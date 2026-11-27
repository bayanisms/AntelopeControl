//! Dedicated channel ownership on the existing sole hardware worker. Preparation
//! is explicit; this module adds neither automatic GETs nor a native listener.
use crate::{
    device_control::{self, Job, OwnerJob, OwnerJobKind},
    *,
};
use ac_device::QualificationIo;
use ac_ipc::afx2daw::{
    ChannelBinding, ChannelKey, ChannelLease, ChannelOperation, ChannelPhase, ChannelReply,
    ChannelStatus,
};
use ac_ipc::{AfxRackEdit, ReadHydration};
use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Instant;

fn refuse(message: &str) -> String {
    format!("{message}; no SET transmitted")
}
pub mod automation;
mod recovery;
mod release;
pub mod settings;

#[derive(Default, Clone)]
pub(crate) struct Channels {
    epoch: u64,
    prepared: bool,
    next_id: u64,
    reserved: BTreeSet<u8>,
    excluded: BTreeSet<u8>,
    leases: BTreeMap<u64, ChannelLease>,
    orphaned: Vec<ChannelLease>,
    origins: BTreeMap<u64, ChannelKey>,
    released: Vec<ChannelKey>,
    error: Option<String>,
}
impl Channels {
    pub(crate) fn status(&self) -> ChannelStatus {
        ChannelStatus {
            device_epoch: self.epoch,
            prepared: self.prepared,
            reserved_strips: self.reserved.iter().copied().collect(),
            excluded_strips: self.excluded.iter().copied().collect(),
            leases: self.leases.values().cloned().collect(),
            orphaned_leases: self.orphaned.clone(),
            error: self.error.clone(),
            plugin_listener_active: false,
        }
    }
    pub(crate) fn invalidate(&mut self, epoch: u64, reason: &str) {
        if self.epoch != epoch {
            return;
        }
        self.prepared = false;
        self.reserved.clear();
        self.excluded.clear();
        self.error = Some(reason.into());
        let lost: Vec<_> = self
            .leases
            .values()
            .cloned()
            .map(|mut l| {
                l.phase = ChannelPhase::Faulted;
                l.error = Some("connection lost; hardware was not cleared or reclaimed".into());
                l
            })
            .collect();
        self.orphaned.extend(lost);
        self.leases.clear();
    }
    fn current(&self, epoch: u64) -> Result<(), String> {
        if !self.prepared || self.epoch != epoch || epoch == 0 {
            return Err(refuse(
                "AFX2DAW channel pool is not prepared for this connection",
            ));
        }
        Ok(())
    }
    fn lease(&self, key: ChannelKey) -> Result<&ChannelLease, String> {
        self.current(key.device_epoch)?;
        self.leases
            .get(&key.lease_id)
            .filter(|l| l.key == key)
            .ok_or_else(|| refuse("stale or different AFX2DAW channel lease"))
    }
    fn fault(&mut self, key: ChannelKey, error: &str) {
        if let Some(l) = self.leases.get_mut(&key.lease_id).filter(|l| l.key == key) {
            l.phase = ChannelPhase::Faulted;
            l.error = Some(error.into());
        }
        self.error = Some(error.into());
    }
    fn prepare(&mut self, state: &ReadHydration) -> Result<ChannelStatus, String> {
        if !self.leases.is_empty() {
            return Err(refuse(
                "close or release existing AFX2DAW channels before preparing again",
            ));
        }
        let limits = state
            .afx_limits
            .ok_or_else(|| refuse("AFX processing profile is unavailable"))?;
        if limits.daw_channels == 0
            || limits.daw_channels > 32
            || limits.slots_per_strip == 0
            || state.errors.contains_key("get_feature_mask")
        {
            return Err(refuse(
                "AFX2DAW is not enabled by the current device profile",
            ));
        }
        validate_rack(state)?;
        let mut reserved = BTreeSet::new();
        let mut excluded = BTreeSet::new();
        for strip in 4..(4 + limits.daw_channels) {
            if empty(state, strip) && !linked(state, strip)? {
                reserved.insert(strip);
            } else {
                excluded.insert(strip);
            }
        }
        // A disconnected client's empty addresses are still its recovery scope.
        for lease in &self.orphaned {
            for strip in lease.key.master..lease.key.master + lease.key.width {
                reserved.remove(&strip);
                excluded.insert(strip);
            }
        }
        self.epoch = state.device_epoch;
        self.prepared = true;
        self.reserved = reserved;
        self.excluded = excluded;
        self.error = None;
        Ok(self.status())
    }
    fn allocate(&mut self, state: &ReadHydration, width: u8) -> Result<ChannelKey, String> {
        self.current(state.device_epoch)?;
        validate_rack(state)?;
        if !matches!(width, 1 | 2) {
            return Err(refuse(
                "AFX2DAW allocation requires mono or a fixed stereo pair",
            ));
        }
        let master = (4..36)
            .find(|first| {
                (width == 1 || first % 2 == 0)
                    && (0..width).all(|offset| {
                        let strip = first + offset;
                        self.reserved.contains(&strip)
                            && empty(state, strip)
                            && linked(state, strip) == Ok(false)
                            && !self.leases.values().any(|l| {
                                (l.key.master..l.key.master + l.key.width).contains(&strip)
                            })
                    })
            })
            .ok_or_else(|| {
                refuse("no free unlinked dedicated mono channel or fixed stereo pair")
            })?;
        let id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| refuse("AFX2DAW lease sequence exhausted"))?;
        let key = ChannelKey {
            device_epoch: self.epoch,
            lease_id: id,
            master,
            width,
        };
        self.next_id = id;
        // Reserve before any link SET can reach hardware. An ambiguous result
        // must keep this identity unavailable until explicit cleanup.
        self.leases.insert(
            id,
            ChannelLease {
                key,
                phase: ChannelPhase::Active,
                error: None,
                bindings: Vec::new(),
                binding_revision: 1,
            },
        );
        Ok(key)
    }
    fn refresh_bindings(
        &mut self,
        key: ChannelKey,
        state: &ReadHydration,
        requested: Option<&[u8]>,
    ) -> Result<(), String> {
        self.lease(key)?;
        let limit = state
            .afx_limits
            .ok_or_else(|| refuse("processing profile unavailable"))?
            .slots_per_strip;
        let previous = self.leases[&key.lease_id].bindings.clone();
        let mut used = BTreeSet::new();
        let mut next = Vec::new();
        for (i, slot) in state.afx_strips[&key.master]
            .iter()
            .take_while(|s| s.type_id != 0)
            .enumerate()
        {
            let id = if let Some(v) = requested {
                *v.get(i)
                    .ok_or_else(|| refuse("incomplete automation assignments"))?
            } else if let Some(b) = previous
                .iter()
                .find(|b| b.type_id == slot.type_id && b.instance == slot.inst)
            {
                b.automation_slot
            } else {
                (0..limit)
                    .find(|v| !used.contains(&(slot.type_id, *v)))
                    .ok_or_else(|| refuse("automation slots exhausted"))?
            };
            if id >= limit || !used.insert((slot.type_id, id)) {
                return Err(refuse("invalid automation assignment"));
            }
            next.push(ChannelBinding {
                type_id: slot.type_id,
                instance: slot.inst,
                physical_slot: i as u8,
                automation_slot: id,
            });
        }
        let l = self.leases.get_mut(&key.lease_id).unwrap();
        if next != l.bindings {
            let revision = l
                .binding_revision
                .checked_add(1)
                .ok_or_else(|| refuse("automation revision exhausted"))?;
            l.bindings = next;
            l.binding_revision = revision;
        }
        Ok(())
    }
    pub(crate) fn authorize(
        &self,
        owner: Option<ChannelKey>,
        epoch: u64,
        intent: &ControlIntent,
        state: &ReadHydration,
    ) -> Result<(), String> {
        let mut affected = BTreeSet::new();
        let identity = match intent {
            ControlIntent::SetAfxConf {
                plugin, inst_id, ..
            } => Some((
                crate::afx_registry::afx_lookup(plugin)
                    .ok_or_else(|| refuse("unknown AFX effect"))?
                    .1,
                *inst_id,
            )),
            ControlIntent::SetCabinetConf { inst_id, .. } => Some((4, *inst_id)),
            ControlIntent::SetAfxBypass {
                type_id, inst_id, ..
            } => Some((*type_id, *inst_id)),
            ControlIntent::EditAfxRack { strip, .. } => {
                affected.insert(*strip);
                None
            }
            ControlIntent::SetStereoLink { family, record, .. } if family == "afx" => {
                affected.insert(record.saturating_mul(2));
                affected.insert(record.saturating_mul(2).saturating_add(1));
                None
            }
            _ => None,
        };
        if let Some((tid, id)) = identity {
            affected.extend(
                state
                    .afx_strips
                    .iter()
                    .filter(|(_, s)| s.iter().any(|v| v.type_id == tid && v.inst == id))
                    .map(|(s, _)| *s),
            );
        }
        // Parameter/rack transactions propagate to linked buddies. Ownership
        // must cover that complete write scope, including a newly observed link.
        let buddies: Vec<_> = affected
            .iter()
            .filter(|s| linked(state, **s) == Ok(true))
            .map(|s| *s ^ 1)
            .collect();
        affected.extend(buddies);
        if let Some(key) = owner {
            let lease = self.lease(key)?;
            if key.device_epoch != epoch
                || !matches!(
                    lease.phase,
                    ChannelPhase::Active | ChannelPhase::Releasing | ChannelPhase::Restoring
                )
                || affected.is_empty()
                || affected
                    .iter()
                    .any(|s| !(key.master..key.master + key.width).contains(s))
            {
                return Err(refuse(
                    "AFX2DAW transaction is outside its active channel ownership",
                ));
            }
            if identity.is_some()
                && (state.afx_addressed.len() != 36 || state.afx_strips.len() != 36)
            {
                return Err(refuse(
                    "complete addressed AFX state is required for channel ownership",
                ));
            }
        } else {
            let protected = |s: &u8| {
                (self.prepared && self.epoch == epoch && self.reserved.contains(s))
                    || self
                        .orphaned
                        .iter()
                        .any(|l| (l.key.master..l.key.master + l.key.width).contains(s))
            };
            if affected.iter().any(protected) {
                return Err(refuse(
                    "this dedicated AFX strip is reserved by the AFX2DAW channel owner",
                ));
            }
            if (!self.leases.is_empty() || !self.orphaned.is_empty())
                && matches!(
                    intent,
                    ControlIntent::SetPower { .. }
                        | ControlIntent::SetSampleRate { .. }
                        | ControlIntent::SetSyncSource { .. }
                        | ControlIntent::RecallPreset { .. }
                )
            {
                return Err(refuse(
                    "release AFX2DAW channels before changing power, clock or a device preset",
                ));
            }
        }
        Ok(())
    }
}

fn validate_rack(s: &ReadHydration) -> Result<(), String> {
    if s.device_epoch == 0
        || s.afx_addressed.len() != 36
        || s.afx_strips.len() != 36
        || s.stereo_links.get("afx").is_none_or(|l| l.len() != 18)
        || s.errors.contains_key("get_afx_order")
    {
        return Err(refuse(
            "fresh complete addressed AFX rack and links are required",
        ));
    }
    let mut identities = BTreeSet::new();
    for strip in 0..36 {
        let slots = s
            .afx_strips
            .get(&strip)
            .ok_or_else(|| refuse("AFX strip is missing"))?;
        let count = slots.iter().take_while(|v| v.type_id != 0).count();
        if slots.len() != 4
            || slots[count..].iter().any(|v| v.type_id != 0)
            || slots[..count]
                .iter()
                .any(|v| !identities.insert((v.type_id, v.inst)))
        {
            return Err(refuse("AFX rack has holes or shared identities"));
        }
    }
    Ok(())
}
fn empty(s: &ReadHydration, strip: u8) -> bool {
    s.afx_strips
        .get(&strip)
        .is_some_and(|v| v.len() == 4 && v.iter().all(|e| e.type_id == 0))
}
fn linked(s: &ReadHydration, strip: u8) -> Result<bool, String> {
    s.stereo_links
        .get("afx")
        .and_then(|l| l.get(usize::from(strip / 2)))
        .copied()
        .ok_or_else(|| refuse("AFX links unavailable"))
}

pub(crate) struct ChannelJob {
    pub epoch: u64,
    pub operation: ChannelOperation,
    pub deadline: Instant,
    pub cancelled: Arc<AtomicBool>,
    pub reply: mpsc::Sender<Result<ChannelReply, String>>,
}
impl DaemonCore {
    pub(crate) fn route_afx2daw(
        &self,
        epoch: u64,
        operation: ChannelOperation,
    ) -> Result<ChannelReply, String> {
        self.route_afx2daw_interruptible(
            epoch,
            operation,
            Arc::new(AtomicBool::new(false)),
            Duration::from_secs(40),
        )
    }
    pub(crate) fn route_afx2daw_interruptible(
        &self,
        epoch: u64,
        operation: ChannelOperation,
        cancelled: Arc<AtomicBool>,
        timeout: Duration,
    ) -> Result<ChannelReply, String> {
        if cancelled.load(Ordering::Acquire) {
            return Err(refuse("AFX2DAW operation was cancelled"));
        }
        if timeout.is_zero() || timeout > Duration::from_secs(40) {
            return Err(refuse("invalid channel operation deadline"));
        }
        let s = self.snapshot();
        let software_stop = matches!(operation, ChannelOperation::Stop);
        if !s.connected
            || (!software_stop && !s.writes_enabled)
            || s.transport_mode != "device_control"
            || s.device_epoch != epoch
            || epoch == 0
            || (!software_stop && s.read_hydration.progress.phase != ac_ipc::HydrationPhase::Ready)
        {
            return Err(refuse(
                "AFX2DAW channels require the current ready device-control connection",
            ));
        }
        let sender = self
            .control_owner
            .lock()
            .clone()
            .ok_or_else(|| refuse("device owner is unavailable"))?;
        let (tx, rx) = mpsc::channel();
        let deadline = Instant::now() + timeout;
        let job = ChannelJob {
            epoch,
            operation,
            deadline,
            cancelled: Arc::clone(&cancelled),
            reply: tx,
        };
        sender
            .try_send(OwnerJob::admit(self, OwnerJobKind::Afx2daw(job))?)
            .map_err(|_| refuse("device control is busy"))?;
        loop {
            if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                cancelled.store(true, Ordering::Release);
                return Err("AFX2DAW operation cancelled or timed out; inspect channel status before retrying".into());
            }
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(
                        "AFX2DAW owner stopped; inspect channel status before retrying".into(),
                    )
                }
            }
        }
    }
    pub(crate) fn authorize_afx2daw(&self, job: &Job, state: &ReadHydration) -> Result<(), String> {
        self.afx2daw_channels
            .lock()
            .authorize(job.afx2daw_owner, job.epoch, &job.intent, state)
    }
}
fn check(core: &DaemonCore, epoch: u64, job: &ChannelJob) -> Result<(), String> {
    let s = core.snapshot();
    if job.epoch != epoch
        || s.device_epoch != epoch
        || !s.connected
        || (!matches!(job.operation, ChannelOperation::Stop) && !s.writes_enabled)
        || s.transport_mode != "device_control"
        || job.cancelled.load(Ordering::Acquire)
        || Instant::now() >= job.deadline
    {
        return Err(refuse("expired AFX2DAW channel operation"));
    }
    if !matches!(job.operation, ChannelOperation::Stop)
        && s.decoded_0x73
            .as_ref()
            .and_then(|v| v.get("power_on"))
            .and_then(JsonValue::as_u64)
            != Some(1)
    {
        return Err(refuse(
            "current awake power status is required for AFX2DAW channels",
        ));
    }
    Ok(())
}
fn read<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &ChannelJob,
) -> Result<ReadHydration, String> {
    check(core, epoch, job)?;
    let (tx, _) = mpsc::channel();
    device_control::execute_afx_read(
        core,
        io,
        protocol,
        epoch,
        &device_control::AfxReadJob {
            epoch,
            type_id: 0,
            instance: 0,
            deadline: job.deadline,
            cancelled: Arc::clone(&job.cancelled),
            reply: tx,
        },
    )?;
    let mut s = *core.snapshot().read_hydration;
    let target = crate::hydration::ReadTarget::StereoLinks(crate::hydration::LinkGroup::Afx);
    s.errors.remove(&target.key());
    crate::hydration::hydrate_read_domains(
        io,
        protocol,
        &mut s,
        epoch,
        std::slice::from_ref(&target),
        job.deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(2)),
    )
    .map_err(|e| e.to_string())?;
    if let Some(error) = s.errors.get(&target.key()) {
        return Err(error.clone());
    }
    validate_rack(&s)?;
    core.publish_read_hydration(s.clone())?;
    Ok(s)
}
/// Release needs fresh owned orders/link state to choose cleanup operations.
/// Each mutating cleanup transaction still does its own full-rack validation;
/// the final link transaction verifies the complete addressed rack afterward.
fn read_release_scope<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &ChannelJob,
    key: ChannelKey,
) -> Result<ReadHydration, String> {
    check(core, epoch, job)?;
    let mut state = *core.snapshot().read_hydration;
    if state.device_epoch != epoch || validate_rack(&state).is_err() {
        return read(core, io, protocol, epoch, job);
    }
    let old_rack = state.afx_strips.clone();
    let mut targets: Vec<_> = (key.master..key.master + key.width)
        .map(crate::hydration::ReadTarget::AfxStrip)
        .collect();
    targets.push(crate::hydration::ReadTarget::StereoLinks(
        crate::hydration::LinkGroup::Afx,
    ));
    for target in targets {
        check(core, epoch, job)?;
        crate::hydration::hydrate_read_domains(
            io,
            protocol,
            &mut state,
            epoch,
            std::slice::from_ref(&target),
            job.deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2)),
        )
        .map_err(|e| e.to_string())?;
        if let Some(error) = state.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    if state.afx_strips != old_rack {
        state.afx_configs.clear();
    }
    check(core, epoch, job)?;
    validate_rack(&state)?;
    core.publish_read_hydration(state.clone())?;
    Ok(state)
}

fn control<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    key: ChannelKey,
    intent: ControlIntent,
    revision: &mut u64,
) -> Result<ControlReceipt, String> {
    let epoch = job.epoch;
    check(core, epoch, job)?;
    *revision = revision
        .checked_add(1)
        .ok_or("operation sequence exhausted")?;
    let (tx, _) = mpsc::channel();
    let snapshot = core.snapshot();
    let owned_empty_link = matches!(&intent,ControlIntent::SetStereoLink{family,record,..}
        if family=="afx" && key.width==2 && *record==key.master/2)
        && (0..36).all(|strip| snapshot.read_hydration.afx_addressed.contains(&strip))
        && (0..key.width).all(|i| empty(&snapshot.read_hydration, key.master + i));
    let device_job = Job {
        afx2daw_owner: Some(key),
        epoch,
        intent,
        deadline: job.deadline,
        cancelled: Arc::clone(&job.cancelled),
        reply: tx,
    };
    if owned_empty_link {
        return device_control::execute_owned_empty_afx_link(
            core,
            io,
            p,
            epoch,
            &device_job,
            *revision,
        );
    }
    device_control::execute(core, io, p, epoch, &device_job, *revision)
}

pub(crate) fn execute<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    epoch: u64,
    job: &ChannelJob,
    revision: &mut u64,
) -> Result<ChannelReply, String> {
    check(core, epoch, job)?;
    let key = match &job.operation {
        ChannelOperation::Release { key }
        | ChannelOperation::ReleaseRetired { key }
        | ChannelOperation::Abandon { key }
        | ChannelOperation::Control { key, .. }
        | ChannelOperation::Automate { key, .. }
        | ChannelOperation::EditNativeParameter { key, .. }
        | ChannelOperation::ReadSettings { key }
        | ChannelOperation::ReadNativeSettings { key }
        | ChannelOperation::RestoreSettings { key, .. }
        | ChannelOperation::RestoreNativeSettings { key, .. } => Some(key),
        _ => None,
    };
    if key.is_some_and(|key| key.device_epoch != epoch) {
        return Err(refuse("stale AFX2DAW channel epoch"));
    }
    match &job.operation {
        ChannelOperation::ReclaimAll { claims, retired } => {
            recovery::execute(core, io, p, job, claims, false, retired)
        }
        ChannelOperation::AdoptSaved { claims, retired } => {
            recovery::execute(core, io, p, job, claims, true, retired)
        }
        ChannelOperation::Prepare => {
            if !core.afx2daw_channels.lock().leases.is_empty() {
                return Err(refuse("release existing AFX2DAW channels before preparing"));
            }
            let state = read(core, io, p, epoch, job)?;
            Ok(ChannelReply::Status(
                core.afx2daw_channels.lock().prepare(&state)?,
            ))
        }
        ChannelOperation::Allocate { width } => {
            core.afx2daw_channels.lock().current(epoch)?;
            if !matches!(width, 1 | 2) {
                return Err(refuse("invalid AFX2DAW channel width"));
            }
            let state = read(core, io, p, epoch, job)?;
            let key = core.afx2daw_channels.lock().allocate(&state, *width)?;
            if *width == 2 {
                if let Err(error) = control(
                    core,
                    io,
                    p,
                    job,
                    key,
                    ControlIntent::SetStereoLink {
                        family: "afx".into(),
                        record: key.master / 2,
                        linked: true,
                    },
                    revision,
                ) {
                    core.afx2daw_channels.lock().fault(key, &error);
                    return Err(error);
                }
            }
            let state = *core.snapshot().read_hydration;
            if !(0..key.width).all(|i| empty(&state, key.master + i))
                || linked(&state, key.master)? != (key.width == 2)
            {
                let error = "AFX2DAW allocation readback changed; channel remains reserved";
                core.afx2daw_channels.lock().fault(key, error);
                return Err(error.into());
            }
            Ok(ChannelReply::Lease(
                core.afx2daw_channels.lock().lease(key)?.clone(),
            ))
        }
        ChannelOperation::Control {
            key,
            intent,
            binding_revision,
        } => {
            let key = *key;
            let state = *core.snapshot().read_hydration;
            {
                let channels = core.afx2daw_channels.lock();
                let lease = channels.lease(key)?;
                if lease.phase != ChannelPhase::Active
                    || binding_revision
                        .as_ref()
                        .is_some_and(|r| *r != lease.binding_revision.to_string())
                {
                    return Err(refuse(
                        "AFX2DAW automation assignment changed; discard the queued control",
                    ));
                }
            }
            core.afx2daw_channels
                .lock()
                .authorize(Some(key), epoch, intent, &state)?;
            match control(core, io, p, job, key, intent.clone(), revision) {
                Ok(r) => {
                    let state = *core.snapshot().read_hydration;
                    core.afx2daw_channels
                        .lock()
                        .refresh_bindings(key, &state, None)?;
                    Ok(ChannelReply::Control(r))
                }
                Err(e) => {
                    if !e.contains("no SET transmitted") {
                        core.afx2daw_channels.lock().fault(key, &e);
                    }
                    Err(e)
                }
            }
        }
        ChannelOperation::Automate { .. } => automation::execute(core, io, p, job, revision),
        ChannelOperation::EditNativeParameter {
            key,
            binding_revision,
            slot,
            type_id,
            edit,
        } => settings::edit_native(
            core,
            io,
            p,
            job,
            *key,
            binding_revision,
            (*slot, *type_id),
            edit,
            revision,
        ),
        ChannelOperation::ReadSettings { key } => Ok(ChannelReply::Settings(settings::read(
            core, io, p, job, *key,
        )?)),
        ChannelOperation::ReadNativeSettings { key } => {
            let state = settings::current(core, io, p, job, *key)?;
            let bindings = core.afx2daw_channels.lock().lease(*key)?.bindings.clone();
            Ok(ChannelReply::Settings(settings::encode_native(
                &settings::observed_owned(&state, *key, &bindings)?,
            )))
        }
        ChannelOperation::RestoreSettings { key, memento } => {
            settings::restore(core, io, p, job, *key, memento, revision).map(ChannelReply::Settings)
        }
        ChannelOperation::RestoreNativeSettings { key, document, .. } => {
            settings::restore(core, io, p, job, *key, document, revision)
                .map(ChannelReply::Settings)
        }
        ChannelOperation::Release { key } | ChannelOperation::ReleaseRetired { key } => {
            let key = *key;
            core.afx2daw_channels.lock().lease(key)?;
            let result = (|| {
                let mut state = read_release_scope(core, io, p, epoch, job, key)?;
                if key.width == 1 && linked(&state, key.master)? {
                    return Err(refuse(
                        "mono AFX2DAW channel unexpectedly linked outside its ownership",
                    ));
                }
                core.afx2daw_channels
                    .lock()
                    .leases
                    .get_mut(&key.lease_id)
                    .expect("checked lease")
                    .phase = ChannelPhase::Releasing;
                // Stock clears the complete owned chains, not one slot per
                // global rack transaction. Keep a single full post-clear
                // observation and retain ownership on every ambiguous result.
                state = release::clear(core, io, p, job, key, state, revision)?;
                // Stock's 300 ms release delay precedes unlink and reuse.
                let until = Instant::now() + Duration::from_millis(300);
                while Instant::now() < until {
                    check(core, epoch, job)?;
                    std::thread::sleep(Duration::from_millis(10));
                }
                let unlink_transaction = key.width == 2 && linked(&state, key.master)?;
                if unlink_transaction {
                    control(
                        core,
                        io,
                        p,
                        job,
                        key,
                        ControlIntent::SetStereoLink {
                            family: "afx".into(),
                            record: key.master / 2,
                            linked: false,
                        },
                        revision,
                    )?;
                    // The link transaction freshly checked all18 links and
                    // all36 addressed orders after its SET. Reuse that exact
                    // committed observation instead of repeating the scan.
                    state = *core.snapshot().read_hydration;
                    validate_rack(&state)?;
                } else {
                    state = read(core, io, p, epoch, job)?;
                }
                if !(0..key.width).all(|i| empty(&state, key.master + i))
                    || linked(&state, key.master)?
                {
                    return Err("AFX2DAW release readback differs; lease remains reserved".into());
                }
                let mut channels = core.afx2daw_channels.lock();
                let origin = channels.origins.remove(&key.lease_id).unwrap_or(key);
                if channels.released.len() == 128 {
                    channels.released.remove(0);
                }
                channels.released.push(origin);
                channels.leases.remove(&key.lease_id);
                if matches!(job.operation, ChannelOperation::ReleaseRetired { .. }) {
                    for strip in key.master..key.master + key.width {
                        channels.reserved.remove(&strip);
                        channels.excluded.insert(strip);
                    }
                }
                Ok(ChannelReply::Status(channels.status()))
            })();
            if let Err(ref e) = result {
                core.afx2daw_channels.lock().fault(key, e);
            }
            result
        }
        ChannelOperation::Abandon { key } => {
            let mut c = core.afx2daw_channels.lock();
            c.lease(*key)?;
            c.leases.remove(&key.lease_id);
            c.origins.remove(&key.lease_id);
            for strip in key.master..key.master + key.width {
                c.reserved.remove(&strip);
                c.excluded.insert(strip);
            }
            c.error = Some(
                "channel abandoned without hardware changes; excluded until a new preparation"
                    .into(),
            );
            Ok(ChannelReply::Status(c.status()))
        }
        ChannelOperation::Stop => {
            let mut channels = core.afx2daw_channels.lock();
            channels.current(epoch)?;
            if !channels.leases.is_empty() {
                return Err(refuse(
                    "AFX2DAW channels are still leased; release them before stopping",
                ));
            }
            channels.prepared = false;
            channels.reserved.clear();
            channels.excluded.clear();
            channels.error = None;
            Ok(ChannelReply::Status(channels.status()))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
