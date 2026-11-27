use ac_proto::Protocol;
use ac_schema::Value;

fn json(value: &Value) -> serde_json::Value {
    match value {
        Value::Int(v) => (*v).into(),
        Value::UInt(v) => (*v).into(),
        Value::Float(v) => (*v).into(),
        Value::Array(a) => a.iter().map(json).collect(),
        Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), json(v))).collect(),
    }
}

#[test]
fn unchanged_legacy_decoder_has_exactly_the_one_known_alternate_command_gap() {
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
    let mut gaps = vec![];
    let mut matches = 0;
    for row in oracle["responses"].as_array().unwrap() {
        let name = row["request"].as_str().unwrap();
        let frame = hex::decode(row["response_hex"].as_str().unwrap()).unwrap();
        match protocol.decode_get_response_named(name, &frame) {
            Ok(decoded) if json(&decoded) == row["records"] => matches += 1,
            Ok(decoded) => gaps.push(format!(
                "{name}: value mismatch\nnative={}\nstock={}",
                json(&decoded),
                row["records"]
            )),
            Err(error) => gaps.push(format!("{name}: {error}")),
        }
    }
    assert_eq!(matches, 72);
    assert_eq!(gaps, ["get_tb_latency: unexpected command 0xE3"]);
}

#[test]
fn all_stock_return_layouts_decode_with_explicit_synthetic_request_context() {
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
    for row in oracle["responses"].as_array().unwrap() {
        let name = row["request"].as_str().unwrap();
        let sent = oracle["packets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["request"] == name)
            .unwrap();
        let request = hex::decode(sent["app_hex"].as_str().unwrap()).unwrap();
        let mut synthetic = hex::decode(row["response_hex"].as_str().unwrap()).unwrap();
        // These are synthetic oracle records, not a repaired hardware capture.
        synthetic[4..8].copy_from_slice(&request[4..8]);
        let decoded = protocol
            .decode_get_response_offline(name, &request, &synthetic)
            .unwrap();
        assert_eq!(json(&decoded.value), row["records"], "{name}");
        assert_eq!(decoded.consumed_bytes, synthetic.len());
        assert!(decoded.opaque_tail.is_empty());
        assert!(protocol
            .decode_get_response_offline(name, &request, &synthetic[..synthetic.len() - 1])
            .is_err());
        synthetic.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let with_tail = protocol
            .decode_get_response_offline(name, &request, &synthetic)
            .unwrap();
        assert_eq!(json(&with_tail.value), row["records"]);
        assert_eq!(with_tail.opaque_tail, [0xde, 0xad, 0xbe, 0xef]);
    }
}

#[test]
fn exact_header_correlation_rejects_aliases_rejection_bits_and_non_app_context() {
    let mut protocol = Protocol::from_format(
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/report_format.json"
        ))
        .unwrap(),
    );
    let request = protocol.encode_tb_latency_get().unwrap();
    let frame = [0xe3u32, 16, 0, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .chain([0; 20])
        .collect::<Vec<_>>();
    assert!(protocol
        .decode_get_response_offline("get_tb_latency", &request, &frame)
        .is_ok());
    for (offset, word) in [
        (0, 0x800000e3u32),
        (0, 0x1e3),
        (4, 272),
        (8, 256),
        (12, 256),
    ] {
        let mut changed = frame.clone();
        changed[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        assert!(protocol
            .decode_get_response_offline("get_tb_latency", &request, &changed)
            .is_err());
    }
    for offset in [0, 4, 8] {
        let mut changed = request.clone();
        changed[offset..offset + 4].copy_from_slice(&999u32.to_le_bytes());
        assert!(protocol
            .decode_get_response_offline("get_tb_latency", &changed, &frame)
            .is_err());
    }
    let mut prefixed = vec![0];
    prefixed.extend_from_slice(&frame);
    assert!(protocol
        .decode_get_response_offline("get_tb_latency", &request, &prefixed)
        .is_err());
    assert!(protocol
        .decode_get_response_offline("get_tb_latency", &request, &[0; 4097])
        .is_err());
    let daw = protocol.encode_get_named("get_daw_mode", None).unwrap();
    assert!(protocol
        .decode_get_response_offline("get_daw_mode", &daw, &frame)
        .is_err());
    protocol
        .format
        .requests
        .get_mut("get_tb_latency")
        .unwrap()
        .returns
        .as_mut()
        .unwrap()
        .count = Some(u32::MAX);
    assert!(protocol
        .decode_get_response_offline("get_tb_latency", &request, &frame)
        .is_err());
}
