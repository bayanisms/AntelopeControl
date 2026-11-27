use super::*;
use ac_ipc::AfxSlotIdentity;
use std::collections::VecDeque;
struct Io {
    rack: BTreeMap<u8, Vec<AfxSlotIdentity>>,
    links: Vec<bool>,
    amp: Vec<u8>,
    pending: VecDeque<Vec<u8>>,
    sets: Vec<Vec<u8>>,
    short: bool,
    wrong_link: bool,
    wrong_sibling: bool,
    wrong_rack: bool,
    wrong_config: bool,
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
                        for s in &self.rack[&strip] {
                            raw.extend([s.type_id, s.inst]);
                        }
                    }
                    (16, 11, 4) => raw.extend(self.links.iter().map(|v| u8::from(*v))),
                    (17, 7, 3) => raw = self.amp.clone(),
                    _ => panic!("unexpected AFX link GET {seq}/{ext2}/{ext3}"),
                }
                raw.resize(320, 0);
                self.pending.push_back(raw);
            }
            Packet::Set { body, .. } => {
                self.sets.push(p.to_vec());
                assert_eq!(body.len(), 3);
                assert_eq!(body[0], 4);
                assert!(body[1] < 18);
                if self.short {
                    return Ok(p.len() - 1);
                }
                if !self.wrong_link {
                    self.links[usize::from(body[1])] = body[2] == 1;
                }
                if self.wrong_sibling {
                    let index = (usize::from(body[1]) + 1) % 18;
                    self.links[index] = !self.links[index];
                }
                if self.wrong_rack {
                    self.rack.get_mut(&20).unwrap()[0] = AfxSlotIdentity {
                        type_id: 46,
                        inst: 0,
                    };
                }
                if self.wrong_config {
                    self.amp[18] ^= 1;
                }
            }
            _ => panic!(),
        }
        Ok(p.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        Ok(self.pending.pop_front())
    }
    fn drain_pending(&mut self) -> Result<(), ac_device::HidError> {
        assert!(self.pending.is_empty());
        Ok(())
    }
}
fn setup(record: u8, loaded: bool, linked: bool) -> (DaemonCore, Protocol, Io, Job) {
    let (core, protocol, mut job) = super::tests::setup(ControlIntent::SetStereoLink {
        family: "afx".into(),
        record,
        linked: !linked,
    });
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    {
        let mut s = core.snapshot.write();
        s.connected = true;
        s.device_epoch = 7;
        s.read_hydration.device_epoch = 7;
    }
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
    if loaded {
        rack.get_mut(&(record * 2)).unwrap()[0] = AfxSlotIdentity {
            type_id: 3,
            inst: 0,
        };
        rack.get_mut(&(record * 2 + 1)).unwrap()[0] = AfxSlotIdentity {
            type_id: 3,
            inst: 1,
        };
    }
    let f: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/afx_amp_bank_1.9.22.json"
    ))
    .unwrap();
    let mut amp = hex::decode(f["recorded_examples"][0]["response_hex"].as_str().unwrap()).unwrap();
    let first = amp[16..33].to_vec();
    amp[33..50].copy_from_slice(&first);
    let mut links = vec![false; 18];
    links[usize::from(record)] = linked;
    job.deadline = Instant::now() + Duration::from_secs(12);
    let io = Io {
        rack,
        links,
        amp,
        pending: VecDeque::new(),
        sets: vec![],
        short: false,
        wrong_link: false,
        wrong_sibling: false,
        wrong_rack: false,
        wrong_config: false,
    };
    (core, protocol, io, job)
}
#[test]
fn all_eighteen_afx_pair_addresses_match_original_stock_binder() {
    let fixture: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/afx_link_stock_contract_1.9.22.json"
    ))
    .unwrap();
    let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
    for row in fixture["vectors"].as_array().unwrap() {
        let intent = ControlIntent::SetStereoLink {
            family: "afx".into(),
            record: row["pair"].as_u64().unwrap() as u8,
            linked: row["linked"].as_bool().unwrap(),
        };
        assert!(matches!(plan(&intent), Ok(ReadPlan::AfxLink)));
        let (name, values) = intent_values(intent).unwrap();
        assert_eq!(
            hex::encode(protocol.encode_set_named(&name, &values).unwrap()),
            row["logical_hex"].as_str().unwrap()
        );
    }
    for record in [18, 255] {
        let intent = ControlIntent::SetStereoLink {
            family: "afx".into(),
            record,
            linked: true,
        };
        assert!(plan(&intent).is_err());
        assert!(intent_values(intent).is_err());
    }
}
#[test]
fn inactive_or_missing_profile_refuses_link_before_set_and_preserves_unlink() {
    for record in [1, 17] {
        for missing in [false, true] {
            for linked in [false, true] {
                let (core, mut protocol, mut io, job) = setup(record, false, linked);
                core.snapshot.write().read_hydration.afx_limits = if missing {
                    None
                } else {
                    Some(ac_schema::AfxLimits {
                        input_channels: 2,
                        slots_per_strip: 2,
                        daw_channels: 0,
                    })
                };
                let result = execute(&core, &mut io, &mut protocol, 7, &job, 1);
                assert_eq!(result.is_ok(), linked);
                assert_eq!(io.sets.len(), usize::from(linked));
                if !linked {
                    assert!(result.unwrap_err().contains("profile"));
                }
            }
        }
    }
}
#[test]
fn empty_and_loaded_pairs_link_and_unlink_without_changing_any_rack_identity() {
    for loaded in [false, true] {
        for linked in [false, true] {
            for record in [0, 17] {
                let (core, mut protocol, mut io, job) = setup(record, loaded, linked);
                let rack = io.rack.clone();
                let amp = io.amp.clone();
                let mut expected = io.links.clone();
                expected[usize::from(record)] = !linked;
                let receipt = execute(&core, &mut io, &mut protocol, 7, &job, 1).unwrap();
                assert!(receipt.transmitted && receipt.state_committed);
                assert_eq!(io.sets.len(), 1);
                assert_eq!(io.rack, rack);
                assert_eq!(io.amp, amp);
                assert_eq!(io.links, expected);
                assert_eq!(core.snapshot().read_hydration.stereo_links["afx"], expected);
            }
        }
    }
}
#[test]
fn wrong_type_order_parameter_state_bypass_or_shared_pool_id_never_writes() {
    for case in 0..5 {
        let (core, mut protocol, mut io, job) = setup(0, true, false);
        match case {
            0 => io.rack.get_mut(&1).unwrap()[0].type_id = 46,
            1 => io.amp[35] ^= 1,
            2 => io.amp[33] = 0,
            3 => io.rack.get_mut(&1).unwrap()[0].inst = 0,
            4 => {
                io.rack.get_mut(&1).unwrap()[0].inst = 2;
            }
            _ => unreachable!(),
        }
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert!(io.sets.is_empty());
        assert!(core.snapshot().control_readbacks.is_empty());
    }
}
#[test]
fn mismatched_link_sibling_rack_config_and_short_write_cannot_commit_or_retry() {
    for case in 0..5 {
        let (core, mut protocol, mut io, job) = setup(0, true, false);
        match case {
            0 => io.wrong_link = true,
            1 => io.wrong_sibling = true,
            2 => io.wrong_rack = true,
            3 => io.wrong_config = true,
            4 => io.short = true,
            _ => unreachable!(),
        }
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert_eq!(io.sets.len(), 1);
        assert!(core.snapshot().control_readbacks.is_empty());
        assert!(!core
            .snapshot()
            .read_hydration
            .stereo_links
            .contains_key("afx"));
    }
}
#[test]
fn unlink_preserves_independent_configs_and_cancelled_or_expired_link_never_writes() {
    let (core, mut protocol, mut io, job) = setup(0, true, true);
    io.amp[35] ^= 1;
    assert!(
        execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap()
            .state_committed
    );
    assert_eq!(io.sets.len(), 1);
    for cancelled in [false, true] {
        let (core, mut protocol, mut io, mut job) = setup(0, true, false);
        if cancelled {
            job.cancelled.store(true, Ordering::Release);
        } else {
            job.deadline = Instant::now();
        }
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert!(io.sets.is_empty());
    }
}
