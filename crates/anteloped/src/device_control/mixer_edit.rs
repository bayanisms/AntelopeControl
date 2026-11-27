//! Interactive edits preserve unedited fields from a fresh, sole-owner GET.
use super::*;
use ac_ipc::{MixerEdit, MixerRecord, ReadHydration};

pub(super) fn validate(mixer: u8, channel: u8, changes: &MixerEdit) -> Result<(), String> {
    ac_proto::addressing::MixerAddress::new(mixer, channel)?;
    if changes == &MixerEdit::default()
        || changes.level.is_some_and(|v| v > 90 && v != 96)
        || changes.pan.is_some_and(|v| !(2..=62).contains(&v))
        || (channel == 0
            && (changes.pan.is_some() || changes.mute.is_some() || changes.solo.is_some()))
    {
        return Err(
            "invalid mixer field edit; master supports level only; no SET transmitted".into(),
        );
    }
    Ok(())
}

fn check(core: &DaemonCore, epoch: u64, job: &Job) -> Result<(), String> {
    let snapshot = core.snapshot();
    if epoch == 0
        || job.epoch != epoch
        || snapshot.device_epoch != epoch
        || !snapshot.connected
        || !snapshot.writes_enabled
        || snapshot.transport_mode != "device_control"
        || job.cancelled.load(Ordering::Acquire)
        || Instant::now() >= job.deadline
    {
        return Err("mixer field operation expired; refresh required".into());
    }
    if snapshot
        .decoded_0x73
        .as_ref()
        .and_then(|v| v.get("power_on"))
        .and_then(JsonValue::as_u64)
        == Some(0)
    {
        return Err("mixer field operation interrupted by standby; refresh required".into());
    }
    Ok(())
}

fn read<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ReadHydration,
    epoch: u64,
    job: &Job,
    target: ReadTarget,
) -> Result<(), String> {
    check(core, epoch, job)?;
    state.errors.remove(&target.key());
    hydrate_read_domains(
        io,
        protocol,
        state,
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
    check(core, epoch, job)
}

fn apply(record: &mut MixerRecord, changes: &MixerEdit, include_pan: bool) {
    if let Some(value) = changes.level {
        record.level = value;
    }
    if let Some(value) = changes.pan.filter(|_| include_pan) {
        record.pan = value;
    }
    if let Some(value) = changes.mute {
        record.mute = value;
    }
    if let Some(value) = changes.solo {
        record.solo = value;
    }
}

struct InvalidateOnFailure<'a> {
    core: &'a DaemonCore,
    epoch: u64,
    mixer: u8,
    armed: bool,
}
impl Drop for InvalidateOnFailure<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = *self.core.snapshot().read_hydration;
            if state.device_epoch == self.epoch {
                state.mixers.remove(&self.mixer);
                let _ = self.core.publish_read_hydration(state);
            }
        }
    }
}

pub(super) fn execute<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
) -> Result<ControlReceipt, String> {
    let ControlIntent::EditMixer {
        mixer,
        channel,
        changes,
    } = &job.intent
    else {
        return Err("mixer edit requires a typed field intent; no SET transmitted".into());
    };
    validate(*mixer, *channel, changes)?;
    check(core, epoch, job).map_err(|e| format!("{e}; no SET transmitted"))?;
    let mut state = *core.snapshot().read_hydration;
    let link_target = ReadTarget::StereoLinks(crate::hydration::LinkGroup::Mixer);
    if *channel > 0 {
        read(
            core,
            io,
            protocol,
            &mut state,
            epoch,
            job,
            link_target.clone(),
        )?;
    }
    read(
        core,
        io,
        protocol,
        &mut state,
        epoch,
        job,
        ReadTarget::Mixer(*mixer),
    )?;
    let before = state
        .mixers
        .get(mixer)
        .filter(|v| v.len() == 33)
        .ok_or("complete mixer baseline missing; no SET transmitted")?;
    let mut expected = before.clone();
    apply(&mut expected[usize::from(*channel)], changes, true);
    let before_links = state.stereo_links.get("mixer").cloned();
    let shared = changes.level.is_some() || changes.mute.is_some() || changes.solo.is_some();
    let buddy = if *channel > 0 {
        let links = before_links
            .as_ref()
            .filter(|v| v.len() == 64)
            .ok_or("complete mixer links missing; no SET transmitted")?;
        let index = usize::from(*mixer) * 16 + (usize::from(*channel) - 1) / 2;
        (links[index] && shared).then_some(((*channel - 1) ^ 1) + 1)
    } else {
        None
    };
    if let Some(buddy) = buddy {
        apply(&mut expected[usize::from(buddy)], changes, false);
    }
    if &expected == before {
        // A no-op can still discover newer observations than the UI cache.
        check(core, epoch, job)?;
        core.publish_read_hydration(state)?;
        return Err("control already has this value; no SET transmitted".into());
    }
    let mut channels = vec![*channel];
    if let Some(buddy) = buddy.filter(|id| expected[usize::from(*id)] != before[usize::from(*id)]) {
        channels.push(buddy);
    }
    // Encode only after fresh reads. Unknown, unedited raw bytes remain exact.
    let packets = channels
        .iter()
        .map(|channel| {
            let record = &expected[usize::from(*channel)];
            let (name, values) = intent_values(ControlIntent::SetMixer {
                mixer: *mixer,
                channel: *channel,
                level: record.level,
                pan: record.pan,
                muted: record.mute,
                soloed: record.solo,
            })?;
            let logical = protocol
                .encode_set_named(&name, &values)
                .map_err(|e| e.to_string())?;
            let report = ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?;
            Ok::<_, String>((logical, report, values))
        })
        .collect::<Result<Vec<_>, _>>()?;
    check(core, epoch, job)?;
    core.authorize_afx2daw(job, &state)?;
    // Keep the last confirmed observation during a healthy write, so polling
    // cannot detach a held control. Any failed/partial write retires that bank
    // before the worker reports failure; only complete verification publishes.
    let mut invalidation = InvalidateOnFailure {
        core,
        epoch,
        mixer: *mixer,
        armed: true,
    };
    for (_, report, _) in &packets {
        check(core, epoch, job)?;
        if io.write_report(report).map_err(|e| e.to_string())? != report.len() {
            return Err("short mixer field SET write; refresh required".into());
        }
    }
    read(
        core,
        io,
        protocol,
        &mut state,
        epoch,
        job,
        ReadTarget::Mixer(*mixer),
    )?;
    if state.mixers.get(mixer) != Some(&expected) {
        return Err("mixer field readback or unedited/sibling preservation mismatch".into());
    }
    if *channel > 0 {
        read(core, io, protocol, &mut state, epoch, job, link_target)?;
        if state.stereo_links.get("mixer") != before_links.as_ref() {
            return Err("mixer links changed during field edit; refresh required".into());
        }
    }
    check(core, epoch, job)?;
    core.publish_read_hydration(state)?;
    let receipt = ControlReceipt {
        name: "set_mixer".into(),
        encoded_hex: hex::encode(&packets[0].0),
        supporting_encoded_hex: packets.iter().skip(1).map(|p| hex::encode(&p.0)).collect(),
        transmitted: true,
        state_committed: true,
        reason:
            "mixer edits confirmed; complete bank preserves unedited fields and sibling records"
                .into(),
        operation_id: revision,
        device_epoch: epoch,
        stage: ReceiptStage::StateCommitted,
        readback_revision: Some(revision),
        expected_response: Some(if *channel == 0 {
            format!("get_mixer#{mixer}")
        } else {
            format!("get_mixer#{mixer} + get_mixer_links")
        }),
        failure_stage: None,
    };
    receipt.assert_consistent().map_err(|e| e.to_string())?;
    let mut fields = schema_fields_to_json(&packets[0].2);
    fields.insert(
        "edited_fields".into(),
        serde_json::to_value(changes).map_err(|e| e.to_string())?,
    );
    core.hydrate_control_readback(&format!("set_mixer#{mixer}:{channel}"), &receipt, fields);
    invalidation.armed = false;
    Ok(receipt)
}
