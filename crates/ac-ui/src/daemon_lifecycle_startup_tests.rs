// General cold-boot/retry/recovery startup contracts. Private inert peers only.
fn startup_fault(fixture: &RetryFixture, fault: &str) {
    let script = std::fs::read_to_string(&fixture.config.daemon_bin).unwrap();
    let replacement = match fault {
        "malformed" => "    conn.sendall(b'invalid\\n')".to_string(),
        "stall" => "    while True: time.sleep(.01)".to_string(),
        "recoverable" => format!("    if os.path.exists('{}'): conn.sendall(b'invalid\\n')\n    else: conn.sendall(resp)", fixture.base.join("snapshot-fault").display()),
        _ => unreachable!(),
    };
    write_executable(
        &fixture.config.daemon_bin,
        &script.replace("    conn.sendall(resp)", &replacement),
    );
}

#[test]
fn general_startup_malformed_stalled_and_never_bound_children_remain_tracked() {
    for fault in ["malformed", "stall", "never-bound"] {
        let mut fixture = activation_fixture();
        fixture.config.extra_args = vec!["--device-control".into()];
        fixture.config.child_env =
            vec![(ac_device::LIVE_HID_ENV.into(), "inert-modern-token".into())];
        fixture.config.readiness_timeout = Duration::from_millis(150);
        if fault == "never-bound" {
            write_executable(
                &fixture.config.daemon_bin,
                "#!/bin/bash\nexec /bin/sleep 30\n",
            );
        } else {
            startup_fault(&fixture, fault);
        }
        let started = Instant::now();
        let supervisor = DaemonSupervisor::connect(&fixture.config).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(supervisor.startup_error.is_some(), "{fault}");
        assert!(supervisor.owned_socket.is_none());
        let pid = supervisor.child.as_ref().unwrap().id();
        let runtime = fixture.runtime();
        runtime.install_supervisor(supervisor);
        assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
        assert_eq!(runtime.child_pid(), Some(pid));
        assert_eq!(runtime.config().extra_args, fixture.config.extra_args);
        assert_eq!(runtime.config().child_env, fixture.config.child_env);
        runtime.shutdown();
        assert_eq!(runtime.child_pid(), Some(pid));
        assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
        assert!(!runtime
            .supervisor
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .child_exited());
        assert!(fixture.quiescence_calls().is_empty());
        activation_cleanup(&runtime);
    }
}

#[test]
fn general_startup_foreign_ready_listener_never_becomes_owned_endpoint() {
    let fixture = activation_fixture();
    write_executable(
        &fixture.config.daemon_bin,
        &format!(
            "#!/bin/bash\ntouch '{}'\nexec /bin/sleep 30\n",
            fixture.base.join("spawned").display()
        ),
    );
    let config = fixture.config.clone();
    let worker = thread::spawn(move || DaemonSupervisor::connect(&config));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !fixture.base.join("spawned").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    let listener = UnixListener::bind(&fixture.config.socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let identity = socket_identity(&fixture.config.socket_path).unwrap();
    let peer = listener.try_clone().unwrap();
    let (stop, stopped) = std::sync::mpsc::channel();
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&requests);
    let server = thread::spawn(move || {
        while matches!(
            stopped.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ) {
            match peer.accept() {
                Ok((mut stream, _)) => {
                    // A probe that already hung up makes this fail; it sent nothing.
                    if stream
                        .set_read_timeout(Some(Duration::from_millis(100)))
                        .is_err()
                    {
                        continue;
                    }
                    let mut bytes = [0; 4096];
                    if stream.read(&mut bytes).is_ok_and(|n| n > 0) {
                        counted.fetch_add(1, Ordering::Relaxed);
                        let _ = stream.write_all(&valid_snapshot_response_bytes());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(_) => break,
            }
        }
    });
    let supervisor = worker.join().unwrap().unwrap();
    stop.send(()).unwrap();
    server.join().unwrap();
    assert!(supervisor
        .startup_error
        .as_deref()
        .is_some_and(|error| error.contains("another process")));
    assert!(supervisor.owned_socket.is_none());
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    let runtime = fixture.runtime();
    runtime.install_supervisor(supervisor);
    assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
    assert!(runtime.retry_connection().is_err());
    assert!(fixture.quiescence_calls().is_empty());
    activation_cleanup(&runtime);
    assert_eq!(
        socket_identity(&fixture.config.socket_path).unwrap(),
        identity
    );
}

#[test]
fn general_startup_explicit_retry_confirms_same_child_without_restart_or_quiescence() {
    let fixture = activation_fixture();
    std::fs::write(fixture.base.join("snapshot-fault"), b"fault").unwrap();
    startup_fault(&fixture, "recoverable");
    let supervisor = DaemonSupervisor::connect(&fixture.config).unwrap();
    assert!(supervisor.startup_error.is_some());
    let pid = supervisor.child.as_ref().unwrap().id();
    let runtime = fixture.runtime();
    runtime.install_supervisor(supervisor);
    std::fs::remove_file(fixture.base.join("snapshot-fault")).unwrap();
    let mut failures = 0;
    runtime.check_health(&mut failures);
    assert_eq!(
        runtime.status().phase,
        LifecyclePhase::Failed,
        "Health cannot erase unknown process identity"
    );
    runtime.retry_connection().unwrap();
    assert_eq!(runtime.child_pid(), Some(pid));
    assert_eq!(runtime.status().phase, LifecyclePhase::Running);
    let slot = runtime.supervisor.lock().unwrap();
    assert!(slot.as_ref().unwrap().startup_error.is_none());
    assert!(slot.as_ref().unwrap().owned_socket.is_some());
    drop(slot);
    assert_eq!(spawn_sections(&fixture.args).len(), 1);
    assert!(fixture.quiescence_calls().is_empty());
    activation_cleanup(&runtime);
}

#[test]
fn general_startup_unknown_child_blocks_stop_and_drop_does_not_kill_it() {
    let mut fixture = activation_fixture();
    fixture.config.readiness_timeout = Duration::from_millis(80);
    write_executable(
        &fixture.config.daemon_bin,
        "#!/bin/bash\nexec /bin/sleep 30\n",
    );
    let mut supervisor = DaemonSupervisor::connect(&fixture.config).unwrap();
    let pid = supervisor.child.as_ref().unwrap().id();
    assert!(supervisor.stop_for_retry().is_err());
    supervisor.shutdown();
    assert!(!supervisor.child_exited());
    drop(supervisor);
    // The PID belongs exclusively to this test's inert sleep child. Drop must
    // preserve it; this explicit test teardown then kills and reaps it.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) },
        pid as libc::pid_t
    );
}

#[test]
fn general_startup_ready_child_drop_never_grants_stop_or_socket_cleanup_authority() {
    let fixture = activation_fixture();
    let supervisor = DaemonSupervisor::connect(&fixture.config).unwrap();
    assert!(supervisor.startup_error.is_none());
    let pid = supervisor.child.as_ref().unwrap().id();
    let identity = supervisor.owned_socket;
    drop(supervisor);
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);
    assert!(matches!(
        probe(&fixture.config.socket_path, fixture.config.probe_timeout),
        ProbeOutcome::Ready
    ));
    assert_eq!(
        socket_identity(&fixture.config.socket_path).unwrap(),
        identity
    );
    assert!(fixture.quiescence_calls().is_empty());
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) },
        pid as libc::pid_t
    );
}

#[test]
fn general_startup_late_ready_install_is_preserved_without_idle_stop_proof() {
    let fixture = activation_fixture();
    let runtime = fixture.runtime();
    runtime.shutdown();
    let supervisor = DaemonSupervisor::connect(&fixture.config).unwrap();
    assert!(supervisor.startup_error.is_none());
    let pid = supervisor.child.as_ref().unwrap().id();
    runtime.install_supervisor(supervisor);
    assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
    runtime.shutdown();
    assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
    let mut slot = runtime.supervisor.lock().unwrap();
    let retained = slot.as_mut().unwrap();
    assert_eq!(retained.child.as_ref().unwrap().id(), pid);
    assert!(!retained.child_exited());
    drop(slot);
    assert!(fixture.quiescence_calls().is_empty());
    assert!(matches!(
        probe(&fixture.config.socket_path, fixture.config.probe_timeout),
        ProbeOutcome::Ready
    ));
    runtime.retry_connection().unwrap();
    assert_eq!(runtime.child_pid(), Some(pid));
    assert_eq!(runtime.status().phase, LifecyclePhase::Running);
    assert_eq!(spawn_sections(&fixture.args).len(), 1);
    assert!(fixture.quiescence_calls().is_empty());
    activation_cleanup(&runtime);
}

#[test]
fn general_startup_late_unknown_install_is_retained_after_shutdown() {
    let mut fixture = activation_fixture();
    fixture.config.readiness_timeout = Duration::from_millis(80);
    write_executable(
        &fixture.config.daemon_bin,
        "#!/bin/bash\nexec /bin/sleep 30\n",
    );
    let runtime = fixture.runtime();
    runtime.shutdown();
    let supervisor = DaemonSupervisor::connect(&fixture.config).unwrap();
    let pid = supervisor.child.as_ref().unwrap().id();
    runtime.install_supervisor(supervisor);
    assert_eq!(runtime.child_pid(), Some(pid));
    assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
    runtime.shutdown();
    assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
    let mut slot = runtime.supervisor.lock().unwrap();
    let retained = slot.as_mut().unwrap();
    assert_eq!(retained.child.as_ref().unwrap().id(), pid);
    assert!(!retained.child_exited());
    drop(slot);
    assert!(runtime.retry_connection().is_err());
    assert!(runtime
        .prepare_session_checkpoint("late-startup-close")
        .is_err());
    activation_cleanup(&runtime);
}

#[test]
fn general_startup_recovery_retains_unconfirmed_child_without_spending_more_attempts() {
    let fixture = activation_fixture();
    let runtime = activation_runtime(&fixture);
    let original = runtime.child_pid().unwrap();
    startup_fault(&fixture, "malformed");
    {
        let mut slot = runtime.supervisor.lock().unwrap();
        let child = slot.as_mut().unwrap().child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }
    runtime.start_crash_monitor();
    let deadline = Instant::now() + Duration::from_secs(3);
    while runtime.child_pid() == Some(original) || runtime.status().phase != LifecyclePhase::Failed
    {
        assert!(
            Instant::now() < deadline,
            "Recovery did not retain its failed startup"
        );
        thread::sleep(Duration::from_millis(2));
    }
    let retained = runtime.child_pid().unwrap();
    assert_ne!(retained, original);
    assert_eq!(runtime.status().restart_attempt, 1);
    thread::sleep(Duration::from_millis(250));
    assert_eq!(runtime.child_pid(), Some(retained));
    assert_eq!(runtime.status().restart_attempt, 1);
    assert_eq!(spawn_sections(&fixture.args).len(), 2);
    assert_eq!(runtime.config().extra_args, fixture.config.extra_args);
    assert_eq!(runtime.config().child_env, fixture.config.child_env);
    assert!(runtime
        .supervisor
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .startup_error
        .is_some());
    activation_cleanup(&runtime);
}

#[test]
fn general_startup_second_install_never_drops_a_live_owned_supervisor() {
    let first = activation_fixture();
    let second = activation_fixture();
    let runtime = activation_runtime(&first);
    let original = runtime.child_pid().unwrap();
    let later = DaemonSupervisor::connect(&second.config).unwrap();
    let later_pid = later.child.as_ref().unwrap().id();
    runtime.install_supervisor(later);
    assert_eq!(runtime.status().phase, LifecyclePhase::Failed);
    assert_eq!(runtime.child_pid(), Some(original));
    let mut close = runtime.session_close.lock().unwrap();
    let retained = close.deferred_installs.first_mut().unwrap();
    assert_eq!(retained.child.as_ref().unwrap().id(), later_pid);
    assert!(!retained.child_exited());
    drop(close);
    assert!(matches!(
        probe(&first.config.socket_path, first.config.probe_timeout),
        ProbeOutcome::Ready
    ));
    assert!(matches!(
        probe(&second.config.socket_path, second.config.probe_timeout),
        ProbeOutcome::Ready
    ));
    assert_eq!(runtime.config().socket_path, first.config.socket_path);
    activation_cleanup(&runtime);
}
