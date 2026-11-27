//! User-authorized transactions on the reconnecting sole HID owner.
//! Typed intents only; fresh read -> SET -> matching readback, within one epoch.
use crate::{
    hydration::{hydrate_read_domains, ReadTarget},
    *,
};
use ac_device::QualificationIo;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod afx_read_tests;
#[cfg(test)]
mod bulk_afx_tests;
#[cfg(test)]
mod device_settings_tests;
#[cfg(test)]
mod guitar_pool_tests;
mod mic;
mod mixer_edit;
#[cfg(test)]
mod mixer_edit_tests;
mod preamp;
#[cfg(test)]
mod preamp_tests;
mod reverb;
#[cfg(test)]
mod reverb_tests;
mod routing_edit;
#[cfg(test)]
mod routing_edit_tests;
#[cfg(test)]
mod session_activity_tests;

pub(crate) struct Job {
    pub afx2daw_owner: Option<ac_ipc::afx2daw::ChannelKey>,
    pub epoch: u64,
    pub intent: ControlIntent,
    pub deadline: Instant,
    pub cancelled: Arc<AtomicBool>,
    pub reply: mpsc::Sender<Result<ControlReceipt, String>>,
}

pub(crate) enum OwnerJobKind {
    Afx2daw(crate::afx2daw_channels::ChannelJob),
    Control(Job),
    ReadAfx(AfxReadJob),
}

/// Queue ownership carries both admissions until actual worker cleanup.
pub(crate) struct OwnerJob {
    kind: OwnerJobKind,
    guards: OwnerJobGuards,
}

pub(crate) struct OwnerJobGuards {
    mutation: Option<crate::session_activity::MutationPermit>,
    _admission: crate::retry_quiescence::AdmissionPermit,
}
impl OwnerJobGuards {
    pub(crate) fn mutation_context(&self) -> Option<crate::session_activity::MutationContext> {
        self.mutation.as_ref().map(|permit| permit.context())
    }
    pub(crate) fn confirm_mutation(&mut self) {
        if let Some(permit) = self.mutation.as_mut() {
            permit.confirm();
        }
    }
    /// Settles before the reply so a caller never observes its own finished
    /// write as pending. Retry admission stays held until worker cleanup.
    pub(crate) fn settle_mutation(&mut self) {
        self.mutation = None;
    }
}
impl OwnerJobKind {
    fn view_only(&self) -> bool {
        matches!(
            self,
            Self::Control(Job {
                intent: ControlIntent::SetMeterSource { .. },
                ..
            })
        )
    }
    fn mutation(&self) -> Option<(u64, Arc<AtomicBool>, Instant)> {
        use ac_ipc::afx2daw::ChannelOperation as Op;
        match self {
            Self::Control(job) => Some((job.epoch, Arc::clone(&job.cancelled), job.deadline)),
            Self::ReadAfx(_) => None,
            Self::Afx2daw(job) => match &job.operation {
                Op::Allocate { width: 2 }
                | Op::Release { .. }
                | Op::ReleaseRetired { .. }
                | Op::Control { .. }
                | Op::Automate { .. }
                | Op::EditNativeParameter { .. }
                | Op::RestoreSettings { .. }
                | Op::RestoreNativeSettings { .. } => {
                    Some((job.epoch, Arc::clone(&job.cancelled), job.deadline))
                }
                Op::Prepare
                | Op::Allocate { .. }
                | Op::ReadSettings { .. }
                | Op::ReadNativeSettings { .. }
                | Op::ReclaimAll { .. }
                | Op::AdoptSaved { .. }
                | Op::Abandon { .. }
                | Op::Stop => None,
            },
        }
    }
}
impl OwnerJob {
    pub(crate) fn admit(core: &DaemonCore, kind: OwnerJobKind) -> Result<Self, String> {
        let admission = core
            .retry_admission
            .try_admit(crate::retry_quiescence::AdmissionKind::OwnerJob)?;
        let view_only = kind.view_only();
        let mutation = kind
            .mutation()
            .map(|(epoch, cancelled, deadline)| {
                core.session_activity.begin(epoch).map(|permit| {
                    let permit = permit.with_cancellation(cancelled, deadline);
                    if view_only {
                        permit.view_only()
                    } else {
                        permit
                    }
                })
            })
            .transpose()?;
        Ok(Self {
            kind,
            guards: OwnerJobGuards {
                mutation,
                _admission: admission,
            },
        })
    }
    pub(crate) fn into_parts(self) -> (OwnerJobKind, OwnerJobGuards) {
        (self.kind, self.guards)
    }
}
pub(crate) struct AfxReadJob {
    pub epoch: u64,
    pub type_id: u8,
    pub instance: u8,
    pub deadline: Instant,
    pub cancelled: Arc<AtomicBool>,
    pub reply: mpsc::Sender<Result<BTreeMap<String, JsonValue>, String>>,
}

pub const COMMANDS: &[&str] = &[
    "set_power",
    "set_monitor_trim",
    "set_oscillator",
    "set_pre_gain",
    "set_pre_phantom",
    "set_pre_phase",
    "set_pre_type",
    "set_adat_gain",
    "set_spdif_gain",
    "set_mixer",
    "edit_mixer",
    "set_volume",
    "set_output_mute",
    "set_output_dim",
    "set_samp_rate",
    "set_sync_source",
    "set_brightness",
    "set_line_out_trim",
    "set_meter_source",
    "set_mic_emulation",
    "set_spdif_src",
    "set_monitor_out",
    "set_panning_law",
    "set_reverb_config",
    "set_reverb_return",
    "set_reverb_send",
    "set_routing_bank",
    "edit_routing",
    "set_stereo_link",
    "set_afx_conf",
    "set_cabinet_conf",
    "edit_afx_rack",
    "set_afx_bypass",
];

impl DaemonCore {
    pub(crate) fn route_device_control(
        &self,
        epoch: u64,
        intent: ControlIntent,
    ) -> Result<ControlReceipt, String> {
        // Validate shape/ranges before enqueueing or touching hardware.
        plan(&intent)?;
        require_awake(self, &intent)?;
        if !matches!(
            intent,
            ControlIntent::EditAfxRack { .. }
                | ControlIntent::EditMixer { .. }
                | ControlIntent::EditRouting { .. }
        ) {
            intent_values(intent.clone())?;
        }
        let mode = self.transport_mode.lock();
        let active = self.read_only_epoch.lock();
        if *mode != TransportMode::DeviceControl || epoch == 0 || epoch != *active {
            return Err("control requires the current device-control epoch".into());
        }
        if !matches!(intent, ControlIntent::SetPower { .. })
            && self.snapshot.read().read_hydration.progress.phase != ac_ipc::HydrationPhase::Ready
        {
            return Err("startup hydration is not ready".into());
        }
        let sender = self
            .control_owner
            .lock()
            .clone()
            .ok_or("device control owner is unavailable")?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let dsp_operation = matches!(
            intent,
            ControlIntent::SetCabinetConf { .. }
                | ControlIntent::SetSampleRate { .. }
                | ControlIntent::SetPower { .. }
        );
        let dsp_operation = dsp_operation
            || matches!(&intent, ControlIntent::SetStereoLink { family, .. } if family == "afx");
        let budget = if dsp_operation { 12 } else { 7 };
        let job = Job {
            afx2daw_owner: None,
            epoch,
            intent,
            deadline: Instant::now() + Duration::from_secs(budget),
            cancelled: Arc::clone(&cancelled),
            reply: tx,
        };
        self.authorize_afx2daw(&job, &self.snapshot.read().read_hydration)?;
        sender
            .try_send(OwnerJob::admit(self, OwnerJobKind::Control(job))?)
            .map_err(|_| "device control is busy; retry after readback".to_string())?;
        drop(active);
        drop(mode);
        match rx.recv_timeout(Duration::from_secs(budget + 1)) {
            Ok(result) => result,
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                Err("device transaction timed out; refresh state before retrying".into())
            }
        }
    }

    pub(crate) fn route_afx_read(
        &self,
        epoch: u64,
        type_id: u8,
        instance: u8,
    ) -> Result<BTreeMap<String, JsonValue>, String> {
        parameter_plan(type_id, instance, serde_json::json!({}))?;
        self.route_afx_read_job(epoch, type_id, instance)
    }
    pub(crate) fn route_afx_rack(&self, epoch: u64) -> Result<BTreeMap<String, JsonValue>, String> {
        self.route_afx_read_job(epoch, 0, 0)
    }
    fn route_afx_read_job(
        &self,
        epoch: u64,
        type_id: u8,
        instance: u8,
    ) -> Result<BTreeMap<String, JsonValue>, String> {
        let mode = self.transport_mode.lock();
        let active = self.read_only_epoch.lock();
        if *mode != TransportMode::DeviceControl
            || epoch == 0
            || *active != epoch
            || self.snapshot.read().read_hydration.progress.phase != ac_ipc::HydrationPhase::Ready
        {
            return Err("AFX read requires the current ready device-control epoch".into());
        }
        let sender = self
            .control_owner
            .lock()
            .clone()
            .ok_or("device owner unavailable")?;
        let (tx, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        sender
            .try_send(OwnerJob::admit(
                self,
                OwnerJobKind::ReadAfx(AfxReadJob {
                    epoch,
                    type_id,
                    instance,
                    deadline: Instant::now() + Duration::from_secs(6),
                    cancelled: Arc::clone(&cancelled),
                    reply: tx,
                }),
            )?)
            .map_err(|_| "device control is busy; retry after readback".to_string())?;
        drop(active);
        drop(mode);
        match rx.recv_timeout(Duration::from_secs(7)) {
            Ok(result) => result,
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                Err("AFX read timed out".into())
            }
        }
    }
}

fn afx_expected(plugin: &str, values: &BTreeMap<String, i64>) -> JsonValue {
    let fields = crate::afx_registry::afx_fields(plugin).unwrap_or_default();
    let mut expected = serde_json::to_value(values).expect("integer AFX values");
    for (name, kind, _, _) in fields {
        if matches!(*kind, "ubyte" | "uint8") {
            if let Some(value) = values.get(*name).filter(|v| **v < 0) {
                expected[*name] = serde_json::json!(value + 256);
            }
        }
    }
    expected
}

fn parameter_plan(type_id: u8, instance: u8, expected: JsonValue) -> Result<ReadPlan, String> {
    if ac_device::afx_config::firmware_banks::TYPES.contains(&type_id) && instance > 1 {
        return Err("this firmware bank profile is limited to confirmed IDs 0/1".into());
    }
    let pointer = format!("/afx_configs/{type_id}#{instance}");
    if type_id == 3 && instance < 4 {
        return Ok(ReadPlan::Amp {
            instance,
            pointer,
            expected,
        });
    }
    if type_id == 4 && instance < 4 {
        return Ok(ReadPlan::Cabinet {
            instance,
            pointer,
            expected,
        });
    }
    // Other indexed identities remain unverified. Accepted bulk/page
    // layouts have stock oracle coverage and are explicit user reads only.
    if !crate::afx_registry::AFX_REGISTRY
        .iter()
        .any(|e| e.1 == type_id)
    {
        return Err("this AFX family requires a dedicated parameter reader".into());
    }
    ac_device::afx_config::ConfigPage::for_instance(type_id, instance)?;
    Ok(get(
        ReadTarget::AfxConfig { type_id, instance },
        pointer,
        expected,
    ))
}

pub(crate) fn execute_afx_read<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &AfxReadJob,
) -> Result<BTreeMap<String, JsonValue>, String> {
    if job.epoch != epoch || job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline
    {
        return Err("expired AFX read".into());
    }
    let mut state = *core.snapshot().read_hydration;
    if job.type_id == 0 {
        read_rack(io, protocol, &mut state, epoch, job.deadline)?;
    } else {
        read_parameter_rack(io, protocol, &mut state, epoch, job)?;
    }
    if job.type_id == 0 {
        if job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline {
            return Err("expired AFX rack read".into());
        }
        core.publish_read_hydration(state)?;
        return Ok(BTreeMap::from([
            ("strips".into(), serde_json::json!(36)),
            ("device_epoch".into(), serde_json::json!(epoch.to_string())),
        ]));
    }
    if state.errors.contains_key("get_afx_order")
        || !state
            .afx_strips
            .values()
            .flatten()
            .any(|s| s.type_id == job.type_id && s.inst == job.instance)
    {
        core.publish_read_hydration(state)?;
        return Err("AFX instance is not loaded; no parameter GET transmitted".into());
    }
    if job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline {
        return Err("expired AFX read".into());
    }
    let mapping = parameter_plan(job.type_id, job.instance, serde_json::json!({}))?;
    fresh(io, protocol, &mut state, epoch, &mapping)?;
    let values = state
        .afx_configs
        .get(&format!("{}#{}", job.type_id, job.instance))
        .cloned()
        .ok_or("AFX configuration missing")?;
    if job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline {
        return Err("expired AFX read".into());
    }
    core.publish_read_hydration(state)?;
    Ok(values)
}

#[derive(Clone)]
enum ReadPlan {
    Rack,
    AfxLink,
    Amp {
        instance: u8,
        pointer: String,
        expected: JsonValue,
    },
    Cabinet {
        instance: u8,
        pointer: String,
        expected: JsonValue,
    },
    Cyclic {
        pointer: String,
        expected: JsonValue,
    },
    Get {
        target: ReadTarget,
        pointer: String,
        expected: JsonValue,
    },
}
fn cyclic(pointer: String, expected: impl Into<JsonValue>) -> ReadPlan {
    ReadPlan::Cyclic {
        pointer,
        expected: expected.into(),
    }
}
fn get(target: ReadTarget, pointer: String, expected: JsonValue) -> ReadPlan {
    ReadPlan::Get {
        target,
        pointer,
        expected,
    }
}

fn plan(intent: &ControlIntent) -> Result<ReadPlan, String> {
    use ControlIntent::*;
    if let EditRouting { bank_idx, changes } = intent {
        routing_edit::validate(*bank_idx, changes)?;
        return Ok(get(
            ReadTarget::Routing(*bank_idx),
            format!("/routing_banks/{bank_idx}"),
            JsonValue::Null,
        ));
    }
    if let EditMixer {
        mixer,
        channel,
        changes,
    } = intent
    {
        mixer_edit::validate(*mixer, *channel, changes)?;
        return Ok(get(
            ReadTarget::Mixer(*mixer),
            format!("/mixers/{mixer}/{channel}"),
            JsonValue::Null,
        ));
    }
    reverb::validate(intent)?;
    if let SetMixer {
        mixer,
        channel,
        level,
        pan,
        ..
    } = intent
    {
        if *mixer >= 4 || *channel > 32 {
            return Err(
                "mixer address outside four banks/master plus 32 inputs; no SET transmitted".into(),
            );
        }
        if (*level > 90 && *level != 96) || !(2..=62).contains(pan) {
            return Err(
                "stock mixer attenuation must be 0..90 dB or 96 (-inf) and pan 2..62; no SET transmitted".into(),
            );
        }
    }
    Ok(match intent {
        SetPower { enabled } => cyclic("/power_on".into(), u8::from(*enabled)),
        SetMonitorTrim { attenuation_db } if *attenuation_db <= 6 => {
            cyclic("/monitor_trim".into(), *attenuation_db)
        }
        SetOscillator {
            freq_left,
            freq_right,
            level,
            mute_left,
            mute_right,
        } if *freq_left <= 1 && *freq_right <= 1 && *level <= 3 => cyclic(
            String::new(),
            serde_json::json!({"freq_left":freq_left,"freq_right":freq_right,"level":level,"mute_left":u8::from(*mute_left),"mute_right":u8::from(*mute_right)}),
        ),
        EditAfxRack {
            strip,
            expected,
            edit,
        } => {
            crate::afx_rack_control::validate(*strip, expected, edit)?;
            ReadPlan::Rack
        }
        SetAfxBypass {
            type_id: 3,
            inst_id,
            bypassed,
        } if *inst_id < 4 => ReadPlan::Amp {
            instance: *inst_id,
            pointer: format!("/afx_configs/3#{inst_id}/enabled"),
            expected: serde_json::json!(u8::from(!bypassed)),
        },
        SetCabinetConf { inst_id, values } if *inst_id < 4 => ReadPlan::Cabinet {
            instance: *inst_id,
            pointer: format!("/afx_configs/4#{inst_id}"),
            expected: serde_json::to_value(ac_device::afx_config::cabinet::normalize(values)?)
                .map_err(|e| e.to_string())?,
        },
        SetAfxBypass {
            type_id: 46,
            inst_id,
            bypassed,
        } if *inst_id < 16 => get(
            ReadTarget::LoadedReelConfigs,
            format!("/afx_configs/46#{inst_id}/enabled"),
            serde_json::json!(u8::from(!bypassed)),
        ),
        SetAfxBypass {
            type_id,
            inst_id,
            bypassed,
        } => parameter_plan(
            *type_id,
            *inst_id,
            serde_json::json!({"enabled":u8::from(!bypassed)}),
        )?,
        SetStereoLink { family, record, .. } if family == "afx" && *record < 18 => {
            ReadPlan::AfxLink
        }
        SetStereoLink {
            family,
            record,
            linked,
        } => {
            let group = match family.as_str() {
                "preamps" if *record < 2 => crate::hydration::LinkGroup::Preamps,
                "mixer" if *record < 64 => crate::hydration::LinkGroup::Mixer,
                _ => return Err("unmapped stereo link address".into()),
            };
            get(
                ReadTarget::StereoLinks(group),
                format!("/stereo_links/{family}/{record}"),
                serde_json::json!(linked),
            )
        }
        SetAfxConf {
            plugin,
            inst_id,
            values,
        } if plugin == "guitar_amp" && *inst_id < 4 => ReadPlan::Amp {
            instance: *inst_id,
            pointer: format!("/afx_configs/3#{inst_id}"),
            expected: serde_json::json!(values),
        },
        SetAfxConf {
            plugin,
            inst_id,
            values,
        } if plugin == "eq" => {
            let band = values
                .get("strip_id")
                .copied()
                .filter(|v| (0..5).contains(v))
                .ok_or("ClearQ band must be 0..4")?;
            ac_device::afx_config::ConfigPage::for_instance(1, *inst_id)?;
            let mut expected = serde_json::to_value(values).map_err(|e| e.to_string())?;
            expected.as_object_mut().unwrap().remove("strip_id");
            get(
                ReadTarget::AfxConfig {
                    type_id: 1,
                    instance: *inst_id,
                },
                format!("/afx_configs/1#{inst_id}/biquads/{band}"),
                expected,
            )
        }
        SetAfxConf {
            plugin,
            inst_id,
            values,
        } => parameter_plan(
            afx_resolve(plugin)?.1,
            *inst_id,
            afx_expected(plugin, values),
        )?,
        SetPreGain { channel, gain_raw } => cyclic(format!("/preamp_gains/{channel}"), *gain_raw),
        SetPrePhantom { channel, enabled } => {
            cyclic(format!("/preamps/{channel}/phantom"), u8::from(*enabled))
        }
        SetPrePhase { channel, inverted } => {
            cyclic(format!("/preamps/{channel}/phase_inv"), u8::from(*inverted))
        }
        SetPreType { channel, pre_type } if *pre_type <= 2 && (*pre_type != 2 || *channel < 2) => {
            cyclic(format!("/preamps/{channel}/type"), *pre_type)
        }
        SetAdatGain { channel, gain_raw } => cyclic(format!("/adat_gains/{channel}"), *gain_raw),
        SetSpdifGain { channel, gain_raw } => cyclic(format!("/spdif_gains/{channel}"), *gain_raw),
        SetVolume { output, volume } if *output < 6 && *volume <= 96 => {
            cyclic(format!("/volumes/{output}/volume"), *volume)
        }
        SetOutputMute { output, muted } if *output < 6 => {
            cyclic(format!("/volumes/{output}/mute"), u8::from(*muted))
        }
        SetOutputDim { output, dimmed } if *output < 5 => {
            cyclic(format!("/volumes/{output}/dim_on"), u8::from(*dimmed))
        }
        SetBrightness { value } => cyclic("/brightness".into(), *value),
        SetMeterSource { bank: 0, source } if *source <= 22 => {
            cyclic("/pm_bank_src/0".into(), *source)
        }
        SetLineOutTrim {
            control,
            levels_centi_db,
        } if *control <= 1 && levels_centi_db.iter().all(|v| *v <= 600) => get(
            ReadTarget::TrimConfigs,
            "/trim_configs/0".into(),
            serde_json::json!({"trim_id":1,"control":control,"levels":levels_centi_db.iter().map(|v|serde_json::json!({"whole":v/100,"fract":v%100})).collect::<Vec<_>>()}),
        ),
        SetSampleRate { index } if *index <= 6 => cyclic("/base_index".into(), *index),
        SetSyncSource { index } if *index <= 5 => cyclic("/sync_source".into(), *index),
        SetSpdifSrc { src } if *src <= 1 => cyclic("/spdif_src".into(), *src),
        SetMonitorOut { out } if *out <= 1 => cyclic("/monitor_out".into(), *out),
        SetMixer {
            mixer,
            channel,
            level,
            pan,
            muted,
            soloed,
        } => get(
            ReadTarget::Mixer(*mixer),
            format!("/mixers/{mixer}/{channel}"),
            serde_json::json!({"level":level,"pan":pan,"mute":muted,"solo":soloed}),
        ),
        SetPanningLaw { panning } if *panning <= 3 => get(
            ReadTarget::PanningLaw,
            "/panning_law".into(),
            serde_json::json!(panning),
        ),
        SetMicEmulation {
            preamp,
            target,
            model,
            channel_swap,
            pattern,
        } => get(
            ReadTarget::MicEmulations,
            format!("/mic_emulations/{preamp}"),
            serde_json::json!({"target":target,"emu_model":model,"ch_swap":u8::from(*channel_swap),"pattern":pattern}),
        ),
        SetRouting {
            bank_idx,
            assignments,
        } => get(
            ReadTarget::Routing(*bank_idx),
            format!("/routing_banks/{bank_idx}"),
            serde_json::json!(assignments
                .iter()
                .map(|(p, c)| ac_ipc::RoutingSource {
                    in_periph_id: *p,
                    in_chann: *c
                })
                .collect::<Vec<_>>()),
        ),
        SetReverbConfig {
            mixer_id: 0,
            room_size,
            color,
            predelay,
            density,
            early_ref_gain,
            late_ref_delay,
            richness,
            reverb_time,
            reverb_level,
            on,
        } => get(
            ReadTarget::ReverbConfig,
            "/reverb_config".into(),
            serde_json::json!({"mixer_id":0,"room_size":room_size,"color":color,"predelay":predelay,"density":density,"early_ref_gain":early_ref_gain,"late_ref_delay":late_ref_delay,"richness":richness,"reverb_time":reverb_time,"reverb_level":reverb_level,"on":u8::from(*on)}),
        ),
        SetReverbReturn {
            mixer_id,
            level,
            muted,
        } => get(
            ReadTarget::ReverbReturns,
            format!("/reverb_returns/{mixer_id}"),
            serde_json::json!({"level":level,"mute":muted}),
        ),
        SetReverbSend {
            mixer_id: 0,
            channel,
            level,
            pan,
            muted,
            soloed,
        } if (1..=16).contains(channel) && *level >= 0 => get(
            ReadTarget::ReverbSends,
            format!("/reverb_sends/{channel}"),
            serde_json::json!({"level":level,"pan":pan,"mute":muted,"solo":soloed}),
        ),
        _ => return Err("this control has no confirmed readback mapping".into()),
    })
}

fn require_awake(core: &DaemonCore, intent: &ControlIntent) -> Result<(), String> {
    if !matches!(intent, ControlIntent::SetPower { .. })
        && core
            .snapshot
            .read()
            .decoded_0x73
            .as_ref()
            .and_then(|v| v.get("power_on"))
            .and_then(JsonValue::as_u64)
            == Some(0)
    {
        return Err("device is in standby; wake it first; no SET transmitted".into());
    }
    Ok(())
}

fn expected_matches(actual: &JsonValue, expected: &JsonValue) -> bool {
    match (actual, expected) {
        (JsonValue::Object(a), JsonValue::Object(e)) => e
            .iter()
            .all(|(k, v)| a.get(k).is_some_and(|av| expected_matches(av, v))),
        (JsonValue::Array(a), JsonValue::Array(e)) => {
            a.len() >= e.len() && a.iter().zip(e).all(|(a, e)| expected_matches(a, e))
        }
        _ => actual == expected,
    }
}

fn fresh<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ac_ipc::ReadHydration,
    epoch: u64,
    plan: &ReadPlan,
) -> Result<JsonValue, String> {
    match plan {
        ReadPlan::Rack | ReadPlan::AfxLink => {
            unreachable!("rack edits have their own bounded transaction")
        }
        ReadPlan::Amp { instance, .. } => {
            let reply = ac_device::afx_config::amp_bank::read_explicit(
                io,
                protocol,
                *instance,
                Duration::from_secs(2),
            )
            .map_err(|e| e.to_string())?;
            for id in 0..4 {
                if state
                    .afx_strips
                    .values()
                    .flatten()
                    .any(|s| s.type_id == 3 && s.inst == id)
                {
                    state.afx_configs.insert(
                        format!("3#{id}"),
                        reply.record(id).map_err(|e| e.to_string())?,
                    );
                }
            }
            serde_json::to_value(state).map_err(|e| e.to_string())
        }
        ReadPlan::Cabinet { instance, .. } => {
            let reply = ac_device::afx_config::cabinet::read(
                io,
                protocol,
                *instance,
                Duration::from_secs(2),
            )?;
            for id in 0..4 {
                if state
                    .afx_strips
                    .values()
                    .flatten()
                    .any(|s| s.type_id == 4 && s.inst == id)
                {
                    state
                        .afx_configs
                        .insert(format!("4#{id}"), reply.record(id)?);
                }
            }
            serde_json::to_value(state).map_err(|e| e.to_string())
        }
        ReadPlan::Get { target, .. } => {
            if let ReadTarget::AfxConfig { type_id, .. } = target {
                if ac_device::afx_config::firmware_banks::TYPES.contains(type_id) {
                    let reply = ac_device::run_read_only_query(
                        io,
                        protocol,
                        ac_device::afx_config::firmware_banks::profile(*type_id)?.0,
                        None,
                        Duration::from_secs(2),
                    )
                    .map_err(|e| e.to_string())?;
                    let bank = ac_device::afx_config::firmware_banks::decode(
                        protocol,
                        *type_id,
                        &reply.raw_response,
                    )?;
                    let ids: std::collections::BTreeSet<_> = state
                        .afx_strips
                        .values()
                        .flatten()
                        .filter(|s| s.type_id == *type_id)
                        .map(|s| s.inst)
                        .collect();
                    let records = ids
                        .into_iter()
                        .map(|id| Ok((format!("{type_id}#{id}"), bank.record(id)?)))
                        .collect::<Result<BTreeMap<_, _>, String>>()?;
                    state
                        .afx_configs
                        .retain(|key, _| !key.starts_with(&format!("{type_id}#")));
                    state.afx_configs.extend(records);
                    return serde_json::to_value(state).map_err(|e| e.to_string());
                }
            }
            // The same response page includes every instance. Retain only
            // loaded identities, so explicit edits can verify sibling records
            // without issuing a new request or publishing unused records.
            let target = match target {
                ReadTarget::AfxConfig { type_id, instance } => ReadTarget::LoadedAfxConfigs {
                    type_id: *type_id,
                    part: ac_device::afx_config::ConfigPage::for_instance(*type_id, *instance)?
                        .part(),
                },
                _ => target.clone(),
            };
            state.errors.remove(&target.key());
            hydrate_read_domains(
                io,
                protocol,
                state,
                epoch,
                std::slice::from_ref(&target),
                Duration::from_secs(2),
            )
            .map_err(|e| e.to_string())?;
            if let Some(error) = state.errors.get(&target.key()) {
                return Err(error.clone());
            }
            serde_json::to_value(state).map_err(|e| e.to_string())
        }
        ReadPlan::Cyclic { .. } => {
            io.drain_pending().map_err(|e| e.to_string())?;
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Some(frame) = io
                    .read_timeout(Duration::from_millis(10))
                    .map_err(|e| e.to_string())?
                {
                    io.forward_unsolicited(&frame);
                    if let Ok(ac_device::CyclicEvent::MainStatus(event)) =
                        ac_device::decode_cyclic_event(protocol, &frame)
                    {
                        return Ok(schema_object_to_json(&event.decoded));
                    }
                }
            }
            Err("fresh cyclic status timed out".into())
        }
    }
}

// The stock controller mirrors linked preamp properties; linked mixer edits
// copy level/mute/solo while preserving the partner's independent pan.
fn link_group(intent: &ControlIntent) -> Option<crate::hydration::LinkGroup> {
    use ControlIntent::*;
    match intent {
        SetPreGain { .. } | SetPreType { .. } | SetPrePhase { .. } | SetPrePhantom { .. } => {
            Some(crate::hydration::LinkGroup::Preamps)
        }
        SetMixer { channel, .. } if *channel > 0 => Some(crate::hydration::LinkGroup::Mixer),
        SetAfxConf { .. } | SetCabinetConf { .. } | SetAfxBypass { .. } => {
            Some(crate::hydration::LinkGroup::Afx)
        }
        _ => None,
    }
}
fn linked_partner(intent: &ControlIntent, state: &ac_ipc::ReadHydration) -> Option<ControlIntent> {
    use ControlIntent::*;
    let linked_pre = |channel: u8| {
        state
            .stereo_links
            .get("preamps")?
            .get(usize::from(channel / 2))
            .copied()
    };
    match intent {
        SetPreGain { channel, gain_raw } if linked_pre(*channel) == Some(true) => {
            Some(SetPreGain {
                channel: channel ^ 1,
                gain_raw: *gain_raw,
            })
        }
        SetPreType { channel, pre_type } if linked_pre(*channel) == Some(true) => {
            Some(SetPreType {
                channel: channel ^ 1,
                pre_type: *pre_type,
            })
        }
        SetPrePhase { channel, inverted } if linked_pre(*channel) == Some(true) => {
            Some(SetPrePhase {
                channel: channel ^ 1,
                inverted: *inverted,
            })
        }
        SetPrePhantom { channel, enabled } if linked_pre(*channel) == Some(true) => {
            Some(SetPrePhantom {
                channel: channel ^ 1,
                enabled: *enabled,
            })
        }
        SetMixer {
            mixer,
            channel,
            level,
            muted,
            soloed,
            ..
        } if *channel > 0 => {
            let record = usize::from(*channel);
            let index = usize::from(*mixer) * 16 + (record - 1) / 2;
            if !state.stereo_links.get("mixer")?.get(index).copied()? {
                return None;
            }
            let buddy = ((record - 1) ^ 1) + 1;
            let pan = state.mixers.get(mixer)?.get(buddy)?.pan;
            Some(SetMixer {
                mixer: *mixer,
                channel: buddy as u8,
                level: *level,
                pan,
                muted: *muted,
                soloed: *soloed,
            })
        }
        _ => None,
    }
}

fn afx_partner(
    state: &ac_ipc::ReadHydration,
    type_id: u8,
    instance: u8,
) -> Result<Option<u8>, String> {
    let matches: Vec<_> = state
        .afx_strips
        .iter()
        .flat_map(|(strip, slots)| {
            slots
                .iter()
                .enumerate()
                .filter(move |(_, s)| s.type_id == type_id && s.inst == instance)
                .map(move |(index, _)| (*strip, index))
        })
        .collect();
    if matches.len() != 1 {
        return Err("AFX identity is missing or shared; no SET transmitted".into());
    }
    let (strip, index) = matches[0];
    let links = state
        .stereo_links
        .get("afx")
        .filter(|v| v.len() == 18)
        .ok_or("AFX links missing; no SET transmitted")?;
    if !links[usize::from(strip / 2)] {
        return Ok(None);
    }
    let partner = state
        .afx_strips
        .get(&(strip ^ 1))
        .and_then(|v| v.get(index))
        .filter(|s| s.type_id == type_id && s.inst != instance)
        .ok_or("linked AFX identity mismatch; no SET transmitted")?;
    Ok(Some(partner.inst))
}

fn read_rack<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ac_ipc::ReadHydration,
    epoch: u64,
    deadline: Instant,
) -> Result<(), String> {
    let old_rack = state.afx_strips.clone();
    let old_configs = state.afx_configs.clone();
    for strip in 0..36 {
        let target = ReadTarget::AfxStrip(strip);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("AFX rack read deadline reached".into());
        }
        hydrate_read_domains(
            io,
            protocol,
            state,
            epoch,
            std::slice::from_ref(&target),
            remaining.min(Duration::from_secs(2)),
        )
        .map_err(|e| e.to_string())?;
        if let Some(error) = state.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    state.errors.remove("get_afx_order");
    if state.afx_strips == old_rack {
        state.afx_configs = old_configs;
    } else {
        state.afx_configs.clear();
    }
    Ok(())
}

fn rack_is_complete(state: &ac_ipc::ReadHydration, epoch: u64) -> bool {
    state.device_epoch == epoch
        && state.afx_addressed.len() == 36
        && state.afx_strips.len() == 36
        && (0..36).all(|strip| {
            state.afx_addressed.contains(&strip)
                && state
                    .afx_strips
                    .get(&strip)
                    .is_some_and(|slots| slots.len() == 4)
        })
        && !state
            .errors
            .keys()
            .any(|key| key == "get_afx_order" || key.starts_with("get_afx_strip_order#"))
}

// Reconfirm the named strips. Every other strip remains a cached observation,
// and any difference in the named ones requires a full addressed read.
fn reconfirm_strips<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ac_ipc::ReadHydration,
    epoch: u64,
    strips: impl IntoIterator<Item = u8>,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let old_rack = state.afx_strips.clone();
    let old_configs = state.afx_configs.clone();
    for strip in strips {
        if cancelled.load(Ordering::Acquire) {
            return Err("expired AFX read".into());
        }
        let target = ReadTarget::AfxStrip(strip);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("AFX rack read deadline reached".into());
        }
        hydrate_read_domains(
            io,
            protocol,
            state,
            epoch,
            std::slice::from_ref(&target),
            remaining.min(Duration::from_secs(2)),
        )
        .map_err(|error| error.to_string())?;
        if let Some(error) = state.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    if state.afx_strips == old_rack {
        state.afx_configs = old_configs;
        Ok(())
    } else {
        state.afx_configs.clear();
        read_rack(io, protocol, state, epoch, deadline)
    }
}

fn read_parameter_rack<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ac_ipc::ReadHydration,
    epoch: u64,
    job: &AfxReadJob,
) -> Result<(), String> {
    let known_identity = state
        .afx_strips
        .values()
        .flatten()
        .any(|slot| slot.type_id == job.type_id && slot.inst == job.instance);
    if !rack_is_complete(state, epoch) || !known_identity {
        return read_rack(io, protocol, state, epoch, job.deadline);
    }
    // Reconfirm every previously observed placement of this family.
    let strips: Vec<_> = state
        .afx_strips
        .iter()
        .filter(|(_, slots)| slots.iter().any(|slot| slot.type_id == job.type_id))
        .map(|(strip, _)| *strip)
        .collect();
    reconfirm_strips(
        io,
        protocol,
        state,
        epoch,
        strips,
        job.deadline,
        &job.cancelled,
    )
}

// A SET addresses a firmware instance rather than a strip, so only the strip
// holding that instance and its linked neighbour decide what the write does.
// Reading all 36 here would cost about 750 ms on every knob movement.
fn read_write_rack<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ac_ipc::ReadHydration,
    epoch: u64,
    job: &Job,
    (type_id, instance): (u8, u8),
) -> Result<(), String> {
    let links = state.stereo_links.get("afx").filter(|v| v.len() == 18);
    let mut strips = std::collections::BTreeSet::new();
    for (strip, slots) in &state.afx_strips {
        if slots
            .iter()
            .any(|s| s.type_id == type_id && s.inst == instance)
        {
            strips.insert(*strip);
            if links.is_some_and(|links| links[usize::from(strip / 2)]) {
                strips.insert(strip ^ 1);
            }
        }
    }
    if !rack_is_complete(state, epoch) || strips.is_empty() {
        return read_rack(io, protocol, state, epoch, job.deadline);
    }
    reconfirm_strips(
        io,
        protocol,
        state,
        epoch,
        strips,
        job.deadline,
        &job.cancelled,
    )
}

pub(crate) fn execute<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
) -> Result<ControlReceipt, String> {
    execute_with_renderer(
        core,
        io,
        protocol,
        epoch,
        job,
        revision,
        ac_device::afx_config::cabinet::render,
    )
}

pub(crate) fn execute_owned_empty_afx_link<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
) -> Result<ControlReceipt, String> {
    afx_link::execute_owned_empty(core, io, protocol, epoch, job, revision)
}
fn execute_with_renderer<I: QualificationIo, F>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
    mut render: F,
) -> Result<ControlReceipt, String>
where
    F: FnMut(&BTreeMap<String, f64>, u32) -> Result<ac_device::afx_config::cabinet::Kernel, String>,
{
    require_awake(core, &job.intent)?;
    core.authorize_afx2daw(job, &core.snapshot().read_hydration)?;
    let mapping = plan(&job.intent)?;
    if matches!(job.intent, ControlIntent::EditMixer { .. }) {
        return mixer_edit::execute(core, io, protocol, epoch, job, revision);
    }
    if matches!(job.intent, ControlIntent::EditRouting { .. }) {
        return routing_edit::execute(core, io, protocol, epoch, job, revision);
    }
    if matches!(mapping, ReadPlan::Rack) {
        return crate::afx_rack_control::execute(core, io, protocol, epoch, job, revision);
    }
    if matches!(mapping, ReadPlan::AfxLink) {
        return afx_link::execute(core, io, protocol, epoch, job, revision);
    }
    // intent_values applies the stock dim OUTPUT_MAPPER for every caller.
    let (name, values) = intent_values(job.intent.clone())?;
    let logical = protocol
        .encode_set_named(&name, &values)
        .map_err(|e| e.to_string())?;
    let report = ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?;
    let (pointer, expected) = match &mapping {
        ReadPlan::Amp {
            pointer, expected, ..
        }
        | ReadPlan::Cabinet {
            pointer, expected, ..
        }
        | ReadPlan::Cyclic { pointer, expected }
        | ReadPlan::Get {
            pointer, expected, ..
        } => (pointer, expected),
        ReadPlan::Rack | ReadPlan::AfxLink => unreachable!(),
    };
    if job.epoch != epoch || job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline
    {
        return Err("expired control; no SET transmitted".into());
    }
    let mut state = *core.snapshot().read_hydration;
    let afx_identity = match &job.intent {
        ControlIntent::SetAfxConf {
            plugin, inst_id, ..
        } => Some((afx_resolve(plugin)?.1, *inst_id)),
        ControlIntent::SetCabinetConf { inst_id, .. } => Some((4, *inst_id)),
        ControlIntent::SetAfxBypass {
            type_id, inst_id, ..
        } => Some((*type_id, *inst_id)),
        _ => None,
    };
    if let Some(group) = link_group(&job.intent) {
        let target = ReadTarget::StereoLinks(group);
        state.errors.remove(&target.key());
        hydrate_read_domains(
            io,
            protocol,
            &mut state,
            epoch,
            std::slice::from_ref(&target),
            Duration::from_secs(2),
        )
        .map_err(|e| e.to_string())?;
        if let Some(error) = state.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    if let Some((type_id, inst_id)) = afx_identity {
        read_write_rack(io, protocol, &mut state, epoch, job, (type_id, inst_id))?;
        core.authorize_afx2daw(job, &state)?;
        if state.errors.contains_key("get_afx_order")
            || !state
                .afx_strips
                .values()
                .flatten()
                .any(|s| s.type_id == type_id && s.inst == inst_id)
        {
            return Err("AFX instance is not loaded; no SET transmitted".into());
        }
        // The feature mask is hydrated once per connection and cannot be
        // changed by this owner. The strips this write depends on are refreshed
        // above.
        // Disabling an already loaded effect remains possible for recovery.
        if !matches!(
            job.intent,
            ControlIntent::SetAfxBypass { bypassed: true, .. }
        ) {
            for (strip, slots) in &state.afx_strips {
                if slots
                    .iter()
                    .any(|s| s.type_id == type_id && s.inst == inst_id)
                {
                    crate::afx_rack_control::require_profile(
                        &state,
                        epoch,
                        *strip,
                        slots.iter().filter(|s| s.type_id != 0).count(),
                    )?;
                }
            }
        }
    }
    if preamp::channel(&job.intent).is_some() {
        let target = ReadTarget::MicEmulations;
        state.errors.remove(&target.key());
        hydrate_read_domains(
            io,
            protocol,
            &mut state,
            epoch,
            std::slice::from_ref(&target),
            Duration::from_secs(2),
        )
        .map_err(|e| e.to_string())?;
        if let Some(error) = state.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    if matches!(
        job.intent,
        ControlIntent::SetMicEmulation {
            target: 1..=u8::MAX,
            ..
        }
    ) {
        let target = ReadTarget::FeatureMask;
        state.errors.remove(&target.key());
        hydrate_read_domains(
            io,
            protocol,
            &mut state,
            epoch,
            std::slice::from_ref(&target),
            Duration::from_secs(2),
        )
        .map_err(|e| e.to_string())?;
        if let Some(error) = state.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    let mut initial = fresh(io, protocol, &mut state, epoch, &mapping)
        .map_err(|e| format!("before SET read failed: {e}"))?;
    if let ControlIntent::SetMicEmulation { preamp, target, .. } = job.intent {
        let cyclic = if target == 0 {
            JsonValue::Null
        } else {
            fresh(
                io,
                protocol,
                &mut state,
                epoch,
                &ReadPlan::Cyclic {
                    pointer: format!("/preamps/{preamp}/type"),
                    expected: 0.into(),
                },
            )?
        };
        mic::validate(&job.intent, &state, &cyclic)?;
    }
    let mut preserved_cyclic = BTreeMap::new();
    let mut preserve = |path: String| {
        if let Some(value) = initial.pointer(&path) {
            preserved_cyclic.insert(path, value.clone());
        }
    };
    match job.intent {
        ControlIntent::SetBrightness { .. }
        | ControlIntent::SetSampleRate { .. }
        | ControlIntent::SetSyncSource { .. } => {
            for path in [
                "/volumes",
                "/preamps",
                "/preamp_gains",
                "/monitor_trim",
                "/adc_trim",
                "/line_out_trim",
            ] {
                preserve(path.into());
            }
            if !matches!(job.intent, ControlIntent::SetBrightness { .. }) {
                preserve("/brightness".into());
            }
            if !matches!(job.intent, ControlIntent::SetSyncSource { .. }) {
                preserve("/sync_source".into());
            }
            if matches!(job.intent, ControlIntent::SetBrightness { .. }) {
                preserve("/base_index".into());
            }
        }
        ControlIntent::SetReverbSend { channel, .. } => {
            for index in 0..33 {
                if index != channel {
                    preserve(format!("/reverb_sends/{index}"));
                }
            }
        }
        ControlIntent::SetReverbReturn { mixer_id, .. } => {
            for index in 0..4 {
                if index != mixer_id {
                    preserve(format!("/reverb_returns/{index}"));
                }
            }
        }
        ControlIntent::SetVolume { output, .. } | ControlIntent::SetOutputMute { output, .. } => {
            for i in 0..6 {
                for field in ["volume", "mute", "dim_on"] {
                    if i != output
                        || !matches!(
                            (&job.intent, field),
                            (ControlIntent::SetVolume { .. }, "volume")
                                | (ControlIntent::SetOutputMute { .. }, "mute")
                        )
                    {
                        preserve(format!("/volumes/{i}/{field}"));
                    }
                }
            }
        }
        ControlIntent::SetMonitorTrim { .. } | ControlIntent::SetOscillator { .. } => {
            for path in [
                "/volumes",
                "/adc_trim",
                "/line_out_trim",
                "/base_index",
                "/sync_source",
            ] {
                preserve(path.into());
            }
            if matches!(job.intent, ControlIntent::SetMonitorTrim { .. }) {
                for name in [
                    "freq_left",
                    "freq_right",
                    "level",
                    "mute_left",
                    "mute_right",
                ] {
                    preserve(format!("/{name}"));
                }
            } else {
                preserve("/monitor_trim".into());
            }
        }
        _ => (),
    }
    let mut partners = if preamp::channel(&job.intent).is_some() {
        preamp::targets(&job.intent, &state)?
    } else {
        linked_partner(&job.intent, &state).into_iter().collect()
    };
    preamp::validate(&job.intent, &state, &initial)?;
    for partner in &partners {
        preamp::validate(partner, &state, &initial)?;
    }
    if let Some((type_id, instance)) = afx_identity {
        if let Some(inst) = afx_partner(&state, type_id, instance)? {
            if !matches!(
                job.intent,
                ControlIntent::SetAfxBypass { bypassed: true, .. }
            ) {
                for (strip, slots) in &state.afx_strips {
                    if slots.iter().any(|s| s.type_id == type_id && s.inst == inst) {
                        crate::afx_rack_control::require_profile(
                            &state,
                            epoch,
                            *strip,
                            slots.iter().filter(|s| s.type_id != 0).count(),
                        )?;
                    }
                }
            }
            partners = vec![match &job.intent {
                ControlIntent::SetAfxConf { plugin, values, .. } => ControlIntent::SetAfxConf {
                    plugin: plugin.clone(),
                    inst_id: inst,
                    values: values.clone(),
                },
                ControlIntent::SetCabinetConf { values, .. } => ControlIntent::SetCabinetConf {
                    inst_id: inst,
                    values: values.clone(),
                },
                ControlIntent::SetAfxBypass { bypassed, .. } => ControlIntent::SetAfxBypass {
                    type_id,
                    inst_id: inst,
                    bypassed: *bypassed,
                },
                _ => unreachable!(),
            }];
        }
    }
    let extra = partners
        .iter()
        .map(|intent| {
            let mapping = plan(intent)?;
            let (name, values) = intent_values(intent.clone())?;
            let logical = protocol
                .encode_set_named(&name, &values)
                .map_err(|e| e.to_string())?;
            let report = ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?;
            Ok::<_, String>((mapping, report))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Config GETs retain only their requested loaded identity. A linked
    // partner needs its own selected record, including ClearQ's other page.
    for (extra_plan, _) in &extra {
        if let extra_plan @ ReadPlan::Get {
            target: ReadTarget::AfxConfig { .. },
            ..
        } = extra_plan
        {
            fresh(io, protocol, &mut state, epoch, extra_plan)?;
            initial = serde_json::to_value(&state).map_err(|e| e.to_string())?;
        }
    }
    let extra_matches = |observed: &JsonValue| {
        extra.iter().all(|(mapping, _)| {
            let (pointer, expected) = match mapping {
                ReadPlan::Cabinet {
                    pointer, expected, ..
                }
                | ReadPlan::Cyclic { pointer, expected }
                | ReadPlan::Get {
                    pointer, expected, ..
                }
                | ReadPlan::Amp {
                    pointer, expected, ..
                } => (pointer, expected),
                ReadPlan::Rack | ReadPlan::AfxLink => unreachable!(),
            };
            observed
                .pointer(pointer)
                .is_some_and(|actual| expected_matches(actual, expected))
        })
    };

    if preamp::channel(&job.intent).is_some() {
        let mut affected = vec![&job.intent];
        affected.extend(partners.iter());
        for channel in 0..4 {
            for field in ["type", "phantom", "phase_inv", "hpf", "zero_cross"] {
                let changed = affected.iter().any(|i| {
                    preamp::channel(i) == Some(channel)
                        && matches!(
                            (i, field),
                            (ControlIntent::SetPreType { .. }, "type")
                                | (ControlIntent::SetPrePhantom { .. }, "phantom")
                                | (ControlIntent::SetPrePhase { .. }, "phase_inv")
                        )
                });
                if !changed {
                    let path = format!("/preamps/{channel}/{field}");
                    if let Some(value) = initial.pointer(&path) {
                        preserved_cyclic.insert(path, value.clone());
                    }
                }
            }
            if !affected.iter().any(|i| {
                preamp::channel(i) == Some(channel)
                    && matches!(
                        i,
                        ControlIntent::SetPreGain { .. } | ControlIntent::SetPreType { .. }
                    )
            }) {
                let path = format!("/preamp_gains/{channel}");
                if let Some(value) = initial.pointer(&path) {
                    preserved_cyclic.insert(path, value.clone());
                }
            }
        }
    }
    let prior = initial
        .pointer(pointer)
        .ok_or("missing authoritative control address; no SET transmitted")?;
    if matches!(job.intent, ControlIntent::SetMixer { channel: 0, .. })
        && ["pan", "mute", "solo"]
            .iter()
            .any(|key| prior.get(key) != expected.get(key))
    {
        return Err(
            "mixer master supports level only; preserve observed pan/mute/solo; no SET transmitted"
                .into(),
        );
    }
    if matches!(job.intent, ControlIntent::SetReverbSend { .. })
        && ["mute", "solo"]
            .iter()
            .any(|key| prior.get(key) != expected.get(key))
    {
        return Err("stock Auraverb sends expose attenuation and pan only; preserve observed mute/solo; no SET transmitted".into());
    }
    if matches!(job.intent, ControlIntent::SetLineOutTrim { .. }) {
        let valid = prior["trim_id"] == 1
            && prior["control"].as_u64().is_some_and(|v| v <= 1)
            && prior["levels"].as_array().is_some_and(|levels| {
                levels.len() == 4
                    && levels.iter().all(|v| {
                        v["whole"]
                            .as_u64()
                            .zip(v["fract"].as_u64())
                            .is_some_and(|(w, f)| f < 100 && w * 100 + f <= 600)
                    })
            });
        if !valid {
            return Err("unrecognized line-output trim baseline; no SET transmitted".into());
        }
    }
    if matches!(job.intent, ControlIntent::SetAfxBypass { .. }) {
        let enabled = prior.get("enabled").unwrap_or(prior).as_u64();
        if enabled.is_none_or(|v| v > 1) {
            return Err("AFX enabled byte is not a confirmed boolean; no SET transmitted".into());
        }
    }
    if let JsonValue::Object(fields) = expected {
        if fields.keys().any(|key| prior.get(key).is_none()) {
            return Err("control readback lacks a requested field; no SET transmitted".into());
        }
    }
    if let ControlIntent::SetRouting {
        bank_idx,
        assignments,
    } = &job.intent
    {
        let width = ac_proto::addressing::routing_destination_width(*bank_idx)?;
        let current = state
            .routing_banks
            .get(bank_idx)
            .ok_or("routing baseline missing")?;
        for index in width..32 {
            if assignments[index] != (current[index].in_periph_id, current[index].in_chann) {
                return Err("unused routing SET tail must be preserved; no SET transmitted".into());
            }
        }
    }

    // The pointer must exist before a SET, even for a no-op.
    if !matches!(job.intent, ControlIntent::SetCabinetConf { .. })
        && expected_matches(prior, expected)
        && extra_matches(&initial)
    {
        return Err("control already has this value; no SET transmitted".into());
    }
    if job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline {
        return Err("cancelled before SET".into());
    }
    core.authorize_afx2daw(job, &state)?;
    let mut clock_rebuilds = Vec::new();
    if let ControlIntent::SetSampleRate { index } = &job.intent {
        if initial.pointer("/sync_source").and_then(JsonValue::as_u64) != Some(0) {
            return Err(
                "sample rate is controlled by the external clock; no SET transmitted".into(),
            );
        }
        if state.afx_bulk_unverified || state.afx_strips.values().flatten().any(|s| s.type_id == 4)
        {
            read_rack(io, protocol, &mut state, epoch, job.deadline)?;
            let ids: std::collections::BTreeSet<_> = state
                .afx_strips
                .values()
                .flatten()
                .filter(|s| s.type_id == 4)
                .map(|s| s.inst)
                .collect();
            if ids.iter().any(|id| *id >= 4) {
                return Err(
                    "cabinet sample-rate rebuild requires supported IDs 0..3; no SET transmitted"
                        .into(),
                );
            }
            if let Some(first) = ids.first() {
                fresh(
                    io,
                    protocol,
                    &mut state,
                    epoch,
                    &ReadPlan::Cabinet {
                        instance: *first,
                        pointer: String::new(),
                        expected: JsonValue::Null,
                    },
                )?;
                let rate = *[32000, 44100, 48000, 88200, 96000, 176400, 192000]
                    .get(usize::from(*index))
                    .ok_or("unmapped cabinet sample rate")?;
                for id in ids {
                    let fields = state
                        .afx_configs
                        .get(&format!("4#{id}"))
                        .ok_or("loaded cabinet settings missing")?;
                    let input: BTreeMap<_, _> = ac_device::afx_config::cabinet::FIELDS
                        .iter()
                        .map(|f| {
                            Ok((
                                f.0.to_owned(),
                                fields
                                    .get(f.0)
                                    .and_then(JsonValue::as_f64)
                                    .ok_or("invalid cabinet baseline")?,
                            ))
                        })
                        .collect::<Result<_, String>>()?;
                    let kernel = render(&input, rate).map_err(|error| {
                        format!("cabinet preparation failed before SET: {error}")
                    })?;
                    clock_rebuilds.push((id, input, kernel, fields.clone()));
                }
            }
        }
    }
    let kernel = if let ControlIntent::SetCabinetConf { values, .. } = &job.intent {
        // Use a fresh cyclic observation for stock's current rate index.
        let cyclic = fresh(
            io,
            protocol,
            &mut state,
            epoch,
            &ReadPlan::Cyclic {
                pointer: "/base_index".into(),
                expected: JsonValue::Null,
            },
        )?;
        let index = cyclic["base_index"]
            .as_u64()
            .ok_or("cabinet sample rate index missing")? as usize;
        let sample_rate = *[32000, 44100, 48000, 88200, 96000, 176400, 192000]
            .get(index)
            .ok_or("cabinet sample rate index unmapped")?;
        Some(
            render(values, sample_rate)
                .map_err(|error| format!("cabinet preparation failed before SET: {error}"))?,
        )
    } else {
        None
    };
    let afx_prefix = afx_identity.map(|(tid, _)| format!("{tid}#"));
    let mut affected_afx = std::collections::BTreeSet::new();
    if let Some((tid, id)) = afx_identity {
        affected_afx.insert(format!("{tid}#{id}"));
    }
    for partner in &partners {
        let identity = match partner {
            ControlIntent::SetAfxConf {
                plugin, inst_id, ..
            } => Some((afx_resolve(plugin)?.1, *inst_id)),
            ControlIntent::SetCabinetConf { inst_id, .. } => Some((4, *inst_id)),
            ControlIntent::SetAfxBypass {
                type_id, inst_id, ..
            } => Some((*type_id, *inst_id)),
            _ => None,
        };
        if let Some((tid, id)) = identity {
            affected_afx.insert(format!("{tid}#{id}"));
        }
    }
    let preserved_afx: BTreeMap<_, _> = state
        .afx_configs
        .iter()
        .filter(|(key, _)| {
            afx_prefix
                .as_ref()
                .is_some_and(|prefix| key.starts_with(prefix))
                && !affected_afx.contains(*key)
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for key in &affected_afx {
        if let Some(fields) = state.afx_configs.get(key) {
            if !matches!(job.intent, ControlIntent::SetAfxBypass { .. })
                && fields
                    .get("_opaque_tail")
                    .is_some_and(|v| v.as_u64() != Some(0))
            {
                return Err("unrecognized firmware extension; no SET transmitted".into());
            }
            for (field, prior) in fields {
                let keep = if matches!(job.intent, ControlIntent::SetAfxBypass { .. }) {
                    field != "enabled"
                } else {
                    field == "enabled" || field.starts_with("_opaque")
                };
                if keep {
                    preserved_cyclic.insert(format!("/afx_configs/{key}/{field}"), prior.clone());
                }
            }
        }
    }
    let mut supporting_encoded_hex = Vec::new();
    let send_kernel = |io: &mut I,
                       protocol: &mut Protocol,
                       instance: u8,
                       record: &mut Vec<String>|
     -> Result<(), String> {
        if let Some(kernel) = &kernel {
            for logical in
                ac_device::afx_config::cabinet::kernel_packets(protocol, instance, kernel)?
            {
                if Instant::now() >= job.deadline {
                    return Err("cabinet upload deadline reached".into());
                }
                let packet =
                    ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?;
                if io.write_report(&packet).map_err(|e| e.to_string())? != packet.len() {
                    return Err("short cabinet DSP upload; operation stopped".into());
                }
                record.push(hex::encode(logical));
            }
        }
        Ok(())
    };
    if job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline {
        return Err("cancelled before hardware upload; no SET transmitted".into());
    }
    require_awake(core, &job.intent)?;
    if let ControlIntent::SetCabinetConf { inst_id, .. } = &job.intent {
        send_kernel(io, protocol, *inst_id, &mut supporting_encoded_hex)?;
    }
    let written = io.write_report(&report).map_err(|e| e.to_string())?;
    if written != report.len() {
        return Err("short hardware SET write".into());
    }
    for ((_, report), partner) in extra.iter().zip(&partners) {
        if job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline {
            return Err(
                "linked control stopped after a partial write; refresh hardware state".into(),
            );
        }
        if let ControlIntent::SetCabinetConf { inst_id, .. } = partner {
            send_kernel(io, protocol, *inst_id, &mut supporting_encoded_hex)?;
        }
        supporting_encoded_hex.push(hex::encode(report));
        if io.write_report(report).map_err(|e| e.to_string())? != report.len() {
            return Err("short linked partner SET write".into());
        }
    }

    // Cyclic status can legitimately contain a frame produced just before SET.
    // Bound convergence by one deadline, without retransmitting the SET.
    let verification_deadline = (Instant::now() + Duration::from_secs(2)).min(job.deadline);
    let confirmed;
    loop {
        let mut observed = fresh(io, protocol, &mut state, epoch, &mapping)
            .map_err(|e| format!("after SET read failed: {e}"))?;
        for (extra_plan, _) in &extra {
            if let extra_plan @ ReadPlan::Get {
                target: ReadTarget::AfxConfig { .. },
                ..
            } = extra_plan
            {
                fresh(io, protocol, &mut state, epoch, extra_plan)?;
                observed = serde_json::to_value(&state).map_err(|e| e.to_string())?;
            }
        }
        if let Some(actual) = observed.pointer(pointer) {
            let brightness_rounding = matches!(job.intent, ControlIntent::SetBrightness { .. })
                && actual
                    .as_u64()
                    .zip(expected.as_u64())
                    .is_some_and(|(a, e)| a.abs_diff(e) <= 1);
            if (expected_matches(actual, expected) || brightness_rounding)
                && extra_matches(&observed)
            {
                for (path, prior) in &preserved_cyclic {
                    if observed.pointer(path) != Some(prior) {
                        return Err(format!(
                            "{name} changed a sibling field {path}; state not committed"
                        ));
                    }
                }
                confirmed = actual.clone();
                break;
            }
        }
        if !matches!(mapping, ReadPlan::Cyclic { .. }) || Instant::now() >= verification_deadline {
            return Err(format!(
                "{name} readback mismatch: expected {expected}, observed {:?}",
                observed.pointer(pointer)
            ));
        }
    }
    // Mic activation can change analog input flags. Consume a post-SET status
    // frame before returning the confirmed mic record to the UI.
    if matches!(job.intent, ControlIntent::SetMicEmulation { .. }) {
        fresh(
            io,
            protocol,
            &mut state,
            epoch,
            &ReadPlan::Cyclic {
                pointer: "/preamps".into(),
                expected: JsonValue::Null,
            },
        )
        .map_err(|e| format!("mic confirmed but analog status unavailable: {e}"))?;
    }
    if !clock_rebuilds.is_empty() {
        for (id, input, kernel, _) in &clock_rebuilds {
            let mut packets =
                ac_device::afx_config::cabinet::kernel_packets(protocol, *id, kernel)?;
            packets.push(
                protocol
                    .encode_set_named(
                        "set_guitar_cab_conf",
                        &ac_device::afx_config::cabinet::settings_values(*id, input)?,
                    )
                    .map_err(|e| e.to_string())?,
            );
            for logical in packets {
                if Instant::now() >= job.deadline {
                    return Err("cabinet sample-rate rebuild deadline reached".into());
                }
                let packet =
                    ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?;
                if io.write_report(&packet).map_err(|e| e.to_string())? != packet.len() {
                    return Err("short cabinet sample-rate DSP write".into());
                }
                supporting_encoded_hex.push(hex::encode(logical));
            }
        }
        fresh(
            io,
            protocol,
            &mut state,
            epoch,
            &ReadPlan::Cabinet {
                instance: clock_rebuilds[0].0,
                pointer: String::new(),
                expected: JsonValue::Null,
            },
        )?;
        for (id, _, _, prior) in &clock_rebuilds {
            if state.afx_configs.get(&format!("4#{id}")) != Some(prior) {
                return Err("cabinet settings changed during sample-rate rebuild".into());
            }
        }
        let status = fresh(io, protocol, &mut state, epoch, &mapping)?;
        if !status
            .pointer(pointer)
            .is_some_and(|actual| expected_matches(actual, expected))
        {
            return Err("clock changed during cabinet DSP rebuild".into());
        }
    }
    for (key, before) in &preserved_afx {
        if state.afx_configs.get(key) != Some(before) {
            return Err(format!("AFX sibling {key} changed unexpectedly"));
        }
    }
    if job.cancelled.load(Ordering::Acquire) {
        return Err("control verification cancelled".into());
    }
    if let ControlIntent::SetPower { enabled } = job.intent {
        core.snapshot.write().control_readbacks.clear();
        if enabled {
            // A user-requested wake refreshes only the existing verified batch.
            // No experimental, cabinet or DAW GET is introduced here.
            crate::read_only::hydrate_startup(core, io, protocol, epoch, &job.cancelled)?;
        } else {
            core.publish_read_hydration(ac_ipc::ReadHydration {
                device_epoch: epoch,
                progress: ac_ipc::HydrationProgress {
                    phase: ac_ipc::HydrationPhase::Ready,
                    ..Default::default()
                },
                ..Default::default()
            })?;
        }
    } else if !matches!(mapping, ReadPlan::Cyclic { .. }) || !clock_rebuilds.is_empty() {
        core.publish_read_hydration(state)?;
    }
    let receipt = ControlReceipt {
        name: name.clone(),
        encoded_hex: hex::encode(logical),
        supporting_encoded_hex,
        transmitted: true,
        state_committed: true,
        reason: if kernel.is_some() {
            "stock cabinet DSP packets transmitted; settings confirmed by GET readback".into()
        } else {
            "hardware state confirmed by readback".into()
        },
        operation_id: revision,
        device_epoch: epoch,
        stage: ReceiptStage::StateCommitted,
        readback_revision: Some(revision),
        expected_response: Some(match mapping {
            ReadPlan::Amp { .. } => "get_guitar_amp_configs_bank".into(),
            ReadPlan::Cabinet { .. } => "get_guitar_cab_configs_bank".into(),
            ReadPlan::Get { target, .. } => target.key(),
            ReadPlan::Cyclic { .. } => "cyclic_0x73".into(),
            ReadPlan::Rack | ReadPlan::AfxLink => unreachable!(),
        }),
        failure_stage: None,
    };
    receipt.assert_consistent().map_err(|e| e.to_string())?;
    let mut fields = schema_fields_to_json(&values);
    if matches!(job.intent, ControlIntent::SetBrightness { .. }) {
        fields.insert("brightness".into(), confirmed);
    }
    if let Some(kernel) = kernel {
        fields.insert("stock_ir_sha256".into(), serde_json::json!(kernel.sha256));
        fields.insert("sample_rate".into(), serde_json::json!(kernel.sample_rate));
        fields.insert(
            "stock_dsp_library_sha256".into(),
            serde_json::json!(ac_device::afx_config::cabinet::LIBRARY_SHA256),
        );
    }
    if !clock_rebuilds.is_empty() {
        fields.insert("cabinet_rebuilds".into(),serde_json::json!(clock_rebuilds.iter().map(|(id,_,kernel,_)|serde_json::json!({"instance":id,"sample_rate":kernel.sample_rate,"stock_ir_sha256":kernel.sha256})).collect::<Vec<_>>()));
    }
    let id = fields
        .get("id")
        .or_else(|| fields.get("periph_id"))
        .or_else(|| fields.get("preamp_ch"))
        .or_else(|| fields.get("inst_id"))
        .or_else(|| fields.get("bank_idx"))
        .and_then(JsonValue::as_u64);
    let key = if let Some(id) = id {
        format!("{name}#{id}")
    } else if let Some(m) = fields.get("mixer_id").and_then(JsonValue::as_u64) {
        if let Some(c) = fields.get("channel").and_then(JsonValue::as_u64) {
            format!("{name}#{m}:{c}")
        } else {
            format!("{name}#{m}")
        }
    } else {
        name.clone()
    };
    core.hydrate_control_readback(&key, &receipt, fields);
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    #[test]
    fn signed_controls_in_unsigned_stock_fields_keep_ctypes_wire_bits() {
        let fixture: JsonValue = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/stock_workflows_1.9.22.json"
        ))
        .unwrap();
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        for row in fixture["signed_ubyte_vectors"].as_array().unwrap() {
            let plugin = row["plugin"].as_str().unwrap();
            let values: BTreeMap<String, i64> =
                serde_json::from_value(row["values"].clone()).unwrap();
            let (name, wire) = intent_values(ControlIntent::SetAfxConf {
                plugin: plugin.into(),
                inst_id: 1,
                values: values.clone(),
            })
            .unwrap();
            assert_eq!(
                hex::encode(protocol.encode_set_named(&name, &wire).unwrap()),
                row["logical_hex"].as_str().unwrap()
            );
            let raw = row["value"].as_i64().unwrap();
            assert_eq!(
                afx_expected(plugin, &values)[row["field"].as_str().unwrap()],
                if raw < 0 { raw + 256 } else { raw }
            );
        }
    }
    #[test]
    fn clearq_linked_band_edit_reads_both_pages_and_preserves_other_bands() {
        struct EqIo {
            configs: Vec<Vec<u8>>,
            pending: VecDeque<Vec<u8>>,
            sets: usize,
            pages: Vec<u8>,
        }
        impl QualificationIo for EqIo {
            fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
                match decode_packet(p).unwrap() {
                    Packet::Get { ext2, ext3, .. } => {
                        let mut body = vec![];
                        match (ext2, ext3) {
                            (25, strip @ 0..=35) => {
                                body = vec![0; 8];
                                if strip < 2 {
                                    body[0] = 1;
                                    body[1] = 7 + strip;
                                }
                            }
                            (11, 4) => {
                                body = vec![0; 18];
                                body[0] = 1;
                            }
                            (7, part @ 0..=1) => {
                                self.pages.push(part);
                                for c in
                                    &self.configs[usize::from(part) * 8..usize::from(part + 1) * 8]
                                {
                                    body.extend(c);
                                }
                            }
                            _ => panic!("unexpected EQ GET"),
                        }
                        let mut raw: Vec<_> = [0x75u32, 16, u32::from(ext2), u32::from(ext3)]
                            .into_iter()
                            .flat_map(u32::to_le_bytes)
                            .collect();
                        raw.extend(body);
                        self.pending.push_back(raw);
                    }
                    Packet::Set {
                        payload_id: 21,
                        body,
                        ..
                    } => {
                        assert_eq!(body.len(), 10);
                        assert_eq!(body[0], 1);
                        assert_eq!(body[2], 4);
                        self.configs[usize::from(body[1])][28..35].copy_from_slice(&body[3..10]);
                        self.sets += 1;
                    }
                    _ => panic!("unexpected EQ report"),
                }
                Ok(p.len())
            }
            fn read_timeout(
                &mut self,
                _: Duration,
            ) -> Result<Option<Vec<u8>>, ac_device::HidError> {
                Ok(self.pending.pop_front())
            }
        }
        let schema = ac_device::default_report_format_path();
        let core = DaemonCore::new(&schema).unwrap();
        let mut protocol = Protocol::load(schema).unwrap();
        *core.transport_mode.lock() = TransportMode::DeviceControl;
        *core.read_only_epoch.lock() = 7;
        {
            let mut s = core.snapshot.write();
            s.connected = true;
            s.device_epoch = 7;
            s.read_hydration.device_epoch = 7;
            s.read_hydration.afx_limits = Some(ac_schema::AfxLimits {
                input_channels: 4,
                slots_per_strip: 4,
                daw_channels: 32,
            });
        }
        let configs: Vec<Vec<u8>> = (0..16)
            .map(|i| {
                let mut raw = vec![];
                for b in 0..5 {
                    raw.extend((1000u16 + i * 10 + b).to_le_bytes());
                    raw.extend(10u16.to_le_bytes());
                    raw.extend((-24i16).to_le_bytes());
                    raw.push(1);
                }
                raw.push(1);
                raw
            })
            .collect();
        let before = configs.clone();
        let mut io = EqIo {
            configs,
            pending: VecDeque::new(),
            sets: 0,
            pages: vec![],
        };
        let (tx, _) = mpsc::channel();
        let job = Job {
            afx2daw_owner: None,
            epoch: 7,
            intent: ControlIntent::SetAfxConf {
                plugin: "eq".into(),
                inst_id: 7,
                values: BTreeMap::from([
                    ("strip_id".into(), 4),
                    ("freq".into(), 12345),
                    ("qual".into(), 200),
                    ("gain".into(), -120),
                    ("ftype".into(), 2),
                ]),
            },
            deadline: Instant::now() + Duration::from_secs(7),
            cancelled: Arc::new(AtomicBool::new(false)),
            reply: tx,
        };
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(io.sets, 2);
        assert_eq!(io.pages, [0, 1, 0, 1]);
        for (i, original) in before.iter().enumerate() {
            if i == 7 || i == 8 {
                assert_eq!(io.configs[i][..28], original[..28]);
                assert_eq!(io.configs[i][35], 1);
            } else {
                assert_eq!(&io.configs[i], original);
            }
        }
        let snapshot = core.snapshot();
        for id in [7, 8] {
            assert_eq!(
                snapshot.read_hydration.afx_configs[&format!("1#{id}")]["biquads"][4]["gain"],
                -120
            );
        }
    }
    #[test]
    fn explicit_bulk_reads_select_loaded_id_and_never_send_sets_or_daw_gets() {
        struct ReplyIo {
            replies: BTreeMap<(u8, u8), Vec<u8>>,
            pending: VecDeque<Vec<u8>>,
            gets: usize,
        }
        impl QualificationIo for ReplyIo {
            fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
                let Packet::Get { ext2, ext3, .. } = decode_packet(p).unwrap() else {
                    panic!("parameter read sent a SET")
                };
                assert_ne!(ext2, 19);
                self.gets += 1;
                self.pending.push_back(self.replies[&(ext2, ext3)].clone());
                Ok(p.len())
            }
            fn read_timeout(
                &mut self,
                _: Duration,
            ) -> Result<Option<Vec<u8>>, ac_device::HidError> {
                Ok(self.pending.pop_front())
            }
        }
        let schema = ac_device::default_report_format_path();
        let fixture: JsonValue = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/get_response_decoding_1.9.22.json"
        ))
        .unwrap();
        let firmware_fixture: JsonValue = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/bulk_afx_plan_1.9.22.json"
        ))
        .unwrap();
        for spec in ac_device::afx_config::AFX_CONFIG_CATALOG
            .iter()
            .filter(|s| s.mode == ac_device::afx_config::ConfigMode::Bulk)
        {
            if !crate::afx_registry::AFX_REGISTRY
                .iter()
                .any(|e| e.1 == spec.type_id)
            {
                continue;
            }
            let core = DaemonCore::new(&schema).unwrap();
            let mut protocol = Protocol::load(&schema).unwrap();
            *core.transport_mode.lock() = TransportMode::DeviceControl;
            *core.read_only_epoch.lock() = 7;
            {
                let mut s = core.snapshot.write();
                s.connected = true;
                s.device_epoch = 7;
                s.read_hydration.device_epoch = 7;
            }
            let row = fixture["response_cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["request"] == spec.request && r["case"] == "pattern")
                .unwrap();
            let firmware_profile =
                ac_device::afx_config::firmware_banks::TYPES.contains(&spec.type_id);
            let (raw, instance, expected) = if firmware_profile {
                let firmware = firmware_fixture["families"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["type_id"] == spec.type_id)
                    .unwrap();
                let mut expected = firmware["defaults"].clone();
                expected["enabled"] = 1.into();
                expected["_opaque_tail"] = 0.into();
                for unsupported in 2..spec.max_instances {
                    assert!(parameter_plan(spec.type_id, unsupported, JsonValue::Null)
                        .err()
                        .unwrap()
                        .contains("confirmed IDs 0/1"));
                }
                (
                    hex::decode(firmware["bank_reply_hex"].as_str().unwrap()).unwrap(),
                    1,
                    expected,
                )
            } else {
                let instance = spec.max_instances - 1;
                (
                    hex::decode(row["response_hex"].as_str().unwrap()).unwrap(),
                    instance,
                    row["stock_value"][usize::from(instance)].clone(),
                )
            };
            let mut rack = vec![0; 320];
            rack[0] = 0x75;
            rack[4] = 16;
            rack[8] = 9;
            rack[16] = spec.type_id;
            rack[17] = instance;
            let mut io = ReplyIo {
                replies: (0..36)
                    .map(|strip| {
                        let mut frame = vec![0; 24];
                        frame[0] = 0x75;
                        frame[4] = 16;
                        frame[8] = 25;
                        frame[12] = strip;
                        if strip == 0 {
                            frame[16] = spec.type_id;
                            frame[17] = instance;
                        }
                        ((25, strip), frame)
                    })
                    .chain([((7, spec.type_id), raw)])
                    .collect(),
                pending: VecDeque::new(),
                gets: 0,
            };
            let (tx, _) = mpsc::channel();
            let job = AfxReadJob {
                epoch: 7,
                type_id: spec.type_id,
                instance,
                deadline: Instant::now() + Duration::from_secs(6),
                cancelled: Arc::new(AtomicBool::new(false)),
                reply: tx,
            };
            let values = execute_afx_read(&core, &mut io, &mut protocol, 7, &job).unwrap();
            assert_eq!(
                serde_json::to_value(values).unwrap(),
                expected,
                "{}",
                spec.request
            );
            assert_eq!(io.gets, 37);
            assert_eq!(core.snapshot().read_hydration.afx_configs.len(), 1);
            let unloaded = AfxReadJob { instance: 0, ..job };
            if instance != 0 {
                assert!(
                    execute_afx_read(&core, &mut io, &mut protocol, 7, &unloaded)
                        .unwrap_err()
                        .contains("not loaded")
                );
                assert_eq!(io.gets, 73);
            }
        }
        let core = DaemonCore::new(schema).unwrap();
        for id in 0..=1 {
            assert!(matches!(
                parameter_plan(4, id, serde_json::json!({})).unwrap(),
                ReadPlan::Cabinet { instance, .. } if instance == id
            ));
        }
        for (tid, id) in [(3, 4), (4, 4), (63, 0), (64, 0), (77, 0)] {
            assert!(parameter_plan(tid, id, serde_json::json!({})).is_err());
        }
        assert!(core.route_afx_read(0, 46, 0).is_err());
        assert!(core.route_afx_read(u64::MAX, 46, 0).is_err());
    }
    struct Scripted {
        frames: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }
    impl QualificationIo for Scripted {
        fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
            self.writes.push(p.to_vec());
            Ok(p.len())
        }
        fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
            Ok(self.frames.pop_front())
        }
    }
    pub(super) fn setup(intent: ControlIntent) -> (DaemonCore, Protocol, Job) {
        let schema = ac_device::default_report_format_path();
        let core = DaemonCore::new(&schema).unwrap();
        // Explicit synthetic full profile for control-contract tests; this is
        // not the captured device's basic 2/2 profile.
        core.snapshot.write().read_hydration.afx_limits = Some(ac_schema::AfxLimits {
            input_channels: 4,
            slots_per_strip: 4,
            daw_channels: 32,
        });
        let (tx, _) = mpsc::channel();
        (
            core,
            Protocol::load(schema).unwrap(),
            Job {
                afx2daw_owner: None,
                epoch: 7,
                intent,
                deadline: Instant::now() + Duration::from_secs(7),
                cancelled: Arc::new(AtomicBool::new(false)),
                reply: tx,
            },
        )
    }
    fn links() -> Vec<u8> {
        let mut frame = vec![0; 320];
        frame[0] = 0x75;
        frame[4] = 16;
        frame[8] = 11;
        frame[12] = 3;
        frame
    }
    fn response(bank: u8, level: u8, record: usize) -> Vec<u8> {
        let mut r = vec![0; 320];
        r[0] = 0x75;
        r[4] = 16;
        r[8] = 4;
        r[12] = bank;
        for c in 0..33 {
            r[16 + c * 2] = if c == record { level } else { 100 };
            r[17 + c * 2] = 32;
        }
        r
    }
    #[test]
    fn all_mixer_banks_and_wire_records_verify_without_master_offset_errors() {
        for bank in 0..4 {
            for record in [0, 1, 32] {
                let intent = ControlIntent::SetMixer {
                    mixer: bank,
                    channel: record,
                    level: 71,
                    pan: 32,
                    muted: false,
                    soloed: false,
                };
                let (core, mut protocol, job) = setup(intent);
                // Use an independent fake-mode publisher to exercise real readback storage.
                *core.transport_mode.lock() = TransportMode::DeviceControl;
                *core.read_only_epoch.lock() = 7;
                {
                    let mut s = core.snapshot.write();
                    s.connected = true;
                    s.read_hydration.device_epoch = 7;
                }
                let mut io = Scripted {
                    frames: VecDeque::from([
                        response(bank, 70, record as usize),
                        response(bank, 71, record as usize),
                    ]),
                    writes: vec![],
                };
                if record > 0 {
                    io.frames.push_front(links());
                }
                let offset = usize::from(record > 0);
                let receipt = execute(&core, &mut io, &mut protocol, 7, &job, 1).unwrap();

                assert!(receipt.state_committed);
                assert_eq!(io.writes.len(), 3 + offset);
                assert_eq!(io.writes[offset][12], bank);
                let Packet::Set { body, .. } = decode_packet(&io.writes[1 + offset]).unwrap()
                else {
                    panic!("expected SET")
                };
                assert_eq!(body[0], bank);
                assert_eq!(body[1], record);
                assert_eq!(
                    core.snapshot().read_hydration.mixers[&bank][record as usize].level,
                    71
                );
            }
        }
    }
    #[test]
    fn stock_mixer_widget_ranges_reject_before_any_io() {
        let oracle: JsonValue = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/stereo_workflows_1.9.22.json"
        ))
        .unwrap();
        assert_eq!(
            oracle["mixer_ui"]["ranges"]["level"],
            serde_json::json!([0, 90])
        );
        assert_eq!(
            oracle["mixer_ui"]["ranges"]["pan"],
            serde_json::json!([2, 62])
        );
        for (level, pan, bank, channel) in [
            (91, 32, 0, 1),
            (95, 32, 0, 1),
            (97, 32, 0, 1),
            (255, 32, 0, 1),
            (0, 0, 0, 1),
            (0, 1, 0, 1),
            (0, 63, 0, 1),
            (0, 32, 4, 1),
            (0, 32, 0, 33),
        ] {
            let (core, mut protocol, job) = setup(ControlIntent::SetMixer {
                mixer: bank,
                channel,
                level,
                pan,
                muted: false,
                soloed: false,
            });
            let mut io = Scripted {
                frames: VecDeque::new(),
                writes: vec![],
            };
            assert!(plan(&job.intent).is_err());
            assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
            assert!(io.writes.is_empty());
        }
        for bank in 0..4 {
            for channel in [0, 1, 32] {
                for level in [0, 90, 96] {
                    for pan in [2, 62] {
                        assert!(plan(&ControlIntent::SetMixer {
                            mixer: bank,
                            channel,
                            level,
                            pan,
                            muted: false,
                            soloed: false
                        })
                        .is_ok());
                    }
                }
            }
        }
    }
    #[test]
    fn master_unqualified_fields_reject_after_fresh_get_before_set() {
        for bank in 0..4 {
            for (pan, muted, soloed) in [(33, false, false), (32, true, false), (32, false, true)] {
                let (core, mut protocol, job) = setup(ControlIntent::SetMixer {
                    mixer: bank,
                    channel: 0,
                    level: 71,
                    pan,
                    muted,
                    soloed,
                });
                let mut io = Scripted {
                    frames: VecDeque::from([response(bank, 70, 0)]),
                    writes: vec![],
                };
                assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
                    .unwrap_err()
                    .contains("master supports level only"));
                assert_eq!(io.writes.len(), 1);
                assert!(matches!(
                    decode_packet(&io.writes[0]).unwrap(),
                    Packet::Get { .. }
                ));
            }
        }
    }
    #[test]
    fn no_op_cancelled_and_stale_jobs_never_transmit_sets() {
        let intent = ControlIntent::SetMixer {
            mixer: 0,
            channel: 32,
            level: 70,
            pan: 32,
            muted: false,
            soloed: false,
        };
        let (core, mut protocol, mut job) = setup(intent);
        let mut io = Scripted {
            frames: VecDeque::from([links(), response(0, 70, 32)]),
            writes: vec![],
        };
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap_err()
            .contains("no SET"));
        assert_eq!(io.writes.len(), 2);
        job.epoch = 8;
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 2).is_err());
        assert_eq!(io.writes.len(), 2);
        job.epoch = 7;
        job.cancelled.store(true, Ordering::Release);
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 3).is_err());
        assert_eq!(io.writes.len(), 2);
    }
    #[test]
    fn mismatched_readback_never_publishes_a_committed_value() {
        let (core, mut protocol, job) = setup(ControlIntent::SetMixer {
            mixer: 2,
            channel: 1,
            level: 71,
            pan: 32,
            muted: false,
            soloed: false,
        });
        let mut io = Scripted {
            frames: VecDeque::from([links(), response(2, 70, 1), response(2, 70, 1)]),
            writes: vec![],
        };
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap_err()
            .contains("mismatch"));
        assert!(core.snapshot().control_readbacks.is_empty());
    }
    #[test]
    fn unauthorized_modes_and_missing_epochs_refuse_before_io() {
        let (core, _, _) = setup(ControlIntent::SetBrightness { value: 100 });
        for mode in [
            TransportMode::EncodeOnly,
            TransportMode::FakeTransport,
            TransportMode::ReadOnlyHydration,
            TransportMode::LiveWrite,
        ] {
            *core.transport_mode.lock() = mode;
            assert!(core
                .route_device_control(7, ControlIntent::SetBrightness { value: 100 })
                .is_err());
        }
    }
    #[test]
    fn invalid_or_unmapped_addresses_are_rejected_without_transport() {
        for intent in [
            ControlIntent::RecallPreset { preset: 0 },
            ControlIntent::SetPreType {
                channel: 0,
                pre_type: 15,
            },
            ControlIntent::SetReverbSend {
                mixer_id: 0,
                channel: 17,
                level: 1,
                pan: 32,
                muted: false,
                soloed: false,
            },
            ControlIntent::SetReverbConfig {
                mixer_id: 1,
                room_size: 1,
                color: 1,
                predelay: 1,
                density: 1,
                early_ref_gain: 1,
                late_ref_delay: 1,
                richness: 1,
                reverb_time: 1,
                reverb_level: 1,
                on: false,
            },
        ] {
            assert!(plan(&intent).is_err());
        }
    }
    struct OnWrite {
        responses: VecDeque<Option<Vec<u8>>>,
        pending: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }
    impl OnWrite {
        fn new(responses: impl IntoIterator<Item = Option<Vec<u8>>>) -> Self {
            Self {
                responses: responses.into_iter().collect(),
                pending: VecDeque::new(),
                writes: vec![],
            }
        }
        fn sets(&self) -> usize {
            self.writes
                .iter()
                .filter(|p| matches!(decode_packet(p), Ok(Packet::Set { .. })))
                .count()
        }
    }
    impl QualificationIo for OnWrite {
        fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
            self.writes.push(p.to_vec());
            if let Some(Some(frame)) = self.responses.pop_front() {
                self.pending.push_back(frame);
            }
            Ok(p.len())
        }
        fn read_timeout(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<Vec<u8>>, ac_device::HidError> {
            if self.pending.is_empty() {
                std::thread::sleep(timeout.min(Duration::from_millis(1)));
            }
            Ok(self.pending.pop_front())
        }
    }
    fn afx_links(linked: bool) -> Vec<u8> {
        let mut link = links();
        link[12] = 4;
        link[16] = u8::from(linked);
        link
    }
    fn afx_strip(strip: u8, slots: [u8; 4]) -> Vec<u8> {
        let mut frame = vec![0; 24];
        frame[0] = 0x75;
        frame[4] = 16;
        frame[8] = 25;
        frame[12] = strip;
        frame[16..20].copy_from_slice(&slots);
        frame
    }
    // Strips 0 and 1 as given; every later strip is empty.
    fn afx_rack(first: [u8; 4], second: [u8; 4]) -> Vec<Option<Vec<u8>>> {
        (0..36)
            .map(|strip| {
                Some(afx_strip(
                    strip,
                    match strip {
                        0 => first,
                        1 => second,
                        _ => [0; 4],
                    },
                ))
            })
            .collect()
    }
    fn amp_bank() -> (Vec<u8>, BTreeMap<String, i64>) {
        let fixture: JsonValue = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_amp_bank_1.9.22.json"
        ))
        .unwrap();
        let example = &fixture["recorded_examples"][0];
        let mut values = BTreeMap::new();
        for (name, _, _, _) in crate::afx_registry::afx_fields("guitar_amp").unwrap() {
            let fields = &example["expected_prefix_records"][1]["fields"];
            values.insert((*name).into(), fields[*name].as_i64().unwrap());
        }
        (
            hex::decode(example["response_hex"].as_str().unwrap()).unwrap(),
            values,
        )
    }
    fn amp_gain(before: &[u8], gain: u8) -> (Vec<u8>, ControlIntent) {
        let mut after = before.to_vec();
        after[35] = gain;
        let (_, mut values) = amp_bank();
        values.insert("gain".into(), i64::from(gain));
        (
            after,
            ControlIntent::SetAfxConf {
                plugin: "guitar_amp".into(),
                inst_id: 1,
                values,
            },
        )
    }
    fn amp_setup(intent: ControlIntent) -> (DaemonCore, Protocol, Job) {
        let (core, protocol, job) = setup(intent);
        *core.transport_mode.lock() = TransportMode::DeviceControl;
        *core.read_only_epoch.lock() = 7;
        {
            let mut snapshot = core.snapshot.write();
            snapshot.connected = true;
            snapshot.read_hydration.device_epoch = 7;
        }
        (core, protocol, job)
    }
    // One write against an unknown rack, which has to read all 36 strips.
    fn first_amp_write(
        first: [u8; 4],
        second: [u8; 4],
    ) -> (DaemonCore, Protocol, Vec<u8>, OnWrite) {
        let (before, _) = amp_bank();
        let (after, intent) = amp_gain(&before, before[35] - 1);
        let (core, mut protocol, job) = amp_setup(intent);
        let mut io = OnWrite::new(
            [Some(afx_links(false))]
                .into_iter()
                .chain(afx_rack(first, second))
                .chain([Some(before.clone()), None, Some(after.clone())]),
        );
        let receipt = execute(&core, &mut io, &mut protocol, 7, &job, 1).unwrap();
        assert!(receipt.state_committed);
        (core, protocol, after, io)
    }
    #[test]
    fn loaded_amp_id_one_is_verified_from_its_own_bank_record_and_preserves_id_zero() {
        let (before, _) = amp_bank();
        let (core, _, _, io) = first_amp_write([3, 0, 3, 1], [0; 4]);
        assert_eq!(io.writes.len(), 40);
        let Packet::Set { body, .. } = decode_packet(&io.writes[38]).unwrap() else {
            panic!("expected amp SET")
        };
        assert_eq!(body[0], 3);
        assert_eq!(body[1], 1);
        let snap = core.snapshot();
        assert_eq!(snap.read_hydration.afx_configs["3#0"]["gain"], before[18]);
        assert_eq!(
            snap.read_hydration.afx_configs["3#1"]["gain"],
            before[35] - 1
        );
    }
    #[test]
    fn afx_write_on_a_known_rack_rereads_only_the_strip_it_depends_on() {
        let (core, mut protocol, bank, _) = first_amp_write([3, 0, 3, 1], [0; 4]);
        let (after, intent) = amp_gain(&bank, bank[35] - 1);
        let (_, _, job) = amp_setup(intent);
        let mut io = OnWrite::new([
            Some(afx_links(false)),
            Some(afx_strip(0, [3, 0, 3, 1])),
            Some(bank),
            None,
            Some(after.clone()),
        ]);
        let receipt = execute(&core, &mut io, &mut protocol, 7, &job, 2).unwrap();
        assert!(receipt.state_committed);
        assert_eq!(io.writes.len(), 5);
        assert!(matches!(
            decode_packet(&io.writes[3]).unwrap(),
            Packet::Set { .. }
        ));
        assert_eq!(
            core.snapshot().read_hydration.afx_configs["3#1"]["gain"],
            after[35]
        );
    }
    #[test]
    fn afx_write_refuses_when_its_strip_no_longer_holds_the_instance() {
        let (core, mut protocol, bank, _) = first_amp_write([3, 0, 3, 1], [0; 4]);
        let (_, intent) = amp_gain(&bank, bank[35] - 1);
        let (_, _, job) = amp_setup(intent);
        let mut io = OnWrite::new(
            [Some(afx_links(false)), Some(afx_strip(0, [0; 4]))]
                .into_iter()
                .chain(afx_rack([0; 4], [0; 4])),
        );
        let error = execute(&core, &mut io, &mut protocol, 7, &job, 2).unwrap_err();
        assert!(error.contains("not loaded"), "{error}");
        assert_eq!(io.sets(), 0);
        // The change is confirmed by a full read before the write is refused.
        assert_eq!(io.writes.len(), 38);
    }
    #[test]
    fn linked_afx_write_rereads_the_neighbour_and_refuses_if_it_changed() {
        let (core, mut protocol, bank, _) = first_amp_write([3, 1, 0, 0], [3, 0, 0, 0]);
        let (_, intent) = amp_gain(&bank, bank[35] - 1);
        let (_, _, job) = amp_setup(intent);
        let mut io = OnWrite::new(
            [
                Some(afx_links(true)),
                Some(afx_strip(0, [3, 1, 0, 0])),
                Some(afx_strip(1, [0; 4])),
            ]
            .into_iter()
            .chain(afx_rack([3, 1, 0, 0], [0; 4]))
            .chain([Some(bank.clone())]),
        );
        let error = execute(&core, &mut io, &mut protocol, 7, &job, 2).unwrap_err();
        assert!(error.contains("linked AFX identity mismatch"), "{error}");
        assert_eq!(io.sets(), 0);
        for (write, strip) in [(1, 0), (2, 1)] {
            let Packet::Get { ext3, .. } = decode_packet(&io.writes[write]).unwrap() else {
                panic!("expected strip GET")
            };
            assert_eq!(ext3, strip);
        }
    }
    #[test]
    fn linked_mixer_updates_both_records_and_preserves_partner_pan() {
        let (core, mut protocol, job) = setup(ControlIntent::SetMixer {
            mixer: 0,
            channel: 1,
            level: 71,
            pan: 34,
            muted: false,
            soloed: false,
        });
        *core.transport_mode.lock() = TransportMode::DeviceControl;
        *core.read_only_epoch.lock() = 7;
        {
            let mut s = core.snapshot.write();
            s.connected = true;
            s.read_hydration.device_epoch = 7;
        }
        let mut linked = links();
        linked[16] = 1;
        let mut after = response(0, 71, 1);
        after[19] = 34;
        after[20] = 71;
        let mut io = Scripted {
            frames: VecDeque::from([linked, response(0, 70, 1), after]),
            writes: vec![],
        };
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(io.writes.len(), 5);
        let Packet::Set { body, .. } = decode_packet(&io.writes[3]).unwrap() else {
            panic!("expected partner SET")
        };
        assert_eq!(body, vec![0, 2, 71, 32]);
        let state = core.snapshot();
        assert_eq!(state.read_hydration.mixers[&0][1].pan, 34);
        assert_eq!(state.read_hydration.mixers[&0][2].pan, 32);
        assert_eq!(state.read_hydration.mixers[&0][2].level, 71);
    }
    #[test]
    fn brightness_rounding_records_observed_value_instead_of_requested_value() {
        let (core, mut protocol, job) = setup(ControlIntent::SetBrightness { value: 100 });
        let capture =
            include_str!("../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl");
        let raw = capture
            .lines()
            .skip(1)
            .find_map(|line| {
                let row: JsonValue = serde_json::from_str(line).unwrap();
                let raw = hex::decode(row["hex"].as_str().unwrap()).unwrap();
                (raw[0] == 0x73).then_some(raw)
            })
            .unwrap();
        let ac_device::CyclicEvent::MainStatus(event) =
            ac_device::decode_cyclic_event(&protocol, &raw).unwrap()
        else {
            panic!("main status")
        };
        let mut fields = event.decoded;
        let mut frame = |brightness| {
            fields.insert("brightness".into(), SchemaValue::UInt(brightness));
            let mut r = vec![0; 16];
            r[0] = 0x73;
            r.extend(
                ac_schema::encode_fields(protocol.format.cyclic_fields(0x73).unwrap(), &fields)
                    .unwrap(),
            );
            r.resize(320, 0);
            r
        };
        let mut io = Scripted {
            frames: VecDeque::from([frame(255), frame(99)]),
            writes: vec![],
        };
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(
            core.snapshot().control_readbacks["set_brightness"].fields["brightness"],
            99
        );
    }
    fn trim_frame(id: u8, mode: u8, levels: [u16; 4]) -> Vec<u8> {
        let mut raw = vec![0; 320];
        raw[0] = 0x75;
        raw[4] = 16;
        raw[8] = 14;
        raw[16] = id;
        raw[17] = mode;
        for (i, v) in levels.iter().enumerate() {
            raw[18 + i * 2] = (v / 100) as u8;
            raw[19 + i * 2] = (v % 100) as u8;
        }
        raw
    }
    #[test]
    fn original_stock_trim_and_meter_wire_vectors_match() {
        let fixture: JsonValue = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/trim_meter_1.9.22.json"
        ))
        .unwrap();
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        for row in fixture["trim_set_vectors"].as_array().unwrap() {
            let levels = serde_json::from_value(row["levels_centi_db"].clone()).unwrap();
            let (name, values) = intent_values(ControlIntent::SetLineOutTrim {
                control: row["control"].as_u64().unwrap() as u8,
                levels_centi_db: levels,
            })
            .unwrap();
            assert_eq!(
                hex::encode(protocol.encode_set_named(&name, &values).unwrap()),
                row["logical_hex"].as_str().unwrap()
            );
        }
        for row in fixture["meter_set_vectors"].as_array().unwrap() {
            let (name, values) = intent_values(ControlIntent::SetMeterSource {
                bank: 0,
                source: row["source"].as_u64().unwrap() as u8,
            })
            .unwrap();
            assert_eq!(
                hex::encode(protocol.encode_set_named(&name, &values).unwrap()),
                row["logical_hex"].as_str().unwrap()
            );
        }
        for intent in [
            ControlIntent::SetMeterSource {
                bank: 0,
                source: 23,
            },
            ControlIntent::SetMeterSource {
                bank: 1,
                source: 19,
            },
            ControlIntent::SetMeterSource { bank: 2, source: 0 },
            ControlIntent::SetLineOutTrim {
                control: 2,
                levels_centi_db: [0; 4],
            },
            ControlIntent::SetLineOutTrim {
                control: 1,
                levels_centi_db: [601; 4],
            },
        ] {
            assert!(intent_values(intent.clone()).is_err());
            assert!(plan(&intent).is_err());
        }
    }
    #[test]
    fn trims_require_the_line_output_baseline_and_exact_four_channel_feedback() {
        for (id, after, success) in [
            (1, [10, 125, 300, 599], true),
            (2, [10, 125, 300, 599], false),
            (1, [10, 125, 301, 599], false),
        ] {
            let (core, mut protocol, job) = setup(ControlIntent::SetLineOutTrim {
                control: 1,
                levels_centi_db: [10, 125, 300, 599],
            });
            *core.transport_mode.lock() = TransportMode::DeviceControl;
            *core.read_only_epoch.lock() = 7;
            {
                let mut s = core.snapshot.write();
                s.connected = true;
                s.read_hydration.device_epoch = 7;
            }
            let mut io = Scripted {
                frames: VecDeque::from([trim_frame(id, 0, [100; 4]), trim_frame(1, 1, after)]),
                writes: vec![],
            };
            let result = execute(&core, &mut io, &mut protocol, 7, &job, 1);
            assert_eq!(result.is_ok(), success, "{result:?}");
            assert_eq!(
                io.writes.iter().filter(|p| p[0] == 0x70).count(),
                usize::from(id == 1)
            );
            if success {
                assert_eq!(
                    core.snapshot()
                        .read_hydration
                        .trim_configs
                        .as_ref()
                        .unwrap()[0]
                        .levels[1]
                        .fract,
                    25
                );
            } else {
                assert!(core.snapshot().control_readbacks.is_empty());
            }
        }
    }
    #[test]
    fn job_settles_before_reply_and_only_meter_rotation_leaves_no_doubt() {
        for (intent, latches) in [
            (
                ControlIntent::SetMeterSource {
                    bank: 0,
                    source: 14,
                },
                false,
            ),
            (ControlIntent::SetBrightness { value: 3 }, true),
        ] {
            let (core, _, job) = setup(intent);
            let (_, mut guards) = OwnerJob::admit(&core, OwnerJobKind::Control(job))
                .unwrap()
                .into_parts();
            let io = guards.mutation_context().unwrap();
            io.before_set(7).unwrap();
            io.after_set(false);
            assert_eq!(core.session_activity.summary().unsettled_mutations, 1);
            guards.settle_mutation();
            let summary = core.session_activity.summary();
            assert_eq!(summary.unsettled_mutations, 0);
            assert_eq!(summary.uncertain_since_revision.is_some(), latches);
            assert!(io.before_set(7).is_err());
        }
    }
    #[test]
    fn meter_source_waits_for_current_cyclic_feedback_without_retransmitting() {
        meter_source_confirms(0, 14);
    }
    fn meter_source_confirms(bank: u8, source: u8) {
        let (core, mut protocol, job) = setup(ControlIntent::SetMeterSource { bank, source });
        let capture =
            include_str!("../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl");
        let raw = capture
            .lines()
            .skip(1)
            .find_map(|line| {
                let row: JsonValue = serde_json::from_str(line).unwrap();
                let raw = hex::decode(row["hex"].as_str().unwrap()).unwrap();
                (raw[0] == 0x73).then_some(raw)
            })
            .unwrap();
        let ac_device::CyclicEvent::MainStatus(event) =
            ac_device::decode_cyclic_event(&protocol, &raw).unwrap()
        else {
            panic!("main")
        };
        let mut fields = event.decoded;
        let mut frame = |selected| {
            let mut banks = vec![u(0); 4];
            banks[usize::from(bank)] = u(selected);
            fields.insert("pm_bank_src".into(), SchemaValue::Array(banks));
            let mut r = vec![0; 16];
            r[0] = 0x73;
            r.extend(
                ac_schema::encode_fields(protocol.format.cyclic_fields(0x73).unwrap(), &fields)
                    .unwrap(),
            );
            r.resize(320, 0);
            r
        };
        let mut io = Scripted {
            frames: VecDeque::from([frame(0), frame(0), frame(source)]),
            writes: vec![],
        };
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(io.writes.len(), 1);
        assert_eq!(
            core.snapshot().control_readbacks["set_peak_source"].fields["source_id"],
            u64::from(source)
        );
    }
    #[test]
    fn stock_factory_compressor_binder_keeps_microsecond_timing_values() {
        let data: JsonValue = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/stock_sessions_1.9.22.json"
        ))
        .unwrap();
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        let rows = data["memento_vectors"]["compressor_stock_binder"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 8);
        for row in rows {
            let values: BTreeMap<String, i64> = row["values"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "type_id" | "inst_id"))
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_i64()
                            .unwrap_or_else(|| i64::from(v.as_bool().unwrap())),
                    )
                })
                .collect();
            let (name, wire) = intent_values(ControlIntent::SetAfxConf {
                plugin: "compressor".into(),
                inst_id: 0,
                values: values.clone(),
            })
            .unwrap();
            assert_eq!(
                hex::encode(protocol.encode_set_named(&name, &wire).unwrap()),
                row["logical_hex"].as_str().unwrap()
            );
            assert!(values["attack"] > 255 && values["release"] > 255);
            for (field, value) in [
                ("attack", 99),
                ("attack", 150001),
                ("release", 999),
                ("release", 600001),
            ] {
                let mut bad = values.clone();
                bad.insert(field.into(), value);
                assert!(intent_values(ControlIntent::SetAfxConf {
                    plugin: "compressor".into(),
                    inst_id: 0,
                    values: bad
                })
                .is_err());
            }
        }
    }
}

#[cfg(test)]
#[path = "device_control/cabinet_tests.rs"]
mod cabinet_tests;

#[cfg(test)]
mod settings_tests;

mod afx_link;

#[cfg(test)]
mod afx_link_tests;
