//! Stock chain operations, with fresh pool allocation on the sole owner.
use crate::{device_control::Job, hydration::*, *};
use ac_device::QualificationIo;
use ac_ipc::{AfxRackEdit, AfxSlotIdentity, ReadHydration};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn active(slots: &[AfxSlotIdentity]) -> Vec<AfxSlotIdentity> {
    slots.iter().filter(|s| s.type_id != 0).cloned().collect()
}
fn padded(mut slots: Vec<AfxSlotIdentity>) -> Vec<AfxSlotIdentity> {
    slots.resize(
        4,
        AfxSlotIdentity {
            type_id: 0,
            inst: 0,
        },
    );
    slots
}

pub(crate) fn require_profile(
    state: &ReadHydration,
    epoch: u64,
    strip: u8,
    count: usize,
) -> Result<(), String> {
    if state.device_epoch != epoch
        || !state
            .afx_limits
            .is_some_and(|limits| limits.allows_chain(strip, count))
        || state.errors.contains_key("get_feature_mask")
    {
        return Err("AFX channel or chain exceeds the current device profile, or profile is unavailable; no SET transmitted".into());
    }
    Ok(())
}
pub(crate) fn validate(
    strip: u8,
    expected: &[AfxSlotIdentity],
    edit: &AfxRackEdit,
) -> Result<(), String> {
    if strip >= 36 || expected.len() != 4 {
        return Err("AFX requires strip 0..35 and four observed slots; no SET transmitted".into());
    }
    let count = active(expected).len();
    if expected.iter().take(count).any(|s| s.type_id == 0) {
        return Err("AFX chain contains holes; refresh before editing; no SET transmitted".into());
    }
    match edit {
        AfxRackEdit::Load { type_id } => {
            if count == 4
                || (*type_id != 4
                    && !crate::afx_registry::AFX_REGISTRY
                        .iter()
                        .any(|e| e.1 == *type_id))
            {
                return Err("AFX chain full or unknown effect type; no SET transmitted".into());
            }
        }
        AfxRackEdit::Remove { slot } if usize::from(*slot) < count => (),
        AfxRackEdit::Move { from, to }
            if from != to && usize::from(*from) < count && usize::from(*to) < count => {}
        _ => return Err("invalid AFX slot operation; no SET transmitted".into()),
    }
    Ok(())
}

/// Pool ids are per effect type. Loading mirrors stock allocate_effect's first
/// unused object. Linked chains allocate separate instances, never shared ids.
fn proposal(
    state: &ReadHydration,
    strip: u8,
    expected: &[AfxSlotIdentity],
    edit: &AfxRackEdit,
) -> Result<std::collections::BTreeMap<u8, Vec<AfxSlotIdentity>>, String> {
    validate(strip, expected, edit)?;
    if state.afx_strips.len() != 36
        || state.afx_strips.get(&strip).map(Vec::as_slice) != Some(expected)
    {
        return Err("AFX rack changed; refresh before editing; no SET transmitted".into());
    }
    let mut used = BTreeSet::new();
    for slot in state
        .afx_strips
        .values()
        .flatten()
        .filter(|s| s.type_id != 0)
    {
        if !used.insert((slot.type_id, slot.inst)) {
            return Err("AFX rack contains a shared instance; no SET transmitted".into());
        }
    }
    let links = state
        .stereo_links
        .get("afx")
        .filter(|l| l.len() == 18)
        .ok_or("AFX link baseline missing; no SET transmitted")?;
    let mut targets = vec![strip];
    if links[usize::from(strip / 2)] {
        let buddy = strip ^ 1;
        let partner = state
            .afx_strips
            .get(&buddy)
            .ok_or("AFX linked strip missing; no SET transmitted")?;
        if active(partner)
            .iter()
            .map(|s| s.type_id)
            .collect::<Vec<_>>()
            != active(expected)
                .iter()
                .map(|s| s.type_id)
                .collect::<Vec<_>>()
        {
            return Err(
                "linked AFX chains differ; reconcile before editing; no SET transmitted".into(),
            );
        }
        targets.push(buddy);
    }
    let mut result = state.afx_strips.clone();
    for target in targets.iter().copied() {
        let mut slots = active(&result[&target]);
        // Removing a legacy/inactive chain remains available for recovery.
        if !matches!(edit, AfxRackEdit::Remove { .. }) {
            require_profile(
                state,
                state.device_epoch,
                target,
                slots.len() + usize::from(matches!(edit, AfxRackEdit::Load { .. })),
            )?;
        }
        match edit {
            AfxRackEdit::Load { type_id } => {
                let available = state
                    .afx_available
                    .as_ref()
                    .and_then(|v| v.iter().find(|c| c.type_id == *type_id))
                    .ok_or("AFX hardware capacity missing; no SET transmitted")?
                    .count;
                let remaining = state
                    .afx_remaining_featured
                    .as_ref()
                    .and_then(|v| v.iter().find(|c| c.type_id == *type_id))
                    .ok_or("AFX featured capacity missing; no SET transmitted")?
                    .count;
                // Both GETs report additional capacity, not the total size of
                // the host's fixed instance pool (stock are_effects_available).
                if available < targets.len() as i16 || remaining < targets.len() as i16 {
                    return Err(
                        "AFX effect has insufficient available instances; no SET transmitted"
                            .into(),
                    );
                }
                // Dynamic capacity and fixed pool identities are independent.
                // This device profile has four guitar identities; dynamic capacity is separate.
                let usable = if ac_device::afx_config::firmware_banks::TYPES.contains(type_id) {
                    2
                } else if matches!(*type_id, 3 | 4) {
                    4
                } else {
                    ac_device::afx_config::ConfigPage::for_instance(*type_id, 0)
                        .map_err(|e| e.to_string())?
                        .spec()
                        .max_instances
                };
                let inst = (0..usable)
                    .find(|i| !used.contains(&(*type_id, *i)))
                    .ok_or("AFX instance pool exhausted; no SET transmitted")?;
                used.insert((*type_id, inst));
                slots.push(AfxSlotIdentity {
                    type_id: *type_id,
                    inst,
                });
            }
            AfxRackEdit::Remove { slot } => {
                slots.remove(usize::from(*slot));
            }
            AfxRackEdit::Move { from, to } => {
                let moved = slots.remove(usize::from(*from));
                slots.insert(usize::from(*to), moved);
            }
        }
        result.insert(target, padded(slots));
    }
    Ok(result)
}

fn check(job: &Job, epoch: u64) -> Result<(), String> {
    if job.epoch != epoch || job.cancelled.load(Ordering::Acquire) || Instant::now() >= job.deadline
    {
        Err("expired AFX control; no SET transmitted".into())
    } else {
        Ok(())
    }
}
fn read<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ReadHydration,
    epoch: u64,
    targets: &[ReadTarget],
    deadline: Instant,
) -> Result<(), String> {
    let expanded: Vec<_> = targets
        .iter()
        .flat_map(|target| {
            if matches!(target, ReadTarget::AfxOrder) {
                (0..36).map(ReadTarget::AfxStrip).collect()
            } else {
                vec![target.clone()]
            }
        })
        .collect();
    for target in &expanded {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("AFX transaction deadline reached".into());
        }
        state.errors.remove(&target.key());
        hydrate_read_domains(
            io,
            protocol,
            state,
            epoch,
            std::slice::from_ref(target),
            remaining.min(Duration::from_secs(2)),
        )
        .map_err(|e| e.to_string())?;
        if let Some(error) = state.errors.get(&target.key()) {
            return Err(error.clone());
        }
    }
    Ok(())
}

pub(crate) fn execute<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    protocol: &mut Protocol,
    epoch: u64,
    job: &Job,
    revision: u64,
) -> Result<ControlReceipt, String> {
    let ControlIntent::EditAfxRack {
        strip,
        expected,
        edit,
    } = &job.intent
    else {
        unreachable!()
    };
    check(job, epoch)?;
    let mut state = *core.snapshot().read_hydration;
    read(
        io,
        protocol,
        &mut state,
        epoch,
        &[
            ReadTarget::AfxOrder,
            ReadTarget::StereoLinks(LinkGroup::Afx),
            ReadTarget::AfxAvailable,
            ReadTarget::AfxRemainingFeatured,
        ],
        job.deadline,
    )?;
    let desired = proposal(&state, *strip, expected, edit)?;
    core.authorize_afx2daw(job, &state)?;
    let mut packets = Vec::new();
    for (id, slots) in &desired {
        if state.afx_strips.get(id) == Some(slots) {
            continue;
        }
        let mut wire_slots: Vec<_> = active(slots)
            .iter()
            .map(|s| {
                SchemaValue::Object(BTreeMap::from([
                    ("type".into(), u(s.type_id)),
                    ("inst".into(), u(s.inst)),
                ]))
            })
            .collect();
        // The stock SET schema declares 36 entries, although a chain has four.
        // Original python_to_centity zero-initializes the remaining entries.
        wire_slots.resize(
            36,
            SchemaValue::Object(BTreeMap::from([
                ("type".into(), u(0)),
                ("inst".into(), u(0)),
            ])),
        );
        let values = BTreeMap::from([
            ("ch_id".into(), u(*id)),
            ("slots".into(), SchemaValue::Array(wire_slots)),
        ]);
        packets.push(
            protocol
                .encode_set_named("set_afx_order", &values)
                .map_err(|e| e.to_string())?,
        );
    }
    check(job, epoch)?;
    // Once a rack mutation can reach hardware, old configuration identities
    // must disappear even if a partial linked write or verification fails.
    state.afx_configs.clear();
    core.publish_read_hydration(state.clone())?;
    for packet in &packets {
        let report = ac_proto::pad_output_report(packet, 320).map_err(|e| e.to_string())?;
        if io.write_report(&report).map_err(|e| e.to_string())? != report.len() {
            return Err("short AFX order SET write; rack refresh required".into());
        }
    }
    read(
        io,
        protocol,
        &mut state,
        epoch,
        &[
            ReadTarget::AfxOrder,
            ReadTarget::AfxAvailable,
            ReadTarget::AfxRemainingFeatured,
        ],
        job.deadline,
    )?;
    if state.afx_strips != desired {
        return Err("AFX order readback mismatch; rack refresh required".into());
    }
    if job.cancelled.load(Ordering::Acquire) {
        return Err("AFX verification cancelled".into());
    }
    core.publish_read_hydration(state)?;
    let receipt = ControlReceipt {
        name: "set_afx_order".into(),
        encoded_hex: packets
            .iter()
            .map(hex::encode)
            .collect::<Vec<_>>()
            .join("\n"),
        supporting_encoded_hex: Vec::new(),
        transmitted: true,
        state_committed: true,
        reason: "complete AFX rack verified; parameters refresh on explicit read".into(),
        operation_id: revision,
        device_epoch: epoch,
        stage: ReceiptStage::StateCommitted,
        readback_revision: Some(revision),
        expected_response: Some("get_afx_strip_order#0..35".into()),
        failure_stage: None,
    };
    receipt.assert_consistent().map_err(|e| e.to_string())?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ac_proto::{decode_packet, Packet};
    use std::collections::VecDeque;
    struct RackIo {
        rack: BTreeMap<u8, Vec<AfxSlotIdentity>>,
        pending: VecDeque<Vec<u8>>,
        sets: Vec<Vec<u8>>,
        corrupt_sibling: bool,
        short: bool,
    }
    impl QualificationIo for RackIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, ac_device::HidError> {
            match decode_packet(report).map_err(|_| ac_device::HidError::Write)? {
                Packet::Get { ext2, ext3, .. } => {
                    let body: Vec<u8> = match (ext2, ext3) {
                        (25, strip @ 0..=35) => self.rack[&strip]
                            .iter()
                            .flat_map(|s| [s.type_id, s.inst])
                            .collect(),
                        (9, 0) => panic!("bulk record offsets must never select write targets"),
                        (11, 4) => vec![0; 18],
                        (12, 0) => (1..=90).flat_map(|id| [id, 16]).collect(),
                        (21, 0) => (0..=90).flat_map(|id| [id, 4]).collect(),
                        _ => return Err(ac_device::HidError::Write),
                    };
                    let mut reply: Vec<_> = [0x75u32, 16, u32::from(ext2), u32::from(ext3)]
                        .into_iter()
                        .flat_map(u32::to_le_bytes)
                        .collect();
                    reply.extend(body);
                    self.pending.push_back(reply);
                }
                Packet::Set {
                    payload_id: 23,
                    body,
                    ..
                } => {
                    assert_eq!(body.len(), 73);
                    assert!(body[9..].iter().all(|b| *b == 0));
                    self.sets.push(report.to_vec());
                    if self.short {
                        return Ok(319);
                    }
                    self.rack.insert(
                        body[0],
                        body[1..9]
                            .chunks_exact(2)
                            .map(|s| AfxSlotIdentity {
                                type_id: s[0],
                                inst: s[1],
                            })
                            .collect(),
                    );
                    if self.corrupt_sibling {
                        self.rack.get_mut(&35).unwrap()[0] = AfxSlotIdentity {
                            type_id: 46,
                            inst: 15,
                        };
                    }
                }
                _ => return Err(ac_device::HidError::Write),
            }
            Ok(report.len())
        }
        fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
            Ok(self.pending.pop_front())
        }
    }
    #[test]
    fn load_uses_address_one_even_when_cached_bulk_candidate_is_at_two() {
        let schema = ac_device::default_report_format_path();
        let core = DaemonCore::new(&schema).unwrap();
        let mut protocol = Protocol::load(schema).unwrap();
        *core.transport_mode.lock() = TransportMode::DeviceControl;
        *core.read_only_epoch.lock() = 7;
        let initial = state();
        {
            let mut s = core.snapshot.write();
            s.connected = true;
            s.device_epoch = 7;
            *s.read_hydration = initial.clone();
            s.read_hydration.afx_bulk_unverified = true;
            s.read_hydration.afx_strips.insert(
                2,
                padded(vec![AfxSlotIdentity {
                    type_id: 46,
                    inst: 3,
                }]),
            );
        }
        let (tx, _) = std::sync::mpsc::channel();
        let job = Job {
            afx2daw_owner: None,
            epoch: 7,
            intent: ControlIntent::EditAfxRack {
                strip: 1,
                expected: initial.afx_strips[&1].clone(),
                edit: AfxRackEdit::Load { type_id: 46 },
            },
            deadline: Instant::now() + Duration::from_secs(7),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            reply: tx,
        };
        let mut io = RackIo {
            rack: initial.afx_strips,
            pending: VecDeque::new(),
            sets: vec![],
            corrupt_sibling: false,
            short: false,
        };
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(
            io.rack[&1][0],
            AfxSlotIdentity {
                type_id: 46,
                inst: 0
            }
        );
        assert!(io.rack[&2].iter().all(|s| s.type_id == 0));
        assert_eq!(core.snapshot().read_hydration.afx_addressed.len(), 36);
    }
    #[test]
    fn sole_owner_transaction_checks_complete_rack_and_invalidates_removed_configs() {
        for (corrupt, short) in [(false, false), (true, false), (false, true)] {
            let schema = ac_device::default_report_format_path();
            let core = DaemonCore::new(&schema).unwrap();
            let mut protocol = Protocol::load(schema).unwrap();
            *core.transport_mode.lock() = TransportMode::DeviceControl;
            *core.read_only_epoch.lock() = 7;
            let mut initial = state();
            initial.afx_strips.insert(
                0,
                padded(vec![
                    AfxSlotIdentity {
                        type_id: 46,
                        inst: 0,
                    },
                    AfxSlotIdentity {
                        type_id: 46,
                        inst: 1,
                    },
                ]),
            );
            {
                let mut snap = core.snapshot.write();
                snap.connected = true;
                snap.device_epoch = 7;
                *snap.read_hydration = initial.clone();
                snap.read_hydration
                    .afx_configs
                    .insert("46#0".into(), BTreeMap::new());
            }
            let (tx, _) = std::sync::mpsc::channel();
            let job = Job {
                afx2daw_owner: None,
                epoch: 7,
                intent: ControlIntent::EditAfxRack {
                    strip: 0,
                    expected: initial.afx_strips[&0].clone(),
                    edit: AfxRackEdit::Move { from: 0, to: 1 },
                },
                deadline: Instant::now() + Duration::from_secs(7),
                cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                reply: tx,
            };
            let mut io = RackIo {
                rack: initial.afx_strips.clone(),
                pending: VecDeque::new(),
                sets: vec![],
                corrupt_sibling: corrupt,
                short,
            };
            let result = execute(&core, &mut io, &mut protocol, 7, &job, 1);
            assert_eq!(result.is_ok(), !corrupt && !short);
            assert_eq!(io.sets.len(), 1);
            assert!(core.snapshot().read_hydration.afx_configs.is_empty());
            if let Ok(receipt) = result {
                assert!(receipt.state_committed);
                assert_eq!(core.snapshot().read_hydration.afx_strips[&0][0].inst, 1);
            }
        }
    }
    fn state() -> ReadHydration {
        ReadHydration {
            device_epoch: 7,
            afx_limits: Some(ac_schema::AfxLimits {
                input_channels: 4,
                slots_per_strip: 4,
                daw_channels: 32,
            }),
            afx_strips: (0..36).map(|i| (i, padded(vec![]))).collect(),
            stereo_links: BTreeMap::from([("afx".into(), vec![false; 18])]),
            afx_available: Some(vec![ac_ipc::AfxInstanceCount {
                type_id: 46,
                count: 16,
            }]),
            afx_remaining_featured: Some(vec![ac_ipc::AfxInstanceCount {
                type_id: 46,
                count: 4,
            }]),
            ..Default::default()
        }
    }
    #[test]
    fn device_profile_bounds_load_move_and_linked_partner_but_allows_cleanup() {
        let mut s = state();
        s.afx_limits = Some(ac_schema::AfxLimits {
            input_channels: 2,
            slots_per_strip: 2,
            daw_channels: 0,
        });
        for strip in 0..36 {
            let result = proposal(
                &s,
                strip,
                &s.afx_strips[&strip],
                &AfxRackEdit::Load { type_id: 46 },
            );
            assert_eq!(result.is_ok(), strip < 2);
        }
        s.afx_strips =
            proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Load { type_id: 46 }).unwrap();
        s.afx_strips =
            proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Load { type_id: 46 }).unwrap();
        assert!(proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Load { type_id: 46 }).is_err());
        s.afx_limits.as_mut().unwrap().slots_per_strip = 1;
        assert!(proposal(
            &s,
            0,
            &s.afx_strips[&0],
            &AfxRackEdit::Move { from: 0, to: 1 }
        )
        .is_err());
        s.afx_limits = None;
        assert!(proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Remove { slot: 1 }).is_ok());
        assert!(require_profile(&s, 7, 0, 1).is_err());
        s.afx_limits = Some(ac_schema::AfxLimits {
            input_channels: 1,
            slots_per_strip: 2,
            daw_channels: 32,
        });
        s.stereo_links.get_mut("afx").unwrap()[0] = true;
        s.afx_strips.insert(
            1,
            s.afx_strips[&0]
                .iter()
                .map(|slot| AfxSlotIdentity {
                    type_id: slot.type_id,
                    inst: slot.inst + 2,
                })
                .collect(),
        );
        assert!(proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Load { type_id: 46 }).is_err());
        assert!(require_profile(&s, 8, 0, 1).is_err());
        s.errors.insert("get_feature_mask".into(), "timeout".into());
        assert!(require_profile(&s, 7, 0, 1).is_err());
    }
    #[test]
    fn allocates_first_unused_per_type_and_preserves_other_strips() {
        let mut s = state();
        s.afx_strips.insert(
            30,
            padded(vec![AfxSlotIdentity {
                type_id: 46,
                inst: 0,
            }]),
        );
        let next = proposal(&s, 2, &s.afx_strips[&2], &AfxRackEdit::Load { type_id: 46 }).unwrap();
        assert_eq!(next[&2][0].inst, 1);
        assert_eq!(next[&30], s.afx_strips[&30]);
        assert_eq!(next.len(), 36);
    }
    #[test]
    fn linked_loading_uses_distinct_ids_and_removal_and_moves_follow_both() {
        let mut s = state();
        s.stereo_links.get_mut("afx").unwrap()[1] = true;
        s.afx_strips =
            proposal(&s, 2, &s.afx_strips[&2], &AfxRackEdit::Load { type_id: 46 }).unwrap();
        assert_eq!(s.afx_strips[&2][0].inst, 0);
        assert_eq!(s.afx_strips[&3][0].inst, 1);
        s.afx_strips =
            proposal(&s, 2, &s.afx_strips[&2], &AfxRackEdit::Load { type_id: 46 }).unwrap();
        s.afx_strips = proposal(
            &s,
            3,
            &s.afx_strips[&3],
            &AfxRackEdit::Move { from: 1, to: 0 },
        )
        .unwrap();
        assert_eq!(s.afx_strips[&2][0].inst, 2);
        assert_eq!(s.afx_strips[&3][0].inst, 3);
        s.afx_strips =
            proposal(&s, 2, &s.afx_strips[&2], &AfxRackEdit::Remove { slot: 0 }).unwrap();
        assert_eq!(s.afx_strips[&2][0].inst, 0);
        assert_eq!(s.afx_strips[&3][0].inst, 1);
    }
    #[test]
    fn additional_capacity_is_independent_of_fixed_pool_ids() {
        let mut s = state();
        s.afx_strips.insert(
            4,
            padded(vec![AfxSlotIdentity {
                type_id: 46,
                inst: 0,
            }]),
        );
        s.afx_available.as_mut().unwrap()[0].count = 1;
        s.afx_remaining_featured.as_mut().unwrap()[0].count = 1;
        let load = AfxRackEdit::Load { type_id: 46 };
        assert_eq!(
            proposal(&s, 5, &s.afx_strips[&5], &load).unwrap()[&5][0].inst,
            1
        );
        s.afx_available.as_mut().unwrap()[0].count = 0;
        assert!(proposal(&s, 5, &s.afx_strips[&5], &load).is_err());
        s.afx_available.as_mut().unwrap()[0].count = 1;
        s.stereo_links.get_mut("afx").unwrap()[3] = true;
        assert!(proposal(&s, 6, &s.afx_strips[&6], &load).is_err());
        s.afx_available.as_mut().unwrap()[0].count = 2;
        assert!(proposal(&s, 6, &s.afx_strips[&6], &load).is_err());
        s.afx_remaining_featured.as_mut().unwrap()[0].count = 2;
        let next = proposal(&s, 6, &s.afx_strips[&6], &load).unwrap();
        assert_eq!((next[&6][0].inst, next[&7][0].inst), (1, 2));
    }
    #[test]
    fn refuses_stale_full_unavailable_shared_or_mismatched_linked_chains() {
        let mut s = state();
        let empty = s.afx_strips[&0].clone();
        s.afx_strips.insert(
            0,
            padded(vec![AfxSlotIdentity {
                type_id: 46,
                inst: 0,
            }]),
        );
        assert!(proposal(&s, 0, &empty, &AfxRackEdit::Load { type_id: 46 }).is_err());
        s.stereo_links.get_mut("afx").unwrap()[0] = true;
        assert!(proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Load { type_id: 46 }).is_err());
        s.stereo_links.get_mut("afx").unwrap()[0] = false;
        s.afx_remaining_featured.as_mut().unwrap()[0].count = 0;
        assert!(proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Load { type_id: 46 }).is_err());
        assert!(proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Remove { slot: 0 }).is_ok());
        s.afx_strips.insert(1, s.afx_strips[&0].clone());
        assert!(proposal(&s, 0, &s.afx_strips[&0], &AfxRackEdit::Remove { slot: 0 }).is_err());
    }
    #[test]
    fn guitar_allocation_uses_four_profile_ids_independently_of_capacity_counts() {
        for tid in [3, 4] {
            let mut s = state();
            s.afx_available.as_mut().unwrap()[0] = ac_ipc::AfxInstanceCount {
                type_id: tid,
                count: 16,
            };
            s.afx_remaining_featured.as_mut().unwrap()[0] = ac_ipc::AfxInstanceCount {
                type_id: tid,
                count: 16,
            };
            s.afx_strips.insert(
                0,
                padded(vec![
                    AfxSlotIdentity {
                        type_id: tid,
                        inst: 0,
                    },
                    AfxSlotIdentity {
                        type_id: tid,
                        inst: 1,
                    },
                ]),
            );
            let edit = AfxRackEdit::Load { type_id: tid };
            s.afx_strips = proposal(&s, 1, &s.afx_strips[&1], &edit).unwrap();
            assert_eq!(s.afx_strips[&1][0].inst, 2);
            s.afx_strips = proposal(&s, 2, &s.afx_strips[&2], &edit).unwrap();
            assert_eq!(s.afx_strips[&2][0].inst, 3);
            assert!(proposal(&s, 3, &s.afx_strips[&3], &edit).is_err());
        }
    }
}
