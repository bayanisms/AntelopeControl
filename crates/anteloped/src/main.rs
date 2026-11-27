use ac_device::default_report_format_path;
use ac_ipc::DEFAULT_SOCKET_PATH;
use anteloped::{serve_connection, DaemonCore};
use anyhow::{bail, Context, Result};
use clap::Parser;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "anteloped",
    about = "Discrete4 state daemon; live writes require an explicit guarded startup mode"
)]
struct Args {
    /// Device serial. Optional: the attached Discrete4 is detected when omitted;
    /// required only when more than one is present.
    #[arg(long)]
    serial: Option<String>,
    /// Exact HID usage on usage page 0xFFA0.
    #[arg(long, default_value_t = 1)]
    usage: u16,
    #[arg(long, default_value = DEFAULT_SOCKET_PATH)]
    socket: PathBuf,
    #[arg(long)]
    schema: Option<PathBuf>,
    /// Enable fake transport mode: writes route through a simulated scheduler
    /// instead of requiring hardware qualification. Intended for integration
    /// testing and frontend development. Production daemons should NOT pass
    /// this flag; they use bounded GET-only hydration by default.
    #[arg(long)]
    fake_transport: bool,
    /// Replay fixed decoded stock examples via simulated GETs, without HID.
    #[arg(long, requires = "fake_transport")]
    fake_read_hydration: bool,
    /// Enable the persistent live HID owner for hardware-qualified controls.
    /// Requires an exact --serial and AC_LIVE_HID=I_ACCEPT_DEVICE_RISK.
    #[arg(long, conflicts_with = "fake_transport")]
    live_write: bool,
    /// User-authorized typed controls with bounded startup/reconnect hydration.
    #[arg(long, conflicts_with_all = ["fake_transport", "live_write"])]
    device_control: bool,
    /// Download optional cabinet response data from Antelope, then exit.
    /// No account, device identifier, HID, or background service is used.
    #[arg(long, conflicts_with_all = ["fake_transport", "live_write", "device_control", "cabinet_data_status"])]
    download_cabinet_data: bool,
    /// Check optional cabinet model data without opening hardware, then exit.
    #[arg(long)]
    cabinet_data_status: bool,
}

fn main() -> Result<()> {
    if let Some(result) = ac_device::afx2daw_resource_client::child_entry(
        &std::env::args_os().skip(1).collect::<Vec<_>>(),
    ) {
        return result.map_err(anyhow::Error::from);
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();
    let args = Args::parse();
    if args.cabinet_data_status {
        return ac_device::afx_config::cabinet_data::resolve()
            .map(|_| println!("Cabinet model data is ready"))
            .map_err(anyhow::Error::msg);
    }
    if args.download_cabinet_data {
        return ac_device::afx_config::cabinet_data::download(|progress| {
            println!(
                "{}: {} MiB{}",
                progress.phase,
                progress.downloaded / (1024 * 1024),
                progress
                    .total
                    .map(|n| format!(" / {} MiB", n / (1024 * 1024)))
                    .unwrap_or_default()
            );
        })
        .map_err(anyhow::Error::msg);
    }
    let schema = args.schema.unwrap_or_else(default_report_format_path);
    let core = Arc::new(DaemonCore::new(&schema)?);
    let renderer = std::env::current_exe()?
        .parent()
        .ok_or_else(|| anyhow::anyhow!("daemon directory unavailable"))?
        .join("ac-afx2daw-renderer");
    core.attach_native_host_runtime(renderer)
        .map_err(anyhow::Error::msg)?;
    // Claim IPC before opening HID: a second daemon must not start another
    // hydration batch against an already-owned connection.
    let listener = bind_private_socket(&args.socket)?;
    let _socket_cleanup = SocketCleanup(args.socket.clone());

    if args.fake_transport {
        // Fake transport: fully synthetic startup, no real HID probe or observer.
        // This prevents the fake daemon from contending with the stock panel
        // for the physical Discrete4 when one is plugged in.
        core.enable_fake_transport();
        let fake_info = ac_device::DeviceInfo {
            path: "fake://discrete4".into(),
            vid: 0x21B1,
            pid: 0xA270,
            manufacturer: Some("Antelope Audio (fake)".into()),
            product: Some("Discrete4 (fake-transport)".into()),
            serial: Some("FAKE0001".into()),
            usage_page: 0xFFA0,
            usage: args.usage,
            interface_number: 0,
        };
        core.set_connected_device(&fake_info);
        if args.fake_read_hydration {
            let mut protocol = ac_proto::Protocol::load(&schema)?;
            let reads =
                anteloped::offline_hydration::replay(&mut protocol, core.snapshot().device_epoch)
                    .map_err(anyhow::Error::msg)?;
            core.publish_read_hydration(reads)
                .map_err(anyhow::Error::msg)?;
        }
        info!("anteloped started in --fake-transport mode; no real HID observed");
    } else if args.live_write {
        let serial = args
            .serial
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--live-write requires an exact --serial"))?;
        let guard = ac_device::LiveGuard::try_acquire()
            .context("--live-write requires the exact AC_LIVE_HID authorization token")?;
        let epoch = core
            .enable_live_writes(guard, serial, args.usage)
            .map_err(anyhow::Error::msg)?;
        info!(
            serial,
            usage = args.usage,
            device_epoch = epoch,
            "persistent live HID owner ready"
        );
    } else {
        if args.device_control {
            ac_device::LiveGuard::try_acquire()
                .context("--device-control requires explicit hardware write authorization")?;
        }
        let allow_control = args.device_control;
        // Production: a single GET-only owner hydrates each connection once.
        // macOS schedules the HID manager on the initializing thread's run
        // loop. Discovery must start on the owner thread too, so subsequent
        // enumeration can observe removal/return instead of a stale cache.
        let requested_serial = args.serial;
        let observer_core = Arc::clone(&core);
        let observer_schema = schema.clone();
        let observer_usage = args.usage;
        thread::Builder::new()
            .name("anteloped-get-only-owner".into())
            .spawn(move || {
                let owner = if allow_control {
                    anteloped::read_only::control_loop
                } else {
                    anteloped::read_only::reader_loop
                };
                // Without --serial the owner detects the attached unit itself.
                owner(
                    observer_core,
                    &observer_schema,
                    requested_serial.as_deref(),
                    observer_usage,
                    &std::sync::atomic::AtomicBool::new(false),
                )
            })?;
    }

    info!(
        socket = %args.socket.display(),
        transport_mode = if args.fake_transport {
            "fake_transport"
        } else if args.device_control {
            "device_control"
        } else if args.live_write {
            "live_write"
        } else {
            "read_only"
        },
        usage = args.usage,
        writes_enabled = args.live_write || args.device_control,
        "anteloped ready"
    );
    // Bounded connection concurrency: each in-flight IPC connection holds one
    // permit. Under a local burst the accept loop BLOCKS instead of spawning
    // unbounded threads/FDs ("Too many open files" observed at ~150
    // simultaneous connections during QA). 64 permits is far above any real
    // client population (UI + acctl) and bounds worst-case resources.
    const MAX_IN_FLIGHT_CONNECTIONS: usize = 64;
    let connection_permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT_CONNECTIONS));
    // Acquire the permit BEFORE accepting so a saturated daemon stops pulling
    // connections out of the backlog: queued peers wait in the kernel queue
    // (holding no FD of ours) instead of exhausting the process FD budget
    // (soft limit observed at 256; burst of 150 previously exhausted it).
    loop {
        let permit = connection_permits.acquire();
        match listener.accept() {
            Ok((stream, _addr)) => {
                let client_core = Arc::clone(&core);
                thread::spawn(move || {
                    let _permit = permit;
                    if let Err(error) = serve_connection(&client_core, stream) {
                        warn!(%error, "IPC request failed");
                    }
                });
            }
            Err(error) => {
                drop(permit);
                error!(%error, "IPC accept failed");
            }
        }
    }
}

/// Minimal counting semaphore (std-only): blocks `acquire` when empty.
struct Semaphore {
    permits: std::sync::Mutex<usize>,
    cond: std::sync::Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            permits: std::sync::Mutex::new(permits),
            cond: std::sync::Condvar::new(),
        }
    }

    /// Block until a permit is free. Takes `Arc<Self>` so the returned ownable
    /// guard can move into a worker thread and release on drop.
    fn acquire(self: &std::sync::Arc<Self>) -> SemaphoreGuard {
        let mut count = self
            .permits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *count == 0 {
            count = self
                .cond
                .wait(count)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *count -= 1;
        SemaphoreGuard {
            sem: std::sync::Arc::clone(self),
        }
    }
}

struct SemaphoreGuard {
    sem: std::sync::Arc<Semaphore>,
}

impl Drop for SemaphoreGuard {
    fn drop(&mut self) {
        let mut count = self
            .sem
            .permits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *count += 1;
        self.sem.cond.notify_one();
    }
}

fn bind_private_socket(path: &Path) -> Result<UnixListener> {
    if path.exists() {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.file_type().is_socket() {
            bail!("refusing to replace non-socket path {}", path.display());
        }
        match UnixStream::connect(path) {
            Ok(_) => bail!("daemon socket already active: {}", path.display()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) => {}
            Err(error) => {
                return Err(error).context("cannot verify existing daemon socket is stale")
            }
        }
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_replay_requires_fake_transport_and_cannot_enable_live_owner() {
        assert!(Args::try_parse_from(["anteloped", "--fake-read-hydration"]).is_err());
        assert!(Args::try_parse_from([
            "anteloped",
            "--fake-read-hydration",
            "--fake-transport",
            "--live-write"
        ])
        .is_err());
        assert!(
            Args::try_parse_from(["anteloped", "--fake-read-hydration", "--fake-transport"])
                .is_ok()
        );
    }

    #[test]
    fn active_socket_is_not_replaced_before_starting_hid() {
        let path =
            std::env::temp_dir().join(format!("anteloped-active-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = bind_private_socket(&path).unwrap();
        assert!(bind_private_socket(&path)
            .unwrap_err()
            .to_string()
            .contains("already active"));
        drop(listener);
        // A stale socket can be reclaimed after its owner closes.
        let replacement = bind_private_socket(&path).unwrap();
        drop(replacement);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn live_write_flag_is_explicit_and_conflicts_with_fake_transport() {
        let live =
            Args::try_parse_from(["anteloped", "--live-write", "--serial", "example-serial"])
                .expect("explicit live-write mode must parse");
        assert!(live.live_write);
        assert!(!live.fake_transport);

        assert!(Args::try_parse_from([
            "anteloped",
            "--live-write",
            "--fake-transport",
            "--serial",
            "example-serial",
        ])
        .is_err());
    }
}
