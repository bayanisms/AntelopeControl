//! Original stock bytes, full sibling feedback and before-SET bounds.
use super::*;
use std::collections::VecDeque;
struct Io {
    frames: VecDeque<Vec<u8>>,
    writes: Vec<Vec<u8>>,
}
impl QualificationIo for Io {
    fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
        self.writes.push(p.to_vec());
        Ok(p.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        Ok(self.frames.pop_front())
    }
}
fn frame(id: u8) -> Vec<u8> {
    let mut p = vec![0; 320];
    p[0] = 0x75;
    p[4] = 16;
    p[8] = id;
    p
}
fn config(row: &JsonValue) -> Vec<u8> {
    let mut p = frame(10);
    for (i, k) in [
        "mixer_id",
        "room_size",
        "color",
        "predelay",
        "density",
        "early_ref_gain",
        "late_ref_delay",
        "richness",
        "reverb_time",
        "reverb_level",
        "on",
    ]
    .iter()
    .enumerate()
    {
        p[16 + i] = row[*k].as_u64().unwrap() as u8;
    }
    p
}
fn sends() -> Vec<u8> {
    let mut p = frame(24);
    for i in 0..33 {
        p[16 + i * 2] = 96;
        p[17 + i * 2] = 32;
    }
    p
}
fn returns() -> Vec<u8> {
    let mut p = frame(23);
    p[16..20].fill(96);
    p
}
fn ready(intent: ControlIntent) -> (DaemonCore, Protocol, Job) {
    let (core, p, j) = tests::setup(intent);
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    {
        let mut s = core.snapshot.write();
        s.connected = true;
        s.read_hydration.device_epoch = 7;
    }
    (core, p, j)
}
#[test]
fn all_factory_presets_and_send_return_bytes_match_original_stock() {
    let oracle: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/auraverb_stock_contract_1.9.22.json"
    ))
    .unwrap();
    for row in oracle["preset_vectors"].as_array().unwrap() {
        let mut value = row["gains"].clone();
        value["type"] = "set_reverb_config".into();
        value["mixer_id"] = 0.into();
        value["density"] = 100.into();
        value["on"] = true.into();
        let intent: ControlIntent = serde_json::from_value(value.clone()).unwrap();
        value["on"] = 1.into();
        let mut before = value.clone();
        before["color"] = ((value["color"].as_u64().unwrap() + 1) % 101).into();
        let (core, mut protocol, job) = ready(intent);
        let mut io = Io {
            frames: VecDeque::from([config(&before), config(&value)]),
            writes: vec![],
        };
        let receipt = execute(&core, &mut io, &mut protocol, 7, &job, 1).unwrap();
        assert!(receipt.state_committed);
        assert_eq!(receipt.encoded_hex, row["logical_hex"].as_str().unwrap());
        assert_eq!(io.writes.len(), 3);
    }
    for row in oracle["wire_vectors"].as_array().unwrap() {
        let v = &row["values"];
        let intent = if row["request"] == "set_reverb_send" {
            ControlIntent::SetReverbSend {
                mixer_id: 0,
                channel: v["channel"].as_u64().unwrap() as u8,
                level: v["level"].as_i64().unwrap() as i8,
                pan: v["pan"].as_u64().unwrap() as u8,
                muted: false,
                soloed: false,
            }
        } else {
            ControlIntent::SetReverbReturn {
                mixer_id: v["mixer_id"].as_u64().unwrap() as u8,
                level: v["level"].as_u64().unwrap() as u8,
                muted: v["mute"] == 1,
            }
        };
        let (name, values) = intent_values(intent.clone()).unwrap();
        let p = Protocol::load(ac_device::default_report_format_path()).unwrap();
        assert_eq!(
            hex::encode(p.encode_set_named(&name, &values).unwrap()),
            row["logical_hex"]
        );
        assert!(plan(&intent).is_ok());
    }
}
#[test]
fn reverb_bounds_refuse_before_any_io() {
    let valid = serde_json::json!({"type":"set_reverb_config","mixer_id":0,"room_size":0,"color":0,"predelay":0,"density":100,"early_ref_gain":0,"late_ref_delay":0,"richness":0,"reverb_time":0,"reverb_level":25,"on":true});
    let mut cases = Vec::new();
    for (k, bad) in [
        ("color", 101),
        ("predelay", 151),
        ("early_ref_gain", 101),
        ("late_ref_delay", 151),
        ("room_size", 101),
        ("richness", 101),
        ("reverb_time", 101),
        ("reverb_level", 0),
        ("reverb_level", 101),
        ("density", 99),
    ] {
        let mut v = valid.clone();
        v[k] = bad.into();
        cases.push(serde_json::from_value(v).unwrap());
    }
    cases.push(ControlIntent::SetReverbSend {
        mixer_id: 0,
        channel: 1,
        level: 97,
        pan: 32,
        muted: false,
        soloed: false,
    });
    cases.push(ControlIntent::SetReverbSend {
        mixer_id: 0,
        channel: 1,
        level: 0,
        pan: 63,
        muted: false,
        soloed: false,
    });
    cases.push(ControlIntent::SetReverbReturn {
        mixer_id: 0,
        level: 95,
        muted: false,
    });
    cases.push(ControlIntent::SetReverbReturn {
        mixer_id: 4,
        level: 0,
        muted: false,
    });
    for i in cases {
        let (core, mut p, j) = ready(i);
        let mut io = Io {
            frames: VecDeque::new(),
            writes: vec![],
        };
        assert!(execute(&core, &mut io, &mut p, 7, &j, 1).is_err());
        assert!(io.writes.is_empty());
    }
}
#[test]
fn all_sends_and_returns_verify_siblings_and_preserve_signed_mute() {
    for ch in 1..=16 {
        let (core, mut p, j) = ready(ControlIntent::SetReverbSend {
            mixer_id: 0,
            channel: ch,
            level: 0,
            pan: 62,
            muted: false,
            soloed: false,
        });
        let before = sends();
        let mut after = before.clone();
        after[16 + ch as usize * 2] = 0;
        after[17 + ch as usize * 2] = 62;
        let mut io = Io {
            frames: VecDeque::from([before, after]),
            writes: vec![],
        };
        assert!(
            execute(&core, &mut io, &mut p, 7, &j, 1)
                .unwrap()
                .state_committed
        );
    }
    for ch in 0..4 {
        let (core, mut p, j) = ready(ControlIntent::SetReverbReturn {
            mixer_id: ch,
            level: 0,
            muted: true,
        });
        let before = returns();
        let mut after = before.clone();
        after[16 + ch as usize] = 128;
        let mut io = Io {
            frames: VecDeque::from([before, after]),
            writes: vec![],
        };
        assert!(
            execute(&core, &mut io, &mut p, 7, &j, 1)
                .unwrap()
                .state_committed
        );
        assert!(
            core.snapshot()
                .read_hydration
                .reverb_returns
                .as_ref()
                .unwrap()[ch as usize]
                .mute
        );
    }
    for send in [false, true] {
        let intent = if send {
            ControlIntent::SetReverbSend {
                mixer_id: 0,
                channel: 1,
                level: 0,
                pan: 32,
                muted: false,
                soloed: false,
            }
        } else {
            ControlIntent::SetReverbReturn {
                mixer_id: 0,
                level: 0,
                muted: false,
            }
        };
        let (core, mut p, j) = ready(intent);
        let before = if send { sends() } else { returns() };
        let mut after = before.clone();
        after[if send { 18 } else { 16 }] = 0;
        after[if send { 80 } else { 19 }] = 1;
        let mut io = Io {
            frames: VecDeque::from([before, after]),
            writes: vec![],
        };
        assert!(execute(&core, &mut io, &mut p, 7, &j, 1)
            .unwrap_err()
            .contains("sibling field"));
        assert!(core.snapshot().control_readbacks.is_empty());
    }
    for ch in 1..=16 {
        let (core, mut p, j) = ready(ControlIntent::SetReverbSend {
            mixer_id: 0,
            channel: ch,
            level: 0,
            pan: 32,
            muted: true,
            soloed: false,
        });
        let mut io = Io {
            frames: VecDeque::from([sends()]),
            writes: vec![],
        };
        assert!(execute(&core, &mut io, &mut p, 7, &j, 1)
            .unwrap_err()
            .contains("preserve observed mute/solo"));
        assert_eq!(io.writes.len(), 1);
    }
}
