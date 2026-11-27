use super::*;
use ac_ipc::{RoutingChange, RoutingSource};
use std::collections::VecDeque;

struct Io<'a> {
    frames: VecDeque<Vec<u8>>,
    writes: Vec<Vec<u8>>,
    on_set: Option<Box<dyn FnMut() + 'a>>,
    short: bool,
}
impl QualificationIo for Io<'_> {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, ac_device::HidError> {
        self.writes.push(report.to_vec());
        if report[0] == 0x70 {
            if let Some(hook) = self.on_set.as_mut() {
                hook();
            }
            if self.short {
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
fn rows(bank: u8) -> Vec<RoutingSource> {
    let width = ac_proto::addressing::routing_destination_width(bank).unwrap();
    (0..64)
        .map(|i| {
            if i < width {
                RoutingSource {
                    in_periph_id: 0,
                    in_chann: (i % 4) as u8,
                }
            } else {
                RoutingSource {
                    in_periph_id: 250 + (i / 32) as u8,
                    in_chann: i as u8,
                }
            }
        })
        .collect()
}
fn response(bank: u8, rows: &[RoutingSource]) -> Vec<u8> {
    let mut frame = vec![0; 320];
    frame[0] = 0x75;
    frame[4] = 16;
    frame[8] = 3;
    frame[12] = bank;
    frame[16] = bank;
    for (i, row) in rows.iter().enumerate() {
        frame[17 + i * 2] = row.in_periph_id;
        frame[18 + i * 2] = row.in_chann;
    }
    frame
}
fn cyclic(protocol: &Protocol, count: u8) -> Vec<u8> {
    let raw = include_str!("../../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl")
        .lines()
        .skip(1)
        .find_map(|line| {
            let row: JsonValue = serde_json::from_str(line).unwrap();
            let raw = hex::decode(row["hex"].as_str().unwrap()).unwrap();
            (raw[0] == 0x73).then_some(raw)
        })
        .unwrap();
    let ac_device::CyclicEvent::MainStatus(event) =
        ac_device::decode_cyclic_event(protocol, &raw).unwrap()
    else {
        panic!("main")
    };
    let mut fields = event.decoded;
    fields.insert("power_on".into(), SchemaValue::UInt(1));
    fields.insert(
        "adat_avail_channels".into(),
        SchemaValue::UInt(count.into()),
    );
    let mut frame = vec![0; 16];
    frame[0] = 0x73;
    frame.extend(
        ac_schema::encode_fields(protocol.format.cyclic_fields(0x73).unwrap(), &fields).unwrap(),
    );
    frame.resize(320, 0);
    frame
}
fn change(entry: u8, peripheral: u8, channel: u8) -> RoutingChange {
    RoutingChange {
        entry_index: entry,
        in_periph_id: peripheral,
        in_chann: channel,
    }
}
fn setup(bank: u8, changes: Vec<RoutingChange>) -> (DaemonCore, Protocol, Job) {
    let (core, protocol, job) = tests::setup(ControlIntent::EditRouting {
        bank_idx: bank,
        changes,
    });
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    {
        let mut s = core.snapshot.write();
        s.connected = true;
        s.read_hydration.device_epoch = 7;
        s.read_hydration.progress.phase = ac_ipc::HydrationPhase::Ready;
        // The cache deliberately disagrees with every fresh GET.
        s.read_hydration.routing_banks.insert(
            bank,
            vec![
                RoutingSource {
                    in_periph_id: 9,
                    in_chann: 0
                };
                64
            ],
        );
    }
    (core, protocol, job)
}
fn io(
    bank: u8,
    before: &[RoutingSource],
    after: &[RoutingSource],
    protocol: &Protocol,
    adat: bool,
) -> Io<'static> {
    let mut frames = VecDeque::from([response(bank, before)]);
    if adat {
        frames.push_back(cyclic(protocol, 8));
    }
    frames.push_back(response(bank, after));
    if adat {
        frames.push_back(cyclic(protocol, 8));
    }
    Io {
        frames,
        writes: vec![],
        on_set: None,
        short: false,
    }
}
fn sets(io: &Io<'_>) -> usize {
    io.writes.iter().filter(|r| r[0] == 0x70).count()
}

#[test]
fn all_172_destination_entries_merge_fresh_banks_and_preserve_both_tails() {
    let output = std::env::var_os("AC_ROUTING_EDIT_FIXTURE_OUTPUT");
    let mut cases = vec![];
    for bank in 0..14 {
        for entry in 0..ac_proto::addressing::routing_destination_width(bank).unwrap() {
            let changes = vec![change(entry as u8, 1, (entry % 16) as u8)];
            let (core, mut protocol, job) = setup(bank, changes.clone());
            let before = rows(bank);
            let mut after = before.clone();
            after[entry] = RoutingSource {
                in_periph_id: 1,
                in_chann: (entry % 16) as u8,
            };
            let mut io = io(bank, &before, &after, &protocol, bank == 7);
            let receipt = execute(&core, &mut io, &mut protocol, 7, &job, 77).unwrap();
            assert!(receipt.state_committed);
            assert_eq!(sets(&io), 1);
            assert_eq!(io.writes.len(), 3);
            assert_eq!(core.snapshot().read_hydration.routing_banks[&bank], after);
            assert_eq!(
                core.snapshot().control_readbacks[&format!("set_routing#{bank}")].fields
                    ["edited_entries"],
                serde_json::to_value(&changes).unwrap()
            );
            for raw in io.writes.iter().filter(|r| r[0] != 0x70) {
                assert!(
                    matches!(decode_packet(raw).unwrap(),Packet::Get{ext2:3,ext3,..} if ext3==bank)
                );
            }
            cases.push(serde_json::json!({"bank":bank,"changes":changes,"before":before,"after":after,"reports_hex":io.writes.iter().map(hex::encode).collect::<Vec<_>>()}));
        }
    }
    assert_eq!(cases.len(), 172);
    if let Some(path) = output {
        let path = std::path::PathBuf::from(path);
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        assert!(
            path.is_absolute()
                && path.starts_with(root.join("target"))
                && !path
                    .components()
                    .any(|v| v == std::path::Component::ParentDir)
        );
        std::fs::write(path,serde_json::to_vec_pretty(&serde_json::json!({"hardware_io":false,"computer_use":false,"observations":"synthetic scripted fresh GETs","cases":cases})).unwrap()).unwrap();
    }
}
#[test]
fn successive_edits_and_multi_entry_changes_preserve_the_first_edit() {
    let (core, mut protocol, mut job) = setup(6, vec![change(0, 9, 0)]);
    let before = rows(6);
    let mut after = before.clone();
    after[0] = RoutingSource {
        in_periph_id: 9,
        in_chann: 0,
    };
    execute(
        &core,
        &mut io(6, &before, &after, &protocol, false),
        &mut protocol,
        7,
        &job,
        1,
    )
    .unwrap();
    job.intent = ControlIntent::EditRouting {
        bank_idx: 6,
        changes: vec![change(1, 10, 1), change(15, 1, 15)],
    };
    let mut last = after.clone();
    last[1] = RoutingSource {
        in_periph_id: 10,
        in_chann: 1,
    };
    last[15] = RoutingSource {
        in_periph_id: 1,
        in_chann: 15,
    };
    execute(
        &core,
        &mut io(6, &after, &last, &protocol, false),
        &mut protocol,
        7,
        &job,
        2,
    )
    .unwrap();
    assert_eq!(core.snapshot().read_hydration.routing_banks[&6], last);
}
#[test]
fn invalid_duplicate_empty_tail_or_unknown_source_edits_fail_before_io() {
    for (bank, changes) in [
        (14, vec![change(0, 0, 0)]),
        (0, vec![]),
        (0, vec![change(0, 0, 1), change(0, 1, 1)]),
        (0, vec![change(4, 0, 0)]),
        (6, vec![change(0, 12, 0)]),
        (6, vec![change(0, 1, 16)]),
        (6, vec![change(32, 0, 0)]),
    ] {
        let (core, mut protocol, job) = setup(6, vec![change(0, 9, 0)]);
        let job = Job {
            intent: ControlIntent::EditRouting {
                bank_idx: bank,
                changes,
            },
            ..job
        };
        let mut io = Io {
            frames: VecDeque::new(),
            writes: vec![],
            on_set: None,
            short: false,
        };
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert!(io.writes.is_empty());
    }
    for text in [
        r#"{"type":"edit_routing","bank_idx":0,"changes":[{"entry_index":0,"in_periph_id":0,"in_chann":0,"extra":0}]}"#,
        r#"{"type":"edit_routing","bank_idx":0,"changes":[{"entry_index":-1,"in_periph_id":0,"in_chann":0}]}"#,
        r#"{"type":"edit_routing","bank_idx":0,"changes":[{"entry_index":0,"in_periph_id":0}]}"#,
    ] {
        assert!(serde_json::from_str::<ControlIntent>(text).is_err());
    }
}
#[test]
fn stale_epoch_deadline_mode_standby_and_cancellation_refuse_before_io() {
    for cause in 0..6 {
        let (core, mut protocol, mut job) = setup(6, vec![change(0, 9, 0)]);
        match cause {
            0 => job.epoch = 8,
            1 => job.deadline = Instant::now(),
            2 => *core.transport_mode.lock() = TransportMode::ReadOnlyHydration,
            3 => core.snapshot.write().decoded_0x73 = Some(serde_json::json!({"power_on":0})),
            4 => job.cancelled.store(true, Ordering::Release),
            _ => core.snapshot.write().connected = false,
        }
        let mut io = Io {
            frames: VecDeque::new(),
            writes: vec![],
            on_set: None,
            short: false,
        };
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert!(io.writes.is_empty());
    }
}
#[test]
fn noop_publishes_fresh_observation_without_set() {
    let before = rows(6);
    let (core, mut protocol, job) = setup(6, vec![change(0, 0, 0)]);
    let mut io = io(6, &before, &before, &protocol, false);
    assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
        .unwrap_err()
        .contains("already"));
    assert_eq!(sets(&io), 0);
    assert_eq!(core.snapshot().read_hydration.routing_banks[&6], before);
}
#[test]
fn short_write_wrong_bank_and_sibling_or_either_tail_drift_retire_authority() {
    for case in 0..5 {
        let before = rows(0);
        let mut after = before.clone();
        after[0] = RoutingSource {
            in_periph_id: 9,
            in_chann: 0,
        };
        let (core, mut protocol, job) = setup(0, vec![change(0, 9, 0)]);
        if case >= 2 {
            let index = [1, 10, 63][case - 2];
            after[index].in_chann ^= 1;
        }
        let mut io = io(0, &before, &after, &protocol, false);
        io.short = case == 0;
        if case == 1 {
            io.frames.back_mut().unwrap()[16] = 1;
        }
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert_eq!(sets(&io), 1);
        assert!(!core
            .snapshot()
            .read_hydration
            .routing_banks
            .contains_key(&0));
    }
}
#[test]
fn fresh_adat_enablement_blocks_unavailable_changes_and_detects_later_change() {
    for (bank, source, entry, channel, count) in [
        (7, 1, 7, 0, 4),
        (6, 2, 0, 7, 4),
        (7, 1, 0, 0, 8),
        (6, 2, 0, 0, 8),
    ] {
        let before = rows(bank);
        let mut after = before.clone();
        after[entry as usize] = RoutingSource {
            in_periph_id: source,
            in_chann: channel,
        };
        let (core, mut protocol, job) = setup(bank, vec![change(entry, source, channel)]);
        let mut io = io(bank, &before, &after, &protocol, true);
        io.frames[1] = cyclic(&protocol, count);
        if count == 8 {
            *io.frames.back_mut().unwrap() = cyclic(&protocol, 4);
        }
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap_err()
            .contains("ADAT"));
        assert_eq!(sets(&io), usize::from(count == 8));
        assert!(!core
            .snapshot()
            .read_hydration
            .routing_banks
            .contains_key(&bank));
    }
}
#[test]
fn an_old_failed_write_cannot_retire_a_new_connection_bank() {
    let before = rows(6);
    let mut after = before.clone();
    after[0] = RoutingSource {
        in_periph_id: 9,
        in_chann: 0,
    };
    let (core, mut protocol, job) = setup(6, vec![change(0, 9, 0)]);
    let mut io = io(6, &before, &after, &protocol, false);
    io.on_set = Some(Box::new(|| {
        *core.read_only_epoch.lock() = 8;
        let mut s = core.snapshot.write();
        s.device_epoch = 8;
        s.read_hydration.device_epoch = 8;
        s.read_hydration.routing_banks.insert(6, before.clone());
    }));
    assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
    assert_eq!(core.snapshot().read_hydration.device_epoch, 8);
    assert_eq!(core.snapshot().read_hydration.routing_banks[&6], before);
}

#[test]
fn serialized_exact_epoch_request_uses_the_bounded_owner_queue() {
    let epoch = 9_007_199_254_740_999;
    let (core, mut protocol, seed) = setup(6, vec![change(0, 9, 0)]);
    let before = rows(6);
    let mut after = before.clone();
    after[0] = RoutingSource {
        in_periph_id: 9,
        in_chann: 0,
    };
    *core.read_only_epoch.lock() = epoch;
    core.snapshot.write().read_hydration.device_epoch = epoch;
    let (tx, rx) = mpsc::sync_channel(4);
    *core.control_owner.lock() = Some(tx);
    let request:ac_ipc::RpcRequest=serde_json::from_str(r#"{"id":17,"method":{"method":"control_at_epoch","params":{"device_epoch":"9007199254740999","intent":{"type":"edit_routing","bank_idx":6,"changes":[{"entry_index":0,"in_periph_id":9,"in_chann":0}]}}}}"#).unwrap();
    let ac_ipc::RpcMethod::ControlAtEpoch {
        device_epoch,
        intent,
    } = request.method
    else {
        panic!("typed epoch request")
    };
    let mut io = io(6, &before, &after, &protocol, false);
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| core.route_device_control(device_epoch, intent));
        let (owner_job, _admission) = rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .into_parts();
        let OwnerJobKind::Control(job) = owner_job else {
            panic!("control job")
        };
        assert_eq!(job.epoch, epoch);
        assert!(job.deadline > seed.deadline - Duration::from_secs(1));
        let result = execute(&core, &mut io, &mut protocol, epoch, &job, 2);
        job.reply.send(result).unwrap();
        let receipt = sender.join().unwrap().unwrap();
        assert_eq!(receipt.device_epoch, epoch);
        assert!(serde_json::to_string(&receipt)
            .unwrap()
            .contains("\"device_epoch\":\"9007199254740999\""));
    });
    assert_eq!(sets(&io), 1);
}
