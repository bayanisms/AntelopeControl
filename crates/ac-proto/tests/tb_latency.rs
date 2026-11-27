use ac_proto::{ProtoError, Protocol};
use ac_schema::{FieldType, Value};
use std::collections::BTreeMap;

const FIELDS: [&str; 5] = [
    "mode",
    "buffer_adjust_in",
    "buffer_adjust_out",
    "latency_adjust_in",
    "latency_adjust_out",
];

fn protocol() -> Protocol {
    Protocol::from_format(
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/report_format.json"
        ))
        .unwrap(),
    )
}

#[test]
fn thunderbolt_get_and_set_match_original_stock_logical_packets() {
    let oracle: serde_json::Value = serde_json::from_str(include_str!(
        "../../../devices/discrete4/fixtures/stock_headless_extended_1.9.22.json"
    ))
    .unwrap();
    let mut protocol = protocol();
    for name in ["get_tb_latency", "set_tb_latency"] {
        let row = oracle["packets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["request"] == name)
            .unwrap();
        let values = row["values"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), Value::Int(v.as_i64().unwrap())))
            .collect();
        let raw = if name.starts_with("get") {
            protocol.encode_tb_latency_get().unwrap()
        } else {
            protocol.encode_tb_latency_set(&values).unwrap()
        };
        assert_eq!(hex::encode(&raw), row["app_hex"].as_str().unwrap());
        assert_eq!(raw.len(), if name.starts_with("get") { 16 } else { 36 });
    }
    // Dedicated offline encoders do not broaden the existing live APIs.
    assert!(matches!(
        protocol.encode_get_named("get_tb_latency", None),
        Err(ProtoError::NotGetRequest(_))
    ));
    assert!(matches!(
        protocol.encode_set_named("set_tb_latency", &BTreeMap::new()),
        Err(ProtoError::MissingPayloadId(_))
    ));
}

#[test]
fn signed_boundaries_and_all_optional_adjustment_subsets_have_no_set_prefix() {
    let protocol = protocol();
    for mask in 0..16 {
        let mut values = BTreeMap::from([("mode".into(), Value::Int(0x01020304))]);
        let mut expected = [0x01020304i32, 0, 0, 0, 0];
        for (index, name) in FIELDS[1..].iter().enumerate() {
            if mask & (1 << index) != 0 {
                expected[index + 1] = -1234567 - index as i32;
                values.insert((*name).into(), Value::Int(expected[index + 1].into()));
            }
        }
        let raw = protocol.encode_tb_latency_set(&values).unwrap();
        assert_eq!(
            &raw[..16],
            &[0xe0u32, 36, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            &raw[16..],
            &expected
                .into_iter()
                .flat_map(i32::to_le_bytes)
                .collect::<Vec<_>>()
        );
    }
    for name in FIELDS {
        for number in [i32::MIN, -1, 0, 1, i32::MAX] {
            let mut values = BTreeMap::from([("mode".into(), Value::Int(0))]);
            values.insert(name.into(), Value::Int(number.into()));
            let raw = protocol.encode_tb_latency_set(&values).unwrap();
            let offset = 16 + 4 * FIELDS.iter().position(|f| *f == name).unwrap();
            assert_eq!(&raw[offset..offset + 4], &number.to_le_bytes());
        }
    }
}

#[test]
fn missing_unknown_noninteger_and_overflow_values_reject() {
    let protocol = protocol();
    assert!(protocol.encode_tb_latency_set(&BTreeMap::new()).is_err());
    assert!(protocol
        .encode_tb_latency_set(&BTreeMap::from([
            ("mode".into(), Value::Int(0)),
            ("ignored".into(), Value::Int(1))
        ]))
        .is_err());
    for field in FIELDS {
        for value in [
            Value::Int(i64::from(i32::MIN) - 1),
            Value::UInt(i32::MAX as u64 + 1),
            Value::UInt(u64::MAX),
            Value::Float(1.0),
            Value::Array(vec![]),
        ] {
            let mut values = BTreeMap::from([("mode".into(), Value::Int(0))]);
            values.insert(field.into(), value);
            assert!(protocol.encode_tb_latency_set(&values).is_err());
        }
    }
}

#[test]
fn changed_command_address_payload_marker_field_order_or_type_rejects() {
    for name in ["get_tb_latency", "set_tb_latency"] {
        for mutation in 0..6 {
            let mut protocol = protocol();
            let spec = protocol.format.requests.get_mut(name).unwrap();
            match mutation {
                0 => spec.header.report_id = Some("0x74".into()),
                1 => spec.header.ext2 = 1,
                2 => spec.header.ext3 = 1,
                3 if name.starts_with("get") => spec.returns.as_mut().unwrap().count = Some(1),
                3 => spec.params.as_mut().unwrap().payload_id = Some(21),
                _ => {
                    let fields = if name.starts_with("get") {
                        &mut spec.returns.as_mut().unwrap().fields
                    } else {
                        &mut spec.params.as_mut().unwrap().fields
                    };
                    if mutation == 4 {
                        fields.swap(0, 1);
                    } else {
                        let ac_schema::FieldDef::Simple(field) = &mut fields[0] else {
                            panic!("simple field expected")
                        };
                        field.ty = FieldType::UInt { bits: 32 };
                    }
                }
            }
            if name.starts_with("get") {
                assert!(protocol.encode_tb_latency_get().is_err());
            } else {
                assert!(protocol
                    .encode_tb_latency_set(&BTreeMap::from([("mode".into(), Value::Int(0))]))
                    .is_err());
            }
        }
    }
}
