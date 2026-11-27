//! Native control-plane service. Fast desired-state replies are distinct from
//! confirmed observations; every mutation runs on the existing device owner.
//! The application must attach its renderer before publishing stock endpoints.
use crate::{
    afx2daw_channels::{automation, settings},
    DaemonCore,
};
use ac_device::afx2daw::{
    self,
    automation::{Binding, Catalog, Owner, Resolution, Session},
    wire::{self, StockCommand},
};
use ac_ipc::afx2daw::{ChannelKey, ChannelLease, ChannelOperation, ChannelReply, ChannelStatus};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    pub epoch: u64,
    pub slots: u8,
}
/// Only the production implementation can grant device authority. The private
/// CLI fixture supplies an explicitly memory-only implementation of this trait.
#[derive(Clone)]
pub struct Observation {
    pub document: settings::Document,
    pub binding_revision: u64,
    pub bindings: Vec<ac_ipc::afx2daw::ChannelBinding>,
    pub orders: Vec<Vec<ac_ipc::AfxSlotIdentity>>,
}
pub trait Backend: Send + Sync + 'static {
    /// Reserve the complete autonomous host lifetime, including startup and
    /// cleanup. Simulated backends have no daemon admission state to reserve.
    fn reserve_host_lifetime(
        &self,
    ) -> Result<Option<crate::retry_quiescence::AdmissionPermit>, String> {
        Ok(None)
    }
    fn audio_driver_inventory(&self) -> Value {
        json!({"state":"not_probed","audio_started":false,"user_client_opened":false,"selected_device_verified":false})
    }
    fn profile(&self) -> Result<Profile, String>;
    fn channels(&self) -> ChannelStatus;
    fn hardware(&self) -> bool {
        false
    }
    fn device_identity(&self) -> Option<String> {
        None
    }
    fn capacities(&self) -> Option<BTreeMap<u8, u8>> {
        None
    }
    fn observed(&self, key: ChannelKey) -> Result<Observation, String>;
    /// Release only an empty software pool. Profile changes do not invalidate
    /// this cleanup, and a different epoch's pool must never be touched.
    fn stop_empty_pool(&self, epoch: u64) -> Result<(), String> {
        let status = self.channels();
        if status.device_epoch != epoch || !status.prepared {
            return Ok(());
        }
        if !status.leases.is_empty() {
            return Err("native channel leases remain; reservations retained".into());
        }
        if self.profile()?.epoch != epoch {
            return Err("native cleanup connection changed".into());
        }
        self.execute(
            ChannelOperation::Stop,
            Arc::new(AtomicBool::new(false)),
            Duration::from_secs(1),
        )?;
        Ok(())
    }
    fn execute(
        &self,
        operation: ChannelOperation,
        cancel: Arc<AtomicBool>,
        timeout: Duration,
    ) -> Result<ChannelReply, String>;
}
pub struct DeviceBackend {
    core: std::sync::Weak<DaemonCore>,
    profile: Profile,
    identity: String,
}
impl DeviceBackend {
    pub fn new(core: Arc<DaemonCore>) -> Result<Self, String> {
        let profile = device_profile(&core)?;
        let identity = device_identity(&core)?;
        Ok(Self {
            core: Arc::downgrade(&core),
            profile,
            identity,
        })
    }
    fn core(&self) -> Result<Arc<DaemonCore>, String> {
        self.core.upgrade().ok_or("native daemon stopped".into())
    }
}
fn device_identity(core: &DaemonCore) -> Result<String, String> {
    let s = core.snapshot();
    let d = s
        .device
        .as_ref()
        .ok_or("native device identity unavailable")?;
    if d.serial.is_empty() {
        return Err("native device serial unavailable".into());
    }
    serde_json::to_string(d).map_err(|e| e.to_string())
}
fn device_profile(core: &DaemonCore) -> Result<Profile, String> {
    let s = core.snapshot();
    if !s.connected
        || !s.writes_enabled
        || s.transport_mode != "device_control"
        || s.device_epoch == 0
        || s.read_hydration.progress.phase != ac_ipc::HydrationPhase::Ready
    {
        return Err("native host requires the ready device-control connection".into());
    }
    let slots = s
        .read_hydration
        .afx_limits
        .ok_or("processing profile unavailable")?
        .slots_per_strip;
    if !(1..=4).contains(&slots) {
        return Err("invalid processing profile".into());
    }
    Ok(Profile {
        epoch: s.device_epoch,
        slots,
    })
}
impl Backend for DeviceBackend {
    fn reserve_host_lifetime(
        &self,
    ) -> Result<Option<crate::retry_quiescence::AdmissionPermit>, String> {
        self.core()?
            .retry_admission
            .try_admit(crate::retry_quiescence::AdmissionKind::HostLifetime)
            .map(Some)
    }
    fn audio_driver_inventory(&self) -> Value {
        ac_device::afx2daw_driver::inventory()
    }
    fn device_identity(&self) -> Option<String> {
        Some(self.identity.clone())
    }
    fn hardware(&self) -> bool {
        true
    }
    fn capacities(&self) -> Option<BTreeMap<u8, u8>> {
        let core = self.core.upgrade()?;
        let snapshot = core.snapshot();
        let state = snapshot.read_hydration;
        if snapshot.device_epoch != self.profile.epoch || state.afx_addressed.len() != 36 {
            return None;
        }
        let available = state.afx_available.as_ref()?;
        let featured = state.afx_remaining_featured.as_ref()?;
        let mut result = BTreeMap::new();
        for a in available {
            let licensed = featured
                .iter()
                .find(|v| v.type_id == a.type_id)
                .map_or(0, |v| v.count);
            let limit = if [3, 4].contains(&a.type_id)
                || ac_device::afx_config::firmware_banks::TYPES.contains(&a.type_id)
            {
                2
            } else {
                ac_device::afx_config::AFX_CONFIG_CATALOG
                    .iter()
                    .find(|s| s.type_id == a.type_id)
                    .map_or(0, |s| s.max_instances)
            };
            let used: BTreeSet<_> = state
                .afx_strips
                .values()
                .flatten()
                .filter(|s| s.type_id == a.type_id)
                .map(|s| s.inst)
                .collect();
            let free = (0..limit).filter(|id| !used.contains(id)).count() as u8;
            result.insert(
                a.type_id,
                a.count.min(licensed).clamp(0, i16::from(free)) as u8,
            );
        }
        Some(result)
    }

    fn profile(&self) -> Result<Profile, String> {
        let core = self.core()?;
        if device_profile(&core)? != self.profile || device_identity(&core)? != self.identity {
            return Err("native connection/profile changed".into());
        }
        Ok(self.profile)
    }
    fn channels(&self) -> ChannelStatus {
        self.core
            .upgrade()
            .map(|core| core.afx2daw_channels.lock().status())
            .unwrap_or_default()
    }
    fn observed(&self, key: ChannelKey) -> Result<Observation, String> {
        let before = self
            .channels()
            .leases
            .into_iter()
            .find(|l| l.key == key)
            .ok_or("native lease is no longer active")?;
        let snapshot = self.core()?.snapshot();
        if snapshot.device_epoch != key.device_epoch {
            return Err("native observation is stale".into());
        }
        let document = settings::observed_owned(&snapshot.read_hydration, key, &before.bindings)?;
        let after = self
            .channels()
            .leases
            .into_iter()
            .find(|l| l.key == key)
            .ok_or("native lease changed during observation")?;
        if before.binding_revision != after.binding_revision || before.bindings != after.bindings {
            return Err("native assignment changed during observation".into());
        }
        Ok(Observation {
            document,
            binding_revision: before.binding_revision,
            bindings: before.bindings,
            orders: (key.master..key.master + key.width)
                .map(|strip| {
                    snapshot
                        .read_hydration
                        .afx_strips
                        .get(&strip)
                        .cloned()
                        .ok_or("native scope order missing".into())
                })
                .collect::<Result<_, String>>()?,
        })
    }
    fn execute(
        &self,
        operation: ChannelOperation,
        cancel: Arc<AtomicBool>,
        timeout: Duration,
    ) -> Result<ChannelReply, String> {
        let epoch = self.profile()?.epoch;
        self.core()?
            .route_afx2daw_interruptible(epoch, operation, cancel, timeout)
    }
    fn stop_empty_pool(&self, epoch: u64) -> Result<(), String> {
        if epoch != self.profile.epoch {
            return Err("native cleanup has a different original epoch".into());
        }
        let core = self.core()?;
        let status = core.afx2daw_channels.lock().status();
        if status.device_epoch != epoch || !status.prepared {
            return Ok(());
        }
        if !status.leases.is_empty() || device_identity(&core)? != self.identity {
            return Err("native cleanup owner changed; reservations retained".into());
        }
        // Stop is checked again on the sole worker, does no HID I/O, and can
        // release software reservations while hydration/profile is unavailable.
        core.route_afx2daw_interruptible(
            epoch,
            ChannelOperation::Stop,
            Arc::new(AtomicBool::new(false)),
            Duration::from_secs(1),
        )?;
        Ok(())
    }
}

/// A new, private directory is required. A journal from a previous run is never
/// overwritten at startup. Durable rename and directory sync precede acceptance.
pub struct Journal {
    directory: File,
    current: RefCell<File>,
}
impl Journal {
    pub fn create(directory: &Path) -> Result<Self, String> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory)
            .map_err(|e| e.to_string())?;
        let m = dir.metadata().map_err(|e| e.to_string())?;
        if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
            return Err("recovery directory must be caller-owned mode0700".into());
        }
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c"journal.json".as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(format!(
                "recovery journal already exists or cannot be created: {}",
                std::io::Error::last_os_error()
            ));
        }
        use std::os::fd::FromRawFd;
        use std::os::unix::fs::PermissionsExt;
        let file = unsafe { File::from_raw_fd(fd) };
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("recovery journal is already in use".into());
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        let j = Self {
            directory: dir,
            current: RefCell::new(file),
        };
        j.save(&json!({"version":1,"phase":"starting","channels":[]}))?;
        Ok(j)
    }
    fn owns(&self, name: &std::ffi::CStr, file: &File) -> bool {
        let Ok(expected) = file.metadata() else {
            return false;
        };
        let mut actual = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe {
            libc::fstatat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                actual.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return false;
        }
        let actual = unsafe { actual.assume_init() };
        actual.st_mode & libc::S_IFMT == libc::S_IFREG
            && actual.st_nlink == 1
            && actual.st_uid == unsafe { libc::geteuid() }
            && actual.st_dev as u64 == expected.dev()
            && actual.st_ino == expected.ino()
            && actual.st_mode & 0o777 == 0o600
    }
    fn save(&self, value: &Value) -> Result<(), String> {
        if !self.owns(c"journal.json", &self.current.borrow()) {
            return Err("recovery journal was replaced; its new owner is preserved".into());
        }
        use std::os::fd::FromRawFd;
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                c".journal-next".as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        let result = (|| {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err("recovery replacement is already in use".into());
            }
            serde_json::to_writer(&mut file, value).map_err(|e| e.to_string())?;
            file.write_all(b"\n").map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
            if !self.owns(c"journal.json", &self.current.borrow())
                || !self.owns(c".journal-next", &file)
            {
                return Err("recovery file ownership changed before commit".into());
            }
            let retained = file.try_clone().map_err(|e| e.to_string())?;
            if unsafe {
                libc::renameat(
                    self.directory.as_raw_fd(),
                    c".journal-next".as_ptr(),
                    self.directory.as_raw_fd(),
                    c"journal.json".as_ptr(),
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
            self.current.replace(retained);
            self.directory.sync_all().map_err(|e| e.to_string())
        })();
        if result.is_err() && self.owns(c".journal-next", &file) {
            unsafe { libc::unlinkat(self.directory.as_raw_fd(), c".journal-next".as_ptr(), 0) };
        }
        result
    }
}
#[derive(Clone)]
struct Channel {
    key: ChannelKey,
    origin: ChannelKey,
    confirmed_bindings: Vec<ac_ipc::afx2daw::ChannelBinding>,
    confirmed_orders: Vec<Vec<ac_ipc::AfxSlotIdentity>>,
    release_requested: bool,
    retired_reusable: bool,
    generation: u64,
    desired: Value,
    confirmed: Value,
    desired_raw: settings::Document,
    confirmed_raw: settings::Document,
    binding_revision: Option<u64>,
    phase: &'static str,
    error: Option<String>,
    needs_feedback: bool,
    needs_change: bool,
    change_value: f64,
    feedback_suppressed: BTreeSet<String>,
}
#[derive(Clone)]
enum Work {
    NativeRestore(Value),
    Field {
        slot: u8,
        type_id: u8,
        edit: ac_ipc::afx2daw::NativeParameterEdit,
    },
    Rack(ac_ipc::AfxRackEdit),
    Restore(Value),
    Automate(Vec<u8>),
    Release,
}
#[derive(Clone)]
struct Job {
    key: ChannelKey,
    generation: u64,
    kind: Work,
    name: Option<String>,
    expected_revision: Option<u64>,
}
struct Completion {
    job: Job,
    result: Result<Option<Observation>, String>,
}

/// Caller drives poll/control/tunnel from one transport event loop. A single
/// background dispatcher serializes slow operations, keeping metadata, saved
/// state and pipe framing independent of HID latency. It is not a second writer.
pub struct Coordinator<B: Backend> {
    backend: Arc<B>,
    profile: Profile,
    journal: Journal,
    channels: BTreeMap<u8, Channel>,
    pending: VecDeque<Job>,
    sender: Option<mpsc::SyncSender<Job>>,
    receiver: mpsc::Receiver<Completion>,
    worker: Option<thread::JoinHandle<()>>,
    cancelled: Arc<AtomicBool>,
    inflight: bool,
    error: Option<String>,
    closed: bool,
    feedback: BTreeMap<(u8, String), Vec<u8>>,
    parked: Option<String>,
    recovery: Option<lifecycle::RecoveryTask<B>>,
    recovery_error: Option<String>,
    stop_control: Option<Arc<runtime::StopControl>>,
    unacknowledged: Vec<ChannelLease>,
    saved_resume_pending: bool,
}
impl<B: Backend> Coordinator<B> {
    pub fn prepare(backend: Arc<B>, journal: Journal) -> Result<Self, String> {
        Self::prepare_interruptible(backend, journal, Arc::new(AtomicBool::new(false)))
    }
    pub fn prepare_interruptible(
        backend: Arc<B>,
        journal: Journal,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let profile = backend.profile()?;
        backend.execute(
            ChannelOperation::Prepare,
            Arc::clone(&cancel),
            Duration::from_secs(40),
        )?;
        let mut preparing = lifecycle::PreparingPool {
            backend: Arc::clone(&backend),
            epoch: profile.epoch,
            armed: true,
        };
        if backend.profile()? != profile {
            return Err("connection changed while preparing native host".into());
        }
        if cancel.load(Ordering::Acquire) {
            return Err("native host startup canceled".into());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, completed_rx, worker) =
            lifecycle::dispatch(Arc::clone(&backend), Arc::clone(&cancel))?;
        let c = Self {
            backend,
            profile,
            journal,
            channels: BTreeMap::new(),
            pending: VecDeque::new(),
            sender: Some(tx),
            receiver: completed_rx,
            worker: Some(worker),
            cancelled: cancel,
            inflight: false,
            error: None,
            closed: false,
            feedback: BTreeMap::new(),
            parked: None,
            recovery: None,
            recovery_error: None,
            stop_control: None,
            unacknowledged: Vec::new(),
            saved_resume_pending: false,
        };
        c.persist()?;
        preparing.armed = false;
        Ok(c)
    }
    pub fn status(&self) -> Value {
        json!({"version":1,"device_epoch":self.profile.epoch.to_string(),"featured_slots":self.profile.slots,"device_identity":self.backend.device_identity(),
            "closed":self.closed,"error":self.error,"parked":self.parked,"unacknowledged_allocations":self.unacknowledged,"recovery_running":self.recovery.is_some(),"recovery_error":self.recovery_error,"pending_jobs":self.pending.len(),"inflight":self.inflight,
            "plugin_renderer_active":false,"audio_transport_verified":false,
            "channels":self.channels.values().map(|c|json!({"key":c.key,"origin":c.origin,"release_requested":c.release_requested,"retired_reusable":c.retired_reusable,"confirmed_bindings":c.confirmed_bindings,"confirmed_orders":c.confirmed_orders,"generation":c.generation.to_string(),"phase":c.phase,"error":c.error,"desired":c.desired,"confirmed":c.confirmed,"binding_revision":c.binding_revision.map(|n|n.to_string()),"desired_raw":raw_document(&c.desired_raw),"confirmed_raw":raw_document(&c.confirmed_raw),"needs_feedback":c.needs_feedback,"needs_change":c.needs_change,"change_value":c.change_value,"feedback_suppressed":c.feedback_suppressed})).collect::<Vec<_>>()})
    }
    fn persist(&self) -> Result<(), String> {
        self.journal.save(&self.status())
    }
    fn current(&self) -> Result<(), String> {
        if self.parked.is_some() {
            return Err("native host is parked; hardware recovery is required".into());
        }
        if self.closed || self.error.is_some() || self.cancelled.load(Ordering::Acquire) {
            return Err("native host is stopped or faulted".into());
        }
        if self.backend.profile()? != self.profile {
            return Err("native host connection/profile changed".into());
        }
        Ok(())
    }
    fn channel(&self, master: u8) -> Result<&Channel, String> {
        if self.parked.is_none() {
            self.current()?;
        } else if self.closed || self.error.is_some() {
            return Err("native host stopped or faulted".into());
        }
        self.channels
            .get(&master)
            .filter(|c| {
                !matches!(
                    c.phase,
                    "retired" | "releasing" | "release_pending" | "faulted"
                )
            })
            .ok_or_else(|| "native channel is unknown, released or faulted".into())
    }
    fn accept(&mut self, channel: Channel, job: Job) -> Result<(), String> {
        let replaces = self.pending.iter().any(|j| {
            j.key == job.key
                && (j.generation != job.generation || (job.name.is_some() && j.name == job.name))
        });
        if self.pending.len() >= 128 && !replaces {
            return Err("native operation queue is full".into());
        }
        let old = self.channels.insert(channel.key.master, channel);
        if let Err(e) = self.persist() {
            if let Some(old) = old {
                self.channels.insert(old.key.master, old);
            } else {
                self.channels.remove(&job.key.master);
            }
            return Err(e);
        }
        self.pending.push_back(job);
        Ok(())
    }
    fn record_unacknowledged(&mut self) -> Result<(), String> {
        self.unacknowledged = self
            .backend
            .channels()
            .leases
            .into_iter()
            .filter(|lease| {
                lease.key.device_epoch == self.profile.epoch
                    && !self.channels.values().any(|c| c.key == lease.key)
            })
            .collect();
        self.persist()
    }
    /// Complete native control payload reply. Allocation is the only foreground
    /// hardware operation (bounded below the plugin's five-second poll). Release
    /// and restore reply after durable acceptance, never after claiming readback.
    pub fn control(&mut self, frame: &[u8]) -> Result<Vec<u8>, String> {
        self.control_with_allocation_timeout(frame, Duration::from_millis(4500))
    }
    pub(super) fn control_with_allocation_timeout(
        &mut self,
        frame: &[u8],
        allocation_timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        if self.closed {
            return Err("native host is closed".into());
        }
        let command = wire::decode_control_frame(frame).map_err(|e| e.to_string())?;
        if let Some(payload) = afx2daw::stock_metadata_payload(self.profile.slots, &command)? {
            return Ok(payload);
        }
        match command {
            StockCommand::Ping => Ok(vec![1]),
            StockCommand::Close => Ok(vec![u8::from(
                self.channels.values().all(|c| c.phase == "retired"),
            )]),
            StockCommand::GetAfxChannel { posix } | StockCommand::GetAfxPair { posix } => {
                if self.current().is_err()
                    || !posix
                    || self.inflight
                    || !self.pending.is_empty()
                    || allocation_timeout.is_zero()
                {
                    return Ok(vec![255]);
                }
                let width = if matches!(command, StockCommand::GetAfxPair { .. }) {
                    2
                } else {
                    1
                };
                let reply = match self.backend.execute(
                    ChannelOperation::Allocate { width },
                    Arc::clone(&self.cancelled),
                    allocation_timeout.min(Duration::from_millis(4500)),
                ) {
                    Ok(reply) => reply,
                    Err(error) => {
                        self.record_unacknowledged()?;
                        return Err(error);
                    }
                };
                let ChannelReply::Lease(lease) = reply else {
                    return Err("allocation returned no lease".into());
                };
                let overlaps = |c: &Channel| {
                    c.key.master < lease.key.master + lease.key.width
                        && lease.key.master < c.key.master + c.key.width
                };
                if self
                    .channels
                    .values()
                    .any(|c| overlaps(c) && (c.phase != "retired" || !c.retired_reusable))
                {
                    self.record_unacknowledged()?;
                    self.fail("native allocation overlaps retained ownership".into());
                    return Err("native address is still retained".into());
                }
                let observed = match self.backend.observed(lease.key) {
                    Ok(observed)
                        if observed.document.effects.is_empty()
                            && observed.document.slots.is_empty()
                            && observed.bindings.is_empty()
                            && observed.binding_revision == lease.binding_revision
                            && observed.orders.len() == usize::from(lease.key.width)
                            && observed.orders.iter().all(|order| {
                                order.len() == 4 && order.iter().all(|slot| slot.type_id == 0)
                            }) =>
                    {
                        observed
                    }
                    _ => {
                        self.record_unacknowledged()?;
                        return Err(
                            "allocation scope observation changed before acknowledgment".into()
                        );
                    }
                };
                let m = json!({"VERSION":"1.1.0","effects":[],"daw_slots":[]});
                // A confirmed release makes its physical address eligible
                // again, as stock does. Keep old tombstones until a fresh
                // allocation is observed, then replace every overlapping row
                // atomically (including mono/pair width changes).
                self.channels.retain(|_, c| !overlaps(c));
                self.channels.insert(
                    lease.key.master,
                    Channel {
                        key: lease.key,
                        origin: lease.key,
                        confirmed_bindings: observed.bindings,
                        confirmed_orders: observed.orders,
                        release_requested: false,
                        retired_reusable: false,
                        generation: 1,
                        desired: m.clone(),
                        confirmed: m,
                        desired_raw: settings::Document {
                            effects: Vec::new(),
                            slots: Vec::new(),
                        },
                        confirmed_raw: settings::Document {
                            effects: Vec::new(),
                            slots: Vec::new(),
                        },
                        binding_revision: Some(lease.binding_revision),
                        phase: "ready",
                        error: None,
                        needs_feedback: false,
                        needs_change: false,
                        change_value: 0.001,
                        feedback_suppressed: BTreeSet::new(),
                    },
                );
                if let Err(e) = self.persist() {
                    self.fail(e.clone());
                    return Err(e);
                }
                let mut payload = vec![lease.key.master, 0];
                payload.extend_from_slice(b"posix\0");
                Ok(payload)
            }
            StockCommand::GetSettings { strip } => {
                let c = self
                    .channels
                    .get(&strip)
                    .filter(|c| c.phase != "retired")
                    .ok_or("native channel is unknown or released")?;
                serde_json::to_vec(&c.desired).map_err(|e| e.to_string())
            }
            StockCommand::SetSettings { strip, memento } => {
                let doc = settings::decode(&memento, self.profile.slots)?;
                let desired = settings::encode_document(&doc)?;
                let mut c = self.channel(strip)?.clone();
                c.generation = c
                    .generation
                    .checked_add(1)
                    .ok_or("native generation exhausted")?;
                c.desired = desired.clone();
                c.desired_raw = doc;
                c.binding_revision = None;
                c.phase = "restoring";
                c.needs_feedback = false;
                c.needs_change = false;
                c.feedback_suppressed.clear();
                self.feedback.retain(|(master, _), _| *master != strip);
                if self.parked.is_some() {
                    c.phase = "parked";
                    self.cache(c)?;
                    return Ok(vec![0]);
                }
                let job = Job {
                    key: c.key,
                    generation: c.generation,
                    kind: Work::Restore(desired),
                    name: None,
                    expected_revision: None,
                };
                self.accept(c, job)?;
                self.pending.retain(|j| {
                    j.key.master != strip || j.generation == self.channels[&strip].generation
                });
                Ok(vec![0])
            }
            StockCommand::PutAfxChannel { strip } | StockCommand::PutAfxPair { strip } => {
                let mut c = self
                    .channels
                    .get(&strip)
                    .filter(|c| !matches!(c.phase, "retired" | "releasing" | "release_pending"))
                    .cloned()
                    .ok_or("native release has no active or faulted owner")?;
                let width = if matches!(command, StockCommand::PutAfxPair { .. }) {
                    2
                } else {
                    1
                };
                if c.key.width != width {
                    return Err("native release width differs".into());
                }
                c.generation = c
                    .generation
                    .checked_add(1)
                    .ok_or("native generation exhausted")?;
                c.release_requested = true;
                if self.parked.is_some() {
                    c.phase = "release_pending";
                    self.cache(c)?;
                    return Ok(vec![strip]);
                }
                self.current()?;
                c.phase = "releasing";
                self.accept(
                    c.clone(),
                    Job {
                        key: c.key,
                        generation: c.generation,
                        kind: Work::Release,
                        name: None,
                        expected_revision: None,
                    },
                )?;
                self.pending
                    .retain(|j| j.key.master != strip || j.generation == c.generation);
                Ok(vec![strip])
            }
            _ => Err("unsupported native control command".into()),
        }
    }
    /// Event32 is one-way. Coalesce repeated values, but preserve order between
    /// distinct controls: linked fields and widget callbacks need that ordering.
    pub fn parameter(&mut self, master: u8, frame: &[u8]) -> Result<(), String> {
        self.accept_parameter(master, frame, false)
    }
    fn accept_parameter(&mut self, master: u8, frame: &[u8], ui: bool) -> Result<(), String> {
        let mut c = self.channel(master)?.clone();
        let mut doc = c.desired_raw.clone();
        let catalog = Catalog::stock(self.profile.slots)?;
        let owner = Owner::new(
            c.key.device_epoch,
            c.key.lease_id,
            c.key.master,
            c.key.width,
        )?;
        let mut session = Session::new(owner, catalog.clone());
        let mut ids = BTreeMap::<u8, u8>::new();
        let mut bindings = Vec::new();
        for (position, e) in doc.effects.iter().enumerate() {
            let instance = ids.entry(e.type_id).or_default();
            bindings.push(Binding {
                automation_idx: catalog
                    .automation_index(e.type_id)
                    .ok_or("unknown effect")?,
                automation_slot: doc.slots[position],
                physical_slot: position as u8,
                instance: *instance,
            });
            *instance += 1;
        }
        session.replace_bindings(owner, &bindings)?;
        let Resolution::Value(action) = session.resolve(owner, frame)? else {
            return Ok(());
        };
        let identity = format!(
            "{}:{}:{}",
            action.type_id(),
            action.binding().automation_slot,
            automation::control_identity(action.type_id(), action.local_index())?
        );
        if ui {
            c.feedback_suppressed.remove(&identity);
        } else {
            c.feedback_suppressed.insert(identity.clone());
        }
        {
            self.feedback.retain(|(m, name), _| {
                if *m != master {
                    return true;
                }
                let parts: Vec<_> = name.split('#').collect();
                let same = parts.len() == 4
                    && parts[1].parse::<u8>().ok() == Some(action.binding().automation_slot)
                    && parts[0]
                        == catalog
                            .effect_identity(action.type_id())
                            .map(|e| e.0.replace(' ', ""))
                            .unwrap_or_default()
                    && parts[3]
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| automation::control_identity(action.type_id(), i).ok())
                        .is_some_and(|field| {
                            identity
                                == format!(
                                    "{}:{}:{field}",
                                    action.type_id(),
                                    action.binding().automation_slot
                                )
                        });
                !same
            });
        }
        let position = usize::from(action.binding().physical_slot);
        if matches!(
            automation::plan(&catalog, &action, &doc.effects[position])?,
            automation::Plan::Ignored | automation::Plan::Unchanged
        ) {
            self.channels.insert(master, c);
            return Ok(());
        }
        c.needs_feedback |= ui;
        doc.effects[position] = automation::project(&catalog, &action, &doc.effects[position])?;
        let desired = settings::encode_document(&doc)?;
        let name = format!(
            "{}:{}:{}",
            action.type_id(),
            action.binding().automation_slot,
            action.local_index()
        );
        c.desired = desired;
        c.desired_raw = doc;
        if self.parked.is_some() {
            c.phase = "parked";
            return self.cache(c);
        }
        c.phase = "automating";
        let job = Job {
            key: c.key,
            generation: c.generation,
            kind: Work::Automate(frame.to_vec()),
            name: Some(name.clone()),
            expected_revision: c.binding_revision,
        };
        // Persist the newest desired state before dropping an older queued value.
        self.accept(c, job)?;
        let last = self.pending.len() - 1;
        let gen = self.channels[&master].generation;
        self.pending = self
            .pending
            .drain(..)
            .enumerate()
            .filter(|(i, j)| {
                *i == last
                    || !(j.key.master == master
                        && j.generation == gen
                        && j.name.as_deref() == Some(&name))
            })
            .map(|(_, j)| j)
            .collect();
        Ok(())
    }
    pub fn poll(&mut self) -> Result<(), String> {
        if self.closed || self.error.is_some() {
            return Err("native host stopped or faulted".into());
        }
        if self.parked.is_some() {
            return self.poll_parked();
        }
        if let Err(e) = self.current() {
            self.park(e)?;
            return self.poll_parked();
        }
        if let Ok(done) = self.receiver.try_recv() {
            self.inflight = false;
            let c = self
                .channels
                .get_mut(&done.job.key.master)
                .ok_or("completion lost its owner")?;
            match done.result {
                Err(e) => {
                    self.feedback
                        .retain(|(master, _), _| *master != c.key.master);
                    c.phase = "faulted";
                    c.error = Some(e);
                    self.pending.retain(|j| j.key != c.key);
                }
                Ok(None) => {
                    if !matches!(done.job.kind, Work::Release)
                        || c.key != done.job.key
                        || c.generation != done.job.generation
                        || !c.release_requested
                    {
                        return Err("release completion lost its exact owner".into());
                    }
                    self.feedback
                        .retain(|(master, _), _| *master != c.key.master);
                    c.phase = "retired";
                    c.retired_reusable = true;
                }
                Ok(Some(observed)) => {
                    let m = settings::encode_document(&observed.document)?;
                    c.confirmed = m.clone();
                    c.confirmed_raw = observed.document.clone();
                    c.confirmed_bindings = observed.bindings;
                    c.confirmed_orders = observed.orders;
                    if c.generation == done.job.generation {
                        c.binding_revision = Some(observed.binding_revision);
                    }
                    if c.generation == done.job.generation
                        && !self.pending.iter().any(|j| j.key == c.key)
                    {
                        c.desired = m;
                        c.desired_raw = observed.document;
                        c.phase = "ready";
                    }
                }
            }
            if let Err(e) = self.persist() {
                self.fail(e.clone());
                return Err(e);
            }
            self.flush_ready_feedback(done.job.key.master)?;
        }
        if !self.inflight {
            if let Some(mut job) = self.pending.pop_front() {
                if matches!(job.kind, Work::Automate(_) | Work::Field { .. })
                    && job.expected_revision.is_none()
                {
                    job.expected_revision = self
                        .channels
                        .get(&job.key.master)
                        .filter(|c| c.generation == job.generation)
                        .and_then(|c| c.binding_revision);
                }

                match self
                    .sender
                    .as_ref()
                    .ok_or("native dispatcher stopped")?
                    .try_send(job)
                {
                    Ok(()) => self.inflight = true,
                    Err(mpsc::TrySendError::Full(job)) => self.pending.push_front(job),
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        self.fail("native dispatcher stopped".into());
                        return Err("native dispatcher stopped".into());
                    }
                }
            }
        }
        Ok(())
    }
    fn flush_ready_feedback(&mut self, master: u8) -> Result<(), String> {
        let c = &self.channels[&master];
        if c.phase == "ready" && c.needs_feedback {
            let observation = Observation {
                document: c.confirmed_raw.clone(),
                binding_revision: c.binding_revision.ok_or("confirmed binding missing")?,
                bindings: c.confirmed_bindings.clone(),
                orders: c.confirmed_orders.clone(),
            };
            self.confirmed_feedback(c.key, &observation)?;
            let c = self.channels.get_mut(&master).unwrap();
            if c.needs_change {
                let (value, frame) =
                    Catalog::stock(self.profile.slots)?.change_feedback(c.change_value)?;
                c.change_value = value;
                c.needs_change = false;
                self.feedback.insert((c.key.master, "Change".into()), frame);
            }
            self.channels.get_mut(&master).unwrap().needs_feedback = false;
        }
        Ok(())
    }
    fn fail(&mut self, error: String) {
        self.error = Some(error.clone());
        self.cancelled.store(true, Ordering::Release);
        self.pending.clear();
        self.feedback.clear();
        for c in self.channels.values_mut().filter(|c| c.phase != "retired") {
            c.phase = "faulted";
            c.error = Some(error.clone());
        }
        let _ = self.persist();
    }
    pub fn close(&mut self) -> Result<(), String> {
        if self.inflight
            || !self.pending.is_empty()
            || self.recovery.is_some()
            || !self.unacknowledged.is_empty()
            || self.channels.values().any(|c| c.phase != "retired")
        {
            return Err("release all native channels before stopping".into());
        }
        self.backend.stop_empty_pool(self.profile.epoch)?;
        self.closed = true;
        self.persist()
    }
}
impl<B: Backend> Drop for Coordinator<B> {
    fn drop(&mut self) {
        self.recovery.take();
        self.cancelled.store(true, Ordering::Release);
        self.sender.take();
        // The receiver must be drained so the sole in-flight completion can exit.
        if let Some(worker) = self.worker.take() {
            while !worker.is_finished() {
                let _ = self.receiver.try_recv();
                thread::sleep(Duration::from_millis(5));
            }
            let _ = worker.join();
        }
        if !self.closed
            && self.channels.values().all(|c| c.phase == "retired")
            && self.unacknowledged.is_empty()
            && self.backend.channels().leases.is_empty()
        {
            // Stop releases only the software reservation pool, with no HID I/O.
            let _ = self.backend.stop_empty_pool(self.profile.epoch);
        }
        if !self.closed {
            self.fail("native host stopped; saved desired/confirmed state retained; channels were not cleared".into());
        }
    }
}
fn execute<B: Backend>(
    backend: &B,
    job: &Job,
    cancel: Arc<AtomicBool>,
) -> Result<Option<Observation>, String> {
    let _lease: ChannelLease = backend
        .channels()
        .leases
        .into_iter()
        .find(|l| l.key == job.key)
        .ok_or("native lease changed before dispatch")?;
    let operation = match &job.kind {
        Work::NativeRestore(document) => ChannelOperation::RestoreNativeSettings {
            key: job.key,
            document: document.clone(),
            binding_revision: job.expected_revision.map(|n| n.to_string()),
        },
        Work::Field {
            slot,
            type_id,
            edit,
        } => ChannelOperation::EditNativeParameter {
            key: job.key,
            binding_revision: job
                .expected_revision
                .ok_or("native editor assignment unconfirmed")?
                .to_string(),
            slot: *slot,
            type_id: *type_id,
            edit: edit.clone(),
        },
        Work::Rack(edit) => {
            if job.expected_revision != Some(_lease.binding_revision) {
                return Err("native editor assignment changed; no SET transmitted".into());
            }
            let mut expected = vec![
                ac_ipc::AfxSlotIdentity {
                    type_id: 0,
                    inst: 0
                };
                4
            ];
            for b in &_lease.bindings {
                let target = expected
                    .get_mut(usize::from(b.physical_slot))
                    .ok_or("native rack binding invalid")?;
                *target = ac_ipc::AfxSlotIdentity {
                    type_id: b.type_id,
                    inst: b.instance,
                };
            }
            ChannelOperation::Control {
                key: job.key,
                binding_revision: job.expected_revision.map(|n| n.to_string()),
                intent: ac_ipc::ControlIntent::EditAfxRack {
                    strip: job.key.master,
                    expected,
                    edit: edit.clone(),
                },
            }
        }
        Work::Restore(m) => ChannelOperation::RestoreSettings {
            key: job.key,
            memento: m.clone(),
        },
        Work::Release => ChannelOperation::Release { key: job.key },
        Work::Automate(frame) => ChannelOperation::Automate {
            key: job.key,
            binding_revision: job
                .expected_revision
                .ok_or("native assignment is not confirmed for this generation")?
                .to_string(),
            frame_hex: hex::encode(frame),
        },
    };
    let result = backend.execute(operation, Arc::clone(&cancel), Duration::from_secs(40))?;
    if matches!(job.kind, Work::Release) {
        return Ok(None);
    }
    if matches!(job.kind, Work::Rack(_)) {
        backend.execute(
            ChannelOperation::ReadNativeSettings { key: job.key },
            Arc::clone(&cancel),
            Duration::from_secs(40),
        )?;
    }
    // Both operations already obtain fresh owned parameters and confirmed
    // readback on the sole worker. Reuse those observations; another full GET
    // batch here would delay every automation value without adding authority.
    match result {
        ChannelReply::Settings(_) | ChannelReply::Automation(_) | ChannelReply::Control(_) => {
            backend.observed(job.key).map(Some)
        }
        _ => Err("native operation returned no confirmed observation".into()),
    }
}
fn raw_document(doc: &settings::Document) -> Value {
    json!({"effects":doc.effects.iter().map(|e|json!({"type_id":e.type_id,"config":e.config,"enabled":e.enabled})).collect::<Vec<_>>(),"slots":doc.slots})
}

#[cfg(test)]
mod tests;

pub mod lifecycle;
pub mod runtime;
pub mod saved;
pub mod service;

pub mod raster;

pub mod editor;

pub mod presentation;

impl<B: Backend> Coordinator<B> {
    pub fn editor_snapshot(&self, master: u8) -> Result<editor::Snapshot, String> {
        let c = self
            .channels
            .get(&master)
            .filter(|c| c.phase != "retired")
            .ok_or("native editor channel unavailable")?;
        let mut available = self.backend.capacities().unwrap_or_default();
        for channel in self
            .channels
            .values()
            .filter(|c| !matches!(c.phase, "retired" | "releasing"))
        {
            let count = |doc: &settings::Document| {
                let mut m = BTreeMap::<u8, u8>::new();
                for e in &doc.effects {
                    *m.entry(e.type_id).or_default() += 1;
                }
                m
            };
            let before = count(&channel.confirmed_raw);
            for (tid, desired) in count(&channel.desired_raw) {
                let growth = desired
                    .saturating_sub(*before.get(&tid).unwrap_or(&0))
                    .saturating_mul(channel.key.width);
                if let Some(free) = available.get_mut(&tid) {
                    *free = free.saturating_sub(growth);
                }
            }
        }
        Ok(editor::Snapshot {
            key: c.key,
            generation: c.generation,
            slots: self.profile.slots,
            desired: c.desired_raw.clone(),
            confirmed: c.confirmed_raw.clone(),
            phase: c.phase.into(),
            error: c
                .error
                .clone()
                .or(self.error.clone())
                .or(self.recovery_error.clone())
                .or_else(|| self.current().err()),
            available,
            editable: self.current().is_ok()
                && matches!(c.phase, "ready" | "automating")
                && c.binding_revision.is_some(),
            hardware: self.backend.hardware(),
        })
    }
    pub fn editor_apply(&mut self, action: editor::Action) -> Result<(), String> {
        let target = action.target();
        let mut c = self.channel(target.key.master)?.clone();
        if c.key != target.key
            || c.generation != target.generation
            || !matches!(c.phase, "ready" | "automating")
            || c.binding_revision.is_none()
        {
            return Err("native editor changed; wait for its current image".into());
        }
        let rack_edit = if let editor::Action::Rack { edit, .. } = &action {
            Some(edit.clone())
        } else {
            None
        };
        match action {
            editor::Action::Parameter { frame, .. } => {
                self.accept_parameter(c.key.master, &frame, true)
            }
            editor::Action::Field {
                slot,
                type_id,
                edit,
                ..
            } => {
                let effect = c
                    .desired_raw
                    .effects
                    .get(usize::from(slot))
                    .filter(|e| e.type_id == type_id)
                    .ok_or("native editor processor changed")?;
                let next = settings::apply_native_edit(effect, &edit)?;
                if next == *effect {
                    return Ok(());
                }
                c.desired_raw.effects[usize::from(slot)] = next;
                c.desired = settings::encode_document(&c.desired_raw)?;
                c.phase = "automating";
                c.needs_feedback = true;
                c.needs_change = true;
                let field = match &edit {
                    ac_ipc::afx2daw::NativeParameterEdit::CompressorTaw { .. } => "taw".into(),
                    ac_ipc::afx2daw::NativeParameterEdit::AmpModel { .. } => "model".to_string(),
                    ac_ipc::afx2daw::NativeParameterEdit::EqFilter { band, .. } => {
                        format!("filter_{band}")
                    }
                    ac_ipc::afx2daw::NativeParameterEdit::CabinetPosition {
                        coordinate, ..
                    } => coordinate.clone(),
                    ac_ipc::afx2daw::NativeParameterEdit::CabinetChoice { field, .. } => {
                        field.clone()
                    }
                };
                if let ac_ipc::afx2daw::NativeParameterEdit::EqFilter { band, filter } = edit {
                    if [3, 4].contains(&filter) {
                        c.feedback_suppressed.remove(&format!(
                            "1:{}:gain:{band}",
                            c.desired_raw.slots[usize::from(slot)]
                        ));
                    }
                }
                let name = Some(format!("field:{slot}:{field}"));
                let expected_revision = c.binding_revision;
                self.accept(
                    c.clone(),
                    Job {
                        key: c.key,
                        generation: c.generation,
                        kind: Work::Field {
                            slot,
                            type_id,
                            edit,
                        },
                        name: name.clone(),
                        expected_revision,
                    },
                )?;
                self.feedback
                    .retain(|(master, _), _| *master != c.key.master);
                let last = self.pending.len() - 1;
                self.pending = self
                    .pending
                    .drain(..)
                    .enumerate()
                    .filter(|(i, j)| {
                        *i == last
                            || !(j.key == c.key && j.generation == c.generation && j.name == name)
                    })
                    .map(|(_, j)| j)
                    .collect();
                Ok(())
            }
            editor::Action::Replace { document, .. }
            | editor::Action::Rack {
                document, edit: _, ..
            } => {
                let desired = settings::decode_native(
                    &settings::encode_native(&document),
                    self.profile.slots,
                )?;
                if let Some(edit) = &rack_edit {
                    let mut expected = c.desired_raw.clone();
                    match edit {
                        ac_ipc::AfxRackEdit::Remove { slot } => {
                            let position = usize::from(*slot);
                            if position >= expected.effects.len() {
                                return Err("invalid removal".into());
                            }
                            expected.effects.remove(position);
                            expected.slots.remove(position);
                        }
                        ac_ipc::AfxRackEdit::Move { from, to } => {
                            if usize::from(*from) >= expected.effects.len()
                                || usize::from(*to) >= expected.effects.len()
                            {
                                return Err("invalid move".into());
                            }
                            let effect = expected.effects.remove(usize::from(*from));
                            let slot = expected.slots.remove(usize::from(*from));
                            expected.effects.insert(usize::from(*to), effect);
                            expected.slots.insert(usize::from(*to), slot);
                        }
                        _ => return Err("unsupported editor topology action".into()),
                    }
                    if expected != desired {
                        return Err("editor topology target differs from its operation".into());
                    }
                }
                let expected_revision = c.binding_revision;
                let new_generation = c
                    .generation
                    .checked_add(1)
                    .ok_or("native generation exhausted")?;
                let mut migrated = VecDeque::new();
                if rack_edit.is_some() {
                    for job in self
                        .pending
                        .iter()
                        .filter(|j| j.key == c.key && j.generation == c.generation)
                    {
                        let mut next = job.clone();
                        match &mut next.kind {
                            Work::Automate(_) => {
                                let parts: Vec<_> =
                                    job.name.as_deref().unwrap_or("").split(':').collect();
                                if parts.len() != 3 {
                                    return Err("pending parameter identity missing".into());
                                }
                                let tid = parts[0].parse::<u8>().map_err(|e| e.to_string())?;
                                let assigned = parts[1].parse::<u8>().map_err(|e| e.to_string())?;
                                if !desired
                                    .effects
                                    .iter()
                                    .zip(&desired.slots)
                                    .any(|(e, s)| e.type_id == tid && *s == assigned)
                                {
                                    continue;
                                }
                            }
                            Work::Field { slot, type_id, .. } => {
                                let assigned = *c
                                    .desired_raw
                                    .slots
                                    .get(usize::from(*slot))
                                    .ok_or("pending field slot missing")?;
                                let Some(position) = desired
                                    .effects
                                    .iter()
                                    .zip(&desired.slots)
                                    .position(|(e, s)| e.type_id == *type_id && *s == assigned)
                                else {
                                    continue;
                                };
                                *slot = position as u8;
                                if let Some(name) = &job.name {
                                    let parts: Vec<_> = name.splitn(3, ':').collect();
                                    next.name = Some(format!(
                                        "field:{position}:{}",
                                        parts.get(2).ok_or("pending field name missing")?
                                    ));
                                }
                            }
                            _ => return Err("topology edit cannot cross a pending restore".into()),
                        }
                        next.generation = new_generation;
                        next.expected_revision = None;
                        migrated.push_back(next);
                    }
                    let other = self.pending.iter().filter(|j| j.key != c.key).count();
                    if other + 1 + migrated.len() > 128 {
                        return Err("native operation queue is full".into());
                    }
                }
                c.generation = c
                    .generation
                    .checked_add(1)
                    .ok_or("native generation exhausted")?;
                c.binding_revision = None;
                c.phase = "restoring";
                c.needs_feedback = true;
                c.needs_change = true;
                if rack_edit.is_none() {
                    c.feedback_suppressed.clear();
                }
                c.desired = settings::encode_document(&desired)?;
                c.desired_raw = desired.clone();
                let kind = match rack_edit {
                    Some(edit) => Work::Rack(edit),
                    None => Work::NativeRestore(settings::encode_native(&desired)),
                };
                self.accept(
                    c.clone(),
                    Job {
                        key: c.key,
                        generation: c.generation,
                        kind,
                        name: None,
                        expected_revision,
                    },
                )?;
                self.pending
                    .retain(|j| j.key.master != c.key.master || j.generation == c.generation);
                self.pending.extend(migrated);
                self.feedback
                    .retain(|(master, _), _| *master != c.key.master);
                Ok(())
            }
        }
    }
    fn confirmed_feedback(
        &mut self,
        key: ChannelKey,
        observation: &Observation,
    ) -> Result<(), String> {
        let lease = self
            .backend
            .channels()
            .leases
            .into_iter()
            .find(|l| l.key == key)
            .ok_or("feedback owner no longer active")?;
        if lease.binding_revision != observation.binding_revision {
            return Err("feedback assignment changed".into());
        }
        let catalog = Catalog::stock(self.profile.slots)?;
        let owner = Owner::new(key.device_epoch, key.lease_id, key.master, key.width)?;
        let mut session = Session::new(owner, catalog.clone());
        let bindings = lease
            .bindings
            .iter()
            .map(|b| {
                Ok(Binding {
                    automation_idx: catalog
                        .automation_index(b.type_id)
                        .ok_or("feedback effect unknown")?,
                    automation_slot: b.automation_slot,
                    physical_slot: b.physical_slot,
                    instance: b.instance,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        session.replace_bindings(owner, &bindings)?;
        for b in &lease.bindings {
            let effect = observation
                .document
                .effects
                .get(usize::from(b.physical_slot))
                .filter(|e| e.type_id == b.type_id)
                .ok_or("feedback placement differs")?;
            for index in 0..128 {
                let Ok(name) = catalog.parameter_name(
                    catalog
                        .automation_index(b.type_id)
                        .ok_or("feedback type missing")?,
                    index,
                ) else {
                    break;
                };
                let identity = format!(
                    "{}:{}:{}",
                    b.type_id,
                    b.automation_slot,
                    automation::control_identity(b.type_id, index)?
                );
                if self
                    .channels
                    .get(&key.master)
                    .is_some_and(|c| c.feedback_suppressed.contains(&identity))
                {
                    continue;
                }
                let Some(value) = automation::observed_ui_value(effect, index)? else {
                    continue;
                };
                let identity = catalog
                    .effect_identity(b.type_id)
                    .ok_or("feedback name missing")?
                    .0
                    .replace(' ', "");
                let name = format!(
                    "{identity}#{}#{}#{index}",
                    b.automation_slot,
                    name.replace(' ', "")
                );
                let definitions = editor::parameter_limits(b.type_id, index)?;
                let normalized = (value - definitions.0) / (definitions.1 - definitions.0);
                let raw = serde_json::to_vec(
                    &json!({"type":"value_from_daw","name":name,"value":normalized}),
                )
                .map_err(|e| e.to_string())?;
                let mut frame = (raw.len() as u32).to_le_bytes().to_vec();
                frame.push(32);
                frame.extend(raw);
                if let Resolution::Value(action) = session.resolve(owner, &frame)? {
                    let reply = session.feedback(owner, &action, value)?;
                    if self.feedback.len() >= 16384
                        && !self.feedback.contains_key(&(key.master, name.clone()))
                    {
                        return Err("native feedback queue is full".into());
                    }
                    self.feedback.insert((key.master, name), reply);
                }
            }
        }
        Ok(())
    }
    pub fn take_feedback(&mut self, limit: usize) -> Vec<(u8, Vec<u8>)> {
        let keys: Vec<_> = self.feedback.keys().take(limit.min(64)).cloned().collect();
        keys.into_iter()
            .filter_map(|key| self.feedback.remove(&key).map(|frame| (key.0, frame)))
            .collect()
    }
}
