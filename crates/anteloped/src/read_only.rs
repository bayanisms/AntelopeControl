//! One GET-only HID owner per connection. Startup/reconnect and explicit
//! epoch-checked refreshes use the same bounded verified batch. Snapshot polls
//! and timers never enqueue GETs; IPC cannot choose reports or addresses.

use crate::{
    hydration::{hydrate_read_domains, LinkGroup, ReadTarget},
    DaemonCore,
};
use ac_device::{DeviceInfo, HidError, QualificationIo};
use ac_ipc::{HydrationPhase, HydrationProgress, ReadHydration};
use ac_proto::Protocol;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

pub const STARTUP_BASE_GETS: u8 = 33;
pub const STARTUP_MAX_GETS: u8 = STARTUP_BASE_GETS + 2;
pub const GET_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const RECONNECT_INTERVAL: Duration = Duration::from_millis(500);
const PRESENCE_INTERVAL: Duration = Duration::from_millis(500);
const MAX_FAILED_GENERATIONS: u8 = 3;

/// macOS HID reads can keep returning an empty timeout after removal. Check
/// enumeration independently of incoming frames, including a changed path for
/// the same serial. Never open a second reader or use a GET as a liveness probe.
fn verify_connection_present(devices: &[DeviceInfo], opened: &DeviceInfo) -> Result<(), HidError> {
    let current = ac_device::select_control_interface(
        devices,
        opened.serial.as_deref().ok_or(HidError::NotFound)?,
        opened.usage,
        opened.interface_number,
    )?;
    if current.path != opened.path {
        return Err(HidError::NotFound);
    }
    Ok(())
}

struct PresenceCheckedIo<I, F> {
    inner: I,
    probe: F,
    last_checked: Option<Instant>,
    interval: Duration,
}

impl<I, F: FnMut() -> Result<(), HidError>> PresenceCheckedIo<I, F> {
    fn new(inner: I, probe: F) -> Self {
        Self {
            inner,
            probe,
            last_checked: None,
            interval: PRESENCE_INTERVAL,
        }
    }

    fn verify_at(&mut self, now: Instant, force: bool) -> Result<(), HidError> {
        if force
            || self
                .last_checked
                .is_none_or(|last| now.duration_since(last) >= self.interval)
        {
            (self.probe)()?;
            self.last_checked = Some(now);
        }
        Ok(())
    }
}

impl<I: QualificationIo, F: FnMut() -> Result<(), HidError>> QualificationIo
    for PresenceCheckedIo<I, F>
{
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        // Check every GET boundary even when the periodic check is not due.
        self.verify_at(Instant::now(), true)?;
        self.inner.write_report(report)
    }

    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        self.verify_at(Instant::now(), false)?;
        self.inner.read_timeout(timeout)
    }
}

#[derive(Default)]
struct ReconnectGate {
    failures: u8,
    path: Option<String>,
}

impl ReconnectGate {
    fn present(&mut self, path: &str) -> bool {
        if self.path.as_deref() != Some(path) {
            self.failures = 0;
            self.path = Some(path.into());
        }
        self.failures < MAX_FAILED_GENERATIONS
    }
    fn absent(&mut self) {
        self.failures = 0;
        self.path = None;
    }
    fn failed(&mut self, elapsed: Duration) {
        if elapsed >= Duration::from_secs(30) {
            self.failures = 0;
        }
        self.failures += 1;
    }
}

/// Startup policy is separate from the general offline encoder. Bulk order
/// replaces 36 per-strip requests; verified Reel and type-3 amp-bank reads
/// are conditional on their loaded identities in the fresh observed rack.
/// Routing/link/default-reverb, mic/trim, panning-law and feature-mask GETs
/// were verified by survey. DAW mode remains excluded after device rejection.
/// At most 35 GETs x 2 seconds per batch; no retries or polling GETs.
pub fn hydrate_startup<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    stop: &AtomicBool,
) -> Result<(), String> {
    let _batch = core
        .retry_admission
        .try_admit(crate::retry_quiescence::AdmissionKind::OwnerJob)?;
    hydrate_startup_admitted(core, io, protocol, epoch, stop)
}

fn hydrate_startup_admitted<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    stop: &AtomicBool,
) -> Result<(), String> {
    let mut state = ReadHydration {
        device_epoch: epoch,
        progress: HydrationProgress {
            phase: HydrationPhase::Hydrating,
            planned_gets: STARTUP_BASE_GETS,
            max_gets: STARTUP_MAX_GETS,
            ..Default::default()
        },
        ..Default::default()
    };
    core.publish_read_hydration(state.clone())?;
    let mut targets: Vec<_> = (0..4).map(ReadTarget::Mixer).collect();
    targets.extend([
        ReadTarget::AfxOrder,
        ReadTarget::AfxAvailable,
        ReadTarget::AfxRemainingFeatured,
    ]);
    targets.extend((0..=13).map(ReadTarget::Routing));
    targets.extend([
        ReadTarget::StereoLinks(LinkGroup::Preamps),
        ReadTarget::StereoLinks(LinkGroup::Adats),
        ReadTarget::StereoLinks(LinkGroup::Spdifs),
        ReadTarget::StereoLinks(LinkGroup::Mixer),
        ReadTarget::StereoLinks(LinkGroup::Afx),
        ReadTarget::ReverbConfig,
        ReadTarget::ReverbReturns,
        ReadTarget::ReverbSends,
        ReadTarget::MicEmulations,
        ReadTarget::TrimConfigs,
        ReadTarget::PanningLaw,
        ReadTarget::FeatureMask,
    ]);
    debug_assert_eq!(targets.len(), usize::from(STARTUP_BASE_GETS));
    for target in targets {
        if stop.load(Ordering::Acquire) {
            return Err("GET startup cancelled".into());
        }
        let key = target.key();
        hydrate_read_domains(io, protocol, &mut state, epoch, &[target], GET_TIMEOUT)
            .map_err(|e| e.to_string())?;
        state.progress.attempted_gets += 1;
        if !state.errors.contains_key(&key) {
            state.progress.completed_gets += 1;
        }
        core.publish_read_hydration(state.clone())?;
    }
    if state
        .afx_strips
        .values()
        .flatten()
        .any(|slot| slot.type_id == 46)
    {
        if stop.load(Ordering::Acquire) {
            return Err("GET startup cancelled".into());
        }
        state.progress.planned_gets += 1;
        core.publish_read_hydration(state.clone())?;
        let target = ReadTarget::LoadedReelConfigs;
        let key = target.key();
        hydrate_read_domains(io, protocol, &mut state, epoch, &[target], GET_TIMEOUT)
            .map_err(|e| e.to_string())?;
        state.progress.attempted_gets += 1;
        if !state.errors.contains_key(&key) {
            state.progress.completed_gets += 1;
        }
    }
    hydrate_loaded_amps(core, io, protocol, &mut state, epoch, stop)?;
    state.progress.phase = if state.errors.is_empty() {
        HydrationPhase::Ready
    } else {
        HydrationPhase::Partial
    };
    core.publish_read_hydration(state)
}

fn hydrate_loaded_amps<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &Protocol,
    state: &mut ReadHydration,
    epoch: u64,
    stop: &AtomicBool,
) -> Result<(), String> {
    use ac_device::afx_config::amp_bank::{self, AmpBankError};
    if state.device_epoch != epoch || epoch == 0 {
        return Err("stale amp-bank rack epoch".into());
    }
    state.afx_configs.retain(|key, _| !key.starts_with("3#"));
    state.errors.remove(amp_bank::HYDRATION_KEY);
    if state.afx_strips.len() != 36 || state.afx_strips.values().any(|slots| slots.len() != 4) {
        return Ok(()); // A failed/missing bulk rack grants no amp GET eligibility.
    }
    let loaded: std::collections::BTreeSet<_> = state
        .afx_strips
        .values()
        .flatten()
        .filter(|slot| slot.type_id == 3 && slot.inst <= 1)
        .map(|slot| slot.inst)
        .collect();
    let Some(requested) = loaded.first().copied() else {
        return Ok(());
    };
    if stop.load(Ordering::Acquire) {
        return Err("GET startup cancelled".into());
    }
    state.progress.planned_gets += 1;
    core.publish_read_hydration(state.clone())?;
    state.progress.attempted_gets += 1;
    match amp_bank::read(io, protocol, requested, GET_TIMEOUT) {
        Ok(reply) => {
            for instance in loaded {
                state.afx_configs.insert(
                    format!("3#{instance}"),
                    reply.records[usize::from(instance)].clone(),
                );
            }
            state.progress.completed_gets += 1;
        }
        Err(error @ (AmpBankError::Transport(_) | AmpBankError::ShortWrite(_))) => {
            *state = ReadHydration {
                device_epoch: epoch,
                ..Default::default()
            };
            return Err(error.to_string());
        }
        Err(error) => {
            state
                .errors
                .insert(amp_bank::HYDRATION_KEY.into(), error.to_string());
        }
    }
    Ok(())
}

/// Preserve cyclic reports read while draining or waiting for a GET. The
/// same owner subsequently reads the idle stream, so there is no second HID
/// handle competing for replies.
struct OwnerIo<I> {
    inner: I,
    core: Arc<DaemonCore>,
    protocol: Protocol,
    epoch: u64,
    allow_control: bool,
    mutation_context: Option<crate::session_activity::MutationContext>,
    // Per owner job: a job that failed before any SET and without a HID
    // error left the device and stream untouched, so it must not reconnect.
    set_attempted: bool,
    io_failed: bool,
}

impl<I> OwnerIo<I> {
    fn begin_job(&mut self) {
        self.set_attempted = false;
        self.io_failed = false;
    }
    fn job_touched_device(&self) -> bool {
        self.set_attempted || self.io_failed
    }
}

impl<I: QualificationIo> QualificationIo for OwnerIo<I> {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        if !self.allow_control {
            ac_device::validate_hydration_get_report(report)?;
        }
        let is_set = report.first() == Some(&ac_proto::CMD_SET);
        if is_set {
            self.set_attempted = true;
            self.mutation_context
                .as_ref()
                .ok_or(HidError::WriteDisabled(
                    "SET requires an active session mutation scope",
                ))?
                .before_set(self.epoch)
                .map_err(|_| HidError::WriteDisabled("session mutation scope refused SET"))?;
        }
        if self.allow_control && crate::afx_meters::affects_meters(report) {
            self.core.invalidate_meters_before_set(self.epoch);
        }
        let result = self.inner.write_report(report);
        if result.is_err() {
            self.io_failed = true;
        }
        if is_set {
            self.mutation_context
                .as_ref()
                .expect("SET scope checked before IO")
                .after_set(
                    result
                        .as_ref()
                        .is_ok_and(|written| *written == report.len()),
                );
        }
        if self.allow_control && std::env::var_os("AC_TRACE_CONTROL").is_some() {
            tracing::info!(output_hex=hex::encode(report),written=?result.as_ref().ok(),write_error=?result.as_ref().err(),"device control output");
        }
        result
    }
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        let frame = self.inner.read_timeout(timeout).inspect_err(|_| {
            self.io_failed = true;
        })?;
        if self.allow_control && std::env::var_os("AC_TRACE_CONTROL").is_some() {
            if let Some(raw) = frame
                .as_ref()
                .filter(|r| !matches!(r.first(), Some(0x73 | 0x83)))
            {
                tracing::info!(frame_hex = hex::encode(raw), "device control input");
            }
        }
        // HWDevice.on_received_data in stock returns immediately when
        // any(report) is false. Firmware emits this idle frame after SETs;
        // it is neither an acknowledgement nor a candidate GET response.
        Ok(frame.filter(|raw| raw.iter().any(|byte| *byte != 0)))
    }
    fn forward_unsolicited(&mut self, frame: &[u8]) {
        self.core.read_only_frame(self.epoch, &self.protocol, frame);
    }
    fn drain_pending(&mut self) -> Result<(), HidError> {
        // A busy cyclic stream cannot make the pre-GET drain unbounded.
        for _ in 0..200 {
            match self.inner.read_timeout(Duration::ZERO)? {
                Some(frame) => self.forward_unsolicited(&frame),
                None => {
                    self.core.meter_queue_drained(self.epoch);
                    break;
                }
            }
        }
        Ok(())
    }
}

pub fn run_connection<I: QualificationIo>(
    core: Arc<DaemonCore>,
    io: I,
    info: &DeviceInfo,
    schema: &Path,
    stop: &AtomicBool,
) -> Result<(), String> {
    run_connection_mode(core, io, info, schema, stop, false)
}

struct ActiveSessionCleanup {
    core: Arc<DaemonCore>,
    epoch: u64,
    armed: bool,
}

impl ActiveSessionCleanup {
    fn finish(mut self, reason: String) {
        self.armed = false;
        self.core.end_read_only_session(self.epoch, reason);
    }
}

impl Drop for ActiveSessionCleanup {
    fn drop(&mut self) {
        if self.armed {
            self.core.end_read_only_session(
                self.epoch,
                "read-only owner unwound before session cleanup",
            );
        }
    }
}

fn run_connection_mode<I: QualificationIo>(
    core: Arc<DaemonCore>,
    io: I,
    info: &DeviceInfo,
    schema: &Path,
    stop: &AtomicBool,
    allow_control: bool,
) -> Result<(), String> {
    let _connection_admission = core
        .retry_admission
        .try_admit(crate::retry_quiescence::AdmissionKind::ConnectionAttempt)?;
    // This local (and later OwnerIo) must drop before the admission guard,
    // including protocol-load failures before a generation is published.
    let connection_io = io;
    let mut protocol = Protocol::load(schema).map_err(|e| e.to_string())?;
    let cyclic_protocol = Protocol::load(schema).map_err(|e| e.to_string())?;
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let epoch = if allow_control {
        core.begin_control_session(info, sender)?
    } else {
        core.begin_read_only_session(info)?
    };
    let mut owner = OwnerIo {
        inner: connection_io,
        core: Arc::clone(&core),
        protocol: cyclic_protocol,
        epoch,
        allow_control,
        mutation_context: None,
        set_attempted: false,
        io_failed: false,
    };
    // Drop after job-local mutation guards, but before IO and connection
    // admission. An owner panic must invalidate its published generation too.
    let cleanup = ActiveSessionCleanup {
        core: Arc::clone(&core),
        epoch,
        armed: true,
    };
    let result = (|| {
        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(_batch) = core.retry_admission.try_admit_read_batch()? {
                hydrate_startup_admitted(&core, &mut owner, &mut protocol, epoch, stop)?;
                finish_read_batch(&core, epoch);
                break;
            }
            // Prepared/checking is temporary; committed remains paused until
            // the caller terminates this owned process. No GET or disconnect.
            std::thread::sleep(POLL_INTERVAL);
        }
        let mut revision = 0u64;
        while !stop.load(Ordering::Acquire) {
            if allow_control {
                if let Ok(owner_job) = receiver.try_recv() {
                    let (owner_job, mut _job_admission) = owner_job.into_parts();
                    owner.mutation_context = _job_admission.mutation_context();
                    owner.begin_job();
                    let job = match owner_job {
                        crate::device_control::OwnerJobKind::Afx2daw(job) => {
                            let result = crate::afx2daw_channels::execute(
                                &core,
                                &mut owner,
                                &mut protocol,
                                epoch,
                                &job,
                                &mut revision,
                            );
                            if result.is_ok() {
                                _job_admission.confirm_mutation();
                            }
                            owner.mutation_context = None;
                            _job_admission.settle_mutation();
                            let failed = result
                                .as_ref()
                                .err()
                                .filter(|e| {
                                    !e.contains("no SET transmitted") && owner.job_touched_device()
                                })
                                .cloned();
                            let _ = job.reply.send(result);
                            if let Some(error) = failed {
                                return Err(error);
                            }
                            continue;
                        }
                        crate::device_control::OwnerJobKind::Control(job) => job,
                        crate::device_control::OwnerJobKind::ReadAfx(job) => {
                            let result = crate::device_control::execute_afx_read(
                                &core,
                                &mut owner,
                                &mut protocol,
                                epoch,
                                &job,
                            );
                            if result.is_ok() {
                                _job_admission.confirm_mutation();
                            }
                            owner.mutation_context = None;
                            _job_admission.settle_mutation();
                            let failed = result
                                .as_ref()
                                .err()
                                .filter(|e| {
                                    !e.contains("no parameter GET")
                                        && !e.contains("expired")
                                        && owner.job_touched_device()
                                })
                                .cloned();
                            let _ = job.reply.send(result);
                            if let Some(error) = failed {
                                return Err(error);
                            }
                            continue;
                        }
                    };
                    revision = revision.saturating_add(1);
                    let result = crate::device_control::execute(
                        &core,
                        &mut owner,
                        &mut protocol,
                        epoch,
                        &job,
                        revision,
                    );
                    if result.is_ok() {
                        _job_admission.confirm_mutation();
                    }
                    owner.mutation_context = None;
                    _job_admission.settle_mutation();
                    let failed = result
                        .as_ref()
                        .err()
                        .filter(|e| {
                            !e.contains("no SET")
                                && !e.contains("cancelled before SET")
                                && !e.contains("expired control")
                                && owner.job_touched_device()
                        })
                        .cloned();
                    let _ = job.reply.send(result);
                    if let Some(error) = failed {
                        return Err(error);
                    }
                }
            }
            refresh_pending(&core, &mut owner, &mut protocol, epoch, stop)?;
            if core.meter_queue_needs_drain(epoch) {
                owner.drain_pending().map_err(|e| e.to_string())?;
            }
            if let Some(frame) = owner
                .read_timeout(POLL_INTERVAL)
                .map_err(|e| e.to_string())?
            {
                owner.forward_unsolicited(&frame);
            }
        }
        Ok(())
    })();
    cleanup.finish(
        result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| "read-only owner stopped".into()),
    );
    result
}

fn finish_read_batch(core: &DaemonCore, epoch: u64) {
    let partial = !core.snapshot().read_hydration.errors.is_empty();
    core.read_refresh
        .lock()
        .finish(epoch, partial, Instant::now());
}

fn refresh_pending<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    stop: &AtomicBool,
) -> Result<bool, String> {
    if !core.read_refresh.lock().queued(epoch) {
        return Ok(false);
    }
    let Some(_batch) = core.retry_admission.try_admit_read_batch()? else {
        return Ok(false);
    };
    let pending = core.read_refresh.lock().take(epoch);
    if !pending {
        return Ok(false);
    }
    hydrate_startup_admitted(core, io, protocol, epoch, stop)?;
    finish_read_batch(core, epoch);
    Ok(true)
}

/// Connection failures are rate-limited. Three failing opened generations
/// latch automatic GETs off until physical absence/new HID path is observed.
/// An absent/busy interface may be checked indefinitely, but sends no GETs.
pub fn reader_loop(
    core: Arc<DaemonCore>,
    schema: &Path,
    serial: Option<&str>,
    usage: u16,
    stop: &AtomicBool,
) {
    owner_loop(core, schema, serial, usage, stop, false)
}

pub fn control_loop(
    core: Arc<DaemonCore>,
    schema: &Path,
    serial: Option<&str>,
    usage: u16,
    stop: &AtomicBool,
) {
    owner_loop(core, schema, serial, usage, stop, true)
}

struct WriteIo(ac_device::HidTransport);
impl QualificationIo for WriteIo {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        self.0.write(report)
    }
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        self.0.read_timeout(timeout)
    }
}

fn owner_loop(
    core: Arc<DaemonCore>,
    schema: &Path,
    requested_serial: Option<&str>,
    usage: u16,
    stop: &AtomicBool,
    allow_control: bool,
) {
    // With no requested serial the attached unit is detected on every pass,
    // so the daemon starts with nothing plugged in and follows a unit that
    // is attached, removed or swapped later.
    if let Err(error) =
        ac_device::validate_hydration_identity(requested_serial.unwrap_or("auto"), usage)
    {
        core.disconnect(error.to_string());
        return;
    }
    let mut gate = ReconnectGate::default();
    while !stop.load(Ordering::Acquire) {
        let selected = ac_device::enumerate_discrete4().and_then(|devices| {
            let serial = match requested_serial {
                Some(serial) => serial.to_string(),
                None => ac_device::detect_control_serial(
                    &devices,
                    usage,
                    ac_device::DISCRETE4_INTERFACE,
                )?,
            };
            ac_device::select_control_interface(
                &devices,
                &serial,
                usage,
                ac_device::DISCRETE4_INTERFACE,
            )
            .map(|info| (info, serial))
        });
        match selected {
            Err(HidError::NotFound) => {
                gate.absent();
                core.note_device_absent();
            }
            Err(error) => {
                core.disconnect(format!("read-only enumeration failed: {error}"));
            }
            Ok((info, serial)) => {
                let serial = serial.as_str();
                if gate.present(&info.path) {
                    let _connection_admission = match core
                        .retry_admission
                        .try_admit(crate::retry_quiescence::AdmissionKind::ConnectionAttempt)
                    {
                        Ok(permit) => permit,
                        Err(_) => {
                            std::thread::sleep(RECONNECT_INTERVAL);
                            continue;
                        }
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if allow_control {
                        let opened = ac_device::LiveGuard::try_acquire().and_then(|guard| {
                            let (mut transport, info) =
                                ac_device::open_discrete4_exact(guard, serial, usage)?;
                            transport.enable_writes(guard);
                            Ok((WriteIo(transport), info))
                        });
                        match opened {
                            Ok((io, opened_info)) => {
                                let io = PresenceCheckedIo::new(io, || {
                                    verify_connection_present(
                                        &ac_device::enumerate_discrete4()?,
                                        &opened_info,
                                    )
                                });
                                let began = Instant::now();
                                if let Err(error) = run_connection_mode(
                                    Arc::clone(&core),
                                    io,
                                    &opened_info,
                                    schema,
                                    stop,
                                    true,
                                ) {
                                    gate.failed(began.elapsed());
                                    core.disconnect(error);
                                }
                            }
                            Err(error) => {
                                core.disconnect(format!("device control open pending: {error}"))
                            }
                        }
                    } else {
                        match ac_device::open_discrete4_get_only(serial, usage) {
                            Ok(io) => {
                                let opened_info = io.info().clone();
                                let io = PresenceCheckedIo::new(io, || {
                                    verify_connection_present(
                                        &ac_device::enumerate_discrete4()?,
                                        &opened_info,
                                    )
                                });
                                let began = Instant::now();
                                if let Err(error) = run_connection(
                                    Arc::clone(&core),
                                    io,
                                    &opened_info,
                                    schema,
                                    stop,
                                ) {
                                    gate.failed(began.elapsed());
                                    core.disconnect(format!("{error}; read-only reconnect failures {}/{MAX_FAILED_GENERATIONS}", gate.failures));
                                }
                            }
                            Err(error) => {
                                core.disconnect(format!("read-only HID open pending: {error}"))
                            }
                        }
                    }
                }
            }
        }
        std::thread::sleep(RECONNECT_INTERVAL);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) fn close_batch_fixture() -> impl ac_device::QualificationIo {
        ScriptedIo::new()
    }
    use super::*;
    use ac_ipc::{ControlIntent, RpcMethod, RpcRequest, MAX_MESSAGE_BYTES};
    use ac_proto::{decode_packet, Packet};
    use std::collections::{BTreeMap, VecDeque};
    use std::path::PathBuf;

    pub(crate) fn scoped_owner<I: QualificationIo>(
        core: Arc<DaemonCore>,
        io: I,
        epoch: u64,
        context: crate::session_activity::MutationContext,
    ) -> impl QualificationIo {
        OwnerIo {
            protocol: Protocol::load(&core.report_format_path).unwrap(),
            inner: io,
            core,
            epoch,
            allow_control: true,
            mutation_context: Some(context),
            set_attempted: false,
            io_failed: false,
        }
    }

    fn schema() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../devices/discrete4/report_format.json")
    }
    fn info() -> DeviceInfo {
        DeviceInfo {
            path: "scripted://verified-unit".into(),
            vid: 0x23e5,
            pid: 0xa270,
            manufacturer: None,
            product: Some("Discrete4".into()),
            serial: Some("0000000000000".into()),
            usage_page: 0xffa0,
            usage: 1,
            interface_number: 3,
        }
    }
    struct ScriptedIo {
        bodies: BTreeMap<(u8, u8), Vec<u8>>,
        input: VecDeque<Vec<u8>>,
        writes: Vec<(u8, u8)>,
        cyclic: bool,
        raw_writes: Vec<Vec<u8>>,
        amp_frames: Vec<Vec<u8>>,
    }
    impl ScriptedIo {
        fn new() -> Self {
            let mut bodies: BTreeMap<_, _> = (0..4).map(|i| ((4, i), vec![i; 66])).collect();
            bodies.insert((9, 0), vec![0; 288]);
            bodies.insert((12, 0), (0..90).flat_map(|i| [i, 16]).collect());
            bodies.insert((21, 0), (0..91).flat_map(|i| [i, 255]).collect());
            bodies.insert((7, 46), (0..16).flat_map(|i| [i; 11]).collect());
            for bank in 0..=13 {
                let mut body = vec![bank];
                body.extend(vec![0; 128]);
                bodies.insert((3, bank), body);
            }
            // Replay actual verified link/reverb response bodies, including
            // the uninterpreted trailing reverb-config bytes.
            let capture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
                "../../devices/discrete4/captures/extended-get-verification-20261021T044347Z",
            );
            for (index, name, address, ext2) in [
                (9, "get_preamps_links", 0, 11),
                (10, "get_adats_links", 1, 11),
                (11, "get_spdifs_links", 2, 11),
                (12, "get_mixer_links", 3, 11),
                (13, "get_afx_links", 4, 11),
                (14, "get_reverb_config", 0, 10),
                (15, "get_reverb_returns", 0, 23),
                (16, "get_reverb_sends", 0, 24),
            ] {
                let frame = std::fs::read(
                    capture.join(format!("{index:02}-{name}-{address}-response.bin")),
                )
                .unwrap();
                bodies.insert((ext2, address), frame[16..].to_vec());
            }
            // Exact mic/trim replies from the bounded hardware survey.
            let capture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
                "../../devices/discrete4/captures/mic-trim-get-verification-20261021T133943Z",
            );
            for (index, name, ext2) in [(0, "get_mic_emulations", 22), (1, "get_trim_configs", 14)]
            {
                let frame =
                    std::fs::read(capture.join(format!("{index:02}-{name}-0-response.bin")))
                        .unwrap();
                bodies.insert((ext2, 0), frame[16..].to_vec());
            }
            // Only successful exact replies from the device-config survey.
            // DAW's flagged rejection is never a startup target or a fixture body.
            let capture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
                "../../devices/discrete4/captures/device-config-get-verification-20261021T144513Z",
            );
            for (name, ext2, ext3) in [
                ("00-get_panning_law-0-response.bin", 18, 0),
                (
                    "remaining-feature-mask/00-get_feature_mask-1-response.bin",
                    17,
                    1,
                ),
            ] {
                let frame = std::fs::read(capture.join(name)).unwrap();
                bodies.insert((ext2, ext3), frame[16..].to_vec());
            }
            Self {
                bodies,
                input: VecDeque::new(),
                writes: vec![],
                cyclic: true,
                raw_writes: vec![],
                amp_frames: vec![],
            }
        }
        fn rack(&mut self, slots: &[(usize, u8, u8)]) {
            let body = self.bodies.get_mut(&(9, 0)).unwrap();
            for &(index, kind, instance) in slots {
                body[index * 2] = kind;
                body[index * 2 + 1] = instance;
            }
        }
    }
    impl QualificationIo for ScriptedIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            assert!(self.input.is_empty(), "one request at a time");
            ac_device::validate_hydration_get_report(report)?;
            self.raw_writes.push(report.to_vec());
            if u32::from_le_bytes(report[4..8].try_into().unwrap()) == 17 {
                self.writes.push((7, 3));
                self.input.extend(self.amp_frames.clone());
                return Ok(report.len());
            }
            let Packet::Get { ext2, ext3, .. } = decode_packet(report).unwrap() else {
                panic!("SET")
            };
            self.writes.push((ext2, ext3));
            if self.cyclic {
                let mut cyclic = vec![0; ac_device::MAIN_STATUS_REPORT_LEN];
                cyclic[0] = 0x73;
                self.input.push_back(cyclic);
            }
            let mut reply: Vec<_> = [0x75u32, 16, u32::from(ext2), u32::from(ext3)]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            reply.extend_from_slice(&self.bodies[&(ext2, ext3)]);
            self.input.push_back(reply);
            Ok(report.len())
        }
        fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.input.pop_front())
        }
    }
    fn start(io: ScriptedIo) -> (Arc<DaemonCore>, OwnerIo<ScriptedIo>, u64) {
        let core = Arc::new(DaemonCore::new(schema()).unwrap());
        let epoch = core.begin_read_only_session(&info()).unwrap();
        let owner = OwnerIo {
            inner: io,
            core: Arc::clone(&core),
            protocol: Protocol::load(schema()).unwrap(),
            epoch,
            allow_control: false,
            mutation_context: None,
            set_attempted: false,
            io_failed: false,
        };
        (core, owner, epoch)
    }

    fn addressed_meter_state(epoch: u64) -> ReadHydration {
        let mut state = ReadHydration {
            device_epoch: epoch,
            afx_limits: Some(ac_schema::AfxLimits {
                input_channels: 2,
                slots_per_strip: 2,
                daw_channels: 32,
            }),
            ..Default::default()
        };
        state.progress.phase = HydrationPhase::Ready;
        for channel in 0..36 {
            state.afx_addressed.insert(channel);
            state.afx_strips.insert(
                channel,
                vec![
                    ac_ipc::AfxSlotIdentity {
                        type_id: 0,
                        inst: 0
                    };
                    4
                ],
            );
        }
        state
    }

    fn meter_frame() -> Vec<u8> {
        let mut frame = vec![0; 320];
        frame[0] = 0x83;
        frame[16..].fill(60);
        frame
    }

    #[test]
    fn meter_barrier_requires_real_empty_queue_after_bounded_busy_and_idle_frames() {
        let (core, mut owner, epoch) = start(ScriptedIo::new());
        core.publish_read_hydration(addressed_meter_state(epoch))
            .unwrap();
        // Exhausting the existing drain budget, including stock zero-filled
        // idle reports, cannot authorize old queued meter bytes.
        owner.inner.input.extend((0..200).map(|i| {
            if i % 2 == 0 {
                meter_frame()
            } else {
                vec![0; 320]
            }
        }));
        owner.drain_pending().unwrap();
        assert!(core.meter_queue_needs_drain(epoch));
        owner.forward_unsolicited(&meter_frame());
        assert!(core.snapshot().afx_meters.is_none());
        owner.drain_pending().unwrap();
        assert!(!core.meter_queue_needs_drain(epoch));
        owner.forward_unsolicited(&meter_frame());
        assert!(core.snapshot().afx_meters.is_some());
        assert!(owner.inner.raw_writes.is_empty());
    }

    #[test]
    fn meter_authority_retires_before_inner_set_even_on_write_failure() {
        struct ObservedWrite {
            core: Arc<DaemonCore>,
            writes: usize,
        }
        impl QualificationIo for ObservedWrite {
            fn write_report(&mut self, _: &[u8]) -> Result<usize, HidError> {
                assert!(self.core.snapshot().afx_meters.is_none());
                self.writes += 1;
                Err(HidError::Write)
            }
            fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
                Ok(None)
            }
        }
        let (core, mut original, epoch) = start(ScriptedIo::new());
        core.publish_read_hydration(addressed_meter_state(epoch))
            .unwrap();
        original.drain_pending().unwrap();
        original.forward_unsolicited(&meter_frame());
        assert!(core.snapshot().afx_meters.is_some());
        let mutation = core.session_activity.begin(epoch).unwrap();
        let mut owner = OwnerIo {
            inner: ObservedWrite {
                core: Arc::clone(&core),
                writes: 0,
            },
            core: Arc::clone(&core),
            protocol: Protocol::load(schema()).unwrap(),
            epoch,
            allow_control: true,
            mutation_context: Some(mutation.context()),
            set_attempted: false,
            io_failed: false,
        };
        let report = owner.protocol.set_afx_bypass(0, 3, false).unwrap();
        assert!(matches!(owner.write_report(&report), Err(HidError::Write)));
        owner.drain_pending().unwrap();
        owner.forward_unsolicited(&meter_frame());
        assert_eq!(owner.inner.writes, 1);
        assert!(core.snapshot().afx_meters.is_none());
        assert!(!core.meter_queue_needs_drain(epoch));
    }
    #[test]
    fn stock_zero_idle_reports_are_ignored_without_accepting_a_get_reply() {
        let (_, mut owner, _) = start(ScriptedIo::new());
        owner.inner.input.push_back(vec![0; 320]);
        owner.inner.input.push_back(vec![0x75; 320]);
        assert_eq!(owner.read_timeout(Duration::ZERO).unwrap(), None);
        assert_eq!(
            owner.read_timeout(Duration::ZERO).unwrap(),
            Some(vec![0x75; 320])
        );
    }
    fn hydrate(core: &DaemonCore, io: &mut OwnerIo<ScriptedIo>, epoch: u64) {
        hydrate_startup(
            core,
            io,
            &mut Protocol::load(schema()).unwrap(),
            epoch,
            &AtomicBool::new(false),
        )
        .unwrap();
    }

    fn amp_frame() -> Vec<u8> {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_amp_bank_1.9.22.json"
        ))
        .unwrap();
        hex::decode(
            fixture["recorded_examples"][0]["response_hex"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn explicit_refresh_replaces_cached_state_on_the_same_owner_with_no_polling_gets() {
        let mut scripted = ScriptedIo::new();
        scripted.rack(&[(0, 3, 0), (1, 3, 1)]);
        scripted.amp_frames = vec![amp_frame()];
        let (core, mut io, epoch) = start(scripted);
        let request = |epoch| {
            rpc_request(
                &core,
                RpcMethod::RefreshReads {
                    device_epoch: epoch,
                },
            )
        };
        assert!(request(epoch).error.is_some());
        hydrate(&core, &mut io, epoch);
        finish_read_batch(&core, epoch);
        assert_eq!(io.inner.writes.len(), 34);
        assert!(request(epoch ^ 1).error.is_some());
        assert!(request(epoch).error.is_none());
        assert!(request(epoch).error.is_some());
        for _ in 0..20 {
            assert_eq!(
                rpc_snapshot(&core).read_refresh.phase,
                ac_ipc::ReadRefreshPhase::Queued
            );
        }
        assert_eq!(io.inner.writes.len(), 34);
        // A changed rack/mixer must replace old values, not merge old amps back.
        io.inner.bodies.insert((9, 0), vec![0; 288]);
        io.inner.bodies.insert((4, 0), vec![123; 66]);
        assert!(refresh_pending(
            &core,
            &mut io,
            &mut Protocol::load(schema()).unwrap(),
            epoch,
            &AtomicBool::new(false)
        )
        .unwrap());
        let snapshot = rpc_snapshot(&core);
        assert_eq!(snapshot.device_epoch, epoch);
        assert_eq!(snapshot.read_refresh.phase, ac_ipc::ReadRefreshPhase::Ready);
        assert_eq!(snapshot.read_refresh.request_id, 1);
        assert!(snapshot.read_refresh.retry_after_ms > 0);
        assert_eq!(snapshot.read_hydration.mixers[&0][0].level, 123);
        assert!(snapshot.read_hydration.afx_configs.is_empty());
        assert_eq!(snapshot.read_hydration.progress.completed_gets, 33);
        assert_eq!(io.inner.writes.len(), 67);
        assert!(snapshot.read_hydration.daw_mode.is_none());
        assert!(!snapshot.writes_enabled);
        assert!(snapshot.control_readbacks.is_empty());
        for _ in 0..20 {
            assert!(!refresh_pending(
                &core,
                &mut io,
                &mut Protocol::load(schema()).unwrap(),
                epoch,
                &AtomicBool::new(false)
            )
            .unwrap());
        }
        assert_eq!(io.inner.writes.len(), 67);
        assert!(request(epoch).error.is_some());
        core.end_read_only_session(epoch, "scripted unplug");
        assert_eq!(
            rpc_snapshot(&core).read_refresh.phase,
            ac_ipc::ReadRefreshPhase::Unavailable
        );
        assert!(request(epoch).error.is_some());
        let next = core.begin_read_only_session(&info()).unwrap();
        assert_ne!(next, epoch);
        assert!(request(epoch).error.is_some());
        assert_eq!(
            rpc_snapshot(&core).read_refresh.phase,
            ac_ipc::ReadRefreshPhase::Startup
        );
    }

    #[test]
    fn failed_refresh_never_retains_old_values_and_queued_refresh_is_cancelled_on_disconnect() {
        let (core, mut io, epoch) = start(ScriptedIo::new());
        hydrate(&core, &mut io, epoch);
        finish_read_batch(&core, epoch);
        let request = || RpcRequest {
            id: 2,
            method: RpcMethod::RefreshReads {
                device_epoch: epoch,
            },
        };
        assert!(core.handle_request(request()).error.is_none());
        // A present but truncated reply becomes a partial result; old bank0 clears.
        io.inner.bodies.insert((4, 0), vec![0; 2]);
        refresh_pending(
            &core,
            &mut io,
            &mut Protocol::load(schema()).unwrap(),
            epoch,
            &AtomicBool::new(false),
        )
        .unwrap();
        let snapshot = rpc_snapshot(&core);
        assert_eq!(
            snapshot.read_refresh.phase,
            ac_ipc::ReadRefreshPhase::Partial
        );
        assert!(!snapshot.read_hydration.mixers.contains_key(&0));
        assert!(snapshot.read_hydration.errors.contains_key("get_mixer#0"));
        assert_eq!(snapshot.read_hydration.progress.attempted_gets, 33);
        assert_eq!(snapshot.read_hydration.progress.completed_gets, 32);
        core.end_read_only_session(epoch, "scripted removal");
        assert!(!core.read_refresh.lock().take(epoch));
        assert!(core.handle_request(request()).error.is_some());
    }

    fn rpc_snapshot(core: &Arc<DaemonCore>) -> ac_ipc::DaemonSnapshot {
        let response = rpc_request(core, RpcMethod::GetSnapshot);
        let Some(ac_ipc::RpcResult::Snapshot(snapshot)) = response.result else {
            panic!("snapshot RPC failed");
        };
        snapshot
    }

    fn rpc_request(core: &Arc<DaemonCore>, method: RpcMethod) -> ac_ipc::RpcResponse {
        use std::io::{BufRead, BufReader, Write};
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let worker_core = Arc::clone(core);
        let worker =
            std::thread::spawn(move || crate::serve_connection(&worker_core, server).unwrap());
        serde_json::to_writer(&mut client, &RpcRequest { id: 1, method }).unwrap();
        client.write_all(b"\n").unwrap();
        let mut text = String::new();
        BufReader::new(client).read_line(&mut text).unwrap();
        worker.join().unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn amp_bank_startup_is_loaded_only_deduplicated_bounded_and_visible_through_rpc() {
        let mut scripted = ScriptedIo::new();
        scripted.rack(&[
            (0, 3, 0),
            (1, 3, 1),
            (2, 3, 1),
            (3, 3, 2),
            // Strip 1 starts 16 bytes in: the bulk reply gives each input
            // strip two 8-byte records and uses only the first.
            (8, 46, 0),
            (9, 4, 0),
            (10, 63, 0),
        ]);
        scripted.amp_frames = vec![amp_frame()];
        let (core, mut io, epoch) = start(scripted);
        hydrate(&core, &mut io, epoch);
        let snapshot = rpc_snapshot(&core);
        assert_eq!(io.inner.writes.len(), 35);
        assert_eq!(snapshot.read_hydration.progress.planned_gets, 35);
        assert_eq!(snapshot.read_hydration.progress.completed_gets, 35);
        assert_eq!(snapshot.read_hydration.progress.max_gets, 35);
        assert_eq!(io.inner.writes.iter().filter(|k| **k == (7, 3)).count(), 1);
        assert_eq!(io.inner.raw_writes.last().unwrap()[16], 0);
        assert_eq!(snapshot.read_hydration.afx_configs.len(), 3);
        assert_eq!(snapshot.read_hydration.afx_configs["3#0"]["gain"], 70);
        assert_eq!(snapshot.read_hydration.afx_configs["3#1"]["gain"], 33);
        assert!(!snapshot.read_hydration.afx_configs.contains_key("3#2"));
        assert!(!snapshot.writes_enabled && snapshot.control_readbacks.is_empty());
        assert!(snapshot.write_capabilities.iter().all(|c| !c.ready));
        assert!(!io.inner.writes.iter().any(|(ext2, _)| *ext2 == 19));
        for _ in 0..5 {
            assert_eq!(rpc_snapshot(&core).read_hydration, snapshot.read_hydration);
        }
        assert_eq!(
            io.inner.writes.len(),
            35,
            "RPC polling must not enqueue GETs"
        );
        println!(
            "AC_AMP_BANK_STARTUP_RPC_JSON:{}",
            serde_json::to_string(&snapshot).unwrap()
        );
    }

    #[test]
    fn amp_bank_single_loaded_id_one_selects_only_its_position_and_unsupported_ids_send_no_get() {
        let mut scripted = ScriptedIo::new();
        scripted.rack(&[(0, 3, 1), (3, 3, 1)]);
        scripted.amp_frames = vec![amp_frame()];
        let (core, mut io, epoch) = start(scripted);
        hydrate(&core, &mut io, epoch);
        assert_eq!(io.inner.writes.len(), 34);
        assert_eq!(io.inner.raw_writes.last().unwrap()[16], 1);
        let snapshot = rpc_snapshot(&core);
        assert_eq!(
            snapshot
                .read_hydration
                .afx_configs
                .keys()
                .collect::<Vec<_>>(),
            vec!["3#1"]
        );
        assert_eq!(snapshot.read_hydration.afx_configs["3#1"]["model"], 6);
        let mut unsupported = ScriptedIo::new();
        unsupported.rack(&[(0, 3, 2), (1, 4, 0), (2, 63, 0)]);
        let (core, mut io, epoch) = start(unsupported);
        hydrate(&core, &mut io, epoch);
        assert_eq!(io.inner.writes.len(), 33);
        assert!(core.snapshot().read_hydration.afx_configs.is_empty());
    }

    #[test]
    fn amp_bank_reconnect_clears_old_state_rehydrates_loaded_ids_and_rejects_old_epoch() {
        let mut scripted = ScriptedIo::new();
        scripted.rack(&[(0, 3, 0), (1, 3, 1)]);
        scripted.amp_frames = vec![amp_frame()];
        let (core, mut io, epoch) = start(scripted);
        hydrate(&core, &mut io, epoch);
        let before = rpc_snapshot(&core);
        core.end_read_only_session(epoch, "simulated USB removal");
        let removed = rpc_snapshot(&core);
        assert!(!removed.connected && removed.read_hydration.afx_configs.is_empty());
        let new_epoch = core.begin_read_only_session(&info()).unwrap();
        assert_ne!(new_epoch, epoch);
        assert!(core
            .publish_read_hydration(before.read_hydration.as_ref().clone())
            .is_err());
        assert!(rpc_snapshot(&core).read_hydration.afx_configs.is_empty());
        let mut scripted = ScriptedIo::new();
        scripted.rack(&[(1, 3, 1)]);
        scripted.amp_frames = vec![amp_frame()];
        let mut io = OwnerIo {
            inner: scripted,
            core: Arc::clone(&core),
            protocol: Protocol::load(schema()).unwrap(),
            epoch: new_epoch,
            allow_control: false,
            mutation_context: None,
            set_attempted: false,
            io_failed: false,
        };
        hydrate(&core, &mut io, new_epoch);
        let after = rpc_snapshot(&core);
        assert_eq!(
            after.read_hydration.afx_configs.keys().collect::<Vec<_>>(),
            vec!["3#1"]
        );
        assert_eq!(after.read_hydration.afx_configs["3#1"]["gain"], 33);
        assert_eq!(after.read_hydration.device_epoch, new_epoch);
        assert!(!after.writes_enabled && after.control_readbacks.is_empty());
        println!(
            "AC_AMP_BANK_RECONNECT_RPC_JSON:{}",
            serde_json::to_string(&after).unwrap()
        );
    }

    #[test]
    fn amp_bank_duplicate_reply_drops_amp_state_preserves_other_domains_without_retry() {
        let mut scripted = ScriptedIo::new();
        scripted.rack(&[(0, 3, 0), (1, 3, 1)]);
        scripted.amp_frames = vec![amp_frame(), amp_frame()];
        let (core, mut io, epoch) = start(scripted);
        hydrate(&core, &mut io, epoch);
        let snapshot = rpc_snapshot(&core);
        assert_eq!(
            snapshot.read_hydration.progress.phase,
            HydrationPhase::Partial
        );
        assert_eq!(snapshot.read_hydration.progress.attempted_gets, 34);
        assert_eq!(snapshot.read_hydration.progress.completed_gets, 33);
        assert_eq!(io.inner.writes.len(), 34);
        assert!(snapshot.read_hydration.afx_configs.is_empty());
        assert_eq!(snapshot.read_hydration.mixers.len(), 4);
        assert_eq!(snapshot.read_hydration.routing_banks.len(), 14);
        assert!(
            snapshot.read_hydration.errors[ac_device::afx_config::amp_bank::HYDRATION_KEY]
                .contains("duplicate")
        );
        assert!(!snapshot.writes_enabled && snapshot.control_readbacks.is_empty());
    }

    #[test]
    fn startup_empty_rack_is_thirty_three_gets_preserves_cyclic_and_never_grants_writes() {
        let (core, mut io, epoch) = start(ScriptedIo::new());
        hydrate(&core, &mut io, epoch);
        let snap = core.snapshot();
        let mut expected = vec![(4, 0), (4, 1), (4, 2), (4, 3), (9, 0), (12, 0), (21, 0)];
        expected.extend((0..=13).map(|bank| (3, bank)));
        expected.extend([
            (11, 0),
            (11, 1),
            (11, 2),
            (11, 3),
            (11, 4),
            (10, 0),
            (23, 0),
            (24, 0),
            (22, 0),
            (14, 0),
            (18, 0),
            (17, 1),
        ]);
        assert_eq!(io.inner.writes, expected);
        assert_eq!(snap.read_hydration.progress.phase, HydrationPhase::Ready);
        assert_eq!(snap.read_hydration.progress.completed_gets, 33);
        assert_eq!(
            snap.read_hydration.mic_emulations.as_ref().unwrap().len(),
            4
        );
        let trim = &snap.read_hydration.trim_configs.as_ref().unwrap()[0];
        assert_eq!(trim.trim_id, 1); // request ext3=0 is separate from returned LINE_OUT ID
        assert_eq!(trim.levels.len(), 4);
        assert_eq!(snap.read_hydration.progress.attempted_gets, 33);
        assert_eq!(snap.read_hydration.panning_law, Some(3));
        assert!(snap.read_hydration.daw_mode.is_none());
        assert_eq!(
            snap.read_hydration.feature_mask.as_ref().unwrap().len(),
            200
        );
        assert!(!io.inner.writes.iter().any(|(ext2, _)| *ext2 == 19));
        assert_eq!(snap.read_hydration.progress.max_gets, 35);
        assert_eq!(snap.read_hydration.mixers.len(), 4);
        assert!(snap.read_hydration.mixers.values().all(|m| m.len() == 33));
        assert_eq!(snap.read_hydration.afx_strips.len(), 36);
        assert_eq!(snap.read_hydration.routing_banks.len(), 14);
        assert!(snap
            .read_hydration
            .routing_banks
            .values()
            .all(|entries| entries.len() == 64));
        assert!(snap.hydrated_domains.contains(&"channel_sources".into()));
        for domain in [
            "routing",
            "links",
            "reverb",
            "mic_emulations",
            "trim_configs",
            "panning_law_read",
            "feature_mask_read",
        ] {
            assert!(snap.hydrated_domains.contains(&domain.into()));
        }
        assert_eq!(snap.read_hydration.stereo_links.len(), 5);
        assert_eq!(
            snap.read_hydration.reverb_config.as_ref().unwrap()["mixer_id"],
            0
        );
        assert_eq!(
            snap.read_hydration.reverb_returns.as_ref().unwrap().len(),
            4
        );
        assert_eq!(snap.read_hydration.reverb_sends.as_ref().unwrap().len(), 33);
        assert_eq!(
            snap.read_hydration.afx_remaining_featured.as_ref().unwrap()[0].count,
            -1
        );
        assert!(!snap.hydrated_domains.contains(&"daw_mode_read".into()));
        assert_eq!(snap.decoded_frames, 33);
        assert_eq!(snap.transport_mode, "read_only");
        assert_eq!(snap.hydration_state, "read_only_hydrated");
        assert!(!snap.writes_enabled);
        assert!(snap.write_capabilities.iter().all(|cap| !cap.ready));
        assert!(snap.control_readbacks.is_empty());
        assert!(serde_json::to_vec(&snap).unwrap().len() < MAX_MESSAGE_BYTES);
        for intent in [
            ControlIntent::SetPanningLaw { panning: 1 },
            ControlIntent::SetMixer {
                mixer: 0,
                channel: 0,
                level: 9,
                pan: 32,
                muted: false,
                soloed: false,
            },
            ControlIntent::SetMixer {
                mixer: 3,
                channel: 32,
                level: 9,
                pan: 32,
                muted: false,
                soloed: false,
            },
            ControlIntent::SetRouting {
                bank_idx: 13,
                assignments: vec![(0, 0); 32],
            },
            ControlIntent::SetAfxConf {
                plugin: "reel_to_reel".into(),
                inst_id: 0,
                values: BTreeMap::new(),
            },
        ] {
            let result = core.handle_request(RpcRequest {
                id: 1,
                method: RpcMethod::Control(intent),
            });
            assert!(result.error.unwrap().contains("writes are disabled"));
        }
        for id in 0..100 {
            core.handle_request(RpcRequest {
                id,
                method: RpcMethod::GetSnapshot,
            });
        }
        assert_eq!(
            io.inner.writes.len(),
            33,
            "snapshot polling cannot enqueue GETs"
        );
    }

    #[test]
    fn loaded_reel_instances_share_one_get_and_other_effects_never_expand_batch() {
        let mut scripted = ScriptedIo::new();
        // Index 27 is strip 3's last slot (strip n starts 16 bytes apart);
        // strips past the four inputs are blank until read individually.
        scripted.rack(&[(0, 46, 2), (1, 46, 2), (27, 46, 15), (2, 45, 0)]);
        let (core, mut io, epoch) = start(scripted);
        hydrate(&core, &mut io, epoch);
        let snap = core.snapshot();
        assert_eq!(io.inner.writes.len(), 34);
        assert_eq!(io.inner.writes[33], (7, 46));
        assert_eq!(snap.read_hydration.progress.planned_gets, 34);
        assert_eq!(snap.read_hydration.afx_configs.len(), 2);
        assert_eq!(snap.read_hydration.afx_configs["46#15"]["input"], 15);
        assert!(!snap.read_hydration.afx_configs.contains_key("45#0"));
    }

    #[test]
    fn malformed_bulk_order_and_out_of_range_loaded_instance_are_partial_not_fabricated() {
        for invalid_order in [true, false] {
            let mut scripted = ScriptedIo::new();
            if invalid_order {
                scripted.bodies.insert((9, 0), vec![0; 287]);
            } else {
                scripted.rack(&[(0, 46, 16)]);
            }
            let (core, mut io, epoch) = start(scripted);
            hydrate(&core, &mut io, epoch);
            let snap = core.snapshot();
            assert_eq!(snap.read_hydration.progress.phase, HydrationPhase::Partial);
            assert_eq!(snap.read_hydration.mixers.len(), 4);
            assert!(snap.read_hydration.afx_configs.is_empty());
            if invalid_order {
                assert!(snap.read_hydration.afx_strips.is_empty());
                assert_eq!(io.inner.writes.len(), 33);
            } else {
                assert_eq!(snap.read_hydration.afx_strips.len(), 36);
                assert_eq!(io.inner.writes.len(), 34);
            }
        }
    }

    #[test]
    fn malformed_expanded_targets_remain_partial_without_retry_or_write_authority() {
        let mut scripted = ScriptedIo::new();
        scripted.bodies.get_mut(&(3, 3)).unwrap()[0] = 2; // wrong payload bank
        scripted.bodies.get_mut(&(11, 1)).unwrap()[0] = 2; // invalid link flag
        scripted.bodies.get_mut(&(10, 0)).unwrap()[0] = 1; // unverified config scope
        scripted.bodies.insert((23, 0), vec![0; 3]); // truncated returns
        let (core, mut io, epoch) = start(scripted);
        hydrate(&core, &mut io, epoch);
        let snap = core.snapshot();
        let reads = &snap.read_hydration;
        assert_eq!(io.inner.writes.len(), 33);
        assert_eq!(reads.progress.attempted_gets, 33);
        assert_eq!(reads.progress.completed_gets, 29);
        assert_eq!(reads.progress.phase, HydrationPhase::Partial);
        assert_eq!(reads.routing_banks.len(), 13);
        assert!(!reads.routing_banks.contains_key(&3));
        assert_eq!(reads.stereo_links.len(), 4);
        assert!(!reads.stereo_links.contains_key("adats"));
        assert!(reads.reverb_config.is_none() && reads.reverb_returns.is_none());
        assert_eq!(reads.reverb_sends.as_ref().unwrap().len(), 33);
        assert_eq!(reads.errors.len(), 4);
        for domain in ["routing", "links", "reverb"] {
            assert!(!snap.hydrated_domains.contains(&domain.into()));
        }
        assert!(snap.hydrated_domains.contains(&"channel_sources".into()));
        assert!(!snap.writes_enabled && snap.control_readbacks.is_empty());
        assert!(snap.write_capabilities.iter().all(|cap| !cap.ready));
    }

    #[test]
    fn malformed_device_config_reads_stay_unavailable_without_retry_or_daw_requests() {
        for (address, body, key) in [
            ((18, 0), vec![], "get_panning_law"),
            ((17, 1), vec![0; 199], "get_feature_mask"),
        ] {
            let mut scripted = ScriptedIo::new();
            scripted.bodies.insert(address, body);
            let (core, mut io, epoch) = start(scripted);
            hydrate(&core, &mut io, epoch);
            let snap = core.snapshot();
            assert_eq!(snap.read_hydration.progress.phase, HydrationPhase::Partial);
            assert_eq!(snap.read_hydration.progress.attempted_gets, 33);
            assert_eq!(snap.read_hydration.progress.completed_gets, 32);
            assert_eq!(snap.read_hydration.errors.len(), 1);
            assert!(snap.read_hydration.errors.contains_key(key));
            assert_eq!(
                snap.read_hydration.panning_law.is_none(),
                address == (18, 0)
            );
            assert_eq!(
                snap.read_hydration.feature_mask.is_none(),
                address == (17, 1)
            );
            assert!(snap.read_hydration.daw_mode.is_none());
            assert_eq!(io.inner.writes.len(), 33);
            assert_eq!(io.inner.writes.iter().filter(|a| **a == address).count(), 1);
            assert!(!io.inner.writes.iter().any(|(ext2, _)| *ext2 == 19));
            assert!(!snap.writes_enabled && snap.control_readbacks.is_empty());
            assert!(snap.write_capabilities.iter().all(|cap| !cap.ready));
        }
    }

    #[test]
    fn malformed_domain_stays_unavailable_without_retry_and_reconnect_rejects_old_epoch() {
        let mut scripted = ScriptedIo::new();
        scripted.bodies.insert((4, 2), vec![0; 65]);
        let (core, mut io, epoch) = start(scripted);
        hydrate(&core, &mut io, epoch);
        let old = core.snapshot();
        assert_eq!(old.read_hydration.progress.phase, HydrationPhase::Partial);
        assert_eq!(old.read_hydration.progress.completed_gets, 32);
        assert_eq!(io.inner.writes.len(), 33);
        assert!(!old.read_hydration.mixers.contains_key(&2));
        assert_eq!(old.read_hydration.afx_strips.len(), 36);
        assert!(core.begin_read_only_session(&info()).is_err());
        core.end_read_only_session(epoch, "scripted unplug");
        assert!(core.snapshot().read_hydration.mixers.is_empty());
        assert!(core.snapshot().decoded_0x73.is_none());
        assert!(core.snapshot().read_hydration.mic_emulations.is_none());
        assert!(core.snapshot().read_hydration.trim_configs.is_none());
        assert!(core.snapshot().read_hydration.panning_law.is_none());
        assert!(core.snapshot().read_hydration.feature_mask.is_none());
        let next = core.begin_read_only_session(&info()).unwrap();
        assert_ne!(next, epoch);
        assert!(core.publish_read_hydration(*old.read_hydration).is_err());
        core.end_read_only_session(epoch, "late old disconnect");
        let mut cyclic = vec![0; ac_device::MAIN_STATUS_REPORT_LEN];
        cyclic[0] = 0x73;
        core.read_only_frame(epoch, &io.protocol, &cyclic);
        assert_eq!(core.snapshot().decoded_frames, 0);
        assert_eq!(core.snapshot().device_epoch, next);
        let mut new_io = OwnerIo {
            inner: ScriptedIo::new(),
            core: Arc::clone(&core),
            protocol: Protocol::load(schema()).unwrap(),
            epoch: next,
            allow_control: false,
            mutation_context: None,
            set_attempted: false,
            io_failed: false,
        };
        new_io.inner.bodies.get_mut(&(22, 0)).unwrap()[1] = 201;
        new_io.inner.bodies.get_mut(&(14, 0)).unwrap()[2] = 6;
        new_io.inner.bodies.get_mut(&(14, 0)).unwrap()[3] = 25;
        new_io.inner.bodies.get_mut(&(10, 0)).unwrap()[3] = 9;
        new_io.inner.bodies.get_mut(&(11, 0)).unwrap()[0] = 0;
        new_io.inner.bodies.get_mut(&(3, 0)).unwrap()[2] = 2;
        new_io.inner.bodies.get_mut(&(18, 0)).unwrap()[0] = 255;
        new_io.inner.bodies.get_mut(&(17, 1)).unwrap()[0] = 254;
        hydrate(&core, &mut new_io, next);
        assert_eq!(
            core.snapshot()
                .read_hydration
                .reverb_config
                .as_ref()
                .unwrap()["predelay"],
            9
        );
        assert!(!core.snapshot().read_hydration.stereo_links["preamps"][0]);
        assert_eq!(
            core.snapshot().read_hydration.routing_banks[&0][0].in_chann,
            2
        );
        assert_eq!(new_io.inner.writes.len(), 33);
        let snapshot = core.snapshot();
        assert_eq!(snapshot.read_hydration.panning_law, Some(255));
        assert_eq!(
            snapshot.read_hydration.feature_mask.as_ref().unwrap()[0],
            254
        );
        assert!(snapshot.read_hydration.daw_mode.is_none());
        assert!(!new_io.inner.writes.iter().any(|(ext2, _)| *ext2 == 19));
        assert_eq!(
            snapshot.read_hydration.mic_emulations.as_ref().unwrap()[0].emu_model,
            201
        );
        assert_eq!(
            snapshot.read_hydration.trim_configs.as_ref().unwrap()[0].levels[0].whole,
            6
        );
        assert_eq!(
            snapshot.read_hydration.trim_configs.as_ref().unwrap()[0].levels[0].fract,
            25
        );
        assert_eq!(
            core.snapshot().read_hydration.progress.phase,
            HydrationPhase::Ready
        );
    }

    #[test]
    fn cancellation_sends_nothing_and_transport_failure_clears_generation() {
        let (core, mut io, epoch) = start(ScriptedIo::new());
        assert!(hydrate_startup(
            &core,
            &mut io,
            &mut Protocol::load(schema()).unwrap(),
            epoch,
            &AtomicBool::new(true)
        )
        .is_err());
        assert!(io.inner.writes.is_empty());
        core.end_read_only_session(epoch, "cancelled");
        struct Disconnected;
        impl QualificationIo for Disconnected {
            fn write_report(&mut self, _: &[u8]) -> Result<usize, HidError> {
                Err(HidError::Write)
            }
            fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
                Ok(None)
            }
        }
        assert!(run_connection(
            Arc::clone(&core),
            Disconnected,
            &info(),
            &schema(),
            &AtomicBool::new(false)
        )
        .is_err());
        let snap = core.snapshot();
        assert!(!snap.connected);
        assert_eq!(snap.device_epoch, 0);
        assert!(snap.read_hydration.mixers.is_empty());
    }

    #[test]
    fn reconnect_failure_budget_resets_only_after_absence_new_path_or_healthy_session() {
        let mut gate = ReconnectGate::default();
        for _ in 0..3 {
            assert!(gate.present("a"));
            gate.failed(Duration::from_millis(10));
        }
        assert!(!gate.present("a"));
        assert!(!gate.present("a"));
        gate.absent();
        assert!(gate.present("a"));
        for _ in 0..3 {
            gate.failed(Duration::from_millis(10));
        }
        assert!(gate.present("b"));
        gate.failed(Duration::from_secs(30));
        assert_eq!(gate.failures, 1);
    }

    #[test]
    fn presence_requires_the_opened_path_and_exact_control_identity() {
        let opened = info();
        assert!(verify_connection_present(std::slice::from_ref(&opened), &opened).is_ok());
        assert!(verify_connection_present(&[], &opened).is_err());
        for field in ["path", "serial", "usage", "page", "interface", "pid"] {
            let mut other = opened.clone();
            match field {
                "path" => other.path = "scripted://replugged".into(),
                "serial" => other.serial = Some("another-unit".into()),
                "usage" => other.usage = 2,
                "page" => other.usage_page = 1,
                "interface" => other.interface_number = 0,
                "pid" => other.pid = 0,
                _ => unreachable!(),
            }
            assert!(
                verify_connection_present(&[other], &opened).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn presence_checks_are_periodic_but_every_get_forces_a_check() {
        let mut probes = 0;
        let mut io = PresenceCheckedIo::new(ScriptedIo::new(), || {
            probes += 1;
            Ok(())
        });
        let now = Instant::now();
        io.verify_at(now, false).unwrap();
        io.verify_at(now + Duration::from_millis(499), false)
            .unwrap();
        io.verify_at(now + PRESENCE_INTERVAL, false).unwrap();
        io.verify_at(now + PRESENCE_INTERVAL, true).unwrap();
        drop(io);
        assert_eq!(probes, 3);
    }

    #[test]
    fn silent_hid_removal_clears_state_and_reopening_hydrates_a_fresh_epoch() {
        let core = Arc::new(DaemonCore::new(schema()).unwrap());
        let mut hydrated = Vec::new();
        for path in ["scripted://before", "scripted://after"] {
            let mut opened = info();
            opened.path = path.into();
            let mut io = PresenceCheckedIo::new(ScriptedIo::new(), || {
                let snapshot = core.snapshot();
                if snapshot.read_hydration.progress.phase == HydrationPhase::Ready {
                    // The underlying fake HID now returns Ok(None) forever,
                    // just like the macOS handle seen in the physical test.
                    hydrated.push(snapshot);
                    Err(HidError::NotFound)
                } else {
                    Ok(())
                }
            });
            io.interval = Duration::ZERO;
            assert!(run_connection(
                Arc::clone(&core),
                io,
                &opened,
                &schema(),
                &AtomicBool::new(false)
            )
            .is_err());
            let snapshot = core.snapshot();
            assert!(!snapshot.connected);
            assert_eq!(snapshot.device_epoch, 0);
            assert!(snapshot.read_hydration.mixers.is_empty());
            assert!(snapshot.read_hydration.afx_strips.is_empty());
            assert!(snapshot.read_hydration.routing_banks.is_empty());
            assert!(snapshot.read_hydration.stereo_links.is_empty());
            assert!(snapshot.read_hydration.reverb_config.is_none());
            assert!(snapshot.read_hydration.reverb_returns.is_none());
            assert!(snapshot.read_hydration.reverb_sends.is_none());
            assert!(snapshot.read_hydration.mic_emulations.is_none());
            assert!(snapshot.read_hydration.trim_configs.is_none());
            assert!(snapshot.read_hydration.panning_law.is_none());
            assert!(snapshot.read_hydration.feature_mask.is_none());
            assert!(snapshot.read_hydration.daw_mode.is_none());
            assert!(snapshot.read_hydration.afx_available.is_none());
            assert!(snapshot.read_hydration.afx_remaining_featured.is_none());
            assert!(snapshot.decoded_0x73.is_none());
        }
        assert_eq!(hydrated.len(), 2);
        assert_ne!(hydrated[1].device_epoch, hydrated[0].device_epoch);
        for snapshot in hydrated {
            assert_eq!(snapshot.read_hydration.progress.attempted_gets, 33);
            assert_eq!(snapshot.read_hydration.panning_law, Some(3));
            assert_eq!(
                snapshot.read_hydration.feature_mask.as_ref().unwrap().len(),
                200
            );
            assert!(snapshot.read_hydration.daw_mode.is_none());
            assert_eq!(snapshot.read_hydration.mixers.len(), 4);
            assert_eq!(snapshot.read_hydration.afx_strips.len(), 36);
            assert_eq!(snapshot.read_hydration.routing_banks.len(), 14);
            assert_eq!(snapshot.read_hydration.stereo_links.len(), 5);
            assert!(snapshot.read_hydration.reverb_config.is_some());
            assert_eq!(
                snapshot
                    .read_hydration
                    .mic_emulations
                    .as_ref()
                    .unwrap()
                    .len(),
                4
            );
            assert_eq!(
                snapshot.read_hydration.trim_configs.as_ref().unwrap()[0]
                    .levels
                    .len(),
                4
            );
            assert_eq!(
                snapshot
                    .read_hydration
                    .reverb_returns
                    .as_ref()
                    .unwrap()
                    .len(),
                4
            );
            assert_eq!(
                snapshot.read_hydration.reverb_sends.as_ref().unwrap().len(),
                33
            );
            assert!(!snapshot.writes_enabled);
            assert!(snapshot.write_capabilities.iter().all(|cap| !cap.ready));
            assert_eq!(
                snapshot.decoded_frames, 33,
                "old cyclic state cannot survive reopening"
            );
        }
    }

    #[test]
    fn physical_removal_during_startup_aborts_before_the_next_get() {
        let core = Arc::new(DaemonCore::new(schema()).unwrap());
        let mut completed_before_removal = 0;
        let mut io = PresenceCheckedIo::new(ScriptedIo::new(), || {
            let snapshot = core.snapshot();
            if snapshot.read_hydration.progress.completed_gets == 1 {
                completed_before_removal = 1;
                Err(HidError::NotFound)
            } else {
                Ok(())
            }
        });
        io.interval = Duration::ZERO;
        assert!(run_connection(
            Arc::clone(&core),
            io,
            &info(),
            &schema(),
            &AtomicBool::new(false)
        )
        .is_err());
        assert_eq!(completed_before_removal, 1);
        assert!(!core.snapshot().connected);
        assert!(core.snapshot().read_hydration.mixers.is_empty());
    }
    #[test]
    fn malformed_mic_or_trim_stays_partial_and_does_not_block_other_reads_or_unlock_writes() {
        for (ext2, name) in [(22, "get_mic_emulations"), (14, "get_trim_configs")] {
            let mut scripted = ScriptedIo::new();
            scripted
                .bodies
                .insert((ext2, 0), vec![0; if ext2 == 22 { 15 } else { 9 }]);
            let (core, mut io, epoch) = start(scripted);
            hydrate(&core, &mut io, epoch);
            let snapshot = core.snapshot();
            let reads = &snapshot.read_hydration;
            assert_eq!(io.inner.writes.len(), 33);
            assert_eq!(reads.progress.attempted_gets, 33);
            assert_eq!(reads.progress.completed_gets, 32);
            assert_eq!(reads.progress.phase, HydrationPhase::Partial);
            assert_eq!(reads.errors.len(), 1);
            assert!(reads.errors.contains_key(name));
            assert_eq!(reads.mic_emulations.is_none(), ext2 == 22);
            assert_eq!(reads.trim_configs.is_none(), ext2 == 14);
            assert_eq!(reads.routing_banks.len(), 14);
            assert_eq!(reads.stereo_links.len(), 5);
            assert!(reads.reverb_sends.is_some());
            assert!(!snapshot.writes_enabled);
            assert!(snapshot.control_readbacks.is_empty());
            assert!(snapshot.write_capabilities.iter().all(|cap| !cap.ready));
        }
    }

    fn prepare_retry(core: &DaemonCore) -> ac_ipc::retry_quiescence::Token {
        let response = core.handle_request(RpcRequest {
            id: 51,
            method: RpcMethod::RetryQuiescence {
                operation: ac_ipc::retry_quiescence::Operation::Begin {
                    request_id: "1234567890abcdef1234567890abcdef".into(),
                    expected_device_epoch: 0,
                },
            },
        });
        assert!(response.error.is_none(), "{:?}", response.error);
        let Some(ac_ipc::RpcResult::RetryQuiescence(reply)) = response.result else {
            panic!("retry preparation result")
        };
        assert_eq!(reply.phase, ac_ipc::retry_quiescence::Phase::Prepared);
        reply.token.unwrap()
    }

    struct AdmissionProbeIo {
        core: Arc<DaemonCore>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        busy_at_drop: Arc<std::sync::Mutex<Option<bool>>>,
    }
    impl QualificationIo for AdmissionProbeIo {
        fn write_report(&mut self, _: &[u8]) -> Result<usize, HidError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(HidError::Write)
        }
        fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(HidError::Write)
        }
    }
    impl Drop for AdmissionProbeIo {
        fn drop(&mut self) {
            let response = self.core.handle_request(RpcRequest {
                id: 52,
                method: RpcMethod::RetryQuiescence {
                    operation: ac_ipc::retry_quiescence::Operation::Begin {
                        request_id: "fedcba0987654321fedcba0987654321".into(),
                        expected_device_epoch: 0,
                    },
                },
            });
            *self.busy_at_drop.lock().unwrap() = Some(response.error.is_some());
        }
    }

    #[test]
    fn connection_admission_outlives_io_cleanup_when_protocol_loading_fails() {
        let core = Arc::new(DaemonCore::new(schema()).unwrap());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let busy_at_drop = Arc::new(std::sync::Mutex::new(None));
        let io = AdmissionProbeIo {
            core: Arc::clone(&core),
            calls: Arc::clone(&calls),
            busy_at_drop: Arc::clone(&busy_at_drop),
        };
        let missing = schema().join("not-a-report-format");
        assert!(run_connection(
            Arc::clone(&core),
            io,
            &info(),
            &missing,
            &AtomicBool::new(false),
        )
        .is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(*busy_at_drop.lock().unwrap(), Some(true));
        assert!(!core.snapshot().connected);
        prepare_retry(&core);
    }

    #[test]
    fn prepared_and_committed_connection_reservations_stop_before_any_scripted_io() {
        for commit in [false, true] {
            let core = Arc::new(DaemonCore::new(schema()).unwrap());
            let token = prepare_retry(&core);
            if commit {
                let response = core.handle_request(RpcRequest {
                    id: 53,
                    method: RpcMethod::RetryQuiescence {
                        operation: ac_ipc::retry_quiescence::Operation::Commit { token },
                    },
                });
                assert!(response.error.is_none(), "{:?}", response.error);
            }
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let io = AdmissionProbeIo {
                core: Arc::clone(&core),
                calls: Arc::clone(&calls),
                busy_at_drop: Arc::new(std::sync::Mutex::new(None)),
            };
            assert!(run_connection_mode(
                Arc::clone(&core),
                io,
                &info(),
                &schema(),
                &AtomicBool::new(false),
                true,
            )
            .is_err());
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            assert!(!core.snapshot().connected);
            assert_eq!(core.snapshot().device_epoch, 0);
        }
    }

    #[test]
    fn aborted_reservation_allows_the_same_present_path_without_a_new_unplug() {
        let core = DaemonCore::new(schema()).unwrap();
        let token = prepare_retry(&core);
        let mut reconnect = ReconnectGate::default();
        let path = "offline-still-present-interface";
        assert!(reconnect.present(path));
        assert!(core
            .retry_admission
            .try_admit(crate::retry_quiescence::AdmissionKind::ConnectionAttempt)
            .is_err());
        assert_eq!(reconnect.failures, 0);
        let response = core.handle_request(RpcRequest {
            id: 54,
            method: RpcMethod::RetryQuiescence {
                operation: ac_ipc::retry_quiescence::Operation::Abort { token },
            },
        });
        assert!(response.error.is_none(), "{:?}", response.error);
        let Some(ac_ipc::RpcResult::RetryQuiescence(reply)) = response.result else {
            panic!("retry abort result")
        };
        assert_eq!(reply.phase, ac_ipc::retry_quiescence::Phase::Aborted);
        assert!(reconnect.present(path));
        let _admission = core
            .retry_admission
            .try_admit(crate::retry_quiescence::AdmissionKind::ConnectionAttempt)
            .unwrap();
        assert_eq!(reconnect.failures, 0);
    }
}

#[cfg(test)]
mod session_activity_tests;

#[cfg(test)]
mod close_batch_tests;

#[cfg(test)]
mod session_cleanup_tests;
