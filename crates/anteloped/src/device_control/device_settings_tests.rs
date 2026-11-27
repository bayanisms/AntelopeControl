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

fn cyclic(protocol: &Protocol, source: u8, rate: u8, brightness: u8, corrupt: bool) -> Vec<u8> {
    let raw = include_str!("../../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl")
        .lines()
        .skip(1)
        .find_map(|line| {
            let row: JsonValue = serde_json::from_str(line).unwrap();
            let bytes = hex::decode(row["hex"].as_str().unwrap()).unwrap();
            (bytes[0] == 0x73).then_some(bytes)
        })
        .unwrap();
    let ac_device::CyclicEvent::MainStatus(event) =
        ac_device::decode_cyclic_event(protocol, &raw).unwrap()
    else {
        panic!("main")
    };
    let mut fields = event.decoded;
    fields.insert("locked".into(), SchemaValue::UInt(0));
    fields.insert("comp_present".into(), SchemaValue::UInt(0));
    fields.insert("sync_source".into(), SchemaValue::UInt(source.into()));
    fields.insert("base_index".into(), SchemaValue::UInt(rate.into()));
    fields.insert("brightness".into(), SchemaValue::UInt(brightness.into()));
    if corrupt {
        fields.insert("monitor_trim".into(), SchemaValue::UInt(6));
    }
    let mut frame = vec![0; 16];
    frame[0] = 0x73;
    frame.extend(
        ac_schema::encode_fields(protocol.format.cyclic_fields(0x73).unwrap(), &fields).unwrap(),
    );
    frame.resize(320, 0);
    frame
}

#[test]
fn all_external_sources_refuse_rate_changes_after_fresh_read_without_set() {
    for source in 1..=5 {
        let (core, mut protocol, job) = tests::setup(ControlIntent::SetSampleRate { index: 2 });
        let mut io = Io {
            frames: VecDeque::from([cyclic(&protocol, source, 1, 255, false)]),
            writes: vec![],
        };
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap_err()
            .contains("external clock"));
        assert!(io.writes.is_empty());
    }
    assert!(plan(&ControlIntent::SetSampleRate { index: 7 }).is_err());
}

#[test]
fn stock_rate_and_sync_vectors_match_with_preserved_siblings() {
    let fixture: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/device_settings_stock_1.9.22.json"
    ))
    .unwrap();
    for row in fixture["vectors"].as_array().unwrap() {
        let request = row["request"].as_str().unwrap();
        let values = &row["values"];
        let (intent, before, after) = match request {
            "set_samp_rate" => {
                let index = values["srate_idx"].as_u64().unwrap() as u8;
                (
                    ControlIntent::SetSampleRate { index },
                    [0, (index + 1) % 7, 255],
                    [0, index, 255],
                )
            }
            "set_sync_source" => {
                let index = values["src_index"].as_u64().unwrap() as u8;
                (
                    ControlIntent::SetSyncSource { index },
                    [(index + 1) % 6, 1, 255],
                    [index, 1, 255],
                )
            }
            "set_brightness" => {
                let value = values["brightness"].as_u64().unwrap() as u8;
                (
                    ControlIntent::SetBrightness { value },
                    [0, 1, 255],
                    [0, 1, value],
                )
            }
            _ => continue,
        };
        let (core, mut protocol, job) = tests::setup(intent);
        let mut io = Io {
            frames: VecDeque::from([
                cyclic(&protocol, before[0], before[1], before[2], false),
                cyclic(&protocol, after[0], after[1], after[2], false),
            ]),
            writes: vec![],
        };
        let result = execute(&core, &mut io, &mut protocol, 7, &job, 1).unwrap();
        assert!(result.state_committed);
        assert_eq!(result.encoded_hex, row["logical_hex"].as_str().unwrap());
        assert_eq!(io.writes.len(), 1);
    }
}

#[test]
fn settings_never_commit_a_changed_output_reference() {
    for intent in [
        ControlIntent::SetBrightness { value: 100 },
        ControlIntent::SetSampleRate { index: 2 },
        ControlIntent::SetSyncSource { index: 1 },
    ] {
        let (core, mut protocol, job) = tests::setup(intent.clone());
        let before = cyclic(&protocol, 0, 1, 255, false);
        let (source, rate, brightness) = match intent {
            ControlIntent::SetSampleRate { .. } => (0, 2, 255),
            ControlIntent::SetSyncSource { .. } => (1, 1, 255),
            _ => (0, 1, 100),
        };
        let after = cyclic(&protocol, source, rate, brightness, true);
        let mut io = Io {
            frames: VecDeque::from([before, after]),
            writes: vec![],
        };
        assert!(execute(&core, &mut io, &mut protocol, 7, &job, 1)
            .unwrap_err()
            .contains("sibling"));
        assert_eq!(io.writes.len(), 1);
        assert!(core.snapshot().control_readbacks.is_empty());
    }
}

#[test]
fn explicit_session_source_recovery_is_available_while_usb_clock_is_in_use() {
    for (locked, computer) in [(1, 0), (0, 1), (1, 1)] {
        let (core, mut protocol, job) = tests::setup(ControlIntent::SetSyncSource { index: 0 });
        let raw = cyclic(&protocol, 5, 1, 255, false);
        let ac_device::CyclicEvent::MainStatus(event) =
            ac_device::decode_cyclic_event(&protocol, &raw).unwrap()
        else {
            panic!("main")
        };
        let mut fields = event.decoded;
        fields.insert("locked".into(), SchemaValue::UInt(locked));
        fields.insert("comp_present".into(), SchemaValue::UInt(computer));
        let mut raw = vec![0; 16];
        raw[0] = 0x73;
        raw.extend(
            ac_schema::encode_fields(protocol.format.cyclic_fields(0x73).unwrap(), &fields)
                .unwrap(),
        );
        raw.resize(320, 0);
        let after = cyclic(&protocol, 0, 1, 255, false);
        let mut io = Io {
            frames: VecDeque::from([raw, after]),
            writes: vec![],
        };
        assert!(
            execute(&core, &mut io, &mut protocol, 7, &job, 1)
                .unwrap()
                .state_committed
        );
        assert_eq!(io.writes.len(), 1);
    }
}
