use super::*;
use ac_device::afx_config::cabinet::{self, Kernel};
use ac_ipc::AfxSlotIdentity;
use std::collections::VecDeque;
fn stock() -> JsonValue {
    serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/cabinet_stock_contract_1.9.22.json"
    ))
    .unwrap()
}
fn input(row: &JsonValue) -> BTreeMap<String, f64> {
    cabinet::FIELDS
        .iter()
        .map(|f| (f.0.to_owned(), row["state"][f.0].as_f64().unwrap()))
        .collect()
}
fn kernel(row: &JsonValue, rate: u32) -> Kernel {
    Kernel {
        impulse: hex::decode(row["impulse_hex"].as_str().unwrap()).unwrap(),
        biquads: hex::decode(row["biquads_hex"].as_str().unwrap()).unwrap(),
        sample_rate: rate,
        sha256: row["kernel_sha256"].as_str().unwrap().into(),
    }
}
fn record(row: &JsonValue, protocol: &Protocol) -> Vec<u8> {
    let mut raw = vec![1];
    let (_, values) = intent_values(ControlIntent::SetCabinetConf {
        inst_id: 0,
        values: input(row),
    })
    .unwrap();
    let logical = protocol
        .encode_set_named("set_guitar_cab_conf", &values)
        .unwrap();
    let Packet::Set { body, .. } = decode_packet(&logical).unwrap() else {
        panic!()
    };
    raw.extend(&body[3..]);
    assert_eq!(raw.len(), 40);
    raw
}
struct Io {
    configs: [Vec<u8>; 2],
    rack: BTreeMap<u8, Vec<AfxSlotIdentity>>,
    pending: VecDeque<Vec<u8>>,
    linked: bool,
    want_cyclic: bool,
    base: u8,
    sets: Vec<Vec<u8>>,
    bad_sibling: bool,
    short_at: Option<usize>,
}
impl QualificationIo for Io {
    fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
        match decode_packet(p).unwrap() {
            Packet::Get {
                seq, ext2, ext3, ..
            } => {
                let mut raw: Vec<_> = [0x75u32, u32::from(seq), u32::from(ext2), u32::from(ext3)]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect();
                match (seq, ext2, ext3) {
                    (16, 25, strip @ 0..=35) => {
                        for slot in &self.rack[&strip] {
                            raw.extend([slot.type_id, slot.inst]);
                        }
                    }
                    (16, 11, 4) => {
                        raw.extend([u8::from(self.linked)]);
                        raw.resize(34, 0);
                    }
                    (17, 7, 4) => {
                        raw[12..16].copy_from_slice(&0x8000_0004u32.to_le_bytes());
                        for c in &self.configs {
                            raw.extend(c);
                        }
                    }
                    _ => panic!("unexpected cabinet GET {seq}/{ext2}/{ext3}"),
                }
                raw.resize(320, 0);
                self.pending.push_back(raw);
            }
            Packet::Set {
                payload_id, body, ..
            } => {
                self.sets.push(p.to_vec());
                if self.short_at == Some(self.sets.len()) {
                    return Ok(p.len() - 1);
                }
                if payload_id == 21 {
                    assert_eq!(body[0], 4);
                    assert!(body[2] <= 1);
                    match body[1] {
                        0 => {
                            assert_eq!(body.len(), 246);
                            assert_eq!(&body[3..5], &512i16.to_le_bytes());
                            assert!(body[5] < 5);
                        }
                        1 => assert_eq!(body.len(), 83),
                        2 => {
                            assert_eq!(body.len(), 42);
                            self.configs[usize::from(body[2])][1..].copy_from_slice(&body[3..]);
                            if self.bad_sibling {
                                self.configs[usize::from(body[2] ^ 1)][1] ^= 1;
                            }
                        }
                        _ => panic!("unknown cabinet selector"),
                    }
                } else {
                    assert_eq!(body.len(), 1);
                    self.base = body[0];
                }
            }
            _ => panic!("unexpected cabinet packet"),
        }
        Ok(p.len())
    }
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        if let Some(raw) = self.pending.pop_front() {
            return Ok(Some(raw));
        }
        if self.want_cyclic && !timeout.is_zero() {
            self.want_cyclic = false;
            let mut raw = vec![0; 320];
            raw[0] = 0x73;
            raw[18] = self.base;
            return Ok(Some(raw));
        }
        Ok(None)
    }
    fn drain_pending(&mut self) -> Result<(), ac_device::HidError> {
        assert!(self.pending.is_empty());
        self.want_cyclic = true;
        Ok(())
    }
}
fn setup(linked: bool, intent: ControlIntent) -> (DaemonCore, Protocol, Io, Job) {
    let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
    let core = DaemonCore::new(ac_device::default_report_format_path()).unwrap();
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    let mut rack = BTreeMap::new();
    for i in 0..36 {
        rack.insert(
            i,
            vec![
                AfxSlotIdentity {
                    type_id: 0,
                    inst: 0
                };
                4
            ],
        );
    }
    rack.get_mut(&0).unwrap()[0] = AfxSlotIdentity {
        type_id: 4,
        inst: 0,
    };
    rack.get_mut(&(if linked { 1 } else { 0 })).unwrap()[if linked { 0 } else { 1 }] =
        AfxSlotIdentity {
            type_id: 4,
            inst: 1,
        };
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
        s.read_hydration.afx_strips = rack.clone();
    }
    let f = stock();
    let configs = [
        record(&f["vectors"][0], &protocol),
        record(&f["vectors"][0], &protocol),
    ];
    let io = Io {
        configs,
        rack,
        pending: VecDeque::new(),
        linked,
        want_cyclic: false,
        base: 1,
        sets: vec![],
        bad_sibling: false,
        short_at: None,
    };
    let (tx, _) = mpsc::channel();
    let job = Job {
        afx2daw_owner: None,
        epoch: 7,
        intent,
        deadline: Instant::now() + Duration::from_secs(20),
        cancelled: Arc::new(AtomicBool::new(false)),
        reply: tx,
    };
    (core, protocol, io, job)
}
#[test]
fn cabinet_full_sequence_preserves_unlinked_loaded_sibling_and_normalizes_floats() {
    let f = stock();
    let row = f["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["state"]["model"] == 1 && r["sample_rate"] == 44100)
        .unwrap();
    let wanted = input(row);
    let (core, mut protocol, mut io, job) = setup(
        false,
        ControlIntent::SetCabinetConf {
            inst_id: 1,
            values: wanted.clone(),
        },
    );
    let before = io.configs[0].clone();
    let r = execute_with_renderer(&core, &mut io, &mut protocol, 7, &job, 1, |values, rate| {
        assert_eq!(values, &wanted);
        assert_eq!(rate, 44100);
        Ok(kernel(row, rate))
    })
    .unwrap();
    assert!(r.transmitted && r.state_committed);
    assert_eq!(r.supporting_encoded_hex.len(), 6);
    assert_eq!(io.sets.len(), 7);
    assert_eq!(io.configs[0], before);
    assert_eq!(io.configs[1], record(row, &protocol));
    assert_eq!(
        core.snapshot().control_readbacks["set_guitar_cab_conf#1"].fields["sample_rate"],
        44100
    );
}
#[test]
fn linked_cabinets_use_separate_instance_kernels_and_complete_bank_confirmation() {
    let f = stock();
    let row = &f["vectors"][7];
    let (core, mut protocol, mut io, job) = setup(
        true,
        ControlIntent::SetCabinetConf {
            inst_id: 0,
            values: input(row),
        },
    );
    let r = execute_with_renderer(&core, &mut io, &mut protocol, 7, &job, 1, |_, rate| {
        Ok(kernel(row, rate))
    })
    .unwrap();
    assert_eq!(r.supporting_encoded_hex.len(), 13);
    assert_eq!(io.sets.len(), 14);
    assert_eq!(io.configs[0], io.configs[1]);
    for (index, raw) in io.sets.iter().enumerate() {
        let Packet::Set { body, .. } = decode_packet(raw).unwrap() else {
            panic!()
        };
        assert_eq!(body[2], u8::from(index >= 7));
    }
}
#[test]
fn missing_renderer_short_upload_and_wrong_sibling_never_commit_or_retry() {
    let f = stock();
    let row = &f["vectors"][7];
    for failure in 0..3 {
        let (core, mut protocol, mut io, job) = setup(
            false,
            ControlIntent::SetCabinetConf {
                inst_id: 1,
                values: input(row),
            },
        );
        io.short_at = if failure == 1 { Some(3) } else { None };
        io.bad_sibling = failure == 2;
        let result = execute_with_renderer(&core, &mut io, &mut protocol, 7, &job, 1, |_, rate| {
            if failure == 0 {
                Err("missing renderer".into())
            } else {
                Ok(kernel(row, rate))
            }
        });
        assert!(result.is_err());
        assert_eq!(io.sets.len(), [0, 3, 7][failure]);
        assert!(core.snapshot().control_readbacks.is_empty());
    }
}
#[test]
fn sample_rate_change_rebuilds_both_loaded_cabinets_at_the_new_rate() {
    let f = stock();
    let row = &f["vectors"][0];
    let (core, mut protocol, mut io, job) = setup(false, ControlIntent::SetSampleRate { index: 2 });
    let before = io.configs.clone();
    let mut rates = vec![];
    let r = execute_with_renderer(&core, &mut io, &mut protocol, 7, &job, 1, |_, rate| {
        rates.push(rate);
        Ok(kernel(row, rate))
    })
    .unwrap();
    assert_eq!(rates, vec![48000, 48000]);
    assert_eq!(io.base, 2);
    assert_eq!(io.configs, before);
    assert_eq!(io.sets.len(), 15);
    assert_eq!(r.supporting_encoded_hex.len(), 14);
    assert!(r.state_committed);
}
