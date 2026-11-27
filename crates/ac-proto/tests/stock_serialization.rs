use ac_proto::Protocol;
use ac_schema::Value;
use std::collections::BTreeMap;

fn value(input: &serde_json::Value) -> Value {
    match input {
        serde_json::Value::Number(n) if n.is_f64() => Value::Float(n.as_f64().unwrap()),
        serde_json::Value::Number(n) if n.is_i64() => Value::Int(n.as_i64().unwrap()),
        serde_json::Value::Number(n) => Value::UInt(n.as_u64().unwrap()),
        serde_json::Value::Array(a) => Value::Array(a.iter().map(value).collect()),
        serde_json::Value::Object(o) => {
            Value::Object(o.iter().map(|(k, v)| (k.clone(), value(v))).collect())
        }
        _ => panic!("numeric fixture expected"),
    }
}

fn json(value: &Value) -> serde_json::Value {
    match value {
        Value::Int(n) => (*n).into(),
        Value::UInt(n) => (*n).into(),
        Value::Float(n) => (*n).into(),
        Value::Array(a) => a.iter().map(json).collect(),
        Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), json(v))).collect(),
    }
}

#[test]
fn cabinet_and_impulse_packets_match_original_stock_serialization() {
    let protocol = Protocol::from_format(
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/report_format.json"
        ))
        .unwrap(),
    );
    let oracle: serde_json::Value = serde_json::from_str(include_str!(
        "../../../devices/discrete4/fixtures/stock_headless_extended_1.9.22.json"
    ))
    .unwrap();
    for name in ["set_guitar_cab_conf", "set_impulse_part"] {
        let row = oracle["packets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["request"] == name)
            .unwrap();
        let Value::Object(values) = value(&row["values"]) else {
            panic!("fields expected")
        };
        let raw = protocol.encode_set_named(name, &values).unwrap();
        assert_eq!(hex::encode(&raw), row["app_hex"].as_str().unwrap());
        assert_eq!(
            raw.len(),
            if name == "set_guitar_cab_conf" {
                60
            } else {
                264
            }
        );
        assert_eq!(
            raw[17],
            if name == "set_guitar_cab_conf" {
                42
            } else {
                246
            }
        );
    }
    let row = oracle["responses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["request"] == "get_guitar_cab_configs")
        .unwrap();
    let raw = hex::decode(row["response_hex"].as_str().unwrap()).unwrap();
    assert_eq!(raw.len(), 56);
    assert_eq!(
        json(
            &protocol
                .decode_get_response_named("get_guitar_cab_configs", &raw)
                .unwrap()
        ),
        row["records"]
    );
    // Correct return widths do not make parameterized GETs eligible for generic GET encoding.
    let mut protocol = protocol;
    assert!(protocol
        .encode_get_named("get_guitar_cab_configs", None)
        .is_err());
}

#[test]
fn short_field_does_not_shift_the_impulse_index_or_package() {
    let protocol = Protocol::from_format(
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/report_format.json"
        ))
        .unwrap(),
    );
    for total_size in [-32768, -1, 0, 255, 256, 32767] {
        let values = BTreeMap::from([
            ("type_id".into(), Value::UInt(4)),
            ("cab_cmd_type".into(), Value::UInt(2)),
            ("inst_id".into(), Value::UInt(1)),
            ("total_size".into(), Value::Int(total_size)),
            ("package_idx".into(), Value::UInt(7)),
            (
                "package".into(),
                Value::Array((0..240).map(Value::UInt).collect()),
            ),
        ]);
        let raw = protocol
            .encode_set_named("set_impulse_part", &values)
            .unwrap();
        assert_eq!(&raw[21..23], &(total_size as i16).to_le_bytes());
        assert_eq!(raw[23], 7);
        assert_eq!(&raw[24..], &(0..240u8).collect::<Vec<_>>());
    }
}
