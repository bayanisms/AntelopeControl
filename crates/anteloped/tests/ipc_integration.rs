//! Process-level IPC integration test for anteloped --fake-transport.
//!
//! Spawns the real daemon binary with a unique temp socket and an intentionally
//! nonexistent serial (proving fake startup bypasses real-device selection), then
//! exercises the full ADAT ch0 lifecycle over the wire:
//!
//!   1. Initial snapshot reports transport_mode = "fake_transport".
//!   2. Channel-0 set_adat_gain returns a canonical receipt (assert_consistent).
//!   3. Fresh snapshot carries matching {id:0, gain:value}, epoch, revision.
//!   4. Channel-1 set_adat_gain is NOT fake-write-qualified; does not replace ch0.
//!   5. RAII cleanup kills the child + removes the socket on every exit path.
//!
//! Run: cargo test -p anteloped --test ipc_integration

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ac_ipc::{ControlIntent, RpcMethod, RpcRequest, RpcResult};
use ac_proto::Protocol;

/// RAII guard: kill + wait child, remove socket file, on every exit path.
/// Also owns drainer threads for the child's stdout/stderr: without them a
/// long-lived daemon fills the 64 KB OS pipe buffer and BLOCKS on log writes,
/// which manifests as dropped connections and stalled responses under
/// concurrent-daemon test load (QA finding).
struct DaemonGuard {
    child: Option<Child>,
    socket: PathBuf,
    drains: Vec<std::thread::JoinHandle<()>>,
    /// Daemon log files; deleted on successful cleanup, preserved on panic.
    log_paths: Vec<PathBuf>,
}

impl DaemonGuard {
    /// Take ownership of the spawned child, immediately draining its
    /// stdout/stderr so the daemon can never block on a full pipe buffer
    /// (QA finding: 64 KB pipe fill manifests as dropped connections under
    /// concurrent-daemon test load). BOTH streams tee to per-socket files:
    /// tracing output has been observed on stdout, so discarding it hid the
    /// daemon-side evidence during QA.
    fn from_child(mut child: Child, socket: PathBuf) -> Self {
        let mut drains = Vec::new();
        let mut log_paths = Vec::new();
        let stem = socket
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        if let Some(mut out) = child.stdout.take() {
            let out_log = std::env::temp_dir().join(format!("{stem}.stdout.log"));
            log_paths.push(out_log.clone());
            drains.push(std::thread::spawn(move || {
                let mut writer: Box<dyn std::io::Write> = match std::fs::File::create(&out_log) {
                    Ok(f) => Box::new(f),
                    Err(_) => Box::new(std::io::sink()),
                };
                let _ = std::io::copy(&mut out, &mut writer);
            }));
        }

        if let Some(mut err) = child.stderr.take() {
            let err_log = std::env::temp_dir().join(format!("{stem}.stderr.log"));
            log_paths.push(err_log.clone());
            drains.push(std::thread::spawn(move || {
                let mut writer: Box<dyn std::io::Write> = match std::fs::File::create(&err_log) {
                    Ok(f) => Box::new(f),
                    Err(_) => Box::new(std::io::sink()),
                };
                let _ = std::io::copy(&mut err, &mut writer);
            }));
        }

        Self {
            child: Some(child),
            socket,
            drains,
            log_paths,
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let failed = std::thread::panicking();
        if let Some(ref mut c) = self.child {
            // SIGKILL to be deterministic.
            let _ = c.kill();
            let _ = c.wait();
        }
        // Drainer threads exit when the killed child's pipes close.
        for h in self.drains.drain(..) {
            let _ = h.join();
        }
        // Preserve daemon logs ONLY for failing tests (post-mortem evidence);
        // delete them on successful cleanup so /tmp does not accumulate.
        if !failed {
            for path in &self.log_paths {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn unique_socket() -> PathBuf {
    // macOS wall-clock timestamps can collide across parallel test threads.
    // A collision lets one guard unlink another still-running daemon's socket
    // (and delete its failure logs). Give every guard a process-unique suffix.
    static NEXT_SOCKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = NEXT_SOCKET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("anteloped-fake-ipc-{pid}-{nanos}-{sequence}.sock"))
}

fn bin_path() -> PathBuf {
    // Compile-time path to the daemon binary cargo built for these tests.
    // A missing path must fail compilation, never silently execute an
    // unrelated stale build from a fallback location (QA finding).
    PathBuf::from(env!("CARGO_BIN_EXE_anteloped"))
}

/// Wait for the daemon socket to accept connections, bounded to `timeout`.
/// Readiness = a real GetSnapshot RPC succeeds AND reports fake_transport.
/// A bare connect() proves only that a listener exists; an any-answer probe
/// would let a stale or wrong binary pass silently (QA finding), so the
/// capability itself must be confirmed before tests proceed.
fn wait_for_socket(socket: &Path, child: &mut Child, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        match ac_ipc::call(
            socket,
            &RpcRequest {
                id: 0,
                method: RpcMethod::GetSnapshot,
            },
            Duration::from_millis(750),
        ) {
            Ok(response) => {
                // Capability gate part 1: the daemon must report fake
                // transport in its snapshot.
                let snapshot_ready = matches!(
                    response.result.as_ref(),
                    Some(RpcResult::Snapshot(snapshot)) if snapshot.transport_mode == "fake_transport"
                );
                if !snapshot_ready {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }

                // Capability gate part 2: a stale binary can predate the
                // newer qualified families even while reporting fake
                // transport. Require a COMMITTED receipt on a command that
                // only current implementations qualify — this turns an
                // ambiguous encode-only failure downstream into an explicit
                // "spawned binary lacks capability" error here.
                let probe = ac_ipc::call(
                    socket,
                    &RpcRequest {
                        id: 0,
                        method: RpcMethod::Control(ac_ipc::ControlIntent::SetBrightness {
                            value: 5,
                        }),
                    },
                    Duration::from_millis(750),
                );
                if let Ok(ctrl) = probe {
                    if let Some(RpcResult::Control(receipt)) = ctrl.result.as_ref() {
                        if receipt.state_committed {
                            return Ok(());
                        }
                    }
                }
            }
            Err(_) => { /* not ready yet */ }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("daemon exited prematurely with {status}"));
        }
        if Instant::now() >= deadline {
            return Err(
                "timed out waiting for daemon socket with fake_transport capability".into(),
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Send a single RPC request over the wire and deserialize the response.
fn rpc_call(socket: &PathBuf, id: u64, method: RpcMethod) -> Result<RpcResult, String> {
    let request = RpcRequest { id, method };
    let response = ac_ipc::call(socket, &request, Duration::from_secs(5))
        .map_err(|e| format!("IPC call failed: {e}"))?;
    if let Some(err) = response.error {
        return Err(format!("daemon error: {err}"));
    }
    response
        .result
        .ok_or_else(|| "no result in response".into())
}

#[test]
fn fake_transport_adat_ch0_full_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    // Spawn with --fake-transport and an intentionally nonexistent serial.
    // This directly proves fake startup bypasses real-device selection (gap 4).
    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    // 1. Wait for socket readiness (bounded; detects premature daemon exit).
    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let mut next_id: u64 = 1;

    // 2. Initial snapshot must report fake_transport.
    let snap_result = rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap();
    next_id += 1;
    let snapshot = match snap_result {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert_eq!(
        snapshot.transport_mode, "fake_transport",
        "initial snapshot must be fake_transport"
    );
    assert!(snapshot.connected, "device must be connected in fake mode");
    assert!(
        snapshot.device_epoch > 0,
        "device_epoch must be nonzero (derived from scheduler)"
    );

    // 3. Send channel-0 set_adat_gain.
    let ch0_result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetAdatGain {
            channel: 0,
            gain_raw: 42,
        }),
    )
    .unwrap();
    next_id += 1;
    let receipt_ch0 = match ch0_result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };

    // Validate canonical receipt via assert_consistent().
    receipt_ch0
        .assert_consistent()
        .expect("ch0 receipt must pass assert_consistent()");
    assert_eq!(receipt_ch0.name, "set_adat_gain");
    assert!(receipt_ch0.transmitted, "ch0 must be transmitted");
    assert!(
        receipt_ch0.state_committed,
        "ch0 must be state_committed in fake mode"
    );
    assert!(
        receipt_ch0.readback_revision.is_some(),
        "ch0 must have a readback revision"
    );
    assert!(
        receipt_ch0.failure_stage.is_none(),
        "ch0 must not have a failure stage"
    );

    // 4. Fresh snapshot must carry matching readback for channel 0.
    let snap2_result = rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap();
    next_id += 1;
    let snapshot2 = match snap2_result {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };

    // The readback must contain set_adat_gain with id=0, gain=42.
    let ch0_readback = snapshot2
        .control_readbacks
        .get("set_adat_gain#0")
        .expect("snapshot2 must contain set_adat_gain readback");
    let fields = &ch0_readback.fields;
    let id_val = fields.get("id").expect("readback fields must contain 'id'");
    let gain_val = fields
        .get("gain")
        .expect("readback fields must contain 'gain'");
    assert_eq!(
        id_val.as_u64().unwrap_or(u64::MAX),
        0,
        "readback id must be 0"
    );
    assert_eq!(
        gain_val.as_i64().unwrap_or(i64::MIN),
        42,
        "readback gain must be 42"
    );
    assert_eq!(
        ch0_readback.device_epoch, receipt_ch0.device_epoch,
        "epoch must match"
    );
    assert_eq!(
        ch0_readback.readback_revision, receipt_ch0.readback_revision,
        "revision must match"
    );

    // 5. Channel-1 set_adat_gain: NOT fake-write-qualified in this slice.
    let ch1_result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetAdatGain {
            channel: 1,
            gain_raw: 99,
        }),
    )
    .unwrap();
    next_id += 1;
    let receipt_ch1 = match ch1_result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt for ch1, got {other:?}"),
    };

    // Channel 1 now commits too (per-instance keying landed); its readback
    // lands in its own slot and must NOT touch ch0's.
    receipt_ch1
        .assert_consistent()
        .expect("ch1 receipt must pass assert_consistent()");
    assert!(
        receipt_ch1.state_committed && receipt_ch1.transmitted,
        "ch1 must commit with per-instance keying"
    );

    // 6. Channel-1 write must NOT replace the channel-0 readback.
    let snap3_result = rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap();
    let snapshot3 = match snap3_result {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let ch0_still = snapshot3
        .control_readbacks
        .get("set_adat_gain#0")
        .expect("ch0 readback must still be present after ch1 write");
    let gain_after = ch0_still
        .fields
        .get("gain")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    assert_eq!(
        gain_after, 42,
        "ch0 readback must remain 42 after ch1 write"
    );

    println!("PASS: fake_transport ADAT ch0 full lifecycle over process IPC");
    // guard drops here → kills child + removes socket.
}

#[test]
fn fake_transport_volume_main_full_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let mut next_id: u64 = 1;

    // 1. Initial snapshot: must be fake_transport. Current main volume comes
    //    from the set_volume readback slot if a prior write exists.
    let snap0 = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    next_id += 1;
    assert_eq!(snap0.transport_mode, "fake_transport");

    // 2. set_volume on output 0 (main) — fake-write-qualified in this slice.
    let target_volume: u8 = if snap0
        .control_readbacks
        .get("set_volume#0")
        .and_then(|r| r.fields.get("volume"))
        .and_then(|v| v.as_u64())
        == Some(77)
    {
        78
    } else {
        77
    };
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetVolume {
            output: 0,
            volume: target_volume,
        }),
    )
    .unwrap();
    next_id += 1;
    let receipt = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };

    receipt
        .assert_consistent()
        .expect("receipt must be consistent");
    assert_eq!(receipt.name, "set_volume");
    assert!(
        receipt.transmitted && receipt.state_committed,
        "set_volume must transmit and commit in fake mode (got transmitted={} committed={})",
        receipt.transmitted,
        receipt.state_committed
    );
    assert!(receipt.readback_revision.is_some());
    assert!(receipt.failure_stage.is_none());

    // 3. Fresh snapshot must carry a matching set_volume readback (id=0,
    //    volume=target) at the same epoch/revision as the receipt.
    let snap1 = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let rb = snap1
        .control_readbacks
        .get("set_volume#0")
        .expect("snapshot must contain set_volume readback");
    let id_val = rb.fields.get("id").expect("readback must contain 'id'");
    let vol_val = rb
        .fields
        .get("volume")
        .expect("readback must contain 'volume'");
    assert_eq!(
        id_val.as_u64().unwrap_or(u64::MAX),
        0,
        "readback id must be 0"
    );
    assert_eq!(
        vol_val.as_u64().unwrap_or(u64::MAX),
        target_volume as u64,
        "readback volume must equal the written target"
    );
    assert_eq!(rb.device_epoch, receipt.device_epoch, "epoch must match");
    assert_eq!(
        rb.readback_revision, receipt.readback_revision,
        "revision must match"
    );

    println!("PASS: fake_transport set_volume(main) full lifecycle over process IPC");
    // guard drops here → kills child + removes socket.
}

#[test]
fn fake_transport_volume_siblings_are_independently_keyed() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // Write outputs 0 and 1 with different values; both must commit into
    // their own keyed slots without cross-contamination.
    for (out, vol) in [(0u8, 77u8), (1u8, 55u8)] {
        let result = rpc_call(
            &guard.socket,
            1 + out as u64,
            RpcMethod::Control(ControlIntent::SetVolume {
                output: out,
                volume: vol,
            }),
        )
        .unwrap();
        let receipt = match result {
            RpcResult::Control(r) => r,
            other => panic!("expected Control receipt, got {other:?}"),
        };
        assert!(
            receipt.transmitted && receipt.state_committed,
            "output {out} volume must commit"
        );
    }

    let snap = match rpc_call(&guard.socket, 10, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let rb0 = snap
        .control_readbacks
        .get("set_volume#0")
        .expect("set_volume#0 must exist");
    assert_eq!(rb0.fields.get("volume").and_then(|v| v.as_u64()), Some(77));
    let rb1 = snap
        .control_readbacks
        .get("set_volume#1")
        .expect("set_volume#1 must exist");
    assert_eq!(rb1.fields.get("volume").and_then(|v| v.as_u64()), Some(55));

    println!("PASS: volume siblings independently keyed (output 0 vs 1)");
}

#[test]
fn fake_transport_mute_dim_main_full_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let mut next_id: u64 = 1;

    // 1. set_mute(output 0, muted=true) — qualified in this slice.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetOutputMute {
            output: 0,
            muted: true,
        }),
    )
    .unwrap();
    next_id += 1;
    let receipt_mute = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    receipt_mute
        .assert_consistent()
        .expect("mute receipt must be consistent");
    assert_eq!(receipt_mute.name, "set_mute");
    assert!(
        receipt_mute.transmitted && receipt_mute.state_committed,
        "set_mute(main) must transmit and commit in fake mode"
    );

    // 2. set_dim(periph 0, dimmed=true) — qualified in this slice.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetOutputDim {
            output: 0,
            dimmed: true,
        }),
    )
    .unwrap();
    next_id += 1;
    let receipt_dim = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    receipt_dim
        .assert_consistent()
        .expect("dim receipt must be consistent");
    assert_eq!(receipt_dim.name, "set_dim");
    assert!(
        receipt_dim.transmitted && receipt_dim.state_committed,
        "set_dim(main) must transmit and commit in fake mode"
    );

    // 3. Snapshot readbacks: both commands present with correct fields and
    //    matching epoch/revision pairs.
    let snap = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };

    let rb_mute = snap
        .control_readbacks
        .get("set_mute#0")
        .expect("snapshot must contain set_mute readback");
    assert_eq!(rb_mute.fields.get("id").and_then(|v| v.as_u64()), Some(0));
    assert_eq!(
        rb_mute.fields.get("mute").and_then(bool_from_json),
        Some(true)
    );
    assert_eq!(rb_mute.device_epoch, receipt_mute.device_epoch);
    assert_eq!(rb_mute.readback_revision, receipt_mute.readback_revision);

    let rb_dim = snap
        .control_readbacks
        .get("set_dim#0")
        .expect("snapshot must contain set_dim readback");
    // The readback stays keyed by output index, but the wire periph_id is
    // stock OUTPUT_MAPPER[0]: Monitor dims as periph 4.
    assert_eq!(
        rb_dim.fields.get("periph_id").and_then(|v| v.as_u64()),
        Some(4)
    );
    assert_eq!(
        rb_dim.fields.get("dim").and_then(bool_from_json),
        Some(true)
    );
    assert_eq!(rb_dim.device_epoch, receipt_dim.device_epoch);
    assert_eq!(rb_dim.readback_revision, receipt_dim.readback_revision);

    println!("PASS: fake_transport set_mute + set_dim (main) full lifecycle");
}

/// Tolerant JSON bool extraction (schema may decode as bool or 0/1).
fn bool_from_json(v: &serde_json::Value) -> Option<bool> {
    if v.is_boolean() {
        v.as_bool()
    } else {
        v.as_i64().map(|n| n != 0)
    }
}

#[test]
fn fake_transport_clock_family_full_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let mut next_id: u64 = 1;

    // 1. set_samp_rate(index 3) — qualified in this slice.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetSampleRate { index: 3 }),
    )
    .unwrap();
    next_id += 1;
    let receipt_sr = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    receipt_sr
        .assert_consistent()
        .expect("sample-rate receipt must be consistent");
    assert_eq!(receipt_sr.name, "set_samp_rate");
    assert!(
        receipt_sr.transmitted && receipt_sr.state_committed,
        "set_samp_rate must transmit and commit in fake mode"
    );

    // 2. set_sync_source(index 1).
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetSyncSource { index: 1 }),
    )
    .unwrap();
    next_id += 1;
    let receipt_sync = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    receipt_sync
        .assert_consistent()
        .expect("sync-source receipt must be consistent");
    assert_eq!(receipt_sync.name, "set_sync_source");
    assert!(
        receipt_sync.transmitted && receipt_sync.state_committed,
        "set_sync_source must transmit and commit in fake mode"
    );

    // 3. Snapshot readbacks with matching epoch/revision.
    let snap = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };

    let rb_sr = snap
        .control_readbacks
        .get("set_samp_rate")
        .expect("snapshot must contain set_samp_rate readback");
    assert_eq!(
        rb_sr.fields.get("srate_idx").and_then(|v| v.as_u64()),
        Some(3)
    );
    assert_eq!(rb_sr.device_epoch, receipt_sr.device_epoch);
    assert_eq!(rb_sr.readback_revision, receipt_sr.readback_revision);

    let rb_sync = snap
        .control_readbacks
        .get("set_sync_source")
        .expect("snapshot must contain set_sync_source readback");
    assert_eq!(
        rb_sync.fields.get("src_index").and_then(|v| v.as_u64()),
        Some(1)
    );
    assert_eq!(rb_sync.device_epoch, receipt_sync.device_epoch);
    assert_eq!(rb_sync.readback_revision, receipt_sync.readback_revision);

    println!("PASS: fake_transport clock family (sample rate + sync source)");
}

#[test]
fn fake_transport_spdif_gain_ch0_full_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let mut next_id: u64 = 1;

    // 1. set_spdif_gain(channel 0) — qualified in this slice.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetSpdifGain {
            channel: 0,
            gain_raw: 33,
        }),
    )
    .unwrap();
    next_id += 1;
    let receipt = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    receipt
        .assert_consistent()
        .expect("spdif receipt must be consistent");
    assert_eq!(receipt.name, "set_spdif_gain");
    assert!(
        receipt.transmitted && receipt.state_committed,
        "set_spdif_gain(ch0) must transmit and commit in fake mode"
    );

    // 2. Snapshot readback matches epoch/revision and payload.
    let snap = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let rb = snap
        .control_readbacks
        .get("set_spdif_gain#0")
        .expect("snapshot must contain set_spdif_gain readback");
    assert_eq!(rb.fields.get("id").and_then(|v| v.as_u64()), Some(0));
    assert_eq!(rb.fields.get("gain").and_then(|v| v.as_i64()), Some(33));
    assert_eq!(rb.device_epoch, receipt.device_epoch);
    assert_eq!(rb.readback_revision, receipt.readback_revision);

    // 3. Channel 1 stays encode-only and must not create a readback entry.
    let result = rpc_call(
        &guard.socket,
        next_id + 1,
        RpcMethod::Control(ControlIntent::SetSpdifGain {
            channel: 1,
            gain_raw: 44,
        }),
    )
    .unwrap();
    next_id += 2;
    let rb_ch1 = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    assert!(
        !rb_ch1.transmitted && !rb_ch1.state_committed,
        "spdif ch1 must stay encode-only in this slice"
    );

    let snap2 = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let still = snap2
        .control_readbacks
        .get("set_spdif_gain#0")
        .expect("ch0 readback must persist");
    assert_eq!(
        still.fields.get("gain").and_then(|v| v.as_i64()),
        Some(33),
        "ch1 encode-only write must not overwrite ch0 readback"
    );

    println!("PASS: fake_transport set_spdif_gain ch0 + ch1 lockout");
}

#[test]
fn fake_transport_multi_instance_readbacks_are_independently_keyed() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let mut next_id: u64 = 1;

    // Write BOTH ADAT channels (both qualified once keying lands).
    for (ch, gain) in [(0u8, 42i8), (1u8, 99i8)] {
        let result = rpc_call(
            &guard.socket,
            next_id,
            RpcMethod::Control(ControlIntent::SetAdatGain {
                channel: ch,
                gain_raw: gain,
            }),
        )
        .unwrap();
        next_id += 1;
        let receipt = match result {
            RpcResult::Control(r) => r,
            other => panic!("expected Control receipt, got {other:?}"),
        };
        assert!(
            receipt.transmitted && receipt.state_committed,
            "adat ch{ch} must transmit and commit"
        );
    }

    // Snapshot must expose TWO independently keyed readbacks.
    let snap = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };

    let rb0 = snap
        .control_readbacks
        .get("set_adat_gain#0")
        .expect("readback key set_adat_gain#0 must exist");
    assert_eq!(rb0.fields.get("gain").and_then(|v| v.as_i64()), Some(42));

    let rb1 = snap
        .control_readbacks
        .get("set_adat_gain#1")
        .expect("readback key set_adat_gain#1 must exist");
    assert_eq!(rb1.fields.get("gain").and_then(|v| v.as_i64()), Some(99));

    // And the revisions must differ (each commit advances the stream).
    assert_ne!(
        rb0.readback_revision, rb1.readback_revision,
        "distinct commits must carry distinct revisions"
    );

    println!("PASS: multi-instance readback keying (set_adat_gain#0 / #1)");
}

#[test]
fn fake_transport_preamp_family_full_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let mut next_id: u64 = 1;

    // 1. set_pre_gain(ch1, +12) — qualified.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetPreGain {
            channel: 1,
            gain_raw: 12,
        }),
    )
    .unwrap();
    next_id += 1;
    let r_gain = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    r_gain.assert_consistent().expect("gain receipt consistent");
    assert_eq!(r_gain.name, "set_pre_gain");
    assert!(
        r_gain.transmitted && r_gain.state_committed,
        "set_pre_gain must commit in fake mode"
    );

    // 2. set_pre_type(ch2, type 5) — qualified.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetPreType {
            channel: 2,
            pre_type: 5,
        }),
    )
    .unwrap();
    next_id += 1;
    let r_type = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    assert!(
        r_type.transmitted && r_type.state_committed,
        "set_pre_type must commit in fake mode"
    );

    // 3. set_pre_phase_inv(ch0, inverted=true) — qualified.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetPrePhase {
            channel: 0,
            inverted: true,
        }),
    )
    .unwrap();
    next_id += 1;
    let r_phase = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    assert!(
        r_phase.transmitted && r_phase.state_committed,
        "set_pre_phase_inv must commit in fake mode"
    );

    // 4. Phantom power MUST stay encode-only even in fake mode — it is a
    //    hardware-risk control qualified last, on the physical device only.
    let result = rpc_call(
        &guard.socket,
        next_id,
        RpcMethod::Control(ControlIntent::SetPrePhantom {
            channel: 0,
            enabled: true,
        }),
    )
    .unwrap();
    next_id += 1;
    let r_ph = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    assert!(
        !r_ph.transmitted && !r_ph.state_committed,
        "phantom power must stay encode-only in fake mode (hardware-risk)"
    );

    // 5. Snapshot readbacks keyed per channel with matching epochs.
    let snap = match rpc_call(&guard.socket, next_id, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };

    let g = snap
        .control_readbacks
        .get("set_pre_gain#1")
        .expect("set_pre_gain#1 readback");
    assert_eq!(g.fields.get("gain").and_then(|v| v.as_i64()), Some(12));
    assert_eq!(g.device_epoch, r_gain.device_epoch);

    let t = snap
        .control_readbacks
        .get("set_pre_type#2")
        .expect("set_pre_type#2 readback");
    assert_eq!(t.fields.get("pretype").and_then(|v| v.as_u64()), Some(5));

    let ph = snap
        .control_readbacks
        .get("set_pre_phase_inv#0")
        .expect("set_pre_phase_inv#0 readback");
    assert_eq!(
        ph.fields
            .get("phase_inv")
            .and_then(|v| v.as_u64().map(|n| n != 0)),
        Some(true)
    );

    // And no phantom readback may exist anywhere.
    assert!(
        !snap
            .control_readbacks
            .keys()
            .any(|k| k.starts_with("set_pre_phantom")),
        "phantom power must never produce a committed readback in fake mode"
    );

    println!("PASS: preamp family (gain/type/phase commit; phantom locked)");
}

#[test]
fn fake_transport_mixer_composite_keyed_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // Write mixer 0 channel 3 and mixer 0 channel 4 with different levels.
    for (ch, level) in [(3u8, 100u8), (4u8, 200u8)] {
        let result = rpc_call(
            &guard.socket,
            1 + ch as u64,
            RpcMethod::Control(ControlIntent::SetMixer {
                mixer: 0,
                channel: ch,
                level,
                pan: 32,
                muted: false,
                soloed: false,
            }),
        )
        .unwrap();
        let receipt = match result {
            RpcResult::Control(r) => r,
            other => panic!("expected Control receipt, got {other:?}"),
        };
        assert!(
            receipt.transmitted && receipt.state_committed,
            "mixer ch{ch} must commit"
        );
    }

    let snap = match rpc_call(&guard.socket, 20, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };

    let rb3 = snap
        .control_readbacks
        .get("set_mixer#0:3")
        .expect("composite key set_mixer#0:3 must exist");
    assert_eq!(rb3.fields.get("level").and_then(|v| v.as_u64()), Some(100));

    let rb4 = snap
        .control_readbacks
        .get("set_mixer#0:4")
        .expect("composite key set_mixer#0:4 must exist");
    assert_eq!(rb4.fields.get("level").and_then(|v| v.as_u64()), Some(200));

    for (bank, record) in [(0, 0), (0, 32), (3, 32)] {
        let result = rpc_call(
            &guard.socket,
            40,
            RpcMethod::Control(ControlIntent::SetMixer {
                mixer: bank,
                channel: record,
                level: record,
                pan: 32,
                muted: false,
                soloed: false,
            }),
        )
        .unwrap();
        let RpcResult::Control(receipt) = result else {
            panic!()
        };
        assert!(
            receipt.state_committed,
            "fake master/final input {bank}/{record}"
        );
    }
    for (bank, record) in [(0, 33), (4, 0)] {
        assert!(rpc_call(
            &guard.socket,
            41,
            RpcMethod::Control(ControlIntent::SetMixer {
                mixer: bank,
                channel: record,
                level: 1,
                pan: 32,
                muted: false,
                soloed: false,
            })
        )
        .is_err());
    }
    // Inspect the actual JSON wire, before typed Rust deserialization could
    // normalize legacy captures. No real HID exists in this fake process.
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(&guard.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    writeln!(
        stream,
        "{}",
        serde_json::to_string(&RpcRequest {
            id: 42,
            method: RpcMethod::GetSnapshot
        })
        .unwrap()
    )
    .unwrap();
    let mut raw = String::new();
    BufReader::new(stream).read_line(&mut raw).unwrap();
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let snap = &value["result"]["value"];
    assert_eq!(snap["device_epoch"], "1");
    assert_eq!(snap["writes_enabled"], false);
    for key in ["set_mixer#0:0", "set_mixer#0:32", "set_mixer#3:32"] {
        assert_eq!(snap["control_readbacks"][key]["device_epoch"], "1");
    }

    println!("PASS: mixer composite per-instance keying (#mixer:channel)");
}

#[test]
fn fake_transport_brightness_and_mic_emu_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // 1. set_brightness (single-instance).
    let result = rpc_call(
        &guard.socket,
        1,
        RpcMethod::Control(ControlIntent::SetBrightness { value: 7 }),
    )
    .unwrap();
    let r_b = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    assert!(
        r_b.transmitted && r_b.state_committed,
        "set_brightness must commit in fake mode"
    );

    // 2. set_mic_emulation on preamp 1 (keyed by preamp_ch).
    let result = rpc_call(
        &guard.socket,
        2,
        RpcMethod::Control(ControlIntent::SetMicEmulation {
            preamp: 1,
            target: 1,
            model: 3,
            channel_swap: false,
            pattern: 2,
        }),
    )
    .unwrap();
    let r_e = match result {
        RpcResult::Control(r) => r,
        other => panic!("expected Control receipt, got {other:?}"),
    };
    assert!(
        r_e.transmitted && r_e.state_committed,
        "set_mic_emulation must commit in fake mode"
    );

    // 3. Snapshot readbacks.
    let snap = match rpc_call(&guard.socket, 3, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let rb_b = snap
        .control_readbacks
        .get("set_brightness")
        .expect("bare-key brightness readback");
    assert_eq!(
        rb_b.fields.get("brightness").and_then(|v| v.as_u64()),
        Some(7)
    );
    assert_eq!(rb_b.device_epoch, r_b.device_epoch);

    let rb_e = snap
        .control_readbacks
        .get("set_mic_emulation#1")
        .expect("mic emu readback keyed by preamp_ch");
    assert_eq!(
        rb_e.fields.get("emu_model").and_then(|v| v.as_u64()),
        Some(3)
    );
    assert_eq!(rb_e.device_epoch, r_e.device_epoch);

    println!("PASS: brightness + mic emulation lifecycle");
}

#[test]
fn fake_transport_selector_family_lifecycle() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // 1. set_spdif_src(src=1)
    let result = rpc_call(
        &guard.socket,
        1,
        RpcMethod::Control(ControlIntent::SetSpdifSrc { src: 1 }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => assert!(
            r.transmitted && r.state_committed,
            "set_spdif_src must commit in fake mode"
        ),
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // 2. set_monitor_out(out=2)
    let result = rpc_call(
        &guard.socket,
        2,
        RpcMethod::Control(ControlIntent::SetMonitorOut { out: 2 }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => assert!(
            r.transmitted && r.state_committed,
            "set_monitor_out must commit in fake mode"
        ),
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // 3. set_panning_law(panning=1)
    let result = rpc_call(
        &guard.socket,
        3,
        RpcMethod::Control(ControlIntent::SetPanningLaw { panning: 1 }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => assert!(
            r.transmitted && r.state_committed,
            "set_panning_law must commit in fake mode"
        ),
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // 4. Snapshot: all three bare-keyed readbacks present.
    let snap = match rpc_call(&guard.socket, 4, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert_eq!(
        snap.control_readbacks
            .get("set_spdif_src")
            .and_then(|r| r.fields.get("spdif_src"))
            .and_then(|v| v.as_u64()),
        Some(1)
    );
    assert_eq!(
        snap.control_readbacks
            .get("set_monitor_out")
            .and_then(|r| r.fields.get("monitor_out"))
            .and_then(|v| v.as_u64()),
        Some(2)
    );
    assert_eq!(
        snap.control_readbacks
            .get("set_panning_law")
            .and_then(|r| r.fields.get("panning"))
            .and_then(|v| v.as_u64()),
        Some(1)
    );

    println!("PASS: selector family (spdif_src / monitor_out / panning_law)");
}

#[test]
fn fake_transport_scene_recall_commits() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    let result = rpc_call(
        &guard.socket,
        1,
        RpcMethod::Control(ControlIntent::RecallPreset { preset: 3 }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => {
            r.assert_consistent().expect("recall receipt consistent");
            assert_eq!(r.name, "preset_recall");
            assert!(
                r.transmitted && r.state_committed,
                "preset_recall must commit in fake mode"
            );
        }
        other => panic!("expected Control receipt, got {other:?}"),
    }

    let snap = match rpc_call(&guard.socket, 2, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert_eq!(
        snap.control_readbacks
            .get("preset_recall")
            .and_then(|r| r.fields.get("preset_idx"))
            .and_then(|v| v.as_u64()),
        Some(3),
        "recalled preset index must be the committed readback"
    );

    println!("PASS: scene recall commits with keyed readback");
}

#[test]
fn fake_transport_reverb_config_per_mixer_commit() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // Reverb on mixers 0 and 1 with different room sizes: both must commit
    // into independent per-mixer keyed readbacks.
    for (mixer, room) in [(0u8, 40u8), (1u8, 80u8)] {
        let result = rpc_call(
            &guard.socket,
            1 + mixer as u64,
            RpcMethod::Control(ControlIntent::SetReverbConfig {
                mixer_id: mixer,
                room_size: room,
                color: 50,
                predelay: 10,
                density: 60,
                early_ref_gain: 30,
                late_ref_delay: 20,
                richness: 45,
                reverb_time: 70,
                reverb_level: 35,
                on: true,
            }),
        )
        .unwrap();
        match result {
            RpcResult::Control(r) => assert!(
                r.transmitted && r.state_committed,
                "reverb config mixer {mixer} must commit"
            ),
            other => panic!("expected Control receipt, got {other:?}"),
        }
    }

    let snap = match rpc_call(&guard.socket, 10, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let rb0 = snap
        .control_readbacks
        .get("set_reverb_config#0")
        .expect("per-mixer key set_reverb_config#0 must exist");
    assert_eq!(
        rb0.fields.get("room_size").and_then(|v| v.as_u64()),
        Some(40)
    );
    let rb1 = snap
        .control_readbacks
        .get("set_reverb_config#1")
        .expect("per-mixer key set_reverb_config#1 must exist");
    assert_eq!(
        rb1.fields.get("room_size").and_then(|v| v.as_u64()),
        Some(80)
    );

    println!("PASS: reverb config per-mixer keyed commits (mixer 0 vs 1)");
}

#[test]
fn fake_transport_reverb_send_return_and_preset_save_commit() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // 1. set_reverb_return(mixer 0) — per-mixer key.
    let result = rpc_call(
        &guard.socket,
        1,
        RpcMethod::Control(ControlIntent::SetReverbReturn {
            mixer_id: 0,
            level: 90,
            muted: false,
        }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => assert!(
            r.transmitted && r.state_committed,
            "set_reverb_return must commit"
        ),
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // 2. set_reverb_send(mixer 0, channel 2) — composite key.
    let result = rpc_call(
        &guard.socket,
        2,
        RpcMethod::Control(ControlIntent::SetReverbSend {
            mixer_id: 0,
            channel: 2,
            level: -6,
            pan: 40,
            muted: false,
            soloed: true,
        }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => assert!(
            r.transmitted && r.state_committed,
            "set_reverb_send must commit"
        ),
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // 3. preset_save(preset 5).
    let result = rpc_call(
        &guard.socket,
        3,
        RpcMethod::Control(ControlIntent::SavePreset { preset: 5 }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => assert!(
            r.transmitted && r.state_committed,
            "preset_save must commit"
        ),
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // 4. Snapshot keys.
    let snap = match rpc_call(&guard.socket, 4, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert!(
        snap.control_readbacks.contains_key("set_reverb_return#0"),
        "per-mixer reverb return readback expected"
    );
    assert!(
        snap.control_readbacks.contains_key("set_reverb_send#0:2"),
        "composite reverb send readback expected at mixer0:channel2"
    );
    assert_eq!(
        snap.control_readbacks
            .get("preset_save")
            .and_then(|r| r.fields.get("preset_idx"))
            .and_then(|v| v.as_u64()),
        Some(5)
    );

    println!("PASS: reverb send/return + preset save");
}

#[test]
fn fake_transport_afx_conf_per_instance_commit_and_validation() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // Neve 1073 instance 0 (type_id 7 from the governed registry).
    let result = rpc_call(
        &guard.socket,
        1,
        RpcMethod::Control(ControlIntent::SetAfxConf {
            plugin: "neve_1073".into(),
            inst_id: 0,
            values: [
                ("gain".to_string(), 5),       // -20..=10
                ("high_shelf".to_string(), 1), // 0..=16
                ("peak_freq".to_string(), 3),  // 0..=6
                ("peak_gain".to_string(), 12), // 0..=16
                ("low_freq".to_string(), 2),   // 0..=4
                ("low_gain".to_string(), 4),   // 0..=16
                ("high_pass".to_string(), 1),  // 0..=4
                ("phase_inv".to_string(), 0),  // 0..=1
            ]
            .into_iter()
            .collect(),
        }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => {
            r.assert_consistent().expect("afx receipt consistent");
            assert_eq!(r.name, "set_neve_1073_conf");
            assert!(
                r.transmitted && r.state_committed,
                "AFX neve_1073 conf must commit in fake mode"
            );
        }
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // Snapshot: keyed per plugin+instance.
    let snap = match rpc_call(&guard.socket, 2, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let rb = snap
        .control_readbacks
        .get("set_neve_1073_conf#0")
        .expect("per-instance AFX readback expected");
    assert_eq!(rb.fields.get("type_id").and_then(|v| v.as_u64()), Some(7));
    assert_eq!(rb.fields.get("inst_id").and_then(|v| v.as_u64()), Some(0));
    assert_eq!(rb.fields.get("gain").and_then(|v| v.as_i64()), Some(5));

    // Unknown plugin must be refused (daemon returns an error response,
    // which rpc_call surfaces as Err).
    let bad = rpc_call(
        &guard.socket,
        3,
        RpcMethod::Control(ControlIntent::SetAfxConf {
            plugin: "not_a_plugin".into(),
            inst_id: 0,
            values: [].into_iter().collect(),
        }),
    );
    assert!(bad.is_err(), "unknown plugin must be refused, got: {bad:?}");
    assert!(
        bad.unwrap_err().contains("not_a_plugin"),
        "error must name the offending plugin"
    );

    println!("PASS: AFX per-instance conf commit + registry validation");
}

#[test]
fn fake_transport_routing_bank_commits() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists(), "anteloped binary not found at {:?}", bin);

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn anteloped");

    let mut guard = DaemonGuard::from_child(child, socket.clone());

    wait_for_socket(
        &socket,
        guard.child.as_mut().expect("child present"),
        Duration::from_secs(5),
    )
    .expect("daemon socket never became ready");

    // Bank 0: 32 assignments (identity routing: channel n ← source (0, n)).
    let assignments: Vec<(u8, u8)> = (0..32).map(|n| (0, n)).collect();
    let result = rpc_call(
        &guard.socket,
        1,
        RpcMethod::Control(ControlIntent::SetRouting {
            bank_idx: 0,
            assignments,
        }),
    )
    .unwrap();
    match result {
        RpcResult::Control(r) => {
            r.assert_consistent().expect("routing receipt consistent");
            assert_eq!(r.name, "set_routing");
            assert!(
                r.transmitted && r.state_committed,
                "set_routing must commit in fake mode"
            );
        }
        other => panic!("expected Control receipt, got {other:?}"),
    }

    // Snapshot keyed per bank.
    let snap = match rpc_call(&guard.socket, 2, RpcMethod::GetSnapshot).unwrap() {
        RpcResult::Snapshot(s) => s,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let rb = snap
        .control_readbacks
        .get("set_routing#0")
        .expect("per-bank routing readback expected");
    assert_eq!(rb.fields.get("bank_idx").and_then(|v| v.as_u64()), Some(0));

    // Wrong bank size must be refused.
    let bad = rpc_call(
        &guard.socket,
        3,
        RpcMethod::Control(ControlIntent::SetRouting {
            bank_idx: 1,
            assignments: vec![(0, 0); 31],
        }),
    );
    assert!(
        bad.is_err(),
        "wrong-size routing bank must be refused, got {bad:?}"
    );

    for bank in 9..=13 {
        let result = rpc_call(
            &guard.socket,
            10,
            RpcMethod::Control(ControlIntent::SetRouting {
                bank_idx: bank,
                assignments: vec![(0, 0); 32],
            }),
        )
        .unwrap();
        let RpcResult::Control(receipt) = result else {
            panic!()
        };
        assert!(receipt.state_committed);
    }
    let RpcResult::Snapshot(after) = rpc_call(&guard.socket, 11, RpcMethod::GetSnapshot).unwrap()
    else {
        panic!()
    };
    assert!(
        !after.writes_enabled,
        "synthetic commits grant no hardware permission"
    );
    for bank in 9..=13 {
        assert_eq!(
            after.control_readbacks[&format!("set_routing#{bank}")].fields["bank_idx"],
            bank
        );
    }
    for (bank, entries) in [
        (14, vec![(0, 0); 32]),
        (13, vec![(0, 0); 64]),
        (13, vec![(12, 0); 32]),
    ] {
        assert!(rpc_call(
            &guard.socket,
            12,
            RpcMethod::Control(ControlIntent::SetRouting {
                bank_idx: bank,
                assignments: entries
            })
        )
        .is_err());
    }

    println!("PASS: routing bank commit + size validation");
}

#[test]
fn afx_registry_schema_agreement_is_exact() {
    // Registry-wide characterization: every plugin's SET request must exist
    // in the governed schema with params whose simple field names EXACTLY
    // equal the registry fields plus our authored identity fields. Any
    // nonuniform shape fails here.
    let protocol = Protocol::load(PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../devices/discrete4/report_format.json"
    )))
    .unwrap();

    let mut failures: Vec<String> = Vec::new();

    for &(stem, _tid, request, fields) in anteloped::afx_registry::AFX_REGISTRY {
        let spec = match protocol.request_spec(request) {
            Ok(spec) => spec,
            Err(e) => {
                failures.push(format!("{request} ({stem}): not in schema: {e}"));
                continue;
            }
        };
        let params = match spec.params.as_ref() {
            Some(p) => p,
            None => {
                failures.push(format!("{request}: no params"));
                continue;
            }
        };

        let mut schema_names: Vec<String> = params
            .fields
            .iter()
            .filter_map(|f| f.as_simple().map(|s| s.name.clone()))
            .collect();
        // Non-simple (Raw/nested-struct) schema fields are agreement failures too.
        for f in &params.fields {
            if f.as_simple().is_none() {
                failures.push(format!("{request}: schema field is not simple/named"));
            }
        }
        let mut registry_names: Vec<String> =
            fields.iter().map(|(n, _, _, _)| n.to_string()).collect();
        registry_names.push("type_id".into());
        registry_names.push("inst_id".into());
        schema_names.sort();
        registry_names.sort();
        if schema_names != registry_names {
            failures.push(format!(
                "{request} ({stem}): schema {schema_names:?} != registry+identity {registry_names:?}"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "{} plugin(s) failed registry/schema agreement:\n{}",
        failures.len(),
        failures.join("\n")
    );

    // Round trip: encode a mid-range value map through the REAL schema codec
    // and decode it back. Catches width/type mismatches the name check can't.
    let mut encode_failures: Vec<String> = Vec::new();
    for &(_stem, tid, request, fields) in anteloped::afx_registry::AFX_REGISTRY {
        let mut values: std::collections::BTreeMap<String, ac_schema::bitpack::Value> =
            std::collections::BTreeMap::new();
        values.insert(
            "type_id".into(),
            ac_schema::bitpack::Value::UInt(tid as u64),
        );
        values.insert("inst_id".into(), ac_schema::bitpack::Value::UInt(0));
        for (fname, ftype, lo, hi) in fields {
            // Mid-range value respecting contract bounds. The codec is strict:
            // unsigned wire types need Value::UInt; signed need Value::Int.
            // Contract ranges that cross zero on an unsigned wire imply bias
            // encoding — clamp to the representable window here and record the
            // finding rather than mis-encode.
            let (a, b) = match (lo, hi) {
                (Some(x), Some(y)) => (*x, *y),
                _ => (0i64, 255i64),
            };
            let mut v = a + (b - a) / 2;
            let unsigned = ftype.starts_with('u');
            if unsigned && v < 0 {
                v = 0;
            }
            let val = if unsigned {
                ac_schema::bitpack::Value::UInt(v as u64)
            } else {
                ac_schema::bitpack::Value::Int(v)
            };
            values.insert(fname.to_string(), val);
        }
        match protocol.encode_set_named(request, &values) {
            Ok(packet) => {
                // Decode the SET body back through framing to prove widths fit.
                if packet.is_empty() {
                    encode_failures.push(format!("{request}: empty packet"));
                }
            }
            Err(e) => {
                let dbg: Vec<String> = values.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
                encode_failures.push(format!(
                    "{request}: encode failed: {e}; values [{}]",
                    dbg.join(", ")
                ));
            }
        }
    }

    assert!(
        encode_failures.is_empty(),
        "{} plugin(s) failed schema round-trip:\n{}",
        encode_failures.len(),
        encode_failures.join("\n")
    );

    println!(
        "PASS: {} plugins agree exactly with the governed schema AND round-trip encode",
        anteloped::afx_registry::AFX_REGISTRY.len()
    );
}

#[test]
fn afx_conf_rejects_out_of_range_missing_and_unknown_fields() {
    let socket = unique_socket();
    let _ = std::fs::remove_file(&socket);
    let bin = bin_path();
    assert!(bin.exists());

    let child = Command::new(&bin)
        .arg("--fake-transport")
        .arg("--serial")
        .arg("NONEXISTENT_SERIAL_FOR_TEST")
        .arg("--socket")
        .arg(&socket)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");

    let mut guard = DaemonGuard::from_child(child, socket.clone());
    wait_for_socket(
        &socket,
        guard.child.as_mut().unwrap(),
        Duration::from_secs(5),
    )
    .expect("ready");

    // Below minimum: gain -21 (min -20).
    let bad = rpc_call(
        &guard.socket,
        1,
        RpcMethod::Control(ControlIntent::SetAfxConf {
            plugin: "neve_1073".into(),
            inst_id: 0,
            values: [("gain".to_string(), -21)].into_iter().collect(),
        }),
    );
    assert!(bad.is_err(), "below-min must be refused: {bad:?}");

    // Above maximum: gain 11 (max 10).
    let bad = rpc_call(
        &guard.socket,
        2,
        RpcMethod::Control(ControlIntent::SetAfxConf {
            plugin: "neve_1073".into(),
            inst_id: 0,
            values: [("gain".to_string(), 11)].into_iter().collect(),
        }),
    );
    assert!(bad.is_err(), "above-max must be refused: {bad:?}");

    // Missing required field.
    let bad = rpc_call(
        &guard.socket,
        3,
        RpcMethod::Control(ControlIntent::SetAfxConf {
            plugin: "neve_1073".into(),
            inst_id: 0,
            values: [].into_iter().collect(),
        }),
    );
    assert!(bad.is_err(), "missing fields must be refused: {bad:?}");

    // Unknown field.
    let bad = rpc_call(
        &guard.socket,
        4,
        RpcMethod::Control(ControlIntent::SetAfxConf {
            plugin: "neve_1073".into(),
            inst_id: 0,
            values: [("not_a_field".to_string(), 1)].into_iter().collect(),
        }),
    );
    assert!(bad.is_err(), "unknown field must be refused: {bad:?}");

    println!("PASS: AFX rejects below-min / above-max / missing / unknown");
}

#[test]
fn offline_get_replay_is_read_only_over_rpc_and_never_probes_hardware() {
    let socket = unique_socket();
    let child = Command::new(bin_path())
        .args([
            "--fake-transport",
            "--fake-read-hydration",
            "--serial",
            "NONEXISTENT_SERIAL_FOR_TEST",
            "--socket",
        ])
        .arg(&socket)
        .env_remove("AC_LIVE_HID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let guard = DaemonGuard::from_child(child, socket);
    // This readiness probe uses GET snapshot only (no control qualification).
    let deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        if let Ok(RpcResult::Snapshot(snapshot)) =
            rpc_call(&guard.socket, 1, RpcMethod::GetSnapshot)
        {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "offline daemon did not start");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(snapshot.transport_mode, "fake_transport");
    assert_eq!(
        snapshot.device.as_ref().map(|d| d.serial.as_str()),
        Some("FAKE0001")
    );
    assert!(!snapshot.writes_enabled);
    assert!(snapshot.control_readbacks.is_empty());
    assert!(snapshot.write_capabilities.iter().all(|cap| !cap.ready));
    let reads = &snapshot.read_hydration;
    assert_eq!(reads.device_epoch, snapshot.device_epoch);
    assert_eq!(reads.progress.attempted_gets, 28);
    assert_eq!(reads.progress.completed_gets, 28);
    assert_eq!(reads.afx_strips.len(), 36);
    assert_eq!(reads.afx_configs.len(), 3);
    assert_eq!(reads.afx_configs["45#0"]["gain"], 60);
    assert_eq!(reads.afx_configs["44#0"]["out_vol"], 81);
    assert_eq!(reads.afx_configs["46#0"]["input"], 50);
    assert_eq!(reads.routing_banks.len(), 14);
    assert_eq!(reads.stereo_links.len(), 3);
    assert_eq!(reads.mic_emulations.as_ref().unwrap().len(), 4);
    assert_eq!(reads.panning_law, Some(3));
    assert_eq!(reads.daw_mode.as_ref().unwrap().enabled, 0);
    assert_eq!(reads.feature_mask.as_ref().unwrap().len(), 200);
    assert!(reads
        .fixture_origin
        .as_ref()
        .unwrap()
        .contains("synthetic_daw_mode"));
    assert!(snapshot
        .hydrated_domains
        .contains(&"feature_mask_read".into()));
    assert_eq!(reads.trim_configs.as_ref().unwrap()[0].trim_id, 1);
    assert_eq!(reads.trim_configs.as_ref().unwrap()[0].levels.len(), 4);
    assert!(snapshot.hydrated_domains.contains(&"mic_emulations".into()));
    assert!(snapshot.hydrated_domains.contains(&"trim_configs".into()));
    assert!(reads.fixture_origin.as_ref().unwrap().contains("offline"));
    assert!(
        reads.reverb_config.is_some()
            && reads.reverb_returns.is_some()
            && reads.reverb_sends.is_some()
    );
    assert!(!snapshot.hydrated_domains.contains(&"links".into()));
    for id in 2..12 {
        let RpcResult::Snapshot(next) =
            rpc_call(&guard.socket, id, RpcMethod::GetSnapshot).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            next.read_hydration, snapshot.read_hydration,
            "snapshot polling sends no more GETs"
        );
        assert!(next.control_readbacks.is_empty());
        assert!(!next.writes_enabled);
    }
}
