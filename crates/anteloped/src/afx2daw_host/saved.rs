//! Bounded, inert inspection of a stopped host's recovery journal. Loading a
//! file grants no device authority; a resume must separately verify hardware.
use super::*;
use ac_ipc::afx2daw::ChannelBinding;
use serde::Deserialize;
use std::io::Read;

const MAX_BYTES: u64 = 2 * 1024 * 1024;
fn exact<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let text = String::deserialize(d)?;
    let n = text.parse::<u64>().map_err(serde::de::Error::custom)?;
    if n == 0 || n.to_string() != text {
        return Err(serde::de::Error::custom("noncanonical saved identifier"));
    }
    Ok(n)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictKey {
    #[serde(deserialize_with = "exact")]
    device_epoch: u64,
    #[serde(deserialize_with = "exact")]
    lease_id: u64,
    master: u8,
    width: u8,
}
fn strict_key<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ChannelKey, D::Error> {
    let k = StrictKey::deserialize(d)?;
    Ok(ChannelKey {
        device_epoch: k.device_epoch,
        lease_id: k.lease_id,
        master: k.master,
        width: k.width,
    })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictLease {
    #[serde(deserialize_with = "strict_key")]
    key: ChannelKey,
    phase: ac_ipc::afx2daw::ChannelPhase,
    error: Option<String>,
    bindings: Vec<ChannelBinding>,
    #[serde(deserialize_with = "exact")]
    binding_revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    #[serde(deserialize_with = "exact")]
    device_epoch: u64,
    featured_slots: u8,
    #[serde(default)]
    device_identity: Option<String>,
    closed: bool,
    error: Option<String>,
    parked: Option<String>,
    unacknowledged_allocations: Vec<StrictLease>,
    recovery_running: bool,
    recovery_error: Option<String>,
    pending_jobs: usize,
    inflight: bool,
    plugin_renderer_active: bool,
    audio_transport_verified: bool,
    channels: Vec<Row>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    #[serde(deserialize_with = "strict_key")]
    key: ChannelKey,
    #[serde(deserialize_with = "strict_key")]
    origin: ChannelKey,
    release_requested: bool,
    #[serde(default)]
    retired_reusable: bool,
    confirmed_bindings: Vec<ChannelBinding>,
    confirmed_orders: Vec<Vec<ac_ipc::AfxSlotIdentity>>,
    #[serde(deserialize_with = "exact")]
    generation: u64,
    phase: String,
    error: Option<String>,
    desired: Value,
    confirmed: Value,
    binding_revision: Option<String>,
    desired_raw: Raw,
    confirmed_raw: Raw,
    #[serde(default)]
    needs_feedback: bool,
    #[serde(default)]
    needs_change: bool,
    #[serde(default = "default_change")]
    change_value: f64,
    #[serde(default)]
    feedback_suppressed: BTreeSet<String>,
}
fn default_change() -> f64 {
    0.001
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    effects: Vec<Value>,
    slots: Vec<Value>,
}
impl Raw {
    fn document(&self, slots: u8) -> Result<settings::Document, String> {
        settings::decode_native(
            &json!({"VERSION":"antelopecontrol.afx-chain/1",
            "effects":self.effects,"daw_slots":self.slots}),
            slots,
        )
    }
}

#[derive(Debug)]
pub struct SavedChannel {
    pub key: ChannelKey,
    pub origin: ChannelKey,
    pub release_requested: bool,
    pub retired_reusable: bool,
    pub confirmed_bindings: Vec<ChannelBinding>,
    pub confirmed_orders: Vec<Vec<ac_ipc::AfxSlotIdentity>>,
    pub generation: u64,
    pub retired: bool,
    pub desired: Value,
    pub confirmed: Value,
    pub desired_raw: settings::Document,
    pub confirmed_raw: settings::Document,
    pub needs_feedback: bool,
    pub needs_change: bool,
    pub change_value: f64,
    pub feedback_suppressed: BTreeSet<String>,
}

#[derive(Debug)]
pub struct SavedHost {
    pub profile: Profile,
    pub device_identity: Option<String>,
    pub closed: bool,
    pub channels: Vec<SavedChannel>,
    pub unacknowledged: Vec<ChannelLease>,
    pub source_sha256: String,
}

fn valid_key(key: ChannelKey) -> bool {
    key.device_epoch != 0
        && key.lease_id != 0
        && (4..=35).contains(&key.master)
        && matches!(key.width, 1 | 2)
        && key.master + key.width <= 36
        && (key.width == 1 || key.master.is_multiple_of(2))
}

impl SavedHost {
    pub fn validate_for<B: Backend>(&self, backend: &B) -> Result<(), String> {
        let profile = backend.profile()?;
        if self.closed || !self.unacknowledged.is_empty() {
            return Err("closed or unacknowledged recovery needs explicit channel review".into());
        }
        if self
            .channels
            .iter()
            .any(|c| c.generation.checked_add(2).is_none())
        {
            return Err("saved native generation is exhausted".into());
        }
        if profile.slots != self.profile.slots
            || self.device_identity != backend.device_identity()
            || (backend.hardware() && self.device_identity.is_none())
        {
            return Err(
                "saved recovery belongs to a different device or processing profile".into(),
            );
        }
        Ok(())
    }
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() || bytes.len() as u64 > MAX_BYTES {
            return Err("recovery journal is empty or exceeds 2 MiB".into());
        }
        let r: Record =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid recovery journal: {e}"))?;
        if r.version != 1
            || r.device_epoch == 0
            || !(1..=4).contains(&r.featured_slots)
            || r.channels.len() > 32
            || r.unacknowledged_allocations.len() > 32
            || r.pending_jobs > 128
            || r.plugin_renderer_active
            || r.audio_transport_verified
        {
            return Err("unsupported recovery version, size or processing profile".into());
        }
        for message in [&r.error, &r.parked, &r.recovery_error] {
            if message.as_ref().is_some_and(|s| s.len() > 16384) {
                return Err("recovery message exceeds budget".into());
            }
        }
        // Pending/in-flight work is a saved target, never proof it completed.
        let _ = (r.recovery_running, r.inflight);
        if let Some(identity) = &r.device_identity {
            let d: ac_ipc::DeviceIdentity =
                serde_json::from_str(identity).map_err(|_| "invalid saved device identity")?;
            if d.serial.is_empty() || identity.len() > 4096 {
                return Err("invalid saved device serial".into());
            }
        }
        let mut used = BTreeSet::new();
        let mut origins = BTreeSet::new();
        let mut channels = Vec::new();
        for row in r.channels {
            if row.retired_reusable && (row.phase != "retired" || !row.release_requested) {
                return Err("reusable address lacks a confirmed release".into());
            }
            if !row.change_value.is_finite()
                || !(0.0..=1.0).contains(&row.change_value)
                || row.feedback_suppressed.len() > 512
                || row.feedback_suppressed.iter().any(|s| s.len() > 128)
            {
                return Err("invalid saved feedback state".into());
            }
            if !valid_key(row.key)
                || !valid_key(row.origin)
                || (row.phase != "retired" && row.key.device_epoch != r.device_epoch)
                || row.key.master != row.origin.master
                || row.key.width != row.origin.width
                || row.generation == 0
                || row.phase.is_empty()
                || row.phase.len() > 64
                || row.error.as_ref().is_some_and(|e| e.len() > 16384)
                || !origins.insert((row.origin.device_epoch, row.origin.lease_id))
                || !(row.key.master..row.key.master + row.key.width).all(|i| used.insert(i))
            {
                return Err("invalid or overlapping saved channel identity".into());
            }
            if let Some(revision) = &row.binding_revision {
                let n = revision
                    .parse::<u64>()
                    .map_err(|_| "invalid saved assignment revision")?;
                if n == 0 || n.to_string() != *revision {
                    return Err("noncanonical saved assignment revision".into());
                }
            }
            let desired_raw = row.desired_raw.document(r.featured_slots)?;
            let confirmed_raw = row.confirmed_raw.document(r.featured_slots)?;
            for (m, raw) in [
                (&row.desired, &desired_raw),
                (&row.confirmed, &confirmed_raw),
            ] {
                let decoded = settings::decode(m, r.featured_slots)?;
                // Both views are checked through the stock projection because
                // raw EQ values can exceed the stock widget's representable range.
                if settings::encode_document(&decoded)? != settings::encode_document(raw)? {
                    return Err("saved stock and native settings disagree".into());
                }
            }
            if row.confirmed_orders.len() != usize::from(row.key.width)
                || row.confirmed_orders.iter().any(|v| v.len() != 4)
                || row.confirmed_bindings.len() != confirmed_raw.effects.len()
            {
                return Err("saved confirmed topology is incomplete".into());
            }
            for (position, b) in row.confirmed_bindings.iter().enumerate() {
                if usize::from(b.physical_slot) != position
                    || b.type_id != confirmed_raw.effects[position].type_id
                    || b.automation_slot != confirmed_raw.slots[position]
                    || row.confirmed_orders[0][position]
                        != (ac_ipc::AfxSlotIdentity {
                            type_id: b.type_id,
                            inst: b.instance,
                        })
                {
                    return Err("saved assignment differs from its confirmed chain".into());
                }
            }
            if row
                .confirmed_orders
                .iter()
                .any(|v| v.iter().filter(|s| s.type_id != 0).count() != confirmed_raw.effects.len())
            {
                return Err("saved confirmed order differs from its settings".into());
            }
            channels.push(SavedChannel {
                key: row.key,
                origin: row.origin,
                release_requested: row.release_requested,
                retired_reusable: row.retired_reusable,
                confirmed_bindings: row.confirmed_bindings,
                confirmed_orders: row.confirmed_orders,
                generation: row.generation,
                retired: row.phase == "retired",
                desired: row.desired,
                confirmed: row.confirmed,
                desired_raw,
                confirmed_raw,
                needs_feedback: row.needs_feedback,
                needs_change: row.needs_change,
                change_value: row.change_value,
                feedback_suppressed: row.feedback_suppressed,
            });
        }
        for lease in &r.unacknowledged_allocations {
            if !valid_key(lease.key)
                || lease.key.device_epoch != r.device_epoch
                || lease.bindings.len() > 4
                || lease.error.as_ref().is_some_and(|s| s.len() > 16384)
                || lease
                    .bindings
                    .iter()
                    .any(|b| b.physical_slot >= 4 || b.automation_slot >= r.featured_slots)
                || !(lease.key.master..lease.key.master + lease.key.width).all(|i| used.insert(i))
            {
                return Err("invalid or overlapping unacknowledged scope".into());
            }
        }
        if r.closed
            && (channels.iter().any(|c| !c.retired) || !r.unacknowledged_allocations.is_empty())
        {
            return Err("closed journal still claims active channels".into());
        }
        use sha2::{Digest, Sha256};
        Ok(Self {
            profile: Profile {
                epoch: r.device_epoch,
                slots: r.featured_slots,
            },
            device_identity: r.device_identity,
            closed: r.closed,
            channels,
            unacknowledged: r
                .unacknowledged_allocations
                .into_iter()
                .map(|l| ChannelLease {
                    key: l.key,
                    phase: l.phase,
                    error: l.error,
                    bindings: l.bindings,
                    binding_revision: l.binding_revision,
                })
                .collect(),
            source_sha256: hex::encode(Sha256::digest(bytes)),
        })
    }

    pub fn inspect(directory: &Path) -> Result<Self, String> {
        if !directory.is_absolute() {
            return Err("recovery directory must be absolute".into());
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory)
            .map_err(|e| e.to_string())?;
        let m = dir.metadata().map_err(|e| e.to_string())?;
        if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
            return Err("recovery directory must be caller-owned mode0700".into());
        }
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c"journal.json".as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        use std::os::fd::FromRawFd;
        let file = unsafe { File::from_raw_fd(fd) };
        let before = file.metadata().map_err(|e| e.to_string())?;
        if !before.is_file()
            || before.uid() != unsafe { libc::geteuid() }
            || before.mode() & 0o777 != 0o600
            || before.nlink() != 1
            || before.len() > MAX_BYTES
        {
            return Err("recovery journal must be one caller-owned regular mode0600 file".into());
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err("recovery journal is in use by a live host".into());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        let after = file.metadata().map_err(|e| e.to_string())?;
        let j = Journal {
            directory: dir,
            current: RefCell::new(file),
        };
        if before.len() != after.len()
            || before.mtime_nsec() != after.mtime_nsec()
            || before.mtime() != after.mtime()
            || before.ctime_nsec() != after.ctime_nsec()
            || before.ctime() != after.ctime()
            || !j.owns(c"journal.json", &j.current.borrow())
        {
            return Err("recovery journal changed while it was read".into());
        }
        Self::parse(&bytes)
    }

    pub fn summary(&self) -> Value {
        json!({"version":1,"source_sha256":self.source_sha256,"device_identity":self.device_identity,
            "device_epoch":self.profile.epoch.to_string(),"featured_slots":self.profile.slots,"closed":self.closed,
            "hardware_authority":false,"hardware_io":false,
            "unacknowledged_allocations":self.unacknowledged.iter().map(|l|json!({"key":l.key,"phase":l.phase,
                "binding_count":l.bindings.len()})).collect::<Vec<_>>(),
            "channels":self.channels.iter().map(|c|json!({"key":c.key,"origin":c.origin,"generation":c.generation.to_string(),
                "retired":c.retired,"release_requested":c.release_requested,"desired_differs":c.desired_raw!=c.confirmed_raw,
                "confirmed_effects":c.confirmed_raw.effects.iter().map(|e|e.type_id).collect::<Vec<_>>() })).collect::<Vec<_>>()})
    }
}

impl<B: Backend> Coordinator<B> {
    pub fn resume_saved(
        backend: Arc<B>,
        journal: Journal,
        saved: SavedHost,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        saved.validate_for(backend.as_ref())?;
        if cancel.load(Ordering::Acquire) {
            return Err("native resume canceled".into());
        }
        let mut channels = BTreeMap::new();
        for row in saved.channels {
            let generation = row
                .generation
                .checked_add(1)
                .ok_or("saved native generation exhausted")?;
            channels.insert(
                row.key.master,
                Channel {
                    key: row.key,
                    origin: row.origin,
                    confirmed_bindings: row.confirmed_bindings,
                    confirmed_orders: row.confirmed_orders,
                    release_requested: row.release_requested,
                    retired_reusable: row.retired_reusable,
                    generation,
                    desired: row.desired,
                    confirmed: row.confirmed,
                    desired_raw: row.desired_raw,
                    confirmed_raw: row.confirmed_raw,
                    binding_revision: None,
                    phase: if row.retired { "retired" } else { "parked" },
                    error: None,
                    needs_feedback: row.needs_feedback,
                    needs_change: row.needs_change,
                    change_value: row.change_value,
                    feedback_suppressed: row.feedback_suppressed,
                },
            );
        }
        let (_tx, receiver) = mpsc::sync_channel(1);
        let mut c = Self {
            backend: Arc::clone(&backend),
            profile: saved.profile,
            journal,
            channels,
            pending: VecDeque::new(),
            sender: None,
            receiver,
            worker: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            inflight: false,
            error: None,
            closed: false,
            feedback: BTreeMap::new(),
            parked: Some("saved state awaits device comparison".into()),
            recovery: None,
            recovery_error: None,
            stop_control: None,
            unacknowledged: Vec::new(),
            saved_resume_pending: true,
        };
        c.persist()?;
        c.start_recovery(backend)?;
        Ok(c)
    }
}
