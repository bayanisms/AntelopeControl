//! Private, bounded FIFO fixture. Never publishes the global stock endpoint,
//! loads vendor code, opens shared memory or creates a hardware owner.
#[cfg(unix)]
mod fixture {
    use ac_device::afx2daw::automation::{Binding, Catalog, Owner, Session};
    use ac_device::afx2daw::wire;
    use ac_device::afx2daw_transport::{DirectoryPolicy, Event, FifoPair, MAX_REPLY_BYTES};
    use anyhow::{bail, Context, Result};
    use clap::Parser;
    use serde::Deserialize;
    use serde_json::json;
    use std::fs::{self, DirBuilder, File};
    use std::io::{Read, Write};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    static CANCELLED: AtomicBool = AtomicBool::new(false);
    extern "C" fn stop(_: libc::c_int) {
        CANCELLED.store(true, Ordering::Release);
    }

    #[derive(Parser)]
    struct Args {
        /// New private directory. Existing directories are always refused.
        #[arg(long)]
        directory: PathBuf,
        /// Version-1 explicit synthetic exchanges, at most 1 MiB / 64 frames.
        #[arg(long)]
        script: PathBuf,
        /// Absolute budget for all exchanges; 100..5000 ms.
        #[arg(long, default_value_t = 3000)]
        budget_ms: u64,
        /// Test event-64 tunnel ping instead of the event-4 control endpoint.
        #[arg(long)]
        tunnel_master: Option<u8>,
        /// Resolve event-32 messages with an explicit offline owner/chain table.
        #[arg(long)]
        automation_profile: Option<PathBuf>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Script {
        version: u8,
        exchanges: Vec<Exchange>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Exchange {
        request_hex: String,
        reply_payload_hex: String,
        #[serde(default = "control_reply")]
        reply_event: Option<u8>,
    }
    fn control_reply() -> Option<u8> {
        Some(4)
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct AutomationProfile {
        epoch: String,
        lease: String,
        master: u8,
        width: u8,
        featured_slots: u8,
        bindings: Vec<Binding>,
    }

    fn exact(value: &str) -> Result<u64> {
        let n: u64 = value.parse()?;
        if n == 0 || n.to_string() != value {
            bail!("automation owner must be an exact nonzero u64 decimal string");
        }
        Ok(n)
    }

    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir(&self.0);
        }
    }

    pub fn run() -> Result<()> {
        let args = Args::parse();
        // The handler only stores a lock-free flag; normal Rust cleanup
        // closes descriptors and removes this fixture's FIFO names.
        unsafe {
            libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
        }
        if std::env::var_os(ac_device::LIVE_HID_ENV).is_some() {
            bail!("remove AC_LIVE_HID before running this offline-only fixture");
        }
        if !(100..=5000).contains(&args.budget_ms)
            || args.tunnel_master.is_some_and(|m| !(4..=35).contains(&m))
        {
            bail!("invalid fixture budget or dedicated tunnel master");
        }
        let mut bytes = Vec::new();
        File::open(&args.script)?
            .take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 1024 * 1024 {
            bail!("fixture exceeds 1 MiB");
        }
        let script: Script = serde_json::from_slice(&bytes)?;
        if script.version != 1 || script.exchanges.is_empty() || script.exchanges.len() > 64 {
            bail!("fixture needs version 1 and 1..64 exchanges");
        }
        let mut decoded = Vec::new();
        for row in script.exchanges {
            if row.request_hex.len() > 2 * (wire::HEADER_BYTES + wire::MAX_PAYLOAD_BYTES)
                || row.reply_payload_hex.len() > 2 * MAX_REPLY_BYTES
            {
                bail!("fixture frame exceeds its endpoint bound");
            }
            let request = hex::decode(row.request_hex)?;
            let reply = hex::decode(row.reply_payload_hex)?;
            if args.tunnel_master.is_some() {
                if request.len() < wire::HEADER_BYTES
                    || request.len()
                        != wire::HEADER_BYTES
                            + u32::from_le_bytes(request[..4].try_into().expect("header")) as usize
                    || ![1, 2, 32, 64].contains(&request[4])
                {
                    bail!("invalid stock tunnel envelope");
                }
            } else {
                wire::decode_control_frame(&request)?;
            }
            let event = row.reply_event.map(Event::try_from).transpose()?;
            if event.is_none() && !reply.is_empty() {
                bail!("one-way fixture event must omit reply data");
            }
            if args.tunnel_master.is_none() && event.is_some_and(|e| e != Event::Control) {
                bail!("control fixture needs event-4 replies");
            }
            decoded.push((request, reply, event));
        }
        let mut automation = if let Some(path) = args.automation_profile {
            let mut bytes = Vec::new();
            File::open(path)?.take(65537).read_to_end(&mut bytes)?;
            if bytes.len() > 65536 {
                bail!("automation profile exceeds 64 KiB");
            }
            let p: AutomationProfile = serde_json::from_slice(&bytes)?;
            if args.tunnel_master != Some(p.master) {
                bail!("automation owner and tunnel master must match");
            }
            // This fixture records UI actions. It must not fabricate immediate
            // feedback; stock suppresses propagation of incoming values.
            if decoded
                .iter()
                .any(|(request, _, reply)| request[4] != 32 || reply.is_some())
            {
                bail!("automation fixture requires one-way event-32 messages");
            }
            let owner = Owner::new(exact(&p.epoch)?, exact(&p.lease)?, p.master, p.width)
                .map_err(anyhow::Error::msg)?;
            let mut session = Session::new(
                owner,
                Catalog::stock(p.featured_slots).map_err(anyhow::Error::msg)?,
            );
            session
                .replace_bindings(owner, &p.bindings)
                .map_err(anyhow::Error::msg)?;
            Some((owner, session))
        } else {
            None
        };
        DirBuilder::new()
            .mode(0o700)
            .create(&args.directory)
            .context("fixture directory must be new")?;
        let directory = Directory(args.directory.canonicalize()?);
        let mut pipe = match args.tunnel_master {
            Some(master) => FifoPair::tunnel(&directory.0, DirectoryPolicy::Private, master)?,
            None => FifoPair::control(&directory.0, DirectoryPolicy::Private)?,
        };
        println!(
            "{}",
            json!({"ready":true,"directory":directory.0,"synthetic_backend":true,
            "hardware_io":false,"vendor_plugin_executed":false,"global_stock_endpoint":false,
            "shared_memory_opened":false,"tunnel_master":args.tunnel_master})
        );
        std::io::stdout().flush()?;
        let deadline = Instant::now() + Duration::from_millis(args.budget_ms);
        let count = decoded.len();
        let mut request_bytes = 0;
        let mut reply_bytes = 0;
        let mut actions = Vec::new();
        for (index, (request, reply, event)) in decoded.into_iter().enumerate() {
            let observed = pipe
                .receive_interruptible(deadline, &CANCELLED)?
                .context("fixture input deadline elapsed")?;
            if observed != request {
                bail!("unexpected fixture frame at exchange {index}");
            }
            if let Some((owner, session)) = &mut automation {
                actions.push(
                    session
                        .resolve(*owner, &observed)
                        .map_err(anyhow::Error::msg)?,
                );
            }
            if let Some(event) = event {
                pipe.send_event_interruptible(event, &reply, deadline, &CANCELLED)?;
                reply_bytes += reply.len() + wire::HEADER_BYTES;
            }
            request_bytes += request.len();
        }
        drop(pipe);
        if let Some((_, session)) = &mut automation {
            session.invalidate();
        }
        if fs::read_dir(&directory.0)?.next().is_some() {
            bail!("fixture FIFO cleanup incomplete");
        }
        drop(directory);
        println!(
            "{}",
            json!({"verdict":"PRIVATE_FIFO_FIXTURE_PASSED","exchanges":count,
            "request_bytes":request_bytes,"reply_bytes":reply_bytes,"pipes_removed":true,
            "hardware_io":false,"synthetic_backend":true,"daw_gets":false,
            "automation_actions":actions,"automation_immediate_feedback_messages":0})
        );
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        fixture::run()
    }
    #[cfg(not(unix))]
    {
        anyhow::bail!("the stock POSIX fixture requires a Unix host")
    }
}
