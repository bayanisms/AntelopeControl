//! Stock AFX pair switch. Chain cloning is explicit and precedes linking.
use super::*;
use ac_ipc::ReadHydration;
use std::collections::BTreeSet;
fn check(job: &Job, epoch: u64) -> Result<(), String> {
    if job.epoch != epoch || job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline
    {
        return Err("expired AFX link transaction".into());
    }
    Ok(())
}
fn read_links<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ReadHydration,
    epoch: u64,
    job: &Job,
) -> Result<Vec<bool>, String> {
    check(job, epoch)?;
    let target = ReadTarget::StereoLinks(crate::hydration::LinkGroup::Afx);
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
    state
        .stereo_links
        .get("afx")
        .filter(|v| v.len() == 18)
        .cloned()
        .ok_or_else(|| "AFX link baseline missing; no SET transmitted".into())
}
fn pair_configs<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ReadHydration,
    epoch: u64,
    job: &Job,
    first: u8,
) -> Result<BTreeMap<String, BTreeMap<String, JsonValue>>, String> {
    let identities: Vec<_> = [first, first + 1]
        .into_iter()
        .flat_map(|id| state.afx_strips[&id].clone())
        .filter(|s| s.type_id != 0)
        .collect();
    let mut bank_reads = BTreeSet::new();
    for slot in &identities {
        check(job, epoch)?;
        let mapping = parameter_plan(slot.type_id, slot.inst, JsonValue::Null)
            .map_err(|e| format!("{e}; no SET transmitted"))?;
        // Both verified positions arrive in one amp/cabinet bank response.
        // Their readers deliberately observe a full two-second duplicate window.
        if !matches!(slot.type_id, 3 | 4) || bank_reads.insert(slot.type_id) {
            fresh(io, protocol, state, epoch, &mapping)?;
        }
    }
    let mut result = BTreeMap::new();
    for slot in identities {
        let key = format!("{}#{}", slot.type_id, slot.inst);
        let config = state
            .afx_configs
            .get(&key)
            .ok_or("AFX link config missing")?;
        if !matches!(
            config.get("enabled").and_then(JsonValue::as_u64),
            Some(0 | 1)
        ) {
            return Err("unknown AFX enabled byte".into());
        }
        result.insert(key, config.clone());
    }
    Ok(result)
}
pub(super) fn execute<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
) -> Result<ControlReceipt, String> {
    execute_inner(core, io, protocol, epoch, job, revision, false)
}

/// Exact owned empty pairs need no parameter clone comparison. Refresh their
/// addressed orders and all links; preserve the full post-SET rack checks.
pub(super) fn execute_owned_empty<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
) -> Result<ControlReceipt, String> {
    execute_inner(core, io, protocol, epoch, job, revision, true)
}

fn execute_inner<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
    owned_empty: bool,
) -> Result<ControlReceipt, String> {
    let ControlIntent::SetStereoLink {
        family,
        record,
        linked,
    } = &job.intent
    else {
        unreachable!()
    };
    if family != "afx" || *record >= 18 {
        return Err("unmapped AFX pair; no SET transmitted".into());
    }
    require_awake(core, &job.intent)?;
    check(job, epoch)?;
    let mut state = *core.snapshot().read_hydration;
    if owned_empty {
        let key = job
            .afx2daw_owner
            .ok_or("empty-pair link requires channel ownership; no SET transmitted")?;
        if key.device_epoch != epoch
            || key.width != 2
            || key.master != record * 2
            || key.master < 4
            || state.device_epoch != epoch
            || !(0..36).all(|strip| state.afx_addressed.contains(&strip))
            || state.errors.contains_key("get_afx_order")
        {
            return Err("empty-pair addressed baseline is incomplete; no SET transmitted".into());
        }
        core.authorize_afx2daw(job, &state)?;
        for strip in key.master..key.master + 2 {
            let target = ReadTarget::AfxStrip(strip);
            hydrate_read_domains(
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
            if state.errors.contains_key(&target.key())
                || state
                    .afx_strips
                    .get(&strip)
                    .is_none_or(|slots| slots.len() != 4 || slots.iter().any(|s| s.type_id != 0))
            {
                return Err("owned stereo pair is not freshly empty; no SET transmitted".into());
            }
        }
    } else {
        read_rack(io, protocol, &mut state, epoch, job.deadline)?;
    }
    let before_rack = state.afx_strips.clone();
    let mut used = BTreeSet::new();
    for slots in state.afx_strips.values() {
        let count = slots.iter().take_while(|s| s.type_id != 0).count();
        if slots.len() != 4
            || slots[count..].iter().any(|s| s.type_id != 0)
            || slots
                .iter()
                .filter(|s| s.type_id != 0)
                .any(|s| !used.insert((s.type_id, s.inst)))
        {
            return Err("AFX rack has holes or shared identities; no SET transmitted".into());
        }
    }
    let mut expected_links = read_links(io, protocol, &mut state, epoch, job)?;
    if expected_links[usize::from(*record)] == *linked {
        return Err("AFX link already has this value; no SET transmitted".into());
    }
    let first = record * 2;
    if *linked {
        for strip in [first, first + 1] {
            crate::afx_rack_control::require_profile(
                &state,
                epoch,
                strip,
                state.afx_strips[&strip]
                    .iter()
                    .filter(|s| s.type_id != 0)
                    .count(),
            )?;
        }
    }
    if *linked
        && state.afx_strips[&first]
            .iter()
            .map(|s| s.type_id)
            .ne(state.afx_strips[&(first + 1)].iter().map(|s| s.type_id))
    {
        return Err(
            "AFX chain types differ; copy the left chain before linking; no SET transmitted".into(),
        );
    }
    // Read independently selected identities, including every ClearQ band and
    // full cabinet settings; matching type ids alone cannot authorize a link.
    let prior = pair_configs(io, protocol, &mut state, epoch, job, first)?;
    if *linked {
        for (left, right) in state.afx_strips[&first]
            .iter()
            .zip(&state.afx_strips[&(first + 1)])
        {
            if left.type_id == 0 {
                continue;
            }
            if prior[&format!("{}#{}", left.type_id, left.inst)]
                != prior[&format!("{}#{}", right.type_id, right.inst)]
            {
                return Err("AFX parameter states differ; copy the left chain before linking; no SET transmitted".into());
            }
        }
    }
    let (name, values) = intent_values(job.intent.clone())?;
    let logical = protocol
        .encode_set_named(&name, &values)
        .map_err(|e| e.to_string())?;
    let report = ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?;
    check(job, epoch)?;
    require_awake(core, &job.intent)?;
    core.authorize_afx2daw(job, &state)?;
    let mut invalidated = state.clone();
    invalidated.stereo_links.remove("afx");
    for key in prior.keys() {
        invalidated.afx_configs.remove(key);
    }
    core.publish_read_hydration(invalidated)?;
    if io.write_report(&report).map_err(|e| e.to_string())? != report.len() {
        return Err("short AFX link SET write; refresh required".into());
    }
    expected_links[usize::from(*record)] = *linked;
    let observed_links = read_links(io, protocol, &mut state, epoch, job)?;
    if observed_links != expected_links {
        return Err("AFX link readback or sibling mismatch".into());
    }
    read_rack(io, protocol, &mut state, epoch, job.deadline)?;
    if state.afx_strips != before_rack {
        return Err("AFX rack changed during link; refresh required".into());
    }
    let after = pair_configs(io, protocol, &mut state, epoch, job, first)?;
    if after != prior {
        return Err("AFX parameters changed during link; refresh required".into());
    }
    check(job, epoch)?;
    core.publish_read_hydration(state)?;
    let receipt = ControlReceipt {
        name,
        encoded_hex: hex::encode(logical),
        supporting_encoded_hex: vec![],
        transmitted: true,
        state_committed: true,
        reason:
            "AFX pair confirmed; all rack identities, sibling links and pair parameters preserved"
                .into(),
        operation_id: revision,
        device_epoch: epoch,
        stage: ReceiptStage::StateCommitted,
        readback_revision: Some(revision),
        expected_response: Some(format!(
            "get_afx_links#{} + addressed rack + pair configs",
            record
        )),
        failure_stage: None,
    };
    receipt.assert_consistent().map_err(|e| e.to_string())?;
    core.hydrate_control_readback(
        &format!("set_stereo_link#4:{record}"),
        &receipt,
        schema_fields_to_json(&values),
    );
    Ok(receipt)
}
