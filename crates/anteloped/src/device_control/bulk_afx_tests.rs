//! Every remaining stock family: complete SET vectors and sibling corruption.
use super::*;
use std::collections::VecDeque;

fn families() -> Vec<JsonValue> {
    let f: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/bulk_afx_plan_1.9.22.json"
    ))
    .unwrap();
    f["families"].as_array().unwrap().clone()
}

struct Io {
    row: JsonValue,
    bank: Vec<u8>,
    pending: VecDeque<Vec<u8>>,
    sets: Vec<Vec<u8>>,
    corrupt: u8,
    linked: bool,
}
impl QualificationIo for Io {
    fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
        let tid = self.row["type_id"].as_u64().unwrap() as u8;
        match decode_packet(p).unwrap() {
            Packet::Get {
                seq, ext2, ext3, ..
            } => {
                let mut raw: Vec<_> = [0x75_u32, seq.into(), ext2.into(), ext3.into()]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect();
                match (seq, ext2, ext3) {
                    (16, 25, strip @ 0..=35) => {
                        if self.linked && (strip == 2 || strip == 3) {
                            raw.extend([tid, strip - 2]);
                        } else if !self.linked && strip == 0 {
                            raw.extend([tid, 0, tid, 1]);
                        }
                    }
                    (16, 11, 4) => {
                        raw.resize(34, 0);
                        raw[17] = u8::from(self.linked);
                    }
                    (16, 7, ty) if ty == tid => raw = self.bank.clone(),
                    _ => panic!("unexpected GET {seq}/{ext2}/{ext3}"),
                }
                raw.resize(320, 0);
                self.pending.push_back(raw);
            }
            Packet::Set {
                payload_id, body, ..
            } => {
                let size = u32::from_le_bytes(p[4..8].try_into().unwrap()) as usize;
                self.sets.push(p[..size].to_vec());
                let n = self.row["record_bytes"].as_u64().unwrap() as usize;
                let enabled = self.row["enabled_offset"].as_u64().unwrap() as usize;
                let id;
                if payload_id == 21 {
                    assert_eq!(body[0], tid);
                    id = usize::from(body[1]);
                    let vector = &self.row["variants"][if self.linked { 0 } else { id }];
                    let mut expected =
                        hex::decode(vector["logical_hex"].as_str().unwrap()).unwrap();
                    expected[19] = id as u8;
                    assert_eq!(&p[..size], expected,);
                    let prior_enabled = self.bank[16 + id * n + enabled];
                    self.bank[16 + id * n..16 + (id + 1) * n].copy_from_slice(
                        &hex::decode(vector["record_hex"].as_str().unwrap()).unwrap(),
                    );
                    self.bank[16 + id * n + enabled] = prior_enabled;
                } else {
                    assert_eq!(payload_id, 24);
                    id = usize::from(body[0]);
                    assert_eq!(body[1], tid);
                    self.bank[16 + id * n + enabled] = body[2];
                }
                if self.corrupt == 1 {
                    self.bank[16 + (id ^ 1) * n + enabled] ^= 1;
                } else if self.corrupt == 2 {
                    self.bank[16 + id * n + enabled] ^= 1;
                } else if self.corrupt == 3 {
                    self.bank[16 + id * n + usize::from(enabled == 0)] ^= 1;
                }
            }
            _ => panic!("unexpected report"),
        }
        Ok(p.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        Ok(self.pending.pop_front())
    }
}

#[test]
fn forty_families_match_stock_and_refuse_sibling_enable_or_parameter_corruption() {
    for row in families() {
        let tid = row["type_id"].as_u64().unwrap() as u8;
        for id in [0, 1] {
            for (bypass, corrupt) in [
                (false, 0),
                (false, 1),
                (false, 2),
                (true, 0),
                (true, 1),
                (true, 3),
            ] {
                let intent = if bypass {
                    ControlIntent::SetAfxBypass {
                        type_id: tid,
                        inst_id: id,
                        bypassed: true,
                    }
                } else {
                    ControlIntent::SetAfxConf {
                        plugin: row["plugin"].as_str().unwrap().into(),
                        inst_id: id,
                        values: serde_json::from_value(
                            row["variants"][usize::from(id)]["values"].clone(),
                        )
                        .unwrap(),
                    }
                };
                let (core, mut protocol, job) = tests::setup(intent);
                *core.transport_mode.lock() = TransportMode::DeviceControl;
                *core.read_only_epoch.lock() = 7;
                {
                    let mut s = core.snapshot.write();
                    s.connected = true;
                    s.device_epoch = 7;
                    s.read_hydration.device_epoch = 7;
                }
                let mut io = Io {
                    row: row.clone(),
                    bank: hex::decode(row["bank_reply_hex"].as_str().unwrap()).unwrap(),
                    pending: VecDeque::new(),
                    sets: vec![],
                    corrupt,
                    linked: false,
                };
                let result = execute(&core, &mut io, &mut protocol, 7, &job, 1);
                if corrupt == 0 {
                    assert!(result.unwrap().state_committed, "type {tid} id {id}");
                    let configs = core.snapshot().read_hydration.afx_configs.clone();
                    assert_eq!(configs.len(), 2, "unused records must remain unavailable");
                    assert!(configs.contains_key(&format!("{tid}#0")));
                    assert!(configs.contains_key(&format!("{tid}#1")));
                    assert_eq!(io.sets.len(), 1);
                } else {
                    assert!(
                        result.is_err(),
                        "type {tid} id {id} bypass {bypass} corrupt {corrupt}"
                    );
                    assert!(core.snapshot().control_readbacks.is_empty());
                }
            }
        }
    }
}

#[test]
fn unknown_firmware_extension_cannot_be_zeroed_by_a_parameter_write() {
    for row in families() {
        let tid = row["type_id"].as_u64().unwrap() as u8;
        if !ac_device::afx_config::firmware_banks::TYPES.contains(&tid) {
            continue;
        }
        let intent = ControlIntent::SetAfxConf {
            plugin: row["plugin"].as_str().unwrap().into(),
            inst_id: 0,
            values: serde_json::from_value(row["variants"][0]["values"].clone()).unwrap(),
        };
        let (core, mut protocol, job) = tests::setup(intent);
        *core.transport_mode.lock() = TransportMode::DeviceControl;
        *core.read_only_epoch.lock() = 7;
        {
            let mut s = core.snapshot.write();
            s.connected = true;
            s.device_epoch = 7;
            s.read_hydration.device_epoch = 7;
        }
        let mut raw = hex::decode(row["bank_reply_hex"].as_str().unwrap()).unwrap();
        raw[16 + row["record_bytes"].as_u64().unwrap() as usize - 1] = 173;
        let mut io = Io {
            row,
            bank: raw,
            pending: VecDeque::new(),
            sets: vec![],
            corrupt: 0,
            linked: false,
        };
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap_err()
            .contains("unrecognized firmware extension"));
        assert!(io.sets.is_empty());
    }
}

#[test]
fn all_forty_four_bulk_families_mirror_linked_edits_and_preserve_both_records() {
    let fixture: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/bulk_afx_links_plan_1.9.22.json"
    ))
    .unwrap();
    for row in fixture["families"].as_array().unwrap() {
        let tid = row["type_id"].as_u64().unwrap() as u8;
        for id in [0, 1] {
            for (bypass, corrupt) in [
                (false, 0),
                (false, 1),
                (false, 2),
                (true, 0),
                (true, 1),
                (true, 3),
            ] {
                let intent = if bypass {
                    ControlIntent::SetAfxBypass {
                        type_id: tid,
                        inst_id: id,
                        bypassed: true,
                    }
                } else {
                    ControlIntent::SetAfxConf {
                        plugin: row["plugin"].as_str().unwrap().into(),
                        inst_id: id,
                        values: serde_json::from_value(row["variants"][0]["values"].clone())
                            .unwrap(),
                    }
                };
                let (core, mut protocol, job) = tests::setup(intent);
                *core.transport_mode.lock() = TransportMode::DeviceControl;
                *core.read_only_epoch.lock() = 7;
                {
                    let mut state = core.snapshot.write();
                    state.connected = true;
                    state.device_epoch = 7;
                    state.read_hydration.device_epoch = 7;
                }
                let mut io = Io {
                    row: row.clone(),
                    bank: hex::decode(row["bank_reply_hex"].as_str().unwrap()).unwrap(),
                    pending: VecDeque::new(),
                    sets: vec![],
                    corrupt,
                    linked: true,
                };
                let result = execute(&core, &mut io, &mut protocol, 7, &job, 1);
                if corrupt == 0 {
                    let receipt = result.unwrap();
                    assert!(receipt.state_committed, "type {tid} id {id}");
                    assert_eq!(io.sets.len(), 2);
                    assert_eq!(receipt.supporting_encoded_hex.len(), 1);
                    let configs = core.snapshot().read_hydration.afx_configs.clone();
                    assert_eq!(configs.len(), 2);
                    assert_eq!(configs[&format!("{tid}#0")], configs[&format!("{tid}#1")]);
                } else {
                    assert!(
                        result.is_err(),
                        "linked type {tid} id {id} bypass {bypass} corrupt {corrupt}"
                    );
                    assert!(core.snapshot().control_readbacks.is_empty());
                }
            }
        }
    }
}

#[test]
fn inactive_profile_blocks_parameters_and_enable_but_keeps_disable_available() {
    let row = families()[0].clone();
    let tid = row["type_id"].as_u64().unwrap() as u8;
    for missing in [false, true] {
        for action in 0..3 {
            let intent = if action == 0 {
                ControlIntent::SetAfxConf {
                    plugin: row["plugin"].as_str().unwrap().into(),
                    inst_id: 0,
                    values: serde_json::from_value(row["variants"][0]["values"].clone()).unwrap(),
                }
            } else {
                ControlIntent::SetAfxBypass {
                    type_id: tid,
                    inst_id: 0,
                    bypassed: action == 2,
                }
            };
            let (core, mut protocol, job) = tests::setup(intent);
            *core.transport_mode.lock() = TransportMode::DeviceControl;
            *core.read_only_epoch.lock() = 7;
            {
                let mut s = core.snapshot.write();
                s.connected = true;
                s.device_epoch = 7;
                s.read_hydration.device_epoch = 7;
                s.read_hydration.afx_limits = if missing {
                    None
                } else {
                    Some(ac_schema::AfxLimits {
                        input_channels: 0,
                        slots_per_strip: 2,
                        daw_channels: 0,
                    })
                };
            }
            let mut io = Io {
                row: row.clone(),
                bank: hex::decode(row["bank_reply_hex"].as_str().unwrap()).unwrap(),
                pending: VecDeque::new(),
                sets: vec![],
                corrupt: 0,
                linked: false,
            };
            let result = execute(&core, &mut io, &mut protocol, 7, &job, 1);
            assert_eq!(result.is_ok(), action == 2);
            assert_eq!(io.sets.len(), usize::from(action == 2));
            if action != 2 {
                assert!(result.unwrap_err().contains("profile"));
            }
        }
    }
}
