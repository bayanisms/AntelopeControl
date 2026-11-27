//! Real private host workers with a memory backend and the daemon admission
//! gate. No device, stock endpoint, driver, graphical app or service is opened.
use super::*;
use ac_ipc::afx2daw::HostOperation;
use ac_ipc::retry_quiescence::{Operation, Phase, Reply, Token};

struct AdmittedMemory {
    inner: Arc<Memory>,
    core: Arc<DaemonCore>,
}
impl Backend for AdmittedMemory {
    fn reserve_host_lifetime(
        &self,
    ) -> Result<Option<crate::retry_quiescence::AdmissionPermit>, String> {
        self.core
            .retry_admission
            .try_admit(crate::retry_quiescence::AdmissionKind::HostLifetime)
            .map(Some)
    }
    fn profile(&self) -> Result<Profile, String> {
        self.inner.profile()
    }
    fn channels(&self) -> ChannelStatus {
        self.inner.channels()
    }
    fn capacities(&self) -> Option<BTreeMap<u8, u8>> {
        self.inner.capacities()
    }
    fn observed(&self, key: ChannelKey) -> Result<Observation, String> {
        self.inner.observed(key)
    }
    fn execute(
        &self,
        operation: ChannelOperation,
        cancel: Arc<AtomicBool>,
        timeout: Duration,
    ) -> Result<ChannelReply, String> {
        self.inner.execute(operation, cancel, timeout)
    }
}
fn core() -> Arc<DaemonCore> {
    Arc::new(DaemonCore::new(ac_device::default_report_format_path()).unwrap())
}
fn rpc(core: &DaemonCore, operation: Operation) -> Result<Reply, String> {
    let response = core.handle_request(ac_ipc::RpcRequest {
        id: 1,
        method: ac_ipc::RpcMethod::RetryQuiescence { operation },
    });
    if let Some(error) = response.error {
        return Err(error);
    }
    match response.result {
        Some(ac_ipc::RpcResult::RetryQuiescence(reply)) => Ok(reply),
        other => panic!("unexpected quiescence reply: {other:?}"),
    }
}
fn begin(core: &DaemonCore, digit: char) -> Result<Reply, String> {
    rpc(
        core,
        Operation::Begin {
            request_id: digit.to_string().repeat(32),
            expected_device_epoch: 0,
        },
    )
}
fn abort(core: &DaemonCore, token: Token) {
    assert_eq!(
        rpc(core, Operation::Abort { token }).unwrap().phase,
        Phase::Aborted
    );
}
fn manager(core: &Arc<DaemonCore>, inner: &Arc<Memory>) -> runtime::Manager<AdmittedMemory> {
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    assert!(
        renderer.is_file(),
        "prepare the existing offline renderer first"
    );
    runtime::Manager::fixture(
        Arc::new(AdmittedMemory {
            inner: Arc::clone(inner),
            core: Arc::clone(core),
        }),
        renderer,
    )
}
fn wait(
    manager: &mut runtime::Manager<AdmittedMemory>,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        let status = manager.status();
        if predicate(&status) {
            return status;
        }
        assert!(Instant::now() < until, "{status}");
        thread::sleep(Duration::from_millis(5));
    }
}
fn wait_idle(manager: &mut runtime::Manager<AdmittedMemory>) {
    let until = Instant::now() + Duration::from_secs(4);
    while !manager.retry_is_idle() {
        assert!(Instant::now() < until, "{}", manager.status());
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[cfg(target_os = "macos")]
fn closed_admission_refuses_start_before_creating_a_session_and_aborting_restores_start() {
    let core = core();
    let prepared = begin(&core, '1').unwrap();
    assert_eq!(prepared.phase, Phase::Prepared);
    let token = prepared.token.unwrap();
    let root = Temp::new();
    let directory = root.0.join("session");
    let b = Memory::new();
    let mut manager = manager(&core, &b);
    let operation = HostOperation::StartPrivate {
        device_epoch: 7,
        directory: directory.clone(),
        auto_recover: false,
    };
    assert!(manager.request(operation.clone()).is_err());
    assert!(!directory.exists());
    assert!(manager.retry_is_idle());
    assert!(b.state.lock().operations.is_empty());
    abort(&core, token);
    manager.request(operation).unwrap();
    wait(&mut manager, |s| s["phase"] == "running");
    assert!(directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    manager
        .request(HostOperation::Stop { preserve: false })
        .unwrap();
    wait_idle(&mut manager);
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    assert_eq!(begin(&core, '2').unwrap().phase, Phase::Prepared);
}

#[test]
#[cfg(target_os = "macos")]
fn startup_reply_retains_admission_until_the_actual_worker_and_cleanup_finish() {
    let core = core();
    let root = Temp::new();
    let directory = root.0.join("session");
    let b = Memory::new();
    b.block.store(true, Ordering::Release);
    let mut manager = manager(&core, &b);
    let status = manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: directory.clone(),
            auto_recover: false,
        })
        .unwrap();
    assert_eq!(status["phase"], "starting");
    let until = Instant::now() + Duration::from_secs(1);
    while !b.entered.load(Ordering::Acquire) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(!manager.retry_is_idle());
    assert!(
        begin(&core, '3').is_err(),
        "the returned RPC must not release startup admission"
    );
    assert!(b.state.lock().operations.is_empty());
    manager
        .request(HostOperation::Stop { preserve: true })
        .unwrap();
    wait_idle(&mut manager);
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    assert!(b.state.lock().operations.is_empty());
    assert_eq!(begin(&core, '4').unwrap().phase, Phase::Prepared);
}

#[test]
#[cfg(target_os = "macos")]
fn running_parked_and_recovered_hosts_retain_the_same_lifetime_admission() {
    let core = core();
    let root = Temp::new();
    let directory = root.0.join("session");
    let b = Memory::new();
    let mut manager = manager(&core, &b);
    manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: directory.clone(),
            auto_recover: false,
        })
        .unwrap();
    wait(&mut manager, |s| s["phase"] == "running");
    assert!(begin(&core, '5').is_err());
    b.online.store(false, Ordering::Release);
    wait(&mut manager, |s| s["phase"] == "parked");
    assert!(!manager.retry_is_idle());
    assert!(
        begin(&core, '6').is_err(),
        "parked plugin transport is still a live host"
    );
    b.reconnect(8);
    manager
        .request(HostOperation::Recover { device_epoch: 8 })
        .unwrap();
    wait(&mut manager, |s| {
        s["phase"] == "running" && s["device_epoch"] == "8"
    });
    assert!(begin(&core, '7').is_err());
    manager
        .request(HostOperation::Stop { preserve: false })
        .unwrap();
    wait_idle(&mut manager);
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    assert!(b.state.lock().operations.iter().all(|operation| matches!(
        operation,
        ChannelOperation::Prepare | ChannelOperation::Stop | ChannelOperation::ReclaimAll { .. }
    )));
    assert_eq!(begin(&core, '8').unwrap().phase, Phase::Prepared);
}

#[test]
#[cfg(target_os = "macos")]
fn resumed_worker_holds_admission_after_reply_and_busy_refusal_preserves_the_saved_journal() {
    let core = core();
    let (source, b) = pending_saved_host();
    let original = fs::read(source.0.join("journal.json")).unwrap();
    let saved = saved::SavedHost::inspect(&source.0).unwrap();
    fresh_memory_daemon(&b, 8);
    b.block.store(true, Ordering::Release);
    b.entered.store(false, Ordering::Release);
    let output = Temp::new();
    let directory = output.0.join("session");
    let mut manager = manager(&core, &b);
    let closed = begin(&core, '9').unwrap().token.unwrap();
    let operation = HostOperation::ResumePrivate {
        device_epoch: 8,
        directory: directory.clone(),
        recovery_directory: source.0.clone(),
        expected_source_sha256: saved.source_sha256,
        auto_recover: false,
    };
    assert!(manager.request(operation.clone()).is_err());
    assert!(!directory.exists());
    assert_eq!(fs::read(source.0.join("journal.json")).unwrap(), original);
    abort(&core, closed);
    let started = manager.request(operation).unwrap();
    assert_eq!(started["phase"], "starting");
    let until = Instant::now() + Duration::from_secs(1);
    while !b.entered.load(Ordering::Acquire) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(!manager.retry_is_idle());
    assert!(begin(&core, 'a').is_err());
    assert_eq!(fs::read(source.0.join("journal.json")).unwrap(), original);
    manager
        .request(HostOperation::Stop { preserve: true })
        .unwrap();
    wait_idle(&mut manager);
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    assert_eq!(fs::read(source.0.join("journal.json")).unwrap(), original);
    assert_eq!(begin(&core, 'b').unwrap().phase, Phase::Prepared);
}

#[test]
fn synchronous_startup_failure_releases_admission_without_changing_existing_files() {
    let core = core();
    let root = Temp::new();
    let directory = root.0.join("retained");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("marker"), b"retain existing session").unwrap();
    let b = Memory::new();
    let mut manager = manager(&core, &b);
    assert!(manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: directory.clone(),
            auto_recover: false,
        })
        .is_err());
    assert!(manager.retry_is_idle());
    assert_eq!(
        fs::read(directory.join("marker")).unwrap(),
        b"retain existing session"
    );
    assert!(b.state.lock().operations.is_empty());
    assert_eq!(begin(&core, 'c').unwrap().phase, Phase::Prepared);
}

#[test]
#[cfg(target_os = "macos")]
fn asynchronous_startup_failure_releases_admission_only_after_empty_pool_cleanup() {
    let core = core();
    let root = Temp::new();
    let b = Memory::new();
    b.state.lock().profile_after_prepare = Some(1);
    let mut manager = manager(&core, &b);
    manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: root.0.join("session"),
            auto_recover: false,
        })
        .unwrap();
    wait(&mut manager, |s| s["phase"] == "faulted");
    wait_idle(&mut manager);
    assert!(!b.channels().prepared);
    assert!(b.state.lock().operations.iter().all(|operation| matches!(
        operation,
        ChannelOperation::Prepare | ChannelOperation::Stop
    )));
    assert_eq!(begin(&core, 'd').unwrap().phase, Phase::Prepared);
}

#[test]
fn public_resource_manager_uses_the_real_device_backend_admission_hook() {
    let core = core();
    let token = begin(&core, 'e').unwrap().token.unwrap();
    // Model an already-created DeviceBackend retained across a disconnect.
    // Only its real admission hook is exercised; there is no ready device or
    // runnable renderer/resource executable in this fixture.
    let backend = Arc::new(DeviceBackend {
        core: Arc::downgrade(&core),
        profile: Profile { epoch: 7, slots: 2 },
        identity: "retained offline identity".into(),
    });
    let expected = backend.reserve_host_lifetime().err().unwrap();
    let root = Temp::new();
    let directory = root.0.join("session");
    let mut manager = runtime::Manager::with_backend_and_resources(
        backend,
        "/not-executed-offline-renderer".into(),
        "/not-executed-offline-resource-owner".into(),
    );
    let operation = HostOperation::StartPrivate {
        device_epoch: 7,
        directory: directory.clone(),
        auto_recover: false,
    };
    assert_eq!(manager.request(operation.clone()).unwrap_err(), expected);
    assert!(!directory.exists());
    abort(&core, token);
    let error = manager.request(operation).unwrap_err();
    assert!(error.contains("ready device-control"));
    assert!(!directory.exists());
    assert!(manager.retry_is_idle());
    assert_eq!(begin(&core, 'f').unwrap().phase, Phase::Prepared);
}
