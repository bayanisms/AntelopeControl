// Included only inside the existing lifecycle cfg(test) module. Every peer is
// a private shell/Python fixture; these tests never import device/vendor code.
fn activation_fixture() -> RetryFixture {
    let mut fixture = RetryFixture::new();
    fixture.config.extra_args.clear();
    fixture.config.child_env.clear();
    fixture.snapshot(false, 0);
    fixture
}

fn activation_runtime(fixture: &RetryFixture) -> Arc<LifecycleRuntime> {
    let runtime = fixture.runtime();
    runtime.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
    runtime
}

fn assert_activation_preserved(runtime: &LifecycleRuntime, pid: u32, fixture: &RetryFixture) {
    assert_eq!(runtime.child_pid(), Some(pid));
    assert!(!runtime
        .supervisor
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .child_exited());
    assert_eq!(runtime.config().extra_args, fixture.config.extra_args);
    assert_eq!(runtime.config().child_env, fixture.config.child_env);
    assert_eq!(spawn_sections(&fixture.args).len(), 1);
}

#[test]
fn activation_safety_connected_nonzero_and_unsupported_states_never_prepare_or_stop() {
    for mode in ["connected", "epoch", "legacy", "simulated"] {
        let fixture = activation_fixture();
        let mut snapshot = ac_ipc::DaemonSnapshot::default();
        match mode {
            "connected" => snapshot.connected = true,
            "epoch" => snapshot.device_epoch = 7,
            "legacy" => snapshot.transport_mode = "live_write".into(),
            _ => snapshot.transport_mode = "fake_transport".into(),
        }
        let bytes = serde_json::to_vec(&ac_ipc::RpcResponse::success(
            0,
            RpcResult::Snapshot(snapshot),
        ))
        .unwrap();
        std::fs::write(
            fixture.base.join("response.json"),
            [bytes, b"\n".to_vec()].concat(),
        )
        .unwrap();
        let runtime = activation_runtime(&fixture);
        let pid = runtime.child_pid().unwrap();
        assert!(runtime
            .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
            .unwrap_err()
            .contains("disconnected supported idle owner"));
        assert!(fixture.quiescence_calls().is_empty());
        assert_activation_preserved(&runtime, pid, &fixture);
        activation_cleanup(&runtime);
    }
}

#[test]
fn activation_safety_modern_owner_cannot_be_downgraded_even_after_child_exit() {
    for exited in [false, true] {
        let mut fixture = activation_fixture();
        fixture.config.extra_args = vec!["--device-control".into()];
        fixture.config.child_env = vec![("AC_LIVE_HID".into(), "modern-existing-token".into())];
        let runtime = activation_runtime(&fixture);
        let pid = runtime.child_pid().unwrap();
        if exited {
            let mut slot = runtime.supervisor.lock().unwrap();
            let child = slot.as_mut().unwrap().child.as_mut().unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert!(runtime
            .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
            .unwrap_err()
            .contains("cannot be downgraded"));
        assert_eq!(runtime.child_pid(), Some(pid));
        assert_eq!(runtime.config().extra_args, fixture.config.extra_args);
        assert_eq!(runtime.config().child_env, fixture.config.child_env);
        assert!(fixture.quiescence_calls().is_empty());
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&runtime);
    }
}

#[test]
fn activation_safety_busy_jobs_and_plugin_leases_keep_the_owner_and_config() {
    for busy in ["active job", "active plugin", "orphaned lease"] {
        let fixture = activation_fixture();
        fixture.quiescence_behavior(serde_json::json!({"begin":"busy","busy_error":busy}));
        let runtime = activation_runtime(&fixture);
        let pid = runtime.child_pid().unwrap();
        assert!(runtime
            .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
            .unwrap_err()
            .contains(busy));
        assert_activation_preserved(&runtime, pid, &fixture);
        assert_eq!(fixture.quiescence_calls().len(), 1);
        activation_cleanup(&runtime);
    }
}

#[test]
fn activation_safety_unknown_unresponsive_and_replaced_endpoints_are_preserved() {
    for (point, fault) in [
        ("begin", "malformed"),
        ("begin", "hang"),
        ("begin", "replace"),
        ("begin", "wrong_pid"),
        ("commit", "busy"),
        ("commit", "wrong_pid"),
        ("commit", "connected"),
        ("commit", "replace"),
    ] {
        let fixture = activation_fixture();
        fixture.quiescence_behavior(serde_json::json!({point:fault}));
        let runtime = activation_runtime(&fixture);
        let pid = runtime.child_pid().unwrap();
        let started = Instant::now();
        assert!(runtime
            .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
            .is_err());
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_activation_preserved(&runtime, pid, &fixture);
        if point == "begin" {
            assert!(fixture
                .quiescence_calls()
                .iter()
                .all(|call| call["operation"] != "commit"));
        }
        if point == "commit" && fault == "busy" {
            // A positive Abort resolves a known failed Commit. Unknown or
            // terminal outcomes must retain their original correlation.
            assert!(runtime.pending_retry.lock().unwrap().is_none());
            assert!(fixture
                .quiescence_calls()
                .iter()
                .any(|call| call["operation"] == "abort"));
        } else {
            assert!(runtime.pending_retry.lock().unwrap().is_some());
        }
        activation_cleanup(&runtime);
    }
}

#[test]
fn activation_safety_lost_begin_and_commit_acknowledgements_resolve_exact_attempt() {
    let fixture = activation_fixture();
    fixture.quiescence_behavior(serde_json::json!({"begin":"drop_once","commit":"drop_once"}));
    let runtime = activation_runtime(&fixture);
    let original = runtime.child_pid().unwrap();
    runtime
        .restart_with_live_write("OFFLINE_ACTIVATION", 2, ac_device::LIVE_HID_TOKEN)
        .unwrap();
    assert_ne!(runtime.child_pid(), Some(original));
    let calls = fixture.quiescence_calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["operation"] == "begin")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["operation"] == "commit")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["operation"] == "status")
            .count(),
        2
    );
    assert_eq!(calls[0]["request_id"], calls[1]["request_id"]);
    assert_eq!(calls[0]["request_id"], calls[2]["token"]["request_id"]);
    assert!(runtime.pending_retry.lock().unwrap().is_none());
    assert_eq!(
        runtime.config().child_env,
        vec![(
            ac_device::LIVE_HID_ENV.into(),
            ac_device::LIVE_HID_TOKEN.into()
        )]
    );
    activation_cleanup(&runtime);
}

#[test]
fn activation_safety_unknown_commit_keeps_the_original_token_until_explicit_retry() {
    let fixture = activation_fixture();
    fixture.quiescence_behavior(serde_json::json!({"commit":"drop","status":"drop"}));
    let runtime = activation_runtime(&fixture);
    let pid = runtime.child_pid().unwrap();
    assert!(runtime
        .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
        .is_err());
    assert_activation_preserved(&runtime, pid, &fixture);
    let original = runtime.pending_retry.lock().unwrap().clone().unwrap();
    assert!(original.token.is_some());
    fixture.quiescence_behavior(serde_json::json!({}));
    runtime
        .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
        .unwrap();
    let calls = fixture.quiescence_calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["operation"] == "begin")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["operation"] == "commit")
            .count(),
        1
    );
    assert!(calls
        .iter()
        .any(|call| call["operation"] == "status" && call["request_id"] == original.request_id));
    assert_ne!(runtime.child_pid(), Some(pid));
    activation_cleanup(&runtime);
}

#[test]
fn activation_safety_already_reaped_owned_child_needs_no_live_quiescence() {
    let fixture = activation_fixture();
    let runtime = activation_runtime(&fixture);
    let original = runtime.child_pid().unwrap();
    {
        let mut slot = runtime.supervisor.lock().unwrap();
        let child = slot.as_mut().unwrap().child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }
    runtime
        .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
        .unwrap();
    assert_ne!(runtime.child_pid(), Some(original));
    assert!(fixture.quiescence_calls().is_empty());
    activation_cleanup(&runtime);
}

#[test]
fn activation_safety_partial_live_start_retains_child_and_token_without_rollback() {
    for fault in ["malformed", "hang"] {
        let fixture = activation_fixture();
        let script = std::fs::read_to_string(&fixture.config.daemon_bin).unwrap();
        let response = if fault == "malformed" {
            "        conn.sendall(b'invalid\\n')"
        } else {
            "        while True: time.sleep(.01)"
        };
        let script = script.replace("    conn.sendall(resp)", &format!(
            "    if os.environ.get('AC_LIVE_HID') == 'I_ACCEPT_DEVICE_RISK':\n{response}\n    else: conn.sendall(resp)"
        ));
        write_executable(&fixture.config.daemon_bin, &script);
        let runtime = activation_runtime(&fixture);
        let original = runtime.child_pid().unwrap();
        let error = runtime
            .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
            .unwrap_err();
        assert!(
            error.contains("live child and activation config retained"),
            "{error}"
        );
        let current = runtime.child_pid().unwrap();
        assert_ne!(current, original);
        assert!(!runtime
            .supervisor
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .child_exited());
        assert!(runtime
            .config()
            .extra_args
            .iter()
            .any(|arg| arg == "--live-write"));
        assert_eq!(
            runtime.config().child_env,
            vec![(
                ac_device::LIVE_HID_ENV.into(),
                ac_device::LIVE_HID_TOKEN.into()
            )]
        );
        assert_eq!(
            spawn_sections(&fixture.args).len(),
            2,
            "Unknown startup must never trigger a third rollback spawn"
        );
        assert!(runtime
            .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
            .is_err());
        assert_eq!(runtime.child_pid(), Some(current));
        activation_cleanup(&runtime);
    }
}

#[test]
fn activation_safety_dead_live_start_does_not_remove_unknown_rollback_endpoint() {
    let fixture = activation_fixture();
    let marker = fixture.config.socket_path.clone();
    let script = std::fs::read_to_string(&fixture.config.daemon_bin).unwrap().replace(
        "exec python3 -c",
        &format!("if [[ \"${{AC_LIVE_HID:-}}\" == \"I_ACCEPT_DEVICE_RISK\" ]]; then printf '%s' preserved > '{}'; exit 7; fi\nexec python3 -c", marker.display()),
    );
    write_executable(&fixture.config.daemon_bin, &script);
    let runtime = activation_runtime(&fixture);
    assert!(runtime
        .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
        .is_err());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "preserved");
    assert_eq!(spawn_sections(&fixture.args).len(), 2);
    assert_eq!(runtime.config().child_env, fixture.config.child_env);
    assert_eq!(runtime.config().extra_args, fixture.config.extra_args);
    assert!(
        runtime
            .supervisor
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .shut_down
    );
    activation_cleanup(&runtime);
}

#[test]
fn activation_safety_competing_ready_peer_cannot_be_claimed_as_the_spawned_child() {
    let fixture = activation_fixture();
    let original_script = std::fs::read_to_string(&fixture.config.daemon_bin).unwrap();
    let script = original_script.replace(
        "exec python3 -c",
        &format!(
            "if [[ \"${{AC_LIVE_HID:-}}\" == \"I_ACCEPT_DEVICE_RISK\" ]]; then touch '{}'; exec /bin/sleep 30; fi\nexec python3 -c",
            fixture.base.join("live-child-waiting").display()
        ),
    );
    write_executable(&fixture.config.daemon_bin, &script);
    let runtime = activation_runtime(&fixture);
    let worker_runtime = Arc::clone(&runtime);
    let worker = thread::spawn(move || {
        worker_runtime.restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !fixture.base.join("live-child-waiting").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    let listener = UnixListener::bind(&fixture.config.socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let identity = socket_identity(&fixture.config.socket_path)
        .unwrap()
        .unwrap();
    let peer = listener.try_clone().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_for_peer = Arc::clone(&requests);
    let (stop, stopped) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        while matches!(
            stopped.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ) {
            match peer.accept() {
                Ok((mut stream, _)) => {
                    // macOS reports EINVAL here when the prober already hung up.
                    if stream
                        .set_read_timeout(Some(Duration::from_millis(100)))
                        .is_err()
                    {
                        continue;
                    }
                    let mut bytes = [0; 4096];
                    if stream.read(&mut bytes).is_ok_and(|length| length > 0) {
                        requests_for_peer.fetch_add(1, Ordering::Relaxed);
                        let _ = stream.write_all(&valid_snapshot_response_bytes());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(_) => break,
            }
        }
    });
    // A compatible same-user peer is ready at exactly the target path, while
    // the spawned Child remains alive elsewhere and has no listening socket.
    let result = worker.join().unwrap();
    stop.send(()).unwrap();
    server.join().unwrap();
    let result = result.unwrap_err();
    assert!(result.contains("another process"), "{result}");
    assert!(result.contains("live child and activation config retained"));
    assert_eq!(
        requests.load(Ordering::Relaxed),
        0,
        "PID rejection precedes even a cached request"
    );
    assert_eq!(
        socket_identity(&fixture.config.socket_path).unwrap(),
        Some(identity)
    );
    assert!(!runtime
        .supervisor
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .child_exited());
    assert!(runtime
        .supervisor
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .owned_socket
        .is_none());
    assert_eq!(spawn_sections(&fixture.args).len(), 2);
    assert!(runtime
        .config()
        .extra_args
        .iter()
        .any(|arg| arg == "--live-write"));
    activation_cleanup(&runtime);
    assert_eq!(
        socket_identity(&fixture.config.socket_path).unwrap(),
        Some(identity)
    );
}

#[test]
fn activation_safety_close_startup_and_recovery_markers_refuse_without_device_work() {
    for state in ["close", "starting", "recovering", "worker"] {
        let fixture = activation_fixture();
        let runtime = activation_runtime(&fixture);
        let pid = runtime.child_pid().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        match state {
            "close" => {
                let _ = runtime.prepare_session_checkpoint("activation-close");
            }
            "starting" => runtime.set_status(LifecyclePhase::Starting, None),
            "recovering" => runtime.set_status(LifecyclePhase::Recovering, None),
            _ => {
                let signal = Arc::clone(&release);
                *runtime.setup_thread.lock().unwrap() = Some(thread::spawn(move || {
                    while !signal.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(1));
                    }
                }));
            }
        }
        assert!(
            runtime
                .restart_with_live_write("OFFLINE_ACTIVATION", 1, ac_device::LIVE_HID_TOKEN)
                .is_err(),
            "{state}"
        );
        assert_activation_preserved(&runtime, pid, &fixture);
        assert!(fixture.quiescence_calls().is_empty());
        release.store(true, Ordering::Release);
        activation_cleanup(&runtime);
    }
}

// Explicit teardown authority applies only to inert children created by these
// tests. Production shutdown must retain a live unconfirmed startup.
pub(super) fn activation_cleanup(runtime: &LifecycleRuntime) {
    runtime.shutdown();
    {
        let mut slot = runtime.supervisor.lock().unwrap();
        if let Some(child) = slot.as_mut().and_then(|sup| sup.child.as_mut()) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    {
        let mut close = runtime.session_close.lock().unwrap();
        for sup in &mut close.deferred_installs {
            if let Some(child) = sup.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    runtime.shutdown();
}

fn cleanup_test_supervisor(supervisor: &mut DaemonSupervisor) {
    if supervisor.ownership == Ownership::Owned {
        if let Some(child) = supervisor.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    supervisor.shutdown();
}
