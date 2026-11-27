//! Patchbay entry edits merge on the sole owner, never against a UI bank copy.
use super::*;
use ac_ipc::{ReadHydration, RoutingChange, RoutingSource};

pub(super) fn validate(bank: u8, changes: &[RoutingChange]) -> Result<(), String> {
    let width = ac_proto::addressing::routing_destination_width(bank)?;
    if changes.is_empty() || changes.len() > width {
        return Err(
            "routing edit requires 1..destination-width changes; no SET transmitted".into(),
        );
    }
    let mut entries = std::collections::BTreeSet::new();
    let mut assignments = vec![(0, 0); 32];
    for change in changes {
        let entry = usize::from(change.entry_index);
        if entry >= width || !entries.insert(entry) {
            return Err("invalid or duplicate routing edit entry; no SET transmitted".into());
        }
        assignments[entry] = (change.in_periph_id, change.in_chann);
    }
    ac_proto::addressing::validate_routing_bank(bank, &assignments)
}

fn check(core: &DaemonCore, epoch: u64, job: &Job) -> Result<(), String> {
    let s = core.snapshot();
    if epoch == 0
        || job.epoch != epoch
        || s.device_epoch != epoch
        || !s.connected
        || !s.writes_enabled
        || s.transport_mode != "device_control"
        || s.read_hydration.progress.phase != ac_ipc::HydrationPhase::Ready
        || job.cancelled.load(Ordering::Acquire)
        || Instant::now() >= job.deadline
    {
        return Err("routing edit expired; refresh required".into());
    }
    if s.decoded_0x73
        .as_ref()
        .and_then(|v| v.get("power_on"))
        .and_then(JsonValue::as_u64)
        == Some(0)
    {
        return Err("routing edit interrupted by standby; refresh required".into());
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
    bank: u8,
) -> Result<(), String> {
    check(core, epoch, job)?;
    let target = ReadTarget::Routing(bank);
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

// The original stock routing controller takes ADAT enablement from cyclic
// status. Only interactive ADAT edits require it; deliberate whole-bank session
// recovery retains its separate contract for inactive saved observations.
fn adat_count<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &Protocol,
    epoch: u64,
    job: &Job,
) -> Result<u64, String> {
    check(core, epoch, job)?;
    io.drain_pending().map_err(|e| e.to_string())?;
    let deadline = job.deadline.min(Instant::now() + Duration::from_secs(2));
    while Instant::now() < deadline {
        check(core, epoch, job)?;
        if let Some(frame) = io
            .read_timeout(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(10)),
            )
            .map_err(|e| e.to_string())?
        {
            io.forward_unsolicited(&frame);
            if let Ok(ac_device::CyclicEvent::MainStatus(event)) =
                ac_device::decode_cyclic_event(protocol, &frame)
            {
                let cyclic = schema_object_to_json(&event.decoded);
                if cyclic["power_on"].as_u64() != Some(1) {
                    return Err("routing edit requires awake ADAT status".into());
                }
                return cyclic["adat_avail_channels"]
                    .as_u64()
                    .filter(|v| *v <= 8)
                    .ok_or_else(|| "invalid ADAT channel availability; refresh required".into());
            }
        }
    }
    Err("fresh ADAT channel availability timed out".into())
}

struct InvalidateOnFailure<'a> {
    core: &'a DaemonCore,
    epoch: u64,
    bank: u8,
    armed: bool,
}
impl Drop for InvalidateOnFailure<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = *self.core.snapshot().read_hydration;
            if state.device_epoch == self.epoch {
                state.routing_banks.remove(&self.bank);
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
    let ControlIntent::EditRouting { bank_idx, changes } = &job.intent else {
        return Err("routing edit requires a typed partial intent; no SET transmitted".into());
    };
    let bank = *bank_idx;
    validate(bank, changes)?;
    check(core, epoch, job)?;
    let mut state = *core.snapshot().read_hydration;
    // A failed initial read also retires a bank previously shown by the UI.
    let mut invalidation = InvalidateOnFailure {
        core,
        epoch,
        bank,
        armed: true,
    };
    read(core, io, protocol, &mut state, epoch, job, bank)?;
    let before = state
        .routing_banks
        .get(&bank)
        .filter(|v| v.len() == 64)
        .ok_or("complete routing baseline missing; no SET transmitted")?;
    let mut expected = before.clone();
    for change in changes {
        expected[usize::from(change.entry_index)] = RoutingSource {
            in_periph_id: change.in_periph_id,
            in_chann: change.in_chann,
        };
    }
    if &expected == before {
        core.publish_read_hydration(state)?;
        invalidation.armed = false;
        return Err("control already has this value; no SET transmitted".into());
    }
    let needs_adat = bank == 7 || changes.iter().any(|c| c.in_periph_id == 2);
    let count = if needs_adat {
        let count = adat_count(core, io, protocol, epoch, job)?;
        if changes.iter().any(|c| {
            (bank == 7 && u64::from(c.entry_index) >= count)
                || (c.in_periph_id == 2 && u64::from(c.in_chann) >= count)
        }) {
            return Err("ADAT channel unavailable; no SET transmitted".into());
        }
        Some(count)
    } else {
        None
    };
    let (name, values) = intent_values(ControlIntent::SetRouting {
        bank_idx: bank,
        assignments: expected
            .iter()
            .take(32)
            .map(|r| (r.in_periph_id, r.in_chann))
            .collect(),
    })?;
    let logical = protocol
        .encode_set_named(&name, &values)
        .map_err(|e| e.to_string())?;
    let report = ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?;
    check(core, epoch, job)?;
    core.authorize_afx2daw(job, &state)?;
    if io.write_report(&report).map_err(|e| e.to_string())? != report.len() {
        return Err("short routing SET write; refresh required".into());
    }
    read(core, io, protocol, &mut state, epoch, job, bank)?;
    if state.routing_banks.get(&bank) != Some(&expected) {
        return Err("routing readback or unedited entry/tail preservation mismatch".into());
    }
    if let Some(before) = count {
        if adat_count(core, io, protocol, epoch, job)? != before {
            return Err("ADAT availability changed during routing edit; refresh required".into());
        }
    }
    check(core, epoch, job)?;
    core.publish_read_hydration(state)?;
    let receipt = ControlReceipt {
        name,
        encoded_hex: hex::encode(logical),
        supporting_encoded_hex: vec![],
        transmitted: true,
        state_committed: true,
        reason: "routing edits confirmed; all unedited entries and tails preserved".into(),
        operation_id: revision,
        device_epoch: epoch,
        stage: ReceiptStage::StateCommitted,
        readback_revision: Some(revision),
        expected_response: Some(format!("get_routing#{bank}")),
        failure_stage: None,
    };
    receipt.assert_consistent().map_err(|e| e.to_string())?;
    let mut fields = schema_fields_to_json(&values);
    fields.insert(
        "edited_entries".into(),
        serde_json::to_value(changes).map_err(|e| e.to_string())?,
    );
    core.hydrate_control_readback(&format!("set_routing#{bank}"), &receipt, fields);
    invalidation.armed = false;
    Ok(receipt)
}
