//! Scripted tests for fresh field merge, linked preservation and failure fencing.
use super::*;
use ac_ipc::{MixerEdit, MixerRecord};
use std::collections::VecDeque;

struct Io<'a> {
    frames: VecDeque<Vec<u8>>,
    writes: Vec<Vec<u8>>,
    on_set: Option<Box<dyn FnMut() + 'a>>,
    short_set: bool,
}
impl QualificationIo for Io<'_> {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, ac_device::HidError> {
        self.writes.push(report.to_vec());
        if report[0] == 0x70 {
            if let Some(hook) = self.on_set.as_mut() {
                hook();
            }
            if self.short_set {
                return Ok(report.len() - 1);
            }
        }
        Ok(report.len())
    }
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        assert!(timeout <= Duration::from_secs(2));
        Ok(self.frames.pop_front())
    }
}
fn response(bank: u8, rows: &[MixerRecord]) -> Vec<u8> {
    let mut frame = vec![0; 320];
    frame[0] = 0x75;
    frame[4] = 16;
    frame[8] = 4;
    frame[12] = bank;
    for (i, row) in rows.iter().enumerate() {
        frame[16 + i * 2] = row.level;
        frame[17 + i * 2] = row.pan | (u8::from(row.mute) << 6) | (u8::from(row.solo) << 7);
    }
    frame
}
fn link_frame(values: &[bool]) -> Vec<u8> {
    let mut frame = vec![0; 320];
    frame[0] = 0x75;
    frame[4] = 16;
    frame[8] = 11;
    frame[12] = 3;
    for (i, value) in values.iter().enumerate() {
        frame[16 + i] = u8::from(*value);
    }
    frame
}
fn rows() -> Vec<MixerRecord> {
    (0..33)
        .map(|i| MixerRecord {
            level: 100 + i,
            pan: 2 + (i * 7) % 61,
            mute: i % 3 == 0,
            solo: i % 5 == 0,
        })
        .collect()
}
fn setup(bank: u8, channel: u8, changes: MixerEdit) -> (DaemonCore, Protocol, Job) {
    let (core, protocol, job) = tests::setup(ControlIntent::EditMixer {
        mixer: bank,
        channel,
        changes,
    });
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    {
        let mut snapshot = core.snapshot.write();
        snapshot.connected = true;
        snapshot.read_hydration.device_epoch = 7;
        snapshot.read_hydration.progress.phase = ac_ipc::HydrationPhase::Ready;
        // Deliberately stale cache. Only the scripted fresh GET is authoritative.
        snapshot.read_hydration.mixers.insert(
            bank,
            vec![
                MixerRecord {
                    level: 0,
                    pan: 32,
                    mute: false,
                    solo: false
                };
                33
            ],
        );
    }
    (core, protocol, job)
}
fn io(
    bank: u8,
    channel: u8,
    before: &[MixerRecord],
    after: &[MixerRecord],
    links: &[bool],
) -> Io<'static> {
    let mut frames = VecDeque::new();
    if channel > 0 {
        frames.push_back(link_frame(links));
    }
    frames.push_back(response(bank, before));
    frames.push_back(response(bank, after));
    if channel > 0 {
        frames.push_back(link_frame(links));
    }
    Io {
        frames,
        writes: vec![],
        on_set: None,
        short_set: false,
    }
}
fn sets(io: &Io<'_>) -> Vec<Vec<u8>> {
    io.writes
        .iter()
        .filter_map(|w| match decode_packet(w).unwrap() {
            Packet::Set {
                payload_id, body, ..
            } => {
                assert_eq!(payload_id, 20);
                Some(body)
            }
            Packet::Get { ext2, ext3, .. } => {
                assert!(ext2 == 4 || (ext2 == 11 && ext3 == 3));
                None
            }
            _ => panic!("unexpected transmission"),
        })
        .collect()
}

#[test]
fn every_partial_mask_uses_fresh_values_and_preserves_independent_linked_fields() {
    let mut cases = 0;
    let output = std::env::var_os("AC_MIXER_EDIT_FIXTURE_OUTPUT");
    let mut vectors = Vec::new();
    for bank in 0..4 {
        for channel in [1, 2, 31, 32] {
            for linked in [false, true] {
                for mask in 1..16 {
                    let before = rows();
                    let mut after = before.clone();
                    let i = usize::from(channel);
                    let mut changes = MixerEdit::default();
                    if mask & 1 != 0 {
                        changes.level = Some(40);
                        after[i].level = 40;
                    }
                    if mask & 2 != 0 {
                        let pan = if before[i].pan == 62 { 2 } else { 62 };
                        changes.pan = Some(pan);
                        after[i].pan = pan;
                    }
                    if mask & 4 != 0 {
                        changes.mute = Some(!before[i].mute);
                        after[i].mute = !before[i].mute;
                    }
                    if mask & 8 != 0 {
                        changes.solo = Some(!before[i].solo);
                        after[i].solo = !before[i].solo;
                    }
                    let mut links = vec![false; 64];
                    links[usize::from(bank) * 16 + (i - 1) / 2] = linked;
                    let buddy = ((i - 1) ^ 1) + 1;
                    if linked {
                        if mask & 1 != 0 {
                            after[buddy].level = 40;
                        }
                        if mask & 4 != 0 {
                            after[buddy].mute = after[i].mute;
                        }
                        if mask & 8 != 0 {
                            after[buddy].solo = after[i].solo;
                        }
                    }
                    let (core, mut protocol, job) = setup(bank, channel, changes);
                    let mut scripted = io(bank, channel, &before, &after, &links);
                    let receipt = execute(&core, &mut scripted, &mut protocol, 7, &job, 9).unwrap();
                    assert!(receipt.transmitted && receipt.state_committed);
                    receipt.assert_consistent().unwrap();
                    let packets = sets(&scripted);
                    let mut addressed = vec![i];
                    if linked && after[buddy] != before[buddy] {
                        addressed.push(buddy);
                    }
                    assert_eq!(packets.len(), addressed.len());
                    for (packet, address) in packets.iter().zip(addressed) {
                        let row = &after[address];
                        assert_eq!(
                            packet,
                            &[
                                bank,
                                address as u8,
                                row.level,
                                row.pan | (u8::from(row.mute) << 6) | (u8::from(row.solo) << 7)
                            ]
                        );
                    }
                    assert_eq!(core.snapshot().read_hydration.mixers[&bank], after);
                    assert_eq!(core.snapshot().read_hydration.stereo_links["mixer"], links);
                    assert!(scripted.frames.is_empty());
                    assert_eq!(scripted.writes.len(), 4 + packets.len());
                    if output.is_some() {
                        vectors.push(serde_json::json!({"intent":job.intent,"linked":linked,"before":before,"after":after,"reports_hex":scripted.writes.iter().map(hex::encode).collect::<Vec<_>>()}));
                    }
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 480);
    if let Some(path) = output {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let path = std::path::PathBuf::from(path);
        assert!(!path.is_symlink());
        assert!(path
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .starts_with(root.join("target").canonicalize().unwrap()));
        std::fs::write(path,serde_json::to_vec_pretty(&serde_json::json!({"version":1,"hardware_io":false,"computer_use":false,"observations":"synthetic scripted fresh GETs","cases":vectors})).unwrap()).unwrap();
    }
}

#[test]
fn all_64_pairs_mirror_only_edited_level_and_preserve_raw_pan_mute_solo() {
    for bank in 0..4 {
        for channel in (1..33).step_by(2) {
            let mut before = rows();
            let i = usize::from(channel);
            before[i].pan = 0;
            before[i + 1].pan = 63;
            let mut after = before.clone();
            after[i].level = 0;
            after[i + 1].level = 0;
            let mut links = vec![false; 64];
            links[usize::from(bank) * 16 + (i - 1) / 2] = true;
            let (core, mut protocol, job) = setup(
                bank,
                channel,
                MixerEdit {
                    level: Some(0),
                    ..Default::default()
                },
            );
            let mut scripted = io(bank, channel, &before, &after, &links);
            execute(&core, &mut scripted, &mut protocol, 7, &job, 1).unwrap();
            assert_eq!(sets(&scripted).len(), 2);
            assert_eq!(core.snapshot().read_hydration.mixers[&bank], after);
        }
    }
}

#[test]
fn master_only_changes_level_and_does_not_read_links() {
    for bank in 0..4 {
        for level in [0, 45, 90] {
            let before = rows();
            let mut after = before.clone();
            after[0].level = level;
            let (core, mut protocol, job) = setup(
                bank,
                0,
                MixerEdit {
                    level: Some(level),
                    ..Default::default()
                },
            );
            let mut scripted = io(bank, 0, &before, &after, &[]);
            let receipt = execute(&core, &mut scripted, &mut protocol, 7, &job, 1).unwrap();
            assert_eq!(scripted.writes.len(), 3);
            assert_eq!(sets(&scripted).len(), 1);
            assert_eq!(receipt.expected_response, Some(format!("get_mixer#{bank}")));
            assert_eq!(core.snapshot().read_hydration.mixers[&bank], after);
        }
    }
}

#[test]
fn invalid_masks_addresses_ranges_and_json_fail_before_io() {
    for (bank, channel, changes) in [
        (
            4,
            1,
            MixerEdit {
                level: Some(1),
                ..Default::default()
            },
        ),
        (
            0,
            33,
            MixerEdit {
                level: Some(1),
                ..Default::default()
            },
        ),
        (0, 1, MixerEdit::default()),
        (
            0,
            1,
            MixerEdit {
                level: Some(91),
                ..Default::default()
            },
        ),
        (
            0,
            1,
            MixerEdit {
                pan: Some(1),
                ..Default::default()
            },
        ),
        (
            0,
            1,
            MixerEdit {
                pan: Some(63),
                ..Default::default()
            },
        ),
        (
            0,
            0,
            MixerEdit {
                pan: Some(32),
                ..Default::default()
            },
        ),
        (
            0,
            0,
            MixerEdit {
                mute: Some(false),
                ..Default::default()
            },
        ),
        (
            0,
            0,
            MixerEdit {
                solo: Some(false),
                ..Default::default()
            },
        ),
    ] {
        let (core, mut protocol, job) = setup(bank, channel, changes);
        let mut scripted = Io {
            frames: VecDeque::new(),
            writes: vec![],
            on_set: None,
            short_set: false,
        };
        assert!(execute(&core, &mut scripted, &mut protocol, 7, &job, 1).is_err());
        assert!(scripted.writes.is_empty());
        assert!(core.route_device_control(7, job.intent.clone()).is_err());
    }
    for value in [
        serde_json::json!({"level":1.5}),
        serde_json::json!({"level":true}),
        serde_json::json!({"mute":1}),
        serde_json::json!({"muted":true}),
        serde_json::json!({"pan":256}),
    ] {
        let intent = serde_json::json!({"type":"edit_mixer","mixer":0,"channel":1,"changes":value});
        assert!(serde_json::from_value::<ControlIntent>(intent).is_err());
    }
    let (_, _, job) = setup(
        0,
        1,
        MixerEdit {
            pan: Some(2),
            ..Default::default()
        },
    );
    assert!(intent_values(job.intent)
        .unwrap_err()
        .contains("fresh device-control owner"));
}

#[test]
fn no_op_and_preflight_epoch_cancel_deadline_never_transmit_a_set() {
    let before = rows();
    let links = vec![false; 64];
    let (core, mut protocol, mut job) = setup(
        0,
        1,
        MixerEdit {
            pan: Some(before[1].pan),
            ..Default::default()
        },
    );
    let mut scripted = io(0, 1, &before, &before, &links);
    assert!(execute(&core, &mut scripted, &mut protocol, 7, &job, 1)
        .unwrap_err()
        .contains("no SET"));
    assert!(sets(&scripted).is_empty());
    assert_eq!(core.snapshot().read_hydration.mixers[&0], before);
    for kind in 0..8 {
        job.intent = ControlIntent::EditMixer {
            mixer: 0,
            channel: 1,
            changes: MixerEdit {
                level: Some(40),
                ..Default::default()
            },
        };
        job.epoch = 7;
        job.deadline = Instant::now() + Duration::from_secs(7);
        job.cancelled.store(false, Ordering::Release);
        *core.read_only_epoch.lock() = 7;
        *core.transport_mode.lock() = TransportMode::DeviceControl;
        {
            let mut s = core.snapshot.write();
            s.connected = true;
            s.decoded_0x73 = None;
            s.read_hydration.progress.phase = ac_ipc::HydrationPhase::Ready;
        }
        match kind {
            0 => job.epoch = 8,
            1 => job.cancelled.store(true, Ordering::Release),
            2 => job.deadline = Instant::now(),
            3 => *core.read_only_epoch.lock() = 8,
            4 => {
                core.snapshot.write().read_hydration.progress.phase =
                    ac_ipc::HydrationPhase::Partial
            }
            5 => *core.transport_mode.lock() = TransportMode::ReadOnlyHydration,
            6 => core.snapshot.write().connected = false,
            _ => core.snapshot.write().decoded_0x73 = Some(serde_json::json!({"power_on":0})),
        };
        let mut scripted = io(0, 1, &before, &before, &links);
        assert!(execute(&core, &mut scripted, &mut protocol, 7, &job, 1).is_err());
        assert!(scripted.writes.is_empty());
    }
}

#[test]
fn a_healthy_pending_write_keeps_only_the_last_confirmed_observation_until_verified() {
    let before = rows();
    let mut after = before.clone();
    after[1].pan = 62;
    let (core, mut protocol, job) = setup(
        0,
        1,
        MixerEdit {
            pan: Some(62),
            ..Default::default()
        },
    );
    let prior = core.snapshot().read_hydration.mixers[&0].clone();
    let core = Arc::new(core);
    let observed = Arc::clone(&core);
    let mut scripted = io(0, 1, &before, &after, &[false; 64]);
    scripted.on_set = Some(Box::new(move || {
        assert_eq!(observed.snapshot().read_hydration.mixers[&0], prior)
    }));
    execute(&core, &mut scripted, &mut protocol, 7, &job, 1).unwrap();
    assert_eq!(core.snapshot().read_hydration.mixers[&0], after);
}

#[test]
fn an_old_write_failure_cannot_invalidate_a_new_connection_observation() {
    let before = rows();
    let mut after = before.clone();
    after[1].pan = 62;
    let (core, mut protocol, job) = setup(
        0,
        1,
        MixerEdit {
            pan: Some(62),
            ..Default::default()
        },
    );
    let mut newer = core.snapshot().read_hydration.as_ref().clone();
    newer.device_epoch = 8;
    newer.mixers.insert(0, after.clone());
    let core = Arc::new(core);
    let changed = Arc::clone(&core);
    let keep = newer.clone();
    let mut scripted = io(0, 1, &before, &after, &[false; 64]);
    scripted.on_set = Some(Box::new(move || {
        *changed.read_only_epoch.lock() = 8;
        changed.publish_read_hydration(keep.clone()).unwrap();
    }));
    assert!(execute(&core, &mut scripted, &mut protocol, 7, &job, 1).is_err());
    assert_eq!(*core.snapshot().read_hydration, newer);
    assert!(core.snapshot().control_readbacks.is_empty());
    assert_eq!(sets(&scripted).len(), 1);
}

#[test]
fn short_write_sibling_drift_readback_and_link_drift_never_commit() {
    for kind in [0, 1, 2, 3] {
        let before = rows();
        let mut after = before.clone();
        after[1].level = 40;
        let links = vec![false; 64];
        let (core, mut protocol, job) = setup(
            0,
            1,
            MixerEdit {
                level: Some(40),
                ..Default::default()
            },
        );
        if kind == 1 {
            after[2].mute = !after[2].mute;
        }
        if kind == 2 {
            after[1].pan = 62;
        }
        let mut scripted = io(0, 1, &before, &after, &links);
        if kind == 0 {
            scripted.short_set = true;
        }
        if kind == 3 {
            let mut changed = links.clone();
            changed[30] = true;
            *scripted.frames.back_mut().unwrap() = link_frame(&changed);
        }
        let err = execute(&core, &mut scripted, &mut protocol, 7, &job, 1).unwrap_err();
        assert!(!err.contains("no SET"), "{err}");
        assert!(!core.snapshot().read_hydration.mixers.contains_key(&0));
        assert!(core.snapshot().control_readbacks.is_empty());
        assert_eq!(sets(&scripted).len(), 1);
    }
}

#[test]
fn linked_cancel_after_first_write_does_not_send_the_partner_or_commit() {
    let before = rows();
    let mut after = before.clone();
    after[1].level = 40;
    after[2].level = 40;
    let mut links = vec![false; 64];
    links[0] = true;
    let (core, mut protocol, job) = setup(
        0,
        1,
        MixerEdit {
            level: Some(40),
            ..Default::default()
        },
    );
    let mut scripted = io(0, 1, &before, &after, &links);
    let cancelled = job.cancelled.clone();
    scripted.on_set = Some(Box::new(move || cancelled.store(true, Ordering::Release)));
    let err = execute(&core, &mut scripted, &mut protocol, 7, &job, 1).unwrap_err();
    assert!(!err.contains("no SET"));
    assert_eq!(sets(&scripted).len(), 1);
    assert!(!core.snapshot().read_hydration.mixers.contains_key(&0));
    assert!(core.snapshot().control_readbacks.is_empty());
}

#[test]
fn serialized_epoch_request_runs_through_the_bounded_owner_queue_and_publishes_receipt() {
    let before = rows();
    let mut after = before.clone();
    after[9].pan = 62;
    let (core, mut protocol, mut seed) = setup(
        2,
        9,
        MixerEdit {
            pan: Some(62),
            ..Default::default()
        },
    );
    let epoch = 9_007_199_254_740_999_u64;
    *core.read_only_epoch.lock() = epoch;
    core.snapshot.write().read_hydration.device_epoch = epoch;
    seed.epoch = epoch;
    let (sender, receiver) = mpsc::sync_channel(1);
    *core.control_owner.lock() = Some(sender);
    assert!(core
        .snapshot()
        .control_commands
        .iter()
        .any(|c| c == "edit_mixer"));
    let request = RpcRequest {
        id: 29,
        method: RpcMethod::ControlAtEpoch {
            device_epoch: epoch,
            intent: seed.intent,
        },
    };
    let encoded = serde_json::to_string(&request).unwrap();
    assert!(encoded.contains("\"device_epoch\":\"9007199254740999\""));
    let request = serde_json::from_str(&encoded).unwrap();
    let core = Arc::new(core);
    let worker_core = Arc::clone(&core);
    let expected = after.clone();
    let worker = std::thread::spawn(move || {
        let (owner_job, _admission) = receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .into_parts();
        let OwnerJobKind::Control(job) = owner_job else {
            panic!("wrong queue operation")
        };
        let mut scripted = io(2, 9, &before, &after, &[false; 64]);
        let result = execute(&worker_core, &mut scripted, &mut protocol, epoch, &job, 21);
        job.reply.send(result).unwrap();
        scripted.writes
    });
    let response = core.handle_request(request);
    let wire = serde_json::to_string(&response).unwrap();
    let response: ac_ipc::RpcResponse = serde_json::from_str(&wire).unwrap();
    assert_eq!(response.id, 29);
    assert!(response.error.is_none(), "{:?}", response.error);
    let Some(RpcResult::Control(receipt)) = response.result else {
        panic!("missing control receipt")
    };
    assert!(receipt.state_committed && receipt.transmitted);
    assert_eq!(receipt.device_epoch, epoch);
    assert_eq!(core.snapshot().read_hydration.mixers[&2], expected);
    let fields = &core.snapshot().control_readbacks["set_mixer#2:9"].fields;
    assert_eq!(fields["edited_fields"], serde_json::json!({"pan":62}));
    assert_eq!(worker.join().unwrap().len(), 5);
}
