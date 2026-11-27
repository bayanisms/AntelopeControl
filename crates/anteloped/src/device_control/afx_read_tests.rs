//! Explicit reads reuse only a complete current-epoch addressed rack.
use super::*;
use std::collections::VecDeque;

struct Io {
    tid: u8,
    pair: u8,
    banks: BTreeMap<[u32; 3], Vec<u8>>,
    pending: VecDeque<Vec<u8>>,
    gets: Vec<[u32; 4]>,
    fail_strip: Option<u8>,
}
impl QualificationIo for Io {
    fn write_report(&mut self, packet: &[u8]) -> Result<usize, ac_device::HidError> {
        assert!(matches!(decode_packet(packet).unwrap(), Packet::Get { .. }));
        let h: Vec<_> = packet[..16]
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        let h: [u32; 4] = h.try_into().unwrap();
        assert_ne!(h[2], 19);
        self.gets.push(h);
        if h[1] == 16 && h[2] == 25 {
            let strip = h[3] as u8;
            if self.fail_strip == Some(strip) {
                return Err(ac_device::HidError::Write);
            }
            let mut raw: Vec<_> = [0x75_u32, h[1], h[2], h[3]]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            if strip / 2 == self.pair {
                raw.extend([self.tid, strip % 2]);
            }
            raw.resize(320, 0);
            self.pending.push_back(raw);
        } else {
            let key = [h[1], h[2], h[3]];
            self.pending.push_back(
                self.banks
                    .get(&key)
                    .unwrap_or_else(|| {
                        panic!(
                            "type {} requested {key:?}; fixtures {:?}",
                            self.tid,
                            self.banks.keys()
                        )
                    })
                    .clone(),
            );
        }
        Ok(packet.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        Ok(self.pending.pop_front())
    }
}

fn setup(tid: u8, raw: Vec<u8>) -> (DaemonCore, Protocol, Io) {
    let (core, protocol, _) = tests::setup(ControlIntent::SetAfxBypass {
        type_id: tid,
        inst_id: 0,
        bypassed: true,
    });
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    {
        let mut state = core.snapshot.write();
        state.connected = true;
        state.device_epoch = 7;
        state.read_hydration.device_epoch = 7;
    }
    let key: Vec<_> = raw[4..16]
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    let io = Io {
        tid,
        pair: 1,
        banks: BTreeMap::from([(key.try_into().unwrap(), raw)]),
        pending: VecDeque::new(),
        gets: vec![],
        fail_strip: None,
    };
    (core, protocol, io)
}

fn read(
    core: &DaemonCore,
    protocol: &mut Protocol,
    io: &mut Io,
    tid: u8,
) -> Result<BTreeMap<String, JsonValue>, String> {
    let (reply, _) = mpsc::channel();
    execute_afx_read(
        core,
        io,
        protocol,
        7,
        &AfxReadJob {
            epoch: 7,
            type_id: tid,
            instance: 0,
            deadline: Instant::now() + Duration::from_secs(6),
            cancelled: Arc::new(AtomicBool::new(false)),
            reply,
        },
    )
}

fn vectors() -> Vec<(u8, Vec<u8>)> {
    let fixture: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/bulk_afx_links_plan_1.9.22.json"
    ))
    .unwrap();
    let mut rows: Vec<_> = fixture["families"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["type_id"].as_u64().unwrap() as u8,
                hex::decode(r["bank_reply_hex"].as_str().unwrap()).unwrap(),
            )
        })
        .collect();
    let guitars: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/guitar_four_stock_1.9.22.json"
    ))
    .unwrap();
    rows.extend([
        (
            3,
            hex::decode(guitars["amp_bank_reply_hex"].as_str().unwrap()).unwrap(),
        ),
        (
            4,
            hex::decode(guitars["cabinet_bank_reply_hex"].as_str().unwrap()).unwrap(),
        ),
    ]);
    let replies: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/get_response_decoding_1.9.22.json"
    ))
    .unwrap();
    for tid in [1, 2] {
        let page = ac_device::afx_config::ConfigPage::for_instance(tid, 0).unwrap();
        let row = replies["response_cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["request"] == page.spec().request && r["case"] == "pattern")
            .unwrap();
        let mut raw = hex::decode(row["response_hex"].as_str().unwrap()).unwrap();
        // The stock fixture uses the default header. ClearQ instance zero
        // explicitly selects page zero rather than that default page one.
        raw[12..16].copy_from_slice(&u32::from(page.ext3()).to_le_bytes());
        rows.push((tid, raw));
    }
    rows
}

#[test]
fn all_48_families_keep_first_read_identity_checks_then_reconfirm_two_strips() {
    let cases = vectors();
    assert_eq!(cases.len(), 48);
    for (tid, raw) in cases {
        let (core, mut protocol, mut io) = setup(tid, raw);
        let first = read(&core, &mut protocol, &mut io, tid).unwrap();
        assert_eq!(
            io.gets.len(),
            37,
            "type {tid}: first read needs all36 strips"
        );
        let again = read(&core, &mut protocol, &mut io, tid).unwrap();
        assert_eq!(again, first, "type {tid}");
        assert_eq!(
            io.gets.len(),
            40,
            "type {tid}: repeated read uses two strips and one bank"
        );
        assert_eq!(io.gets[37][3], 2);
        assert_eq!(io.gets[38][3], 3);
        let count = io.gets.len();
        read(&core, &mut protocol, &mut io, 0).unwrap();
        assert_eq!(
            io.gets.len() - count,
            36,
            "explicit whole-rack read remains complete"
        );
    }
}

#[test]
fn partial_stale_or_error_caches_fall_back_to_full_addressed_reads() {
    for damage in 0..5 {
        let (tid, raw) = vectors().into_iter().find(|v| v.0 == 9).unwrap();
        let (core, mut protocol, mut io) = setup(tid, raw);
        read(&core, &mut protocol, &mut io, tid).unwrap();
        {
            let mut state = core.snapshot.write();
            match damage {
                0 => {
                    state.read_hydration.afx_addressed.remove(&0);
                }
                1 => state.read_hydration.device_epoch = 6,
                2 => {
                    state
                        .read_hydration
                        .errors
                        .insert("get_afx_order".into(), "stale".into());
                }
                3 => {
                    state
                        .read_hydration
                        .errors
                        .insert("get_afx_strip_order#35".into(), "stale".into());
                }
                _ => {
                    state.read_hydration.afx_strips.get_mut(&35).unwrap().pop();
                }
            }
        }
        let before = io.gets.len();
        read(&core, &mut protocol, &mut io, tid).unwrap();
        assert_eq!(io.gets.len() - before, 37, "cache damage {damage}");
    }
}

#[test]
fn removed_instance_publishes_the_fresh_rack_without_a_parameter_get() {
    let (tid, raw) = vectors().into_iter().find(|v| v.0 == 9).unwrap();
    let (core, mut protocol, mut io) = setup(tid, raw);
    read(&core, &mut protocol, &mut io, tid).unwrap();
    io.tid = 8;
    let before = io.gets.len();
    assert!(read(&core, &mut protocol, &mut io, tid)
        .unwrap_err()
        .contains("no parameter GET"));
    assert_eq!(io.gets.len() - before, 38);
    let state = core.snapshot();
    assert_eq!(state.read_hydration.afx_strips[&2][0].type_id, 8);
    assert!(state.read_hydration.afx_configs.is_empty());
}

#[test]
fn changed_placement_is_resolved_in_full_and_failed_refresh_never_publishes() {
    let (tid, raw) = vectors().into_iter().find(|v| v.0 == 9).unwrap();
    let (core, mut protocol, mut io) = setup(tid, raw);
    read(&core, &mut protocol, &mut io, tid).unwrap();
    io.pair = 2;
    let before = io.gets.len();
    read(&core, &mut protocol, &mut io, tid).unwrap();
    assert_eq!(io.gets.len() - before, 39);
    assert_eq!(
        core.snapshot().read_hydration.afx_strips[&4][0].type_id,
        tid
    );
    assert_eq!(core.snapshot().read_hydration.afx_strips[&2][0].type_id, 0);
    let prior = core.snapshot().read_hydration.clone();
    io.fail_strip = Some(4);
    let before = io.gets.len();
    assert!(read(&core, &mut protocol, &mut io, tid).is_err());
    assert_eq!(io.gets.len() - before, 1);
    assert_eq!(core.snapshot().read_hydration, prior);
}
