//! Four selected guitar identities, original wire bytes and sibling preservation.
use super::*;
use ac_device::afx_config::cabinet::{self, Kernel};
use std::collections::VecDeque;
fn fixture() -> JsonValue {
    serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/guitar_four_stock_1.9.22.json"
    ))
    .unwrap()
}
struct Io {
    tid: u8,
    records: [Vec<u8>; 4],
    pending: VecDeque<Vec<u8>>,
    sets: Vec<Vec<u8>>,
    requests: Vec<u8>,
    want_cyclic: bool,
    corrupt: u8,
}
impl QualificationIo for Io {
    fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
        match decode_packet(p).unwrap() {
            Packet::Get {
                seq, ext2, ext3, ..
            } => {
                let mut raw: Vec<_> = [0x75_u32, u32::from(seq), u32::from(ext2), u32::from(ext3)]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect();
                match (seq, ext2, ext3) {
                    (16, 25, strip @ 0..=35) => {
                        if strip == 0 {
                            for id in 0..4 {
                                raw.extend([self.tid, id]);
                            }
                        }
                    }
                    (16, 11, 4) => {}
                    (17, 7, tid) if tid == self.tid => {
                        self.requests.push(p[16]);
                        assert!(p[16] < 4);
                        raw[12..16]
                            .copy_from_slice(&(0x80000000_u32 | u32::from(tid)).to_le_bytes());
                        for record in &self.records {
                            raw.extend(record);
                        }
                    }
                    _ => panic!("unexpected GET {seq}/{ext2}/{ext3}"),
                }
                raw.resize(320, 0);
                self.pending.push_back(raw);
            }
            Packet::Set {
                payload_id, body, ..
            } => {
                self.sets.push(p.to_vec());
                let id;
                if payload_id == 24 {
                    assert_eq!(body[1], self.tid);
                    id = usize::from(body[0]);
                    self.records[id][0] = body[2];
                } else if payload_id == 21 && body[0] == 3 {
                    id = usize::from(body[1]);
                    self.records[id][1..].copy_from_slice(&body[2..]);
                } else if payload_id == 21 && body[0] == 4 {
                    id = usize::from(body[2]);
                    if body[1] != 2 {
                        return Ok(p.len());
                    }
                    self.records[id][1..].copy_from_slice(&body[3..]);
                } else {
                    panic!("unexpected SET");
                }
                assert!(id < 4);
                if self.corrupt == 1 {
                    self.records[(id + 1) % 4][1] ^= 1;
                } else if self.corrupt == 2 {
                    self.records[id][1] ^= 1;
                } else if self.corrupt == 3 {
                    self.records[id][0] ^= 1;
                }
            }
            _ => panic!("unexpected packet"),
        }
        Ok(p.len())
    }
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        if let Some(frame) = self.pending.pop_front() {
            return Ok(Some(frame));
        }
        if self.want_cyclic && !timeout.is_zero() {
            self.want_cyclic = false;
            let mut frame = vec![0; 320];
            frame[0] = 0x73;
            frame[18] = 1;
            return Ok(Some(frame));
        }
        if !timeout.is_zero() {
            std::thread::sleep(timeout.min(Duration::from_millis(1)));
        }
        Ok(None)
    }
    fn drain_pending(&mut self) -> Result<(), ac_device::HidError> {
        assert!(self.pending.is_empty());
        self.want_cyclic = true;
        Ok(())
    }
}
fn setup(tid: u8, intent: ControlIntent) -> (DaemonCore, Protocol, Job, Io) {
    let (core, p, j) = tests::setup(intent);
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    {
        let mut snapshot = core.snapshot.write();
        snapshot.connected = true;
        snapshot.device_epoch = 7;
        snapshot.read_hydration.device_epoch = 7;
    }
    let f = fixture();
    let raw = hex::decode(
        f[if tid == 3 {
            "amp_bank_reply_hex"
        } else {
            "cabinet_bank_reply_hex"
        }]
        .as_str()
        .unwrap(),
    )
    .unwrap();
    let n = if tid == 3 { 17 } else { 40 };
    let io = Io {
        tid,
        records: std::array::from_fn(|i| raw[16 + i * n..16 + (i + 1) * n].to_vec()),
        pending: VecDeque::new(),
        sets: vec![],
        requests: vec![],
        want_cyclic: false,
        corrupt: 0,
    };
    (core, p, j, io)
}
fn values(row: &JsonValue) -> BTreeMap<String, f64> {
    serde_json::from_value(row["values"].clone()).unwrap()
}
#[test]
fn all_amp_and_cabinet_ids_match_stock_and_preserve_other_records() {
    let f = fixture();
    for tid in [3, 4] {
        for id in 0..4 {
            let row = &f[if tid == 3 { "amp" } else { "cabinet" }][id];
            let intent = if tid == 3 {
                ControlIntent::SetAfxConf {
                    plugin: "guitar_amp".into(),
                    inst_id: id as u8,
                    values: serde_json::from_value(row["values"].clone()).unwrap(),
                }
            } else {
                ControlIntent::SetCabinetConf {
                    inst_id: id as u8,
                    values: values(row),
                }
            };
            let (core, mut p, j, mut io) = setup(tid, intent);
            io.records[id][1] = if id == 0 { 1 } else { 0 };
            let before = io.records.clone();
            let r = execute_with_renderer(&core, &mut io, &mut p, 7, &j, 1, |_, rate| {
                Ok(Kernel {
                    impulse: hex::decode(row["impulse_hex"].as_str().unwrap()).unwrap(),
                    biquads: hex::decode(row["biquads_hex"].as_str().unwrap()).unwrap(),
                    sample_rate: rate,
                    sha256: row["kernel_sha256"].as_str().unwrap().into(),
                })
            })
            .unwrap();
            assert!(r.state_committed);
            assert_eq!(io.requests, vec![id as u8, id as u8]);
            for (sibling, prior) in before.iter().enumerate() {
                if sibling != id {
                    assert_eq!(&io.records[sibling], prior);
                }
            }
            if tid == 3 {
                assert_eq!(r.encoded_hex, row["logical_hex"].as_str().unwrap());
                assert_eq!(io.sets.len(), 1);
            } else {
                let expected: Vec<_> = row["stock_packets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v["logical_hex"].as_str().unwrap().to_owned())
                    .collect();
                let mut actual = r.supporting_encoded_hex;
                actual.push(r.encoded_hex);
                assert_eq!(actual, expected);
                assert_eq!(io.sets.len(), 7);
            }
            for n in 0..4 {
                assert!(core
                    .snapshot()
                    .read_hydration
                    .afx_configs
                    .contains_key(&format!("{tid}#{n}")));
            }
        }
    }
}
#[test]
fn bypass_and_sibling_corruption_never_commit() {
    for tid in [3, 4] {
        for id in [2, 3] {
            for corrupt in [0, 1, 2] {
                let (core, mut p, j, mut io) = setup(
                    tid,
                    ControlIntent::SetAfxBypass {
                        type_id: tid,
                        inst_id: id,
                        bypassed: true,
                    },
                );
                io.corrupt = corrupt;
                let before = io.records.clone();
                let result = execute(&core, &mut io, &mut p, 7, &j, 1);
                if corrupt == 0 {
                    assert!(result.unwrap().state_committed);
                    assert_eq!(io.records[id as usize][0], 0);
                    assert_eq!(&io.records[id as usize][1..], &before[id as usize][1..]);
                } else {
                    assert!(result.is_err());
                    assert!(core.snapshot().control_readbacks.is_empty());
                }
            }
        }
    }
}
#[test]
fn explicit_profile_rejects_fifth_id_and_short_or_unloaded_records() {
    let f = fixture();
    let p = tests::setup(ControlIntent::SetBrightness { value: 1 }).1;
    let raw = hex::decode(f["cabinet_bank_reply_hex"].as_str().unwrap()).unwrap();
    let reply = cabinet::decode(&p, &raw).unwrap();
    for id in 0..4 {
        let actual = reply.record(id).unwrap();
        let expected = f["cabinet"][id as usize]["record"].as_object().unwrap();
        assert_eq!(actual.len(), expected.len());
        for (field, value) in actual {
            // The stock fields are f32 on the wire; Python and serde may print
            // their widened f64 values with different final decimal digits.
            assert_eq!(
                (value.as_f64().unwrap() as f32).to_bits(),
                (expected[&field].as_f64().unwrap() as f32).to_bits(),
                "cabinet {id} field {field}"
            );
        }
    }
    assert!(reply.record(4).is_err());
    let short = cabinet::CabinetBankReply {
        raw_response: vec![],
    };
    assert!(short.record(0).is_err());
    let mut invalid = raw;
    invalid[16 + 3 * 40 + 3..16 + 3 * 40 + 7].copy_from_slice(&f32::NAN.to_le_bytes());
    let sparse = cabinet::decode(&p, &invalid).unwrap();
    assert!(sparse.record(0).is_ok());
    assert!(sparse.record(3).is_err());
    for tid in [3, 4] {
        assert!(parameter_plan(tid, 4, JsonValue::Null).is_err());
    }
}

#[test]
fn configuration_writes_refuse_unrequested_enable_changes() {
    let f = fixture();
    for tid in [3, 4] {
        for id in [2, 3] {
            let row = &f[if tid == 3 { "amp" } else { "cabinet" }][id];
            let intent = if tid == 3 {
                ControlIntent::SetAfxConf {
                    plugin: "guitar_amp".into(),
                    inst_id: id as u8,
                    values: serde_json::from_value(row["values"].clone()).unwrap(),
                }
            } else {
                ControlIntent::SetCabinetConf {
                    inst_id: id as u8,
                    values: values(row),
                }
            };
            let (core, mut p, j, mut io) = setup(tid, intent);
            io.records[id][1] = 0;
            io.corrupt = 3;
            let result = execute_with_renderer(&core, &mut io, &mut p, 7, &j, 1, |_, rate| {
                Ok(Kernel {
                    impulse: hex::decode(row["impulse_hex"].as_str().unwrap()).unwrap(),
                    biquads: hex::decode(row["biquads_hex"].as_str().unwrap()).unwrap(),
                    sample_rate: rate,
                    sha256: row["kernel_sha256"].as_str().unwrap().into(),
                })
            });
            assert!(result.is_err());
            assert!(core.snapshot().control_readbacks.is_empty());
        }
    }
}
