use super::*;
use std::collections::VecDeque;
fn schema(v: &JsonValue) -> SchemaValue {
    match v {
        JsonValue::Array(a) => SchemaValue::Array(a.iter().map(schema).collect()),
        JsonValue::Object(o) => {
            SchemaValue::Object(o.iter().map(|(k, v)| (k.clone(), schema(v))).collect())
        }
        _ if v.as_u64().is_some() => SchemaValue::UInt(v.as_u64().unwrap()),
        _ if v.as_i64().is_some() => SchemaValue::Int(v.as_i64().unwrap()),
        _ => SchemaValue::Float(v.as_f64().unwrap()),
    }
}
struct Io {
    core: Arc<DaemonCore>,
    fields: JsonValue,
    mic: [[u8; 4]; 4],
    features: Vec<u8>,
    links: [u8; 2],
    pending: VecDeque<Vec<u8>>,
    sets: Vec<Vec<u8>>,
    gets: Vec<(u8, u8)>,
    short: bool,
    wrong: bool,
    sibling: bool,
    mic_power: bool,
}
impl QualificationIo for Io {
    fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
        match decode_packet(p).unwrap() {
            Packet::Set {
                payload_id, body, ..
            } => {
                self.sets.push(p.to_vec());
                if self.short {
                    return Ok(p.len() - 1);
                }
                if !self.wrong {
                    let ch = usize::from(body[0]);
                    match payload_id {
                        39 => {
                            self.mic[ch].copy_from_slice(&body[1..5]);
                            if self.mic_power && body[1] != 0 {
                                self.fields["preamps"][ch]["phantom"] = 1.into();
                            }
                        }
                        15 => self.fields["preamps"][ch]["type"] = body[1].into(),
                        16 => self.fields["preamp_gains"][ch] = (body[1] as i8).into(),
                        17 => self.fields["preamps"][ch]["phantom"] = body[1].into(),
                        18 => self.fields["preamps"][ch]["phase_inv"] = body[1].into(),
                        _ => panic!("unexpected SET {payload_id}"),
                    }
                }
                if self.sibling {
                    self.fields["preamps"][3]["zero_cross"] = 1.into();
                }
            }
            Packet::Get {
                seq, ext2, ext3, ..
            } => {
                self.gets.push((ext2, ext3));
                let mut raw: Vec<_> = [0x75u32, u32::from(seq), u32::from(ext2), u32::from(ext3)]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect();
                match (ext2, ext3) {
                    (11, 0) => raw.extend(self.links),
                    (22, 0) => raw.extend(self.mic.into_iter().flatten()),
                    (17, 1) => raw.extend(&self.features),
                    _ => panic!("unexpected GET {ext2}/{ext3}"),
                };
                raw.resize(320, 0);
                self.pending.push_back(raw);
            }
            _ => panic!(),
        }
        Ok(p.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        if let Some(raw) = self.pending.pop_front() {
            return Ok(Some(raw));
        }
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        let SchemaValue::Object(fields) = schema(&self.fields) else {
            panic!()
        };
        let mut raw = vec![0; 16];
        raw[0] = 0x73;
        raw.extend(
            ac_schema::encode_fields(protocol.format.cyclic_fields(0x73).unwrap(), &fields)
                .unwrap(),
        );
        raw.resize(320, 0);
        Ok(Some(raw))
    }
    fn drain_pending(&mut self) -> Result<(), ac_device::HidError> {
        assert!(self.pending.is_empty());
        Ok(())
    }
    fn forward_unsolicited(&mut self, raw: &[u8]) {
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        if let Ok(ac_device::CyclicEvent::MainStatus(e)) =
            ac_device::decode_cyclic_event(&protocol, raw)
        {
            self.core.update_main_status(&e);
        }
    }
}
fn setup(intent: ControlIntent) -> (Arc<DaemonCore>, Protocol, Io, Job) {
    let (core, protocol, job) = super::tests::setup(intent);
    let core = Arc::new(core);
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    {
        let mut s = core.snapshot.write();
        s.connected = true;
        s.device_epoch = 7;
        s.read_hydration.device_epoch = 7;
    }
    let fields = include_str!("../../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl")
        .lines()
        .skip(1)
        .find_map(|line| {
            let row: JsonValue = serde_json::from_str(line).unwrap();
            let raw = hex::decode(row["hex"].as_str().unwrap()).unwrap();
            if let Ok(ac_device::CyclicEvent::MainStatus(e)) =
                ac_device::decode_cyclic_event(&protocol, &raw)
            {
                Some(schema_object_to_json(&e.decoded))
            } else {
                None
            }
        })
        .unwrap();
    let mut io = Io {
        core: core.clone(),
        fields,
        mic: [[0, 0, 0, 50]; 4],
        features: vec![255; 200],
        links: [0, 0],
        pending: VecDeque::new(),
        sets: vec![],
        gets: vec![],
        short: false,
        wrong: false,
        sibling: false,
        mic_power: false,
    };
    io.fields["power_on"] = 1.into();
    for ch in 0..4 {
        io.fields["preamps"][ch]["type"] = 0.into();
        io.fields["preamp_gains"][ch] = 0.into();
        io.fields["preamps"][ch]["phantom"] = 0.into();
        io.fields["preamps"][ch]["phase_inv"] = 0.into();
        io.fields["preamps"][ch]["zero_cross"] = 0.into();
    }
    (core, protocol, io, job)
}
#[test]
fn polarity_targets_all_channels_and_modes_and_preserves_every_other_preamp_field() {
    for channel in 0..4 {
        for mode in 0..=if channel < 2 { 2 } else { 1 } {
            for inverted in [false, true] {
                for linked in [false, true] {
                    let (core, mut protocol, mut io, job) =
                        setup(ControlIntent::SetPrePhase { channel, inverted });
                    let pair = usize::from(channel / 2);
                    io.links[pair] = u8::from(linked);
                    io.fields["preamps"][usize::from(channel)]["type"] = mode.into();
                    for ch in [channel, channel ^ 1] {
                        io.fields["preamps"][usize::from(ch)]["phase_inv"] =
                            u8::from(!inverted).into();
                    }
                    let mut expected = io.fields["preamps"].clone();
                    expected[usize::from(channel)]["phase_inv"] = u8::from(inverted).into();
                    if linked {
                        expected[usize::from(channel ^ 1)]["phase_inv"] = u8::from(inverted).into();
                    }
                    let receipt = execute(&core, &mut io, &mut protocol, 7, &job, 1).unwrap();
                    assert!(receipt.state_committed);
                    assert_eq!(io.fields["preamps"], expected);
                    assert_eq!(io.sets.len(), if linked { 2 } else { 1 });
                    let mut addressed = Vec::new();
                    for packet in &io.sets {
                        let Packet::Set {
                            payload_id: 18,
                            body,
                            ..
                        } = decode_packet(packet).unwrap()
                        else {
                            panic!("unexpected polarity SET")
                        };
                        assert_eq!(body[1], u8::from(inverted));
                        addressed.push(body[0]);
                    }
                    assert_eq!(
                        addressed,
                        if linked {
                            vec![channel, channel ^ 1]
                        } else {
                            vec![channel]
                        }
                    );
                }
            }
        }
    }
}

#[test]
fn polarity_short_write_and_changed_sibling_never_commit() {
    for short in [false, true] {
        let (core, mut protocol, mut io, job) = setup(ControlIntent::SetPrePhase {
            channel: 0,
            inverted: true,
        });
        io.short = short;
        io.sibling = !short;
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert_eq!(
            io.sets.len(),
            1,
            "no retry after a partial or unverified write"
        );
        assert!(core.snapshot().control_readbacks.is_empty());
    }
}

#[test]
fn gain_limits_use_fresh_mode_and_reject_before_any_set() {
    for (mode, lo, hi) in [(0, -12, 65), (1, -6, 20), (2, 0, 40)] {
        for gain in [lo - 1, lo, hi, hi + 1] {
            let (core, mut p, mut io, job) = setup(ControlIntent::SetPreGain {
                channel: 0,
                gain_raw: gain,
            });
            io.fields["preamps"][0]["type"] = mode.into();
            io.fields["preamp_gains"][0] = (if gain == 0 { 1 } else { 0 }).into();
            let result = execute(&core, &mut io, &mut p, 7, &job, 1);
            if (lo..=hi).contains(&gain) {
                assert!(result.unwrap().state_committed);
                assert_eq!(io.sets.len(), 1);
            } else {
                assert!(result.unwrap_err().contains("gain must be"));
                assert!(io.sets.is_empty());
            }
            assert_eq!(io.gets, [(11, 0), (22, 0)]);
        }
    }
}
#[test]
fn input_modes_limit_instrument_to_first_two_preamps() {
    for channel in 0..4 {
        let intent = ControlIntent::SetPreType {
            channel,
            pre_type: 2,
        };
        if channel >= 2 {
            assert!(plan(&intent).is_err());
            continue;
        }
        let (core, mut p, mut io, job) = setup(intent);
        assert!(
            execute(&core, &mut io, &mut p, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(io.sets.len(), 1);
    }
}
#[test]
fn emulation_interlocks_and_non_mic_session_flag_restore_follow_stock() {
    for intent in [
        ControlIntent::SetPrePhantom {
            channel: 0,
            enabled: true,
        },
        ControlIntent::SetPrePhase {
            channel: 0,
            inverted: true,
        },
        ControlIntent::SetPreType {
            channel: 0,
            pre_type: 1,
        },
    ] {
        let (core, mut p, mut io, job) = setup(intent);
        io.mic[0][0] = 3;
        assert!(execute(&core, &mut io, &mut p, 7, &job, 1)
            .unwrap_err()
            .contains("emulation"));
        assert!(io.sets.is_empty());
    }
    for mode in [1, 2] {
        let (core, mut p, mut io, job) = setup(ControlIntent::SetPrePhantom {
            channel: 0,
            enabled: true,
        });
        io.fields["preamps"][0]["type"] = mode.into();
        assert!(execute(&core, &mut io, &mut p, 7, &job, 1)
            .unwrap_err()
            .contains("48V requires mic"));
        assert!(io.sets.is_empty());
        for intent in [
            ControlIntent::SetPrePhantom {
                channel: 0,
                enabled: false,
            },
            ControlIntent::SetPrePhase {
                channel: 0,
                inverted: true,
            },
        ] {
            let (core, mut p, mut io, job) = setup(intent);
            io.fields["preamps"][0]["type"] = mode.into();
            io.fields["preamps"][0]["phantom"] = 1.into();
            let before = io.fields["preamps"][0]["type"].clone();
            assert!(
                execute(&core, &mut io, &mut p, 7, &job, 1)
                    .unwrap()
                    .state_committed
            );
            assert_eq!(io.sets.len(), 1);
            assert_eq!(io.fields["preamps"][0]["type"], before);
        }
    }
}
#[test]
fn mic_flags_and_paired_gain_preserve_unaffected_preamp_fields() {
    for intent in [
        ControlIntent::SetPrePhantom {
            channel: 0,
            enabled: true,
        },
        ControlIntent::SetPrePhase {
            channel: 0,
            inverted: true,
        },
        ControlIntent::SetPreGain {
            channel: 0,
            gain_raw: 12,
        },
    ] {
        let (core, mut p, mut io, job) = setup(intent);
        io.links[0] = 1;
        let before = io.fields.clone();
        let receipt = execute(&core, &mut io, &mut p, 7, &job, 1).unwrap();
        assert!(receipt.state_committed);
        assert_eq!(io.sets.len(), 2);
        assert_eq!(io.fields["preamps"][2], before["preamps"][2]);
        assert_eq!(io.fields["preamps"][3], before["preamps"][3]);
        assert_eq!(io.fields["preamp_gains"][2], before["preamp_gains"][2]);
        assert_eq!(receipt.supporting_encoded_hex.len(), 1);
    }
    let (core, mut p, mut io, job) = setup(ControlIntent::SetPreGain {
        channel: 0,
        gain_raw: 30,
    });
    io.links[0] = 1;
    io.fields["preamps"][1]["type"] = 1.into();
    assert!(execute(&core, &mut io, &mut p, 7, &job, 1).is_err());
    assert!(io.sets.is_empty());
}
#[test]
fn duo_and_quadro_gain_mirror_complete_mic_groups() {
    for target in [1, 4] {
        let (core, mut p, mut io, job) = setup(ControlIntent::SetPreGain {
            channel: 0,
            gain_raw: 10,
        });
        for row in &mut io.mic[..if target == 1 { 2 } else { 4 }] {
            row[0] = target;
        }
        let receipt = execute(&core, &mut io, &mut p, 7, &job, 1).unwrap();
        assert!(receipt.state_committed);
        assert_eq!(io.sets.len(), if target == 1 { 2 } else { 4 });
        assert_eq!(receipt.supporting_encoded_hex.len(), io.sets.len() - 1);
        for channel in 0..if target == 1 { 2 } else { 4 } {
            assert_eq!(io.fields["preamp_gains"][channel], 10);
        }
    }
    for target in [1, 4, 255] {
        let (core, mut p, mut io, job) = setup(ControlIntent::SetPreGain {
            channel: 0,
            gain_raw: 10,
        });
        io.mic[0][0] = target;
        assert!(execute(&core, &mut io, &mut p, 7, &job, 1).is_err());
        assert!(io.sets.is_empty());
    }
}
#[test]
fn short_write_wrong_readback_sibling_change_and_cancellation_do_not_commit() {
    for failure in 0..4 {
        let (core, mut p, mut io, mut job) = setup(ControlIntent::SetPreGain {
            channel: 0,
            gain_raw: 10,
        });
        io.short = failure == 0;
        io.wrong = failure == 1;
        io.sibling = failure == 2;
        if failure == 3 {
            job.cancelled.store(true, Ordering::Release);
        }
        job.deadline = Instant::now() + Duration::from_millis(30);
        assert!(execute(&core, &mut io, &mut p, 7, &job, 1).is_err());
        assert!(core.snapshot().control_readbacks.is_empty());
        if failure == 3 {
            assert!(io.sets.is_empty());
        }
    }
}

#[test]
fn packets_and_ranges_match_original_stock_vm_vectors() {
    let fixture: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/stock_preamp_1.9.22.json"
    ))
    .unwrap();
    let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
    for row in fixture["preamp_ranges"].as_array().unwrap() {
        assert_eq!(
            preamp::gain_range(row["mode"].as_u64().unwrap()).unwrap(),
            (
                row["minimum_db"].as_i64().unwrap(),
                row["maximum_db"].as_i64().unwrap()
            )
        );
    }
    for row in fixture["gain_vectors"].as_array().unwrap() {
        let intent = ControlIntent::SetPreGain {
            channel: row["channel"].as_u64().unwrap() as u8,
            gain_raw: row["gain_db"].as_i64().unwrap() as i8,
        };
        let (name, values) = intent_values(intent).unwrap();
        assert_eq!(
            hex::encode(protocol.encode_set_named(&name, &values).unwrap()),
            row["logical_hex"].as_str().unwrap()
        );
    }
}

#[test]
fn mic_sets_require_enabled_features_valid_patterns_and_mic_mode() {
    let intent = |target, model, pattern| ControlIntent::SetMicEmulation {
        preamp: 0,
        target,
        model,
        channel_swap: false,
        pattern,
    };
    for (target, model, pattern, valid) in [
        (1, 0, 50, true),
        (1, 1, 0, true),
        (1, 3, 2, true),
        (1, 3, 3, false),
        (1, 19, 0, false),
        (5, 0, 0, false),
        (3, 1, 50, true),
    ] {
        let (core, mut p, mut io, job) = setup(intent(target, model, pattern));
        let result = execute(&core, &mut io, &mut p, 7, &job, 1);
        if valid {
            assert!(result.unwrap().state_committed);
            assert_eq!(io.sets.len(), 1);
        } else {
            assert!(result.is_err());
            assert!(io.sets.is_empty());
        }
        assert_eq!(
            io.gets,
            if valid {
                vec![(17, 1), (22, 0), (22, 0)]
            } else {
                vec![(17, 1), (22, 0)]
            }
        );
    }
    for failure in 0..2 {
        let (core, mut p, mut io, job) = setup(intent(1, 0, 50));
        if failure == 0 {
            io.features = vec![0; 200];
        } else {
            io.fields["preamps"][0]["type"] = 1.into();
        }
        assert!(execute(&core, &mut io, &mut p, 7, &job, 1).is_err());
        assert!(io.sets.is_empty());
    }
}
#[test]
fn turning_mic_off_does_not_need_licensing_or_change_unused_bytes() {
    let (core, mut p, mut io, job) = setup(ControlIntent::SetMicEmulation {
        preamp: 0,
        target: 0,
        model: 18,
        channel_swap: false,
        pattern: 50,
    });
    io.features = vec![0; 200];
    io.mic[0] = [1, 18, 0, 50];
    io.fields["preamps"][0]["type"] = 1.into();
    let before = io.fields.clone();
    assert!(
        execute(&core, &mut io, &mut p, 7, &job, 1)
            .unwrap()
            .state_committed
    );
    assert_eq!(io.gets, [(22, 0), (22, 0)]);
    assert_eq!(io.mic[0], [0, 18, 0, 50]);
    assert_eq!(io.fields, before);
}

#[test]
fn mic_confirmation_refreshes_analog_flags_before_reply() {
    let (core, mut p, mut io, job) = setup(ControlIntent::SetMicEmulation {
        preamp: 0,
        target: 1,
        model: 0,
        channel_swap: false,
        pattern: 50,
    });
    io.mic_power = true;
    assert!(
        execute(&core, &mut io, &mut p, 7, &job, 1)
            .unwrap()
            .state_committed
    );
    assert_eq!(
        core.snapshot().decoded_0x73.unwrap()["preamps"][0]["phantom"],
        1
    );
    assert_eq!(io.gets, [(17, 1), (22, 0), (22, 0)]);
}
