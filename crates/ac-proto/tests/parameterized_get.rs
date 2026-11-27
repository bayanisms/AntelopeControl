use ac_proto::{ProtoError, Protocol};
use ac_schema::Value;
use std::collections::BTreeMap;

const INDEXED: [&str; 4] = [
    "get_guitar_amp_configs",
    "get_guitar_cab_configs",
    "get_ssl4kbus_conf",
    "get_ssl4kstrip_conf",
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
fn all_five_parameterized_layouts_match_original_stock_packets() {
    let oracle: serde_json::Value = serde_json::from_str(include_str!(
        "../../../devices/discrete4/fixtures/stock_headless_extended_1.9.22.json"
    ))
    .unwrap();
    let protocol = protocol();
    for name in INDEXED.into_iter().chain(["get_cmd_set_assignment"]) {
        let row = oracle["packets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["request"] == name)
            .unwrap();
        let fields: BTreeMap<_, _> = row["values"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| {
                let value = if let Some(a) = v.as_array() {
                    Value::Array(a.iter().map(|v| Value::UInt(v.as_u64().unwrap())).collect())
                } else {
                    Value::UInt(v.as_u64().unwrap())
                };
                (k.clone(), value)
            })
            .collect();
        let bytes = protocol
            .encode_parameterized_get_named(name, &fields, None)
            .unwrap();
        assert_eq!(
            hex::encode(&bytes),
            row["app_hex"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
            bytes.len()
        );
    }
}

#[test]
fn indexed_wire_bytes_and_full_ext3_words_survive_without_reply_authority() {
    let mut protocol = protocol();
    for (name, type_id) in INDEXED.into_iter().zip([3u32, 4, 63, 64]) {
        for id in 0..=255 {
            let fields = BTreeMap::from([("id".into(), Value::UInt(id))]);
            for ext3 in [type_id, 0x80000000 | type_id, u32::MAX] {
                let bytes = protocol
                    .encode_parameterized_get_named(name, &fields, Some(ext3))
                    .unwrap();
                let mut expected = [0x74u32, 17, 7, ext3]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>();
                expected.push(id as u8);
                assert_eq!(bytes, expected);
            }
        }
        // No fallback ID, live generic GET, or permissive response decoder.
        assert!(matches!(
            protocol.encode_get_named(name, None),
            Err(ProtoError::UnsupportedGetParameters(_))
        ));
        let response = [0x75u32, 17, 7, 0x80000000 | type_id]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .chain([0; 304])
            .collect::<Vec<_>>();
        assert!(protocol.decode_get_response_named(name, &response).is_err());
    }
}

#[test]
fn assignment_query_has_fixed_301_byte_array_and_uint16_length_without_set_prefix() {
    let mut protocol = protocol();
    let message = (0..301)
        .map(|n| Value::UInt((n * 37 % 256) as u64))
        .collect::<Vec<_>>();
    for length in [0, 1, 255, 256, 301, 65535] {
        let values = BTreeMap::from([
            ("length".into(), Value::UInt(length)),
            ("message".into(), Value::Array(message.clone())),
        ]);
        let bytes = protocol
            .encode_parameterized_get_named("get_cmd_set_assignment", &values, None)
            .unwrap();
        assert_eq!(bytes.len(), 319);
        assert_eq!(
            &bytes[..16],
            &[0x74u32, 319, 17, 3]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
        );
        assert_eq!(&bytes[16..18], &(length as u16).to_le_bytes());
        assert_eq!(
            &bytes[18..],
            &(0..301).map(|n| (n * 37 % 256) as u8).collect::<Vec<_>>()
        );
    }
    assert!(matches!(
        protocol.encode_get_named("get_cmd_set_assignment", None),
        Err(ProtoError::UnsupportedGetParameters(_))
    ));
}

#[test]
fn malformed_or_implicit_parameters_fail_without_changing_empty_body_gets() {
    let mut protocol = protocol();
    for bad in [
        Value::Int(-1),
        Value::UInt(256),
        Value::UInt(u64::MAX),
        Value::Float(1.0),
        Value::Array(vec![]),
    ] {
        assert!(protocol
            .encode_parameterized_get_named(INDEXED[0], &BTreeMap::from([("id".into(), bad)]), None)
            .is_err());
    }
    for fields in [
        BTreeMap::new(),
        BTreeMap::from([
            ("id".into(), Value::UInt(1)),
            ("ignored".into(), Value::UInt(1)),
        ]),
    ] {
        assert!(protocol
            .encode_parameterized_get_named(INDEXED[0], &fields, None)
            .is_err());
    }
    for count in [0, 300, 302] {
        let fields = BTreeMap::from([
            ("length".into(), Value::UInt(0)),
            ("message".into(), Value::Array(vec![Value::UInt(0); count])),
        ]);
        assert!(protocol
            .encode_parameterized_get_named("get_cmd_set_assignment", &fields, None)
            .is_err());
    }
    for name in [
        "get_mixer",
        "get_daw_mode",
        "get_tb_latency",
        "set_pre_gain",
        "missing",
    ] {
        assert!(protocol
            .encode_parameterized_get_named(name, &BTreeMap::new(), None)
            .is_err());
    }
    assert_eq!(
        protocol.encode_get_named("get_mixer", None).unwrap(),
        [0x74u32, 16, 4, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>()
    );
}
