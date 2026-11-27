//! Complete-chain release on the sole worker. The caller has just refreshed
//! the exact owned orders and links; no cached observation selects a SET target.
use super::*;

pub(super) fn clear<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    job: &ChannelJob,
    key: ChannelKey,
    state: ReadHydration,
    revision: &mut u64,
) -> Result<ReadHydration, String> {
    check(core, key.device_epoch, job)?;
    validate_rack(&state)?;
    let mut expected = state.afx_strips.clone();
    let mut packets = Vec::new();
    for strip in key.master..key.master + key.width {
        if empty(&state, strip) {
            continue;
        }
        let intent = ControlIntent::EditAfxRack {
            strip,
            expected: state.afx_strips[&strip].clone(),
            edit: AfxRackEdit::Remove { slot: 0 },
        };
        core.afx2daw_channels
            .lock()
            .authorize(Some(key), key.device_epoch, &intent, &state)?;
        // The original stock clear fills all36 schema entries with zero. A
        // Discrete4 chain has four slots; the remaining entries are padding.
        let values = BTreeMap::from([
            ("ch_id".into(), SchemaValue::UInt(u64::from(strip))),
            (
                "slots".into(),
                SchemaValue::Array(vec![
                    SchemaValue::Object(BTreeMap::from([
                        ("type".into(), SchemaValue::UInt(0)),
                        ("inst".into(), SchemaValue::UInt(0)),
                    ]));
                    36
                ]),
            ),
        ]);
        let logical = protocol
            .encode_set_named("set_afx_order", &values)
            .map_err(|e| e.to_string())?;
        packets.push(ac_proto::pad_output_report(&logical, 320).map_err(|e| e.to_string())?);
        expected
            .get_mut(&strip)
            .expect("validated owned strip")
            .fill(ac_ipc::AfxSlotIdentity {
                type_id: 0,
                inst: 0,
            });
    }
    if packets.is_empty() {
        return Ok(state);
    }
    let mut invalidated = state.clone();
    invalidated.afx_configs.clear();
    invalidated.afx_available = None;
    invalidated.afx_remaining_featured = None;
    for strip in key.master..key.master + key.width {
        invalidated.afx_strips.remove(&strip);
        invalidated.afx_addressed.remove(&strip);
    }
    core.publish_read_hydration(invalidated)?;
    for packet in packets {
        check(core, key.device_epoch, job)?;
        *revision = revision
            .checked_add(1)
            .ok_or("operation sequence exhausted")?;
        if io.write_report(&packet).map_err(|e| e.to_string())? != packet.len() {
            return Err("short owned AFX clear SET; channel remains reserved".into());
        }
    }
    let mut observed = read(core, io, protocol, key.device_epoch, job)?;
    if observed.afx_strips != expected || observed.stereo_links != state.stereo_links {
        return Err(
            "owned AFX clear readback or sibling mismatch; channel remains reserved".into(),
        );
    }
    for target in [
        crate::hydration::ReadTarget::AfxAvailable,
        crate::hydration::ReadTarget::AfxRemainingFeatured,
    ] {
        check(core, key.device_epoch, job)?;
        crate::hydration::hydrate_read_domains(
            io,
            protocol,
            &mut observed,
            key.device_epoch,
            std::slice::from_ref(&target),
            job.deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2)),
        )
        .map_err(|e| e.to_string())?;
        if let Some(error) = observed.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    check(core, key.device_epoch, job)?;
    core.publish_read_hydration(observed.clone())?;
    Ok(observed)
}
