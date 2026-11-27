//! Explicit native-host supervision on a transport thread. Status/RPC do not
//! wait for device reads, renderer setup, recovery, or a plugin's FIFO traffic.
use super::*;
use ac_ipc::afx2daw::HostOperation;
use parking_lot::Mutex;
use std::{
    path::{Path, PathBuf},
    sync::Weak,
    time::Instant,
};
type Factory<B> = Arc<dyn Fn() -> Result<Arc<B>, String> + Send + Sync>;
enum Command {
    Recover(u64),
    Stop(bool),
}
pub(super) struct StopControl {
    pub(super) stop: Arc<AtomicBool>,
    work: Mutex<Option<Arc<AtomicBool>>>,
}
impl StopControl {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            work: Mutex::new(None),
        }
    }
    fn request(&self) {
        let work = self.work.lock();
        self.stop.store(true, Ordering::Release);
        if let Some(work) = work.as_ref() {
            work.store(true, Ordering::Release);
        }
    }
    pub(super) fn register(&self, flag: Arc<AtomicBool>) {
        let mut work = self.work.lock();
        if self.stop.load(Ordering::Acquire) {
            flag.store(true, Ordering::Release);
        }
        *work = Some(flag);
    }
}
struct Running {
    commands: mpsc::SyncSender<Command>,
    stop_control: Arc<StopControl>,
    status: Arc<Mutex<Value>>,
    worker: Option<thread::JoinHandle<Option<crate::retry_quiescence::AdmissionPermit>>>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.stop_control.request();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
pub struct Manager<B: Backend> {
    factory: Option<Factory<B>>,
    running: Option<Running>,
    renderer: Option<PathBuf>,
    resource_executable: Option<PathBuf>,
    last: Value,
}
impl<B: Backend> Default for Manager<B> {
    fn default() -> Self {
        Self {
            factory: None,
            running: None,
            renderer: None,
            resource_executable: None,
            last: json!({"phase":"stopped","transport_scope":"private","global_stock_endpoint_enabled":false,"audio_transport_verified":false}),
        }
    }
}
impl Manager<DeviceBackend> {
    pub fn attach(&mut self, core: Weak<DaemonCore>, renderer: PathBuf) -> Result<(), String> {
        if self.factory.is_some() {
            return Err("native host manager already initialized".into());
        }
        self.renderer = Some(renderer);
        self.resource_executable = Some(std::env::current_exe().map_err(|e| e.to_string())?);
        self.factory = Some(Arc::new(move || {
            Ok(Arc::new(DeviceBackend::new(
                core.upgrade().ok_or("native daemon stopped")?,
            )?))
        }));
        Ok(())
    }
}
impl<B: Backend> Manager<B> {
    /// Injectable backend and real process-owned transport for offline host
    /// qualification. Device authority remains entirely in the supplied backend.
    pub fn with_backend_and_resources(
        backend: Arc<B>,
        renderer: PathBuf,
        executable: PathBuf,
    ) -> Self {
        Self {
            factory: Some(Arc::new(move || Ok(Arc::clone(&backend)))),
            renderer: Some(renderer),
            resource_executable: Some(executable),
            ..Self::default()
        }
    }
    #[cfg(test)]
    pub(super) fn fixture(backend: Arc<B>, renderer: PathBuf) -> Self {
        Self {
            factory: Some(Arc::new(move || Ok(Arc::clone(&backend)))),
            renderer: Some(renderer),
            ..Self::default()
        }
    }
    pub fn status(&mut self) -> Value {
        if self
            .running
            .as_ref()
            .is_some_and(|r| r.worker.as_ref().is_some_and(|w| w.is_finished()))
        {
            let mut running = self.running.take().unwrap();
            if let Some(worker) = running.worker.take() {
                if worker.join().is_err() {
                    running.status.lock()["error"] = "native host thread panicked".into();
                    running.status.lock()["phase"] = "faulted".into();
                }
            }
            self.last = running.status.lock().clone();
        }
        self.running
            .as_ref()
            .map(|r| r.status.lock().clone())
            .unwrap_or_else(|| self.last.clone())
    }
    /// A displayed stopped/faulted phase is insufficient: the actual worker
    /// must have exited and completed resource cleanup before retry is idle.
    pub fn retry_is_idle(&mut self) -> bool {
        if self.running.as_ref().is_some_and(|running| {
            running
                .worker
                .as_ref()
                .is_none_or(|worker| !worker.is_finished())
        }) {
            // An active worker may hold its status mutex. A quiescence check
            // must refuse it immediately, without waiting to clone that status.
            return false;
        }
        self.status();
        self.running.is_none()
    }
    pub fn request(&mut self, operation: HostOperation) -> Result<Value, String> {
        self.status();
        let startup = if matches!(
            &operation,
            HostOperation::StartPrivate { .. }
                | HostOperation::StartStock { .. }
                | HostOperation::ResumePrivate { .. }
                | HostOperation::ResumeStock { .. }
        ) {
            if self.running.is_some() {
                return Err("native host is already running".into());
            }
            let factory = Arc::clone(
                self.factory
                    .as_ref()
                    .ok_or("native host manager is unavailable")?,
            );
            let backend = factory()?;
            let host_lifetime = backend.reserve_host_lifetime()?;
            Some((factory, backend, host_lifetime))
        } else {
            None
        };
        let stock = matches!(
            &operation,
            HostOperation::StartStock { .. } | HostOperation::ResumeStock { .. }
        );
        let (operation, saved) = match operation {
            HostOperation::ResumePrivate {
                device_epoch,
                directory,
                recovery_directory,
                expected_source_sha256,
                auto_recover,
            }
            | HostOperation::ResumeStock {
                device_epoch,
                directory,
                recovery_directory,
                expected_source_sha256,
                auto_recover,
            } => {
                if self.running.is_some() {
                    return Err("native host is already running".into());
                }
                let saved = saved::SavedHost::inspect(&recovery_directory)?;
                if saved.source_sha256 != expected_source_sha256 {
                    return Err("saved recovery journal changed since inspection".into());
                }
                (
                    HostOperation::StartPrivate {
                        device_epoch,
                        directory,
                        auto_recover,
                    },
                    Some(saved),
                )
            }
            HostOperation::StartStock {
                device_epoch,
                directory,
                auto_recover,
            } => (
                HostOperation::StartPrivate {
                    device_epoch,
                    directory,
                    auto_recover,
                },
                None,
            ),
            other => (other, None),
        };
        match operation {
            HostOperation::Status => Ok(self.status()),
            HostOperation::InspectRecovery { directory } => {
                Ok(saved::SavedHost::inspect(&directory)?.summary())
            }
            HostOperation::StartPrivate {
                device_epoch,
                directory,
                auto_recover,
            } => {
                let (factory, backend, host_lifetime) =
                    startup.ok_or("native startup admission is unavailable")?;
                let profile = backend.profile()?;
                if let Some(saved) = &saved {
                    saved.validate_for(backend.as_ref())?;
                }
                if profile.epoch != device_epoch {
                    return Err("native host startup epoch changed".into());
                }
                let renderer = self
                    .renderer
                    .clone()
                    .filter(|p| p.is_absolute() && p.is_file())
                    .ok_or("native editor renderer is missing from this installation")?;
                if !directory.is_absolute() || directory.exists() {
                    return Err("native host needs a new absolute private session directory".into());
                }
                let parent = directory
                    .parent()
                    .ok_or("native session parent unavailable")?;
                let meta = std::fs::symlink_metadata(parent).map_err(|e| e.to_string())?;
                if !meta.is_dir()
                    || meta.uid() != unsafe { libc::geteuid() }
                    || meta.mode() & 0o777 != 0o700
                {
                    return Err("native session parent must be caller-owned and private".into());
                }
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&directory)
                    .map_err(|e| e.to_string())?;
                for name in ["journal", "pipes"] {
                    std::fs::DirBuilder::new()
                        .mode(0o700)
                        .create(directory.join(name))
                        .map_err(|e| e.to_string())?;
                }
                let resource_executable = self.resource_executable.clone();
                let mut random = vec![0; if resource_executable.is_some() { 8 } else { 5 }];
                getrandom::fill(&mut random).map_err(|e| e.to_string())?;
                let namespace = hex::encode(random);
                let (tx, rx) = mpsc::sync_channel(4);
                let stop_control = Arc::new(StopControl::new());
                let worker_control = Arc::clone(&stop_control);
                let worker_cancel = Arc::clone(&stop_control.stop);
                let status = Arc::new(Mutex::new(
                    json!({"phase":"starting","device_epoch":device_epoch.to_string(),"session_directory":directory,"transport_scope":if stock {"stock"} else {"private"},"global_stock_endpoint_enabled":false,"audio_transport_verified":false,"auto_recover":auto_recover,"channels":[]}),
                ));
                let worker_status = Arc::clone(&status);
                let worker = thread::Builder::new()
                    .name("afx2daw-host".into())
                    .spawn(move || {
                        let result = run(
                            backend,
                            factory,
                            &directory,
                            &renderer,
                            &namespace,
                            stock,
                            auto_recover,
                            &rx,
                            &worker_cancel,
                            &worker_control,
                            &worker_status,
                            saved,
                            resource_executable.as_deref(),
                        );
                        worker_status.lock()["global_stock_endpoint_enabled"] = false.into();
                        if worker_cancel.load(Ordering::Acquire) {
                            worker_status.lock()["phase"] = "stopped".into();
                        } else if let Err(error) = result {
                            let mut s = worker_status.lock();
                            s["phase"] = "faulted".into();
                            s["error"] = error.into();
                        } else {
                            worker_status.lock()["phase"] = "stopped".into();
                        }
                        // The join result retains admission through actual
                        // worker completion and reaping, beyond the RPC and
                        // all coordinator/editor/resource cleanup in run().
                        host_lifetime
                    })
                    .map_err(|e| e.to_string())?;
                self.running = Some(Running {
                    commands: tx,
                    stop_control,
                    status,
                    worker: Some(worker),
                });
                Ok(self.status())
            }
            HostOperation::Recover { device_epoch } => self.command(Command::Recover(device_epoch)),
            HostOperation::Stop { preserve } => self.command(Command::Stop(preserve)),
            HostOperation::ResumePrivate { .. }
            | HostOperation::ResumeStock { .. }
            | HostOperation::StartStock { .. } => {
                Err("native resume request was not normalized".into())
            }
        }
    }
    fn command(&mut self, command: Command) -> Result<Value, String> {
        let running = self.running.as_ref().ok_or("native host is not running")?;
        if matches!(command, Command::Stop(true))
            || (matches!(command, Command::Stop(false))
                && running.status.lock()["phase"] == "starting")
        {
            running.stop_control.request();
        }
        running
            .commands
            .try_send(command)
            .map_err(|e| format!("native host command unavailable: {e}"))?;
        Ok(self.status())
    }
}
fn summary<B: Backend>(server: &service::ControlServer<B>, base: &Value) -> Value {
    let c = &server.coordinator;
    let mut result = base.clone();
    result["phase"] = if c.error.is_some() {
        "faulted"
    } else if c.recovery.is_some() {
        "recovering"
    } else if c.parked.is_some() {
        "parked"
    } else {
        "running"
    }
    .into();
    result["global_stock_endpoint_enabled"] = server.is_stock().into();
    result["resource_owner_pid"] = server
        .resource_owner_pid()
        .map(Value::from)
        .unwrap_or(Value::Null);
    result["control_pipes_adopted"] = server.control_pipes_adopted().into();
    result["editor_images"] = server.editor_images();
    result["last_request_error"] = server
        .last_request_error()
        .map(Value::from)
        .unwrap_or(Value::Null);
    result["device_epoch"] = c.profile.epoch.to_string().into();
    result["error"] = c
        .error
        .clone()
        .or(c.recovery_error.clone())
        .or(c.parked.clone())
        .map(Value::from)
        .unwrap_or(Value::Null);
    result["unacknowledged_allocations"] = json!(c.unacknowledged);
    result["pending_jobs"] = c.pending.len().into();
    result["inflight"] = c.inflight.into();
    result["channels"]=json!(c.channels.values().map(|channel|json!({"key":channel.key,"origin":channel.origin,"phase":channel.phase,"generation":channel.generation.to_string(),"error":channel.error,"release_requested":channel.release_requested})).collect::<Vec<_>>());
    result
}
#[allow(clippy::too_many_arguments)]
fn run<B: Backend>(
    backend: Arc<B>,
    factory: Factory<B>,
    directory: &Path,
    renderer: &Path,
    namespace: &str,
    stock: bool,
    auto_recover: bool,
    commands: &mpsc::Receiver<Command>,
    cancel: &Arc<AtomicBool>,
    stop_control: &Arc<StopControl>,
    status: &Mutex<Value>,
    saved: Option<saved::SavedHost>,
    resource_executable: Option<&Path>,
) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    if stock {
        status.lock()["audio_driver"] = backend.audio_driver_inventory();
    }
    let resuming = saved.is_some();
    let journal = Journal::create(&directory.join("journal"))?;
    let mut coordinator = if let Some(saved) = saved {
        Coordinator::resume_saved(backend, journal, saved, Arc::clone(cancel))?
    } else {
        Coordinator::prepare_interruptible(backend, journal, Arc::clone(cancel))?
    };
    stop_control.register(Arc::clone(&coordinator.cancelled));
    coordinator.stop_control = Some(Arc::clone(stop_control));
    let mut server = if let Some(executable) = resource_executable {
        let scope = if stock {
            ac_device::afx2daw_resource_owner::Scope::stock()
        } else {
            ac_device::afx2daw_resource_owner::Scope::private(&directory.join("pipes"), namespace)
        }
        .map_err(|e| e.to_string())?;
        let resources = ac_device::afx2daw_resource_client::Owner::spawn(executable, scope)
            .map_err(|e| e.to_string())?;
        service::ControlServer::bind_owned(coordinator, resources)?
    } else if stock {
        service::ControlServer::bind_stock(coordinator)?
    } else {
        service::ControlServer::bind_private(coordinator, &directory.join("pipes"))?
    };
    if stock {
        server.enable_stock_editor(renderer)?;
    } else {
        server.enable_private_editor(renderer, namespace)?;
    }
    server.restore_saved_tunnels()?;
    let base = status.lock().clone();
    let mut last_attempt = if resuming {
        factory()
            .ok()
            .and_then(|b| b.profile().ok())
            .map(|p| p.epoch)
    } else {
        None
    };
    let mut last_update = Instant::now() - Duration::from_secs(1);
    loop {
        if cancel.load(Ordering::Acquire) {
            server
                .coordinator
                .park("native host stopped; recovery state retained".into())?;
            break;
        }
        while let Ok(command) = commands.try_recv() {
            match command {
                Command::Recover(epoch) => {
                    let result = factory().and_then(|backend| {
                        if backend.profile()?.epoch != epoch {
                            return Err("recovery request epoch changed".into());
                        }
                        last_attempt = Some(epoch);
                        server.coordinator.start_recovery(backend)
                    });
                    if let Err(error) = result {
                        server.coordinator.recovery_error = Some(error);
                    }
                }
                Command::Stop(preserve) => {
                    if preserve {
                        server
                            .coordinator
                            .park("native host stopped; recovery state retained".into())?;
                        *status.lock() = summary(&server, &base);
                        return Ok(());
                    }
                    if server.can_close() {
                        server.close()?;
                        *status.lock() = summary(&server, &base);
                        return Ok(());
                    }
                    server.coordinator.recovery_error=Some("release plugin channels before stopping, or explicitly preserve their recovery state".into());
                }
            }
        }
        server.step()?;
        if auto_recover
            && server.coordinator.parked.is_some()
            && !server.coordinator.inflight
            && server.coordinator.recovery.is_none()
        {
            if let Ok(backend) = factory() {
                if let Ok(profile) = backend.profile() {
                    if profile.epoch != server.coordinator.profile.epoch
                        && last_attempt != Some(profile.epoch)
                    {
                        last_attempt = Some(profile.epoch);
                        if let Err(error) = server.coordinator.start_recovery(backend) {
                            server.coordinator.recovery_error = Some(error);
                        }
                    }
                }
            }
        }
        if last_update.elapsed() >= Duration::from_millis(100) {
            *status.lock() = summary(&server, &base);
            last_update = Instant::now();
        }
        thread::sleep(Duration::from_millis(5));
    }
    *status.lock() = summary(&server, &base);
    Ok(())
}
// DirBuilderExt is kept here so all native-session directory creation uses 0700.
use std::os::unix::fs::DirBuilderExt;

#[cfg(test)]
mod retry_idle_tests {
    use super::*;
    use ac_ipc::retry_quiescence::{Operation, Phase};

    #[test]
    fn begin_refuses_an_unfinished_host_without_waiting_for_its_locked_status() {
        let core = Arc::new(DaemonCore::new(ac_device::default_report_format_path()).unwrap());
        let permit = core
            .retry_admission
            .try_admit(crate::retry_quiescence::AdmissionKind::HostLifetime)
            .unwrap();
        let status = Arc::new(Mutex::new(json!({"phase":"stopped"})));
        let (entered, ready) = mpsc::channel();
        let (release, finish) = mpsc::channel();
        let held_status = Arc::clone(&status);
        let worker = thread::spawn(move || {
            let _held = held_status.lock();
            entered.send(()).unwrap();
            finish.recv().unwrap();
            Some(permit)
        });
        let (commands, _commands) = mpsc::sync_channel(1);
        core.native_host.lock().running = Some(Running {
            commands,
            stop_control: Arc::new(StopControl::new()),
            status,
            worker: Some(worker),
        });
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let (replied, response) = mpsc::channel();
        let caller = Arc::clone(&core);
        let request = thread::spawn(move || {
            let result = caller.handle_request(ac_ipc::RpcRequest {
                id: 1,
                method: ac_ipc::RpcMethod::RetryQuiescence {
                    operation: Operation::Begin {
                        request_id: "a".repeat(32),
                        expected_device_epoch: 0,
                    },
                },
            });
            replied.send(result).unwrap();
        });
        // Release and join the fixture even when the assertion fails, so a
        // regression cannot strand a test thread behind its own mutex barrier.
        let timely = response.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        request.join().unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        while !core.native_host.lock().retry_is_idle() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(2));
        }
        let result = timely.expect("Begin waited for an active worker's status mutex");
        assert!(result.error.as_deref().unwrap().contains("busy"));
        let result = core.handle_request(ac_ipc::RpcRequest {
            id: 2,
            method: ac_ipc::RpcMethod::RetryQuiescence {
                operation: Operation::Begin {
                    request_id: "b".repeat(32),
                    expected_device_epoch: 0,
                },
            },
        });
        assert!(matches!(
            result.result,
            Some(ac_ipc::RpcResult::RetryQuiescence(
                ac_ipc::retry_quiescence::Reply {
                    phase: Phase::Prepared,
                    ..
                }
            ))
        ));
    }
}
