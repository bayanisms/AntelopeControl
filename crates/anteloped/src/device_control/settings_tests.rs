use super::*;
use std::collections::VecDeque;
fn fixture() -> JsonValue {
    serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/stock_settings_1.9.22.json"
    ))
    .unwrap()
}
fn oscillator(v: &JsonValue) -> ControlIntent {
    ControlIntent::SetOscillator {
        freq_left: v["freq_left"].as_u64().unwrap() as u8,
        freq_right: v["freq_right"].as_u64().unwrap() as u8,
        level: v["level"].as_u64().unwrap() as u8,
        mute_left: v["mute_left"] == 1,
        mute_right: v["mute_right"] == 1,
    }
}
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
    pending: VecDeque<Vec<u8>>,
    sets: Vec<Vec<u8>>,
    gets: Vec<(u8, u8, u8)>,
    short: bool,
    wrong: bool,
    sibling: bool,
}
impl Io {
    fn frame(&self) -> Vec<u8> {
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
        raw
    }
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
                    match payload_id {
                        1 => self.fields["power_on"] = body[0].into(),
                        7 => {
                            self.fields["volumes"][usize::from(body[0])]["volume"] = body[1].into()
                        }
                        8 => self.fields["volumes"][usize::from(body[0])]["mute"] = body[1].into(),
                        10 => {
                            for (name, value) in [
                                ("freq_left", body[0] & 3),
                                ("freq_right", (body[0] >> 2) & 3),
                                ("level", (body[0] >> 4) & 3),
                                ("mute_left", (body[0] >> 6) & 1),
                                ("mute_right", body[0] >> 7),
                            ] {
                                self.fields[name] = value.into();
                            }
                        }
                        11 => {
                            assert_eq!(&body[..2], &[0, 1]);
                            assert_eq!(body.len(), 66);
                            assert!(body[3..].iter().all(|v| *v == 0));
                            self.fields["monitor_trim"] = body[2].into();
                        }
                        _ => panic!("unexpected settings SET {payload_id}"),
                    }
                }
                if self.sibling {
                    self.fields["volumes"][0]["volume"] = 95.into();
                }
            }
            Packet::Get {
                seq, ext2, ext3, ..
            } => {
                self.gets.push((seq, ext2, ext3));
                let mut raw: Vec<_> = [0x75u32, u32::from(seq), u32::from(ext2), u32::from(ext3)]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect();
                raw.resize(320, 0);
                if ext2 == 3 {
                    raw[16] = ext3;
                }
                self.pending.push_back(raw);
            }
            _ => panic!(),
        }
        Ok(p.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        Ok(Some(
            self.pending.pop_front().unwrap_or_else(|| self.frame()),
        ))
    }
    fn drain_pending(&mut self) -> Result<(), ac_device::HidError> {
        assert!(self.pending.is_empty());
        Ok(())
    }
    fn forward_unsolicited(&mut self, frame: &[u8]) {
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        if let Ok(ac_device::CyclicEvent::MainStatus(event)) =
            ac_device::decode_cyclic_event(&protocol, frame)
        {
            self.core.update_main_status(&event);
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
    let raw = include_str!("../../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl")
        .lines()
        .skip(1)
        .find_map(|line| {
            let r: JsonValue = serde_json::from_str(line).unwrap();
            let raw = hex::decode(r["hex"].as_str().unwrap()).unwrap();
            (raw[0] == 0x73).then_some(raw)
        })
        .unwrap();
    let ac_device::CyclicEvent::MainStatus(event) =
        ac_device::decode_cyclic_event(&protocol, &raw).unwrap()
    else {
        panic!()
    };
    let mut fields = schema_object_to_json(&event.decoded);
    fields["power_on"] = 1.into();
    let io = Io {
        core: core.clone(),
        fields,
        pending: VecDeque::new(),
        sets: vec![],
        gets: vec![],
        short: false,
        wrong: false,
        sibling: false,
    };
    (core, protocol, io, job)
}
#[test]
fn original_stock_binders_match_all_settings_packets() {
    let f = fixture();
    let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
    for (key, rows) in f.as_object().unwrap() {
        if !key.ends_with("_vectors") {
            continue;
        }
        for row in rows.as_array().unwrap() {
            let intent = match key.as_str() {
                "oscillator_vectors" => oscillator(&row["values"]),
                "monitor_vectors" => ControlIntent::SetMonitorTrim {
                    attenuation_db: row["attenuation_db"].as_u64().unwrap() as u8,
                },
                "line_volume_vectors" => ControlIntent::SetVolume {
                    output: 5,
                    volume: row["attenuation_db"].as_u64().unwrap() as u8,
                },
                "line_mute_vectors" => ControlIntent::SetOutputMute {
                    output: 5,
                    muted: row["muted"].as_bool().unwrap(),
                },
                "power_vectors" => ControlIntent::SetPower {
                    enabled: row["enabled"].as_bool().unwrap(),
                },
                _ => panic!(),
            };
            assert!(plan(&intent).is_ok());
            let (name, values) = intent_values(intent).unwrap();
            assert_eq!(
                hex::encode(protocol.encode_set_named(&name, &values).unwrap()),
                row["logical_hex"].as_str().unwrap()
            );
        }
    }
}
#[test]
fn all_oscillator_states_require_full_readback_and_preserve_other_settings() {
    for row in fixture()["oscillator_vectors"].as_array().unwrap() {
        let (core, mut protocol, mut io, job) = setup(oscillator(&row["values"]));
        io.fields["freq_left"] = 2.into(); // Ensure each vector produces a SET.
        let before = io.fields.clone();
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        for name in [
            "volumes",
            "monitor_trim",
            "adc_trim",
            "line_out_trim",
            "base_index",
            "sync_source",
        ] {
            assert_eq!(io.fields[name], before[name]);
        }
        assert_eq!(io.sets.len(), 1);
        assert!(io.gets.is_empty());
    }
}
#[test]
fn monitor_table_does_not_touch_line_output_adc_or_oscillators() {
    for value in 0..7 {
        let (core, mut protocol, mut io, job) = setup(ControlIntent::SetMonitorTrim {
            attenuation_db: value,
        });
        io.fields["monitor_trim"] = 7.into();
        let before = io.fields.clone();
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(io.fields["monitor_trim"], value);
        for name in [
            "volumes",
            "adc_trim",
            "line_out_trim",
            "freq_left",
            "freq_right",
            "level",
            "mute_left",
            "mute_right",
        ] {
            assert_eq!(io.fields[name], before[name]);
        }
        assert_eq!(io.sets.len(), 1);
        assert!(io.gets.is_empty());
    }
}
#[test]
fn sixth_output_addresses_only_line_out_and_never_uses_dim() {
    for intent in [
        ControlIntent::SetVolume {
            output: 5,
            volume: 96,
        },
        ControlIntent::SetOutputMute {
            output: 5,
            muted: true,
        },
    ] {
        let (core, mut protocol, mut io, job) = setup(intent);
        io.fields["volumes"][5]["volume"] = 30.into();
        io.fields["volumes"][5]["mute"] = 0.into();
        let before = io.fields["volumes"].clone();
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(
            &io.fields["volumes"].as_array().unwrap()[..5],
            &before.as_array().unwrap()[..5]
        );
        assert_eq!(io.sets.len(), 1);
    }
    for intent in [
        ControlIntent::SetOutputDim {
            output: 5,
            dimmed: true,
        },
        ControlIntent::SetVolume {
            output: 6,
            volume: 1,
        },
        ControlIntent::SetVolume {
            output: 5,
            volume: 97,
        },
        ControlIntent::SetMonitorTrim { attenuation_db: 7 },
        ControlIntent::SetOscillator {
            freq_left: 2,
            freq_right: 0,
            level: 0,
            mute_left: true,
            mute_right: true,
        },
        ControlIntent::SetOscillator {
            freq_left: 0,
            freq_right: 0,
            level: 4,
            mute_left: true,
            mute_right: true,
        },
    ] {
        let (core, mut protocol, mut io, job) = setup(intent);
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert!(io.sets.is_empty() && io.gets.is_empty());
    }
}
#[test]
fn bad_sibling_short_write_and_wrong_readback_cannot_commit_or_retry() {
    for mode in 0..3 {
        let (core, mut protocol, mut io, mut job) = setup(ControlIntent::SetVolume {
            output: 5,
            volume: 96,
        });
        io.fields["volumes"][5]["volume"] = 30.into();
        io.sibling = mode == 0;
        io.short = mode == 1;
        io.wrong = mode == 2;
        job.deadline = Instant::now() + Duration::from_millis(200);
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1).is_err());
        assert_eq!(io.sets.len(), 1);
        assert!(core.snapshot().control_readbacks.is_empty());
    }
}
#[test]
fn standby_invalidates_reads_blocks_writes_and_wake_reuses_verified_batch() {
    let (core, mut protocol, mut io, job) = setup(ControlIntent::SetPower { enabled: false });
    core.snapshot.write().read_hydration.panning_law = Some(3);
    assert!(
        execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap()
            .state_committed
    );
    assert_eq!(core.snapshot().decoded_0x73.unwrap()["power_on"], 0);
    assert!(core.snapshot().read_hydration.panning_law.is_none());
    assert!(io.gets.is_empty());
    let mut next = Job {
        afx2daw_owner: None,
        intent: ControlIntent::SetVolume {
            output: 5,
            volume: 96,
        },
        ..job
    };
    assert!(execute(&core, &mut io, &mut protocol, 7, &next, 2)
        .unwrap_err()
        .contains("standby"));
    assert_eq!(io.sets.len(), 1);
    next.intent = ControlIntent::SetPower { enabled: true };
    assert!(
        execute(&core, &mut io, &mut protocol, 7, &next, 3)
            .unwrap()
            .state_committed
    );
    let state = core.snapshot();
    assert_eq!(state.decoded_0x73.unwrap()["power_on"], 1);
    assert_eq!(state.read_hydration.progress.planned_gets, 33);
    assert_eq!(
        state.read_hydration.progress.completed_gets, 33,
        "{:?}",
        state.read_hydration.errors
    );
    assert_eq!(io.gets.len(), 33);
    assert!(io.gets.iter().all(|(seq, _, _)| *seq == 16));
    assert_eq!(io.sets.len(), 2);
}
#[test]
fn spdif_source_and_monitor_out_have_no_readback_and_never_transmit() {
    for intent in [
        ControlIntent::SetSpdifSrc { src: 1 },
        ControlIntent::SetMonitorOut { out: 1 },
    ] {
        let (core, mut protocol, mut io, job) = setup(intent);
        let err = execute(&core, &mut io, &mut protocol, 7, &job, 1).unwrap_err();
        assert!(err.contains("no SET transmitted"), "{err}");
        assert!(io.sets.is_empty() && io.gets.is_empty());
    }
}
