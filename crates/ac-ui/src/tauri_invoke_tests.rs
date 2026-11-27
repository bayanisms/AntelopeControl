//! Actual Tauri argument extraction/dispatch with MockRuntime and private Unix
//! RPC peers. No WebKit, AppKit window, hardware, daemon process or HID owner.
use super::*;
use ac_ipc::{RpcMethod, RpcRequest, RpcResponse, RpcResult};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tauri::{
    test::{mock_builder, mock_context, noop_assets, MockRuntime},
    Manager,
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
struct Peer {
    directory: PathBuf,
    socket: PathBuf,
    requests: Arc<Mutex<Vec<RpcRequest>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Peer {
    fn new(mut reply: impl FnMut(&RpcRequest) -> RpcResponse + Send + 'static) -> Self {
        let directory = PathBuf::from(format!(
            "/private/tmp/ac-invoke-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let socket = directory.join("rpc.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stopped.load(Ordering::Acquire) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut line = String::new();
                        BufReader::new(stream.try_clone().unwrap())
                            .read_line(&mut line)
                            .unwrap();
                        let request: RpcRequest = serde_json::from_str(&line).unwrap();
                        recorded.lock().push(request.clone());
                        let response = reply(&request);
                        let bytes = serde_json::to_vec(&response).unwrap();
                        // A deliberately expired client can close its private
                        // descriptor; no reply failure triggers another call.
                        let _ = stream.write_all(&bytes);
                        let _ = stream.write_all(b"\n");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    Err(error) => panic!("private RPC accept failed: {error}"),
                }
            }
        });
        Self {
            directory,
            socket,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap();
        std::fs::remove_dir_all(&self.directory).unwrap();
    }
}
fn app(peer: &Peer) -> (tauri::App<MockRuntime>, tauri::WebviewWindow<MockRuntime>) {
    let app = mock_builder()
        .manage(AppState {
            daemon: DaemonClient::new(&peer.socket),
            dev_state: Mutex::new(DeviceState::default()),
            lifecycle: None,
        })
        .manage(Mutex::new(session_close::Guard::default()))
        .invoke_handler(tauri::generate_handler![
            super::read_afx_rack,
            super::get_state,
            super::enable_live_write
        ])
        .build(mock_context(noop_assets()))
        .unwrap();
    let webview =
        tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::App("index.html".into()))
            .build()
            .unwrap();
    (app, webview)
}
fn invoke(
    webview: &tauri::WebviewWindow<MockRuntime>,
    command: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, serde_json::Value> {
    tauri::test::get_ipc_response(
        webview,
        tauri::webview::InvokeRequest {
            cmd: command.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: "tauri://localhost".parse().unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.into(),
        },
    )
    .map(|body| body.deserialize::<serde_json::Value>().unwrap())
}
fn activation() -> serde_json::Value {
    serde_json::json!({"serial":"serial7","usage":1,"token":ac_device::LIVE_HID_TOKEN})
}
fn activity() -> session_close::Activity {
    session_close::Activity {
        serial: "serial7".into(),
        device_epoch: "7".into(),
        revision: "0".into(),
        write_revision: "0".into(),
        dirty: false,
        comparable: true,
    }
}
fn snapshot(epoch: u64) -> DaemonSnapshot {
    let mut snapshot = DaemonSnapshot {
        connected: true,
        hydrated: true,
        device_epoch: epoch,
        transport_mode: "device_control".into(),
        writes_enabled: true,
        hydration_state: "read_only_hydrated".into(),
        hydrated_domains: vec!["main_status_0x73".into(), "afx_order".into()],
        state_source: "live_hid_0x73_schema_prefix".into(),
        device: Some(ac_ipc::DeviceIdentity {
            serial: "serial7".into(),
            product: "Discrete4".into(),
            usage_page: 0xffa0,
            usage: 1,
            interface_number: 3,
        }),
        decoded_0x73: Some(serde_json::json!({"power_on":true,"preamp_gains":[1,2,3,4]})),
        ..Default::default()
    };
    snapshot.read_hydration.device_epoch = epoch;
    snapshot.read_hydration.progress.phase = ac_ipc::HydrationPhase::Ready;
    for strip in 0..36 {
        snapshot.read_hydration.afx_addressed.insert(strip);
        snapshot.read_hydration.afx_strips.insert(
            strip,
            vec![
                ac_ipc::AfxSlotIdentity {
                    type_id: 0,
                    inst: 0
                };
                4
            ],
        );
    }
    snapshot
}

#[test]
fn real_invoke_extracts_camel_case_exact_large_and_maximum_epochs() {
    let peer = Peer::new(|request| {
        let RpcMethod::ReadAfxRack { device_epoch } = request.method else {
            panic!("unexpected RPC")
        };
        RpcResponse::success(
            request.id,
            RpcResult::AfxRack(
                [
                    (
                        "device_epoch".into(),
                        serde_json::json!(device_epoch.to_string()),
                    ),
                    ("strips".into(), serde_json::json!(36)),
                ]
                .into_iter()
                .collect(),
            ),
        )
    });
    let (_app, webview) = app(&peer);
    for epoch in [7, 9_007_199_254_740_993, u64::MAX] {
        let result = invoke(
            &webview,
            "read_afx_rack",
            serde_json::json!({"deviceEpoch":epoch.to_string()}),
        )
        .unwrap();
        assert_eq!(result["device_epoch"], epoch.to_string());
        assert_eq!(result["strips"], 36);
    }
    assert_eq!(peer.requests.lock().len(), 3);
}

#[test]
fn real_invoke_rejects_missing_wrong_case_numeric_and_noncanonical_epochs_before_rpc() {
    let peer = Peer::new(|_| panic!("bad invoke reached RPC"));
    let (_app, webview) = app(&peer);
    let mut bodies = vec![
        serde_json::json!({}),
        serde_json::json!({"device_epoch":"7"}),
        serde_json::json!({"deviceEpoch":7}),
        serde_json::json!({"deviceEpoch":u64::MAX}),
        serde_json::json!({"deviceEpoch":null}),
    ];
    for value in [
        "0",
        "07",
        "+7",
        "-7",
        " 7",
        "7.0",
        "18446744073709551616",
        "",
    ] {
        bodies.push(serde_json::json!({"deviceEpoch":value}));
    }
    for body in bodies {
        assert!(invoke(&webview, "read_afx_rack", body).is_err());
    }
    assert!(peer.requests.lock().is_empty());
}

#[test]
fn real_invoke_preserves_daemon_rejection_and_wrong_result_errors_without_fallback() {
    let mut calls = 0;
    let peer = Peer::new(move |request| {
        calls += 1;
        if calls == 1 {
            RpcResponse::error(request.id, "active client owns this scope")
        } else {
            RpcResponse::success(request.id, RpcResult::Pong)
        }
    });
    let (_app, webview) = app(&peer);
    let body = serde_json::json!({"deviceEpoch":"7"});
    assert_eq!(
        invoke(&webview, "read_afx_rack", body.clone()).unwrap_err(),
        "anteloped rejected request: active client owns this scope"
    );
    assert!(invoke(&webview, "read_afx_rack", body)
        .unwrap_err()
        .as_str()
        .unwrap()
        .contains("unexpected daemon result"));
    assert!(peer
        .requests
        .lock()
        .iter()
        .all(|request| matches!(request.method, RpcMethod::ReadAfxRack { device_epoch: 7 })));
}

#[test]
fn real_get_state_invoke_projects_cached_topology_and_clears_it_on_disconnect() {
    let mut calls = 0;
    let peer = Peer::new(move |request| {
        assert_eq!(request.method, RpcMethod::GetSnapshot);
        calls += 1;
        RpcResponse::success(
            request.id,
            RpcResult::Snapshot(if calls == 1 {
                snapshot(u64::MAX)
            } else {
                DaemonSnapshot::default()
            }),
        )
    });
    let (_app, webview) = app(&peer);
    let ready = invoke(&webview, "get_state", serde_json::json!({})).unwrap();
    assert_eq!(ready["device_epoch"], u64::MAX.to_string());
    assert_eq!(ready["device"]["connected"], true);
    assert_eq!(
        ready["read_hydration"]["afx_addressed"]
            .as_array()
            .unwrap()
            .len(),
        36
    );
    assert_eq!(ready["afx_channels"].as_array().unwrap().len(), 36);
    let disconnected = invoke(&webview, "get_state", serde_json::json!({})).unwrap();
    assert_eq!(disconnected["device_epoch"], "0");
    assert_eq!(disconnected["device"]["connected"], false);
    assert!(disconnected["afx_channels"].as_array().unwrap().is_empty());
    assert_eq!(peer.requests.lock().len(), 2);
}

#[test]
fn real_get_state_invoke_surfaces_cached_rpc_failure_as_unknown_not_stale_authority() {
    let peer = Peer::new(|request| RpcResponse::error(request.id, "cached snapshot unavailable"));
    let (_app, webview) = app(&peer);
    let value = invoke(&webview, "get_state", serde_json::json!({})).unwrap();
    assert_eq!(value["device_snapshot_available"], false);
    assert!(value["device_snapshot_error"]
        .as_str()
        .unwrap()
        .contains("cached snapshot unavailable"));
    assert_eq!(value["state_authority"]["writes"], false);
    assert!(value["afx_channels"].as_array().unwrap().is_empty());
    assert_eq!(peer.requests.lock().len(), 1);
}

#[test]
fn real_activation_invoke_rejects_arguments_and_local_work_before_cached_rpc() {
    let peer = Peer::new(|_| panic!("refused activation reached RPC"));
    let (app, webview) = app(&peer);
    for body in [
        serde_json::json!({"serial":"","usage":1,"token":ac_device::LIVE_HID_TOKEN}),
        serde_json::json!({"serial":"serial7","usage":3,"token":ac_device::LIVE_HID_TOKEN}),
        serde_json::json!({"serial":"serial7","usage":1,"token":"wrong"}),
    ] {
        assert!(invoke(&webview, "enable_live_write", body).is_err());
        assert!(app
            .state::<Mutex<session_close::Guard>>()
            .lock()
            .can_retry_connection()
            .is_ok());
    }
    let guard = app.state::<Mutex<session_close::Guard>>();
    guard.lock().publish(activity()).unwrap();
    guard.lock().begin_write("7").unwrap();
    assert!(invoke(&webview, "enable_live_write", activation())
        .unwrap_err()
        .as_str()
        .unwrap()
        .contains("current device control"));
    guard.lock().finish_write("7", true);
    let id = guard.lock().request().unwrap().request_id;
    assert!(invoke(&webview, "enable_live_write", activation())
        .unwrap_err()
        .as_str()
        .unwrap()
        .contains("Cancel closing"));
    guard.lock().cancel(&id).unwrap();
    assert!(peer.requests.lock().is_empty());
}

#[test]
fn real_activation_worker_keeps_guard_exclusive_while_cached_rpc_is_pending() {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let peer = Peer::new(move |request| {
        assert_eq!(request.method, RpcMethod::GetSnapshot);
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut value = snapshot(7);
        value.transport_mode = "read_only".into();
        RpcResponse::success(request.id, RpcResult::Snapshot(value))
    });
    let (app, webview) = app(&peer);
    app.state::<Mutex<session_close::Guard>>()
        .lock()
        .publish(activity())
        .unwrap();
    let handle = app.handle().clone();
    let observer = std::thread::spawn(move || {
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let guard = handle.state::<Mutex<session_close::Guard>>();
        assert!(guard.lock().can_retry_connection().is_err());
        assert!(guard.lock().begin_write("7").is_err());
        let id = guard.lock().request().unwrap().request_id;
        assert!(guard.lock().can_prepare(&id).is_err());
        release_tx.send(()).unwrap();
        id
    });
    assert!(invoke(&webview, "enable_live_write", activation())
        .unwrap_err()
        .as_str()
        .unwrap()
        .contains("GET-only hydration owner"));
    let id = observer.join().unwrap();
    let guard = app.state::<Mutex<session_close::Guard>>();
    assert!(guard.lock().can_prepare(&id).is_ok());
    guard.lock().cancel(&id).unwrap();
    assert!(guard.lock().can_retry_connection().is_ok());
    assert_eq!(peer.requests.lock().len(), 1);
}

#[test]
fn real_activation_invoke_preserves_modern_owner_and_releases_permit_on_rpc_error() {
    let mut calls = 0;
    let peer = Peer::new(move |request| {
        calls += 1;
        if calls == 1 {
            RpcResponse::success(request.id, RpcResult::Snapshot(snapshot(7)))
        } else {
            RpcResponse::error(request.id, "snapshot unavailable")
        }
    });
    let (app, webview) = app(&peer);
    assert!(invoke(&webview, "enable_live_write", activation())
        .unwrap_err()
        .as_str()
        .unwrap()
        .contains("cannot be downgraded"));
    assert!(app
        .state::<Mutex<session_close::Guard>>()
        .lock()
        .can_retry_connection()
        .is_ok());
    assert!(invoke(&webview, "enable_live_write", activation())
        .unwrap_err()
        .as_str()
        .unwrap()
        .contains("snapshot unavailable"));
    assert!(app
        .state::<Mutex<session_close::Guard>>()
        .lock()
        .can_retry_connection()
        .is_ok());
    assert!(peer
        .requests
        .lock()
        .iter()
        .all(|request| request.method == RpcMethod::GetSnapshot));
}
