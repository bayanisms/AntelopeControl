use crate::framing::{decode_packet, encode_get, encode_set, Packet};
use ac_schema::bitpack::{decode_fields, decode_fields_counted, encode_fields, Value};
use ac_schema::{load_report_format, ReportFormat, RequestSpec};
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("{0}")]
    InvalidAddress(String),
    #[error(transparent)]
    Schema(#[from] ac_schema::SchemaError),
    #[error(transparent)]
    Bitpack(#[from] ac_schema::bitpack::BitpackError),
    #[error(transparent)]
    Frame(#[from] crate::framing::FrameError),
    #[error("unknown request '{0}'")]
    UnknownRequest(String),
    #[error("request '{0}' is missing params/returns definition")]
    IncompleteRequest(String),
    #[error("missing payload_id for set request '{0}'")]
    MissingPayloadId(String),
    #[error(
        "response identity mismatch for '{name}': expected cmd=0x75 seq=16 ext2={expected_ext2} ext3={expected_ext3}, got cmd={actual_cmd:#010x} seq={actual_seq} ext2={actual_ext2} ext3={actual_ext3}"
    )]
    ResponseIdentityMismatch {
        name: String,
        expected_ext2: u8,
        expected_ext3: u8,
        actual_cmd: u32,
        actual_seq: u32,
        actual_ext2: u32,
        actual_ext3: u32,
    },
    #[error("device rejected GET '{name}': cmd={command:#010x} ext2={ext2:#010x} ext3={ext3:#010x}; response body is not valid state")]
    RejectedGetResponse {
        name: String,
        command: u32,
        ext2: u32,
        ext3: u32,
    },
    #[error("response for '{0}' lacks a structured identity header")]
    UnstructuredGetResponse(String),
    #[error("'{0}' is not a schema-defined GET request")]
    NotGetRequest(String),
    #[error("'{0}' requires GET parameters; empty-body GET encoding is unsupported")]
    UnsupportedGetParameters(String),
    #[error("invalid explicit GET parameters for '{name}': {reason}")]
    InvalidGetParameters { name: String, reason: String },
}

// Re-export SchemaError path - need to make parse::SchemaError public
// Actually SchemaError is in parse module - ensure it's public via ac_schema

pub struct Protocol {
    pub format: ReportFormat,
}

fn validate_default_get_address(name: &str, ext3: u8) -> Result<(), ProtoError> {
    let expected = match name {
        "get_mic_emulations" | "get_trim_configs" | "get_panning_law" | "get_daw_mode" => Some(0),
        "get_feature_mask" => Some(1),
        _ => None,
    };
    if let Some(expected) = expected.filter(|expected| ext3 != *expected) {
        return Err(ProtoError::InvalidAddress(format!(
            "{name}: only the stock default GET address ext3={expected} is supported"
        )));
    }
    Ok(())
}

impl Protocol {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ProtoError> {
        let format = load_report_format(path)?;
        Ok(Self { format })
    }

    pub fn from_format(format: ReportFormat) -> Self {
        Self { format }
    }

    pub fn request_spec(&self, name: &str) -> Result<&RequestSpec, ProtoError> {
        self.format
            .request(name)
            .ok_or_else(|| ProtoError::UnknownRequest(name.into()))
    }

    /// Build a SET HID payload for a named request.
    pub fn encode_set_named(
        &self,
        name: &str,
        values: &BTreeMap<String, Value>,
    ) -> Result<Vec<u8>, ProtoError> {
        let spec = self.request_spec(name)?;
        let params = spec
            .params
            .as_ref()
            .ok_or_else(|| ProtoError::IncompleteRequest(name.into()))?;
        let payload_id = params
            .payload_id
            .ok_or_else(|| ProtoError::MissingPayloadId(name.into()))?;
        let body = encode_fields(&params.fields, values)?;
        let ext2 = spec.header.ext2;
        let ext3 = spec.header.ext3;
        Ok(encode_set(ext2, ext3, payload_id, &body))
    }

    /// Build a GET HID payload. `ext3_override` replaces header.ext3 when provided
    /// (used for banked gets like routing/mixer/afx strip).
    pub fn encode_get_named(
        &mut self,
        name: &str,
        ext3_override: Option<u8>,
    ) -> Result<Vec<u8>, ProtoError> {
        let spec = self.request_spec(name)?;
        if spec.header.report_id.as_deref() != Some("0x74") || spec.returns.is_none() {
            return Err(ProtoError::NotGetRequest(name.into()));
        }
        if spec
            .params
            .as_ref()
            .is_some_and(|params| !params.fields.is_empty())
        {
            return Err(ProtoError::UnsupportedGetParameters(name.into()));
        }
        let ext2 = spec.header.ext2;
        let ext3 = ext3_override.unwrap_or(spec.header.ext3);
        validate_default_get_address(name, ext3)?;
        Ok(encode_get(16, ext2, ext3))
    }

    /// Serialize explicit APP-mode GET parameters for offline inspection.
    /// The raw body has no SET payload marker; the second header word is the
    /// complete logical length. Full ext3 words preserve stock single-mode flags.
    /// Wire encoding does not qualify pool IDs, reply identity, service effects,
    /// or live/hydration eligibility. Live callers retain `encode_get_named`.
    pub fn encode_parameterized_get_named(
        &self,
        name: &str,
        values: &BTreeMap<String, Value>,
        ext3_override: Option<u32>,
    ) -> Result<Vec<u8>, ProtoError> {
        let spec = self.request_spec(name)?;
        if spec.header.report_id.as_deref() != Some("0x74") || spec.returns.is_none() {
            return Err(ProtoError::NotGetRequest(name.into()));
        }
        let invalid = |reason: &str| ProtoError::InvalidGetParameters {
            name: name.into(),
            reason: reason.into(),
        };
        let params = spec
            .params
            .as_ref()
            .filter(|p| !p.fields.is_empty())
            .ok_or_else(|| invalid("request does not declare GET parameters"))?;
        let fields = params
            .fields
            .iter()
            .map(|f| f.as_simple())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid("unsupported parameter schema"))?;
        if values.len() != fields.len() || fields.iter().any(|f| !values.contains_key(&f.name)) {
            return Err(invalid("supply exactly the declared parameter names"));
        }
        // These five stock layouts contain scalar fields and one flat fixed
        // array. Do not silently truncate extra message bytes like the stock
        // keyword composer or the general bitpacker can do.
        for field in fields {
            if let ac_schema::FieldType::Array { count, .. } = &field.ty {
                if !matches!(&values[&field.name], Value::Array(a) if a.len() == *count as usize) {
                    return Err(invalid(&format!(
                        "{} requires exactly {count} elements",
                        field.name
                    )));
                }
            }
        }
        let body = encode_fields(&params.fields, values)?;
        let length = u32::try_from(16 + body.len())
            .map_err(|_| invalid("logical request length exceeds uint32"))?;
        let mut packet = Vec::with_capacity(length as usize);
        for word in [
            0x74,
            length,
            u32::from(spec.header.ext2),
            ext3_override.unwrap_or(u32::from(spec.header.ext3)),
        ] {
            packet.extend_from_slice(&word.to_le_bytes());
        }
        packet.extend_from_slice(&body);
        Ok(packet)
    }

    pub fn decode_get_response_named(
        &self,
        name: &str,
        packet: &[u8],
    ) -> Result<Value, ProtoError> {
        self.decode_get_response_at(name, None, packet)
    }

    /// Decode against the address actually sent, rather than the schema's
    /// default bank/strip address. Effect config ext3 remains its type ID.
    pub fn decode_get_response_at(
        &self,
        name: &str,
        ext3_override: Option<u8>,
        packet: &[u8],
    ) -> Result<Value, ProtoError> {
        let spec = self.request_spec(name)?;
        let expected_ext3 = ext3_override.unwrap_or(spec.header.ext3);
        validate_default_get_address(name, expected_ext3)?;
        let returns = spec
            .returns
            .as_ref()
            .ok_or_else(|| ProtoError::IncompleteRequest(name.into()))?;
        let pkt = decode_packet(packet)?;
        let body = match pkt {
            Packet::GetResponse {
                raw_header: [command, seq, ext2, ext3],
                body,
                ..
            } => {
                // Stock HWDevice._sanitize_response rejects command bit 31.
                // The live DAW reply also flags ext2; never decode its zero body
                // as enabled=0/split_point=0. Unrelated flagged addresses remain
                // identity mismatches, so they cannot reject another GET.
                if command & 0x8000_0000 != 0
                    && seq == 16
                    && ext2 & 0x7fff_ffff == u32::from(spec.header.ext2)
                    && ext3 == u32::from(expected_ext3)
                {
                    return Err(ProtoError::RejectedGetResponse {
                        name: name.into(),
                        command,
                        ext2,
                        ext3,
                    });
                }
                if command != 0x75
                    || seq != 16
                    || ext2 != u32::from(spec.header.ext2)
                    || ext3 != u32::from(expected_ext3)
                {
                    return Err(ProtoError::ResponseIdentityMismatch {
                        name: name.into(),
                        expected_ext2: spec.header.ext2,
                        expected_ext3,
                        actual_cmd: command,
                        actual_seq: seq,
                        actual_ext2: ext2,
                        actual_ext3: ext3,
                    });
                }
                body
            }
            Packet::Raw(b) if b.first() == Some(&0x75) => {
                return Err(ProtoError::UnstructuredGetResponse(name.into()));
            }
            other => {
                return Err(ProtoError::Frame(
                    crate::framing::FrameError::UnexpectedCmd(match other {
                        Packet::Raw(bytes) => bytes.first().copied().unwrap_or(0),
                        _ => packet.first().copied().unwrap_or(0),
                    }),
                ));
            }
        };
        if let Some(count) = returns.count {
            Ok(decode_fields_counted(&returns.fields, count, &body)?)
        } else {
            Ok(Value::Object(decode_fields(&returns.fields, &body)?))
        }
    }

    pub fn decode_status_0x73(&self, packet: &[u8]) -> Result<BTreeMap<String, Value>, ProtoError> {
        let pkt = decode_packet(packet)?;
        let body = match pkt {
            Packet::Status { body } => body,
            Packet::Raw(b) if !b.is_empty() && b[0] == 0x73 => b[1..].to_vec(),
            Packet::Raw(b) => b,
            _ => {
                return Err(ProtoError::Frame(
                    crate::framing::FrameError::UnexpectedCmd(packet.first().copied().unwrap_or(0)),
                ))
            }
        };
        let fields = self
            .format
            .cyclic_fields(0x73)
            .ok_or_else(|| ProtoError::UnknownRequest("cyclic:0x73".into()))?;
        Ok(decode_fields(fields, &body)?)
    }
}

/// Convenience constructors for common Value maps.
pub mod vals {
    use super::*;
    pub fn u(v: u64) -> Value {
        Value::UInt(v)
    }
    pub fn i(v: i64) -> Value {
        Value::Int(v)
    }
    pub fn map(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::Protocol;
    use ac_schema::bitpack::Value;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn discrete4_schema() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../devices/discrete4/report_format.json")
    }

    #[test]
    fn app_get_requests_keep_the_decompiled_sixteen_byte_length() {
        let mut protocol = Protocol::load(discrete4_schema()).unwrap();
        let first = protocol.encode_get_named("get_mixer", None).unwrap();
        let second = protocol.encode_get_named("get_mixer", None).unwrap();

        assert_eq!(&first[4..8], &16u32.to_le_bytes());
        assert_eq!(&second[4..8], &16u32.to_le_bytes());
    }

    #[test]
    fn named_get_rejects_response_identity_mismatch() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();
        let mut response = hex::decode(
            "7500000010000000070000002e00000001320101000000003201000132000101020000290100",
        )
        .unwrap();
        response[12] = 47;
        response.resize(320, 0);
        let error = protocol
            .decode_get_response_named("get_reel_to_reel_conf", &response)
            .unwrap_err();
        assert!(error.to_string().contains("response identity mismatch"));
    }

    #[test]
    fn app_set_volume_derives_nparams_from_the_encoded_payload_size() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();
        let values = BTreeMap::from([
            ("id".to_string(), Value::UInt(1)),
            ("volume".to_string(), Value::UInt(0x5f)),
        ]);

        let packet = protocol.encode_set_named("set_volume", &values).unwrap();
        assert_eq!(packet[16], 0x47);
    }

    #[test]
    fn reel_meter_select_candidates_match_the_frozen_logical_layout() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();
        let values = |meter_select| {
            BTreeMap::from([
                ("type_id".to_string(), Value::UInt(46)),
                ("inst_id".to_string(), Value::UInt(0)),
                ("input".to_string(), Value::UInt(50)),
                ("speed".to_string(), Value::UInt(0)),
                ("eq".to_string(), Value::UInt(0)),
                ("bias".to_string(), Value::UInt(0)),
                ("tape_type".to_string(), Value::UInt(0)),
                ("modulation".to_string(), Value::UInt(0)),
                ("hiss".to_string(), Value::UInt(0)),
                ("output".to_string(), Value::UInt(50)),
                ("meter_select".to_string(), Value::UInt(meter_select)),
                ("linked".to_string(), Value::UInt(0)),
            ])
        };

        let baseline = protocol
            .encode_set_named("set_reel_to_reel_conf", &values(0))
            .unwrap();
        let toggled = protocol
            .encode_set_named("set_reel_to_reel_conf", &values(1))
            .unwrap();

        assert_eq!(
            hex::encode(&baseline),
            "700000001e0000000000000000000000d50c2e0032000000000000320000"
        );
        assert_eq!(
            hex::encode(&toggled),
            "700000001e0000000000000000000000d50c2e0032000000000000320100"
        );
        let padded = crate::pad_output_report(&toggled, 320).unwrap();
        assert_eq!(padded.len(), 320);
        assert_eq!(&padded[..toggled.len()], toggled);
        assert!(padded[toggled.len()..].iter().all(|byte| *byte == 0));
    }

    // === Golden vector regression tests ===
    // Source: devices/discrete4/captures/afx-reel-qualification-20260817_225807/
    // Fixture: golden/reel-to-reel.json (SHA256 d76da40d828c1771259b5a1a38f86a01779e8254e27e0fb2bf6d64bec58b1ca5)
    // Stock capture: panel 1.9.22, ManagerServer 1.8.20, DYLD interposer 2026-08-18.
    // These lock our encoder/decoder to byte-exact stock behavior.

    #[test]
    fn golden_reel_to_reel_set_meter_select_0_matches_stock_capture() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();
        let values = BTreeMap::from([
            ("type_id".to_string(), Value::UInt(46)),
            ("inst_id".to_string(), Value::UInt(0)),
            ("input".to_string(), Value::UInt(50)),
            ("speed".to_string(), Value::UInt(1)),
            ("eq".to_string(), Value::UInt(1)),
            ("bias".to_string(), Value::UInt(0)),
            ("tape_type".to_string(), Value::UInt(0)),
            ("modulation".to_string(), Value::UInt(0)),
            ("hiss".to_string(), Value::UInt(0)),
            ("output".to_string(), Value::UInt(50)),
            ("meter_select".to_string(), Value::UInt(0)),
            ("linked".to_string(), Value::UInt(0)),
        ]);
        let encoded = protocol
            .encode_set_named("set_reel_to_reel_conf", &values)
            .unwrap();
        // Golden vector: raw stock SET_REEL_TO_REEL_CONF, capture unix 1787079986.248369
        assert_eq!(
            hex::encode(&encoded),
            "700000001e0000000000000000000000d50c2e0032010100000000320000",
            "SET encoding must match stock byte-for-byte"
        );
        let padded = crate::pad_output_report(&encoded, 320).unwrap();
        assert_eq!(padded.len(), 320);
        assert!(padded[encoded.len()..].iter().all(|b| *b == 0));
    }

    #[test]
    fn golden_reel_to_reel_set_meter_select_1_matches_stock_capture() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();
        let values = BTreeMap::from([
            ("type_id".to_string(), Value::UInt(46)),
            ("inst_id".to_string(), Value::UInt(0)),
            ("input".to_string(), Value::UInt(50)),
            ("speed".to_string(), Value::UInt(1)),
            ("eq".to_string(), Value::UInt(1)),
            ("bias".to_string(), Value::UInt(0)),
            ("tape_type".to_string(), Value::UInt(0)),
            ("modulation".to_string(), Value::UInt(0)),
            ("hiss".to_string(), Value::UInt(0)),
            ("output".to_string(), Value::UInt(50)),
            ("meter_select".to_string(), Value::UInt(1)),
            ("linked".to_string(), Value::UInt(0)),
        ]);
        let encoded = protocol
            .encode_set_named("set_reel_to_reel_conf", &values)
            .unwrap();
        // Golden vector: raw stock SET_REEL_TO_REEL_CONF, capture unix 1787079987.287148
        assert_eq!(
            hex::encode(&encoded),
            "700000001e0000000000000000000000d50c2e0032010100000000320100",
            "SET encoding must match stock byte-for-byte"
        );
        let padded = crate::pad_output_report(&encoded, 320).unwrap();
        assert_eq!(padded.len(), 320);
        assert!(padded[encoded.len()..].iter().all(|b| *b == 0));
    }

    #[test]
    fn golden_reel_to_reel_get_request_matches_stock_capture() {
        let mut protocol = Protocol::load(discrete4_schema()).unwrap();
        let encoded = protocol
            .encode_get_named("get_reel_to_reel_conf", None)
            .unwrap();
        // Golden vector: raw stock GET_REEL_TO_REEL_CONF, capture unix 1787035235.331370
        assert_eq!(
            hex::encode(&encoded),
            "7400000010000000070000002e000000",
            "GET encoding must match stock byte-for-byte"
        );
        let padded = crate::pad_output_report(&encoded, 320).unwrap();
        assert_eq!(padded.len(), 320);
    }

    #[test]
    fn golden_reel_to_reel_get_response_decodes_full_body() {
        // Golden vector: raw stock GET_REEL_TO_REEL_CONF response,
        // capture unix 1787035235.346864, full 320-byte HID input report.
        let resp_hex =
            "7500000010000000070000002e00000001320101000000003201000132000101020000290100";
        let mut data = hex::decode(resp_hex).unwrap();
        data.extend(vec![0u8; 320 - data.len()]);

        let pkt = crate::decode_packet(&data).unwrap();
        match pkt {
            crate::Packet::GetResponse {
                seq,
                ext2,
                ext3,
                body,
                ..
            } => {
                assert_eq!(seq, 16, "declared_len=16 is the constant header marker");
                assert_eq!(ext2, 7, "ext2 must be 7 (reel_to_reel GET group)");
                assert_eq!(ext3, 46, "ext3 must be 46 (reel_to_reel type_id)");
                assert!(
                    body.len() >= 22,
                    "body must contain >=2 instances x 11 bytes, got {}",
                    body.len()
                );
                // Instance 0: enabled=1, input=50, speed=1, eq=1, meter_select=1
                assert_eq!(body[0], 1, "inst 0 enabled");
                assert_eq!(body[1], 50, "inst 0 input");
                assert_eq!(body[2], 1, "inst 0 speed");
                assert_eq!(body[3], 1, "inst 0 eq");
                assert_eq!(body[9], 1, "inst 0 meter_select");
                // Instance 1: enabled=1, input=50, speed=0, eq=1, bias=1, tape_type=2, output=41
                assert_eq!(body[11], 1, "inst 1 enabled");
                assert_eq!(body[12], 50, "inst 1 input");
                assert_eq!(body[13], 0, "inst 1 speed");
                assert_eq!(body[14], 1, "inst 1 eq");
                assert_eq!(body[15], 1, "inst 1 bias");
                assert_eq!(body[16], 2, "inst 1 tape_type");
                assert_eq!(body[19], 41, "inst 1 output");
            }
            other => panic!("expected GetResponse, got {other:?}"),
        }
    }

    // === Reel To Reel RMW codec (qualification transport) ===
    // Contract: decode live GET state, change ONLY meter_select, re-encode
    // the logical 30-byte SET packet. Padding to the 320-byte HID report
    // happens in ac-device immediately before transport. No captured
    // full-config fixture is used by the production path — the golden vector
    // below is the stock encoding of exactly this synthetic state.

    fn synthetic_live_state(ms: u8) -> crate::ReelToReelGetState {
        // Matches the user's device state as of the 2026-08-18 capture:
        // speed=1, eq=1, meter_select=<ms>, everything else default.
        crate::ReelToReelGetState {
            enabled: 1,
            input: 50,
            speed: 1,
            eq: 1,
            output: 50,
            meter_select: ms,
            ..Default::default()
        }
    }

    fn golden_get_response_report() -> Vec<u8> {
        let resp_hex =
            "7500000010000000070000002e00000001320101000000003201000132000101020000290100";
        let mut data = hex::decode(resp_hex).unwrap();
        data.extend(vec![0u8; 320 - data.len()]);
        data
    }

    #[test]
    fn reel_to_reel_decodes_live_get_into_structured_state() {
        let state = crate::ReelToReel::decode_response(&golden_get_response_report()).unwrap();
        assert_eq!(state.enabled, 1);
        assert_eq!(state.input, 50);
        assert_eq!(state.speed, 1);
        assert_eq!(state.eq, 1);
        assert_eq!(state.bias, 0);
        assert_eq!(state.tape_type, 0);
        assert_eq!(state.modulation, 0);
        assert_eq!(state.hiss, 0);
        assert_eq!(state.output, 50);
        assert_eq!(state.meter_select, 1, "golden capture has meter_select=1");
        assert_eq!(state.linked, 0);
    }

    #[test]
    fn reel_to_reel_rejects_identity_mismatches_and_bad_bodies() {
        let data = golden_get_response_report();

        let mut bad = data.clone();
        bad[0] = 0x76; // wrong command
        assert!(crate::ReelToReel::decode_response(&bad).is_err());

        let mut bad = data.clone();
        bad[8] = 8; // wrong ext2 (low byte of LE u32)
        assert!(crate::ReelToReel::decode_response(&bad).is_err());

        let mut bad = data.clone();
        bad[12] = 47; // wrong ext3 (AFX type 47)
        assert!(crate::ReelToReel::decode_response(&bad).is_err());

        let mut bad = data.clone();
        bad[17] = 200; // input out of range (0..=100)
        assert!(crate::ReelToReel::decode_response(&bad).is_err());

        // Truncated body: only 4 of the required 11 body bytes.
        assert!(crate::ReelToReel::decode_response(&data[..20]).is_err());
    }

    #[test]
    fn reel_to_reel_rmw_only_meter_select_changes_byte_for_byte() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();

        // Baseline meter_select=0, RMW targets 1. The logical packet must
        // equal the immutable stock golden vector for exactly this state
        // (speed=1, eq=1, meter_select=1).
        let (encoded, changed) =
            crate::ReelToReel::rmw(&protocol, &synthetic_live_state(0), 1).unwrap();
        assert_eq!(
            hex::encode(&encoded),
            "700000001e0000000000000000000000d50c2e0032010100000000320100",
            "RMW SET must match the immutable stock golden vector exactly"
        );
        assert_eq!(changed, vec!["meter_select".to_string()]);

        // Same state, opposite target: exactly one byte may differ —
        // meter_select, at logical byte 28 (16 header + 2 + body offset 10).
        let (base_enc, _) = crate::ReelToReel::rmw(&protocol, &synthetic_live_state(1), 0).unwrap();
        assert_eq!(encoded.len(), base_enc.len());
        let diffs = encoded
            .iter()
            .zip(base_enc.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(diffs, 1, "exactly one byte may differ (meter_select)");
        let diff_idx = encoded
            .iter()
            .zip(base_enc.iter())
            .position(|(a, b)| a != b)
            .unwrap();
        assert_eq!(diff_idx, 28);
    }

    #[test]
    fn reel_to_reel_rmw_refuses_unchanged_or_invalid_targets() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();
        assert!(matches!(
            crate::ReelToReel::rmw(&protocol, &synthetic_live_state(1), 1),
            Err(crate::ReelRttError::NoChange(1))
        ));
        assert!(matches!(
            crate::ReelToReel::rmw(&protocol, &synthetic_live_state(0), 2),
            Err(crate::ReelRttError::OutOfRange {
                field: "meter_select",
                value: 2
            })
        ));
    }

    #[test]
    fn reel_to_reel_rmw_round_trips_through_set_body_decode() {
        let protocol = Protocol::load(discrete4_schema()).unwrap();
        let source = synthetic_live_state(0);
        let (encoded, _) = crate::ReelToReel::rmw(&protocol, &source, 1).unwrap();
        assert_eq!(
            encoded.len(),
            30,
            "RMW returns the logical 30-byte SET packet"
        );
        // Body starts at byte 18 (16 header + payload_id + nbytes).
        let body = &encoded[18..18 + 12];
        let decoded = crate::ReelToReel::decode_set_body(body).unwrap();
        let expected = crate::ReelToReelSetState {
            meter_select: 1,
            ..source.to_set_state()
        };
        assert_eq!(decoded, expected);
    }
}
