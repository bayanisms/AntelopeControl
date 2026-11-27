//! Offline interpretation of the four-block prefix in captured Discrete4 amp
//! replies. Only positions 0/1 have independent loaded-instance evidence.
//! This is not a complete bank contract or a production hydration decoder.
use ac_device::afx_config::indexed::IndexedConfig;
use serde::Serialize;
use serde_json::{json, Value};

pub const FRAME_BYTES: usize = 320;
pub const RECORD_BYTES: usize = 17;
pub const PREFIX_RECORDS: usize = 4;
pub const OPAQUE_TAIL_OFFSET: usize = 16 + RECORD_BYTES * PREFIX_RECORDS;

#[derive(Debug, Serialize)]
pub struct AmpFields {
    pub enabled: u8,
    pub model: u8,
    pub gain: u8,
    pub bass: u8,
    pub mid: u8,
    pub midfreq: u8,
    pub treble: u8,
    pub density: u8,
    pub presence: u8,
    pub volume: u8,
    pub boost: u8,
    pub mode1: u8,
    pub mode2: u8,
    pub mode3: u8,
    pub mode4: u8,
    pub mode5: u8,
    pub level: i8,
}

#[derive(Debug, Serialize)]
pub struct AmpBlock {
    pub block_index: usize,
    pub frame_byte_offset: usize,
    pub raw_record_hex: String,
    pub fields: AmpFields,
}

#[derive(Debug, Serialize)]
pub struct AmpBankPrefix {
    pub header_words: [u32; 4],
    pub raw_frame_hex: String,
    pub prefix_records: [AmpBlock; PREFIX_RECORDS],
    pub opaque_tail_hex: String,
    pub opaque_tail_has_nonzero_bytes: bool,
}

impl AmpBankPrefix {
    /// Require the entire observed frame. There is no instance echo, length
    /// normalization, padding repair, response rewriting or GET construction.
    pub fn decode(schema: &Value, frame: &[u8]) -> Result<Self, String> {
        IndexedConfig::new(3, 0)?.validate_schema(schema)?;
        if frame.len() != FRAME_BYTES {
            return Err("offline amp-bank profile requires an exact 320-byte frame".into());
        }
        let mut header_words = [0; 4];
        for (word, bytes) in header_words.iter_mut().zip(frame[..16].chunks_exact(4)) {
            *word = u32::from_le_bytes(bytes.try_into().expect("four-byte header word"));
        }
        if header_words == [0x8000_0075, 17, 7, 0x8000_0003] {
            return Err("device rejected amp GET in supplied offline frame".into());
        }
        if header_words != [0x75, 17, 7, 0x8000_0003] {
            return Err(
                "offline amp-bank reply requires cmd75/seq17/ext2=7/full flagged type3".into(),
            );
        }
        let prefix_records = std::array::from_fn(|block_index| {
            let frame_byte_offset = 16 + block_index * RECORD_BYTES;
            let raw = &frame[frame_byte_offset..frame_byte_offset + RECORD_BYTES];
            AmpBlock {
                block_index,
                frame_byte_offset,
                raw_record_hex: hex::encode(raw),
                fields: AmpFields {
                    enabled: raw[0],
                    model: raw[1],
                    gain: raw[2],
                    bass: raw[3],
                    mid: raw[4],
                    midfreq: raw[5],
                    treble: raw[6],
                    density: raw[7],
                    presence: raw[8],
                    volume: raw[9],
                    boost: raw[10],
                    mode1: raw[11],
                    mode2: raw[12],
                    mode3: raw[13],
                    mode4: raw[14],
                    mode5: raw[15],
                    level: raw[16] as i8,
                },
            }
        });
        Ok(Self {
            header_words,
            raw_frame_hex: hex::encode(frame),
            prefix_records,
            opaque_tail_hex: hex::encode(&frame[OPAQUE_TAIL_OFFSET..]),
            opaque_tail_has_nonzero_bytes: frame[OPAQUE_TAIL_OFFSET..].iter().any(|b| *b != 0),
        })
    }

    /// Explicit reference-capture assumption, not identity extracted from this
    /// frame. Other IDs are refused even though four blocks can be inspected.
    pub fn captured_pair_candidate(&self, instance: u8) -> Result<&AmpBlock, String> {
        if instance > 1 {
            return Err("only captured amp IDs 0/1 have an offline position correlation".into());
        }
        Ok(&self.prefix_records[usize::from(instance)])
    }

    pub fn offline_json(&self, captured_instance: Option<u8>) -> Result<Value, String> {
        let selected = captured_instance
            .map(|instance| {
                self.captured_pair_candidate(instance).map(|record| {
                    json!({"assumed_instance_id":instance,
                        "selection_basis":"explicit_reference_capture_position_assumption",
                        "record":record})
                })
            })
            .transpose()?;
        Ok(json!({
            "profile":"discrete4_captured_amp_bank_prefix_v1",
            "type_id":3,"decoded":self,"candidate_selection":selected,
            "reference_capture":{
                "serial":"0000000000000",
                "survey":"devices/discrete4/captures/loaded-guitar-pair-verification-20261023T005215Z/hardware/survey.json",
                "request_id_order":[0,1,1,0],
                "position_correlations":[{"block_index":0,"logged_instance_id":0},{"block_index":1,"logged_instance_id":1}],
                "shared_fields_matched_per_instance":16,
                "enabled_independently_established":false
            },
            "evidence_kind":"caller_supplied_offline_frame",
            "instance_echo_present":false,"instance_correlation_verified":false,
            "configuration_authoritative":false,"general_bank_layout_verified":false,
            "total_bank_size_known":false,"hardware_qualified":false,
            "hardware_io":false,"hardware_writes_enabled":false,
            "new_gets_added_to_hydration":false,"automatic_hydration_changed":false,
            "daw_mode_gets_enabled":false
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/report_format.json"
        ))
        .unwrap()
    }

    fn survey() -> Value {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/captures/loaded-guitar-pair-verification-20261023T005215Z/hardware/survey.json"
        ))
        .unwrap()
    }

    fn raw_frame() -> Vec<u8> {
        hex::decode(survey()["queries"][2]["raw_response_hex"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn all_four_captured_replies_decode_both_independent_baselines() {
        let survey = survey();
        let evidence: Value = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/captures/stock-loaded-guitar-baselines-20261023T004857Z/baseline-summary.json"
        ))
        .unwrap();
        for (query_index, requested_id) in [(2, 0), (3, 1), (4, 1), (5, 0)] {
            let query = &survey["queries"][query_index];
            let request = hex::decode(query["report_hex"].as_str().unwrap()).unwrap();
            assert_eq!(request[16], requested_id);
            let raw = hex::decode(query["raw_response_hex"].as_str().unwrap()).unwrap();
            let before = raw.clone();
            let bank = AmpBankPrefix::decode(&schema(), &raw).unwrap();
            assert_eq!(bank.header_words, [0x75, 17, 7, 0x8000_0003]);
            assert_eq!(hex::decode(&bank.raw_frame_hex).unwrap(), before);
            assert_eq!(raw, before);
            for instance in [0, 1] {
                let record = bank.captured_pair_candidate(instance).unwrap();
                assert_eq!(record.frame_byte_offset, 16 + usize::from(instance) * 17);
                let fields = serde_json::to_value(&record.fields).unwrap();
                let expected =
                    &evidence["comparable_get_fields_from_logged_sets"][instance.to_string()];
                assert_eq!(expected.as_object().unwrap().len(), 16);
                for (name, value) in expected.as_object().unwrap() {
                    assert_eq!(&fields[name], value, "ID {instance} field {name}");
                }
                assert_eq!(fields["enabled"], 1);
            }
            assert_ne!(
                bank.prefix_records[0].raw_record_hex,
                bank.prefix_records[1].raw_record_hex
            );
            assert_eq!(bank.opaque_tail_hex, hex::encode(&raw[84..]));
        }
    }

    #[test]
    fn prefix_positions_do_not_infer_unloaded_ids_or_enable_authority() {
        let bank = AmpBankPrefix::decode(&schema(), &raw_frame()).unwrap();
        assert_eq!(bank.prefix_records.len(), 4);
        assert_eq!(
            bank.prefix_records[2].raw_record_hex,
            bank.prefix_records[3].raw_record_hex
        );
        for instance in 2..=u8::MAX {
            assert!(bank.captured_pair_candidate(instance).is_err());
            assert!(bank.offline_json(Some(instance)).is_err());
        }
        let output = bank.offline_json(None).unwrap();
        assert!(output["candidate_selection"].is_null());
        assert!(!bank.opaque_tail_has_nonzero_bytes);
        for key in [
            "instance_echo_present",
            "instance_correlation_verified",
            "configuration_authoritative",
            "general_bank_layout_verified",
            "total_bank_size_known",
            "hardware_qualified",
            "hardware_io",
            "hardware_writes_enabled",
            "new_gets_added_to_hydration",
            "automatic_hydration_changed",
            "daw_mode_gets_enabled",
        ] {
            assert_eq!(output[key], false, "{key}");
        }
        assert_eq!(
            bank.offline_json(Some(1)).unwrap()["candidate_selection"]["record"]["fields"]["gain"],
            33
        );
    }

    #[test]
    fn unknown_tail_raw_flags_and_signed_levels_are_lossless() {
        let mut raw = raw_frame();
        for (index, level) in [0_u8, 127, 128, 255].into_iter().enumerate() {
            raw[16 + index * 17] = 255; // raw enabled, not a bool or a loaded-ID test
            raw[32 + index * 17] = level;
        }
        raw[84] = 0xa5;
        raw[319] = 0x5a;
        let bank = AmpBankPrefix::decode(&schema(), &raw).unwrap();
        for (index, level) in [0, 127, -128, -1].into_iter().enumerate() {
            assert_eq!(bank.prefix_records[index].fields.enabled, 255);
            assert_eq!(bank.prefix_records[index].fields.level, level);
        }
        assert!(bank.opaque_tail_has_nonzero_bytes);
        assert_eq!(hex::decode(&bank.opaque_tail_hex).unwrap(), raw[84..]);
        assert_eq!(hex::decode(&bank.raw_frame_hex).unwrap(), raw);
        assert_eq!(
            bank.offline_json(Some(0)).unwrap()["configuration_authoritative"],
            false
        );
    }

    #[test]
    fn wrong_identity_rejection_short_frames_and_extra_bytes_are_refused() {
        let schema = schema();
        let raw = raw_frame();
        for offset in 0..16 {
            let mut wrong = raw.clone();
            wrong[offset] ^= 1;
            assert!(
                AmpBankPrefix::decode(&schema, &wrong).is_err(),
                "offset {offset}"
            );
        }
        let mut rejected = raw.clone();
        rejected[3] = 0x80;
        assert!(AmpBankPrefix::decode(&schema, &rejected)
            .unwrap_err()
            .contains("rejected"));
        for size in 0..FRAME_BYTES {
            assert!(
                AmpBankPrefix::decode(&schema, &raw[..size]).is_err(),
                "length {size}"
            );
        }
        let mut too_long = raw.clone();
        too_long.push(0);
        assert!(AmpBankPrefix::decode(&schema, &too_long).is_err());
        too_long = vec![0];
        too_long.extend_from_slice(&raw);
        assert!(AmpBankPrefix::decode(&schema, &too_long).is_err());
    }

    #[test]
    fn original_one_record_schema_is_validated_without_rewriting_it_to_a_bank() {
        let schema = schema();
        let before = schema.clone();
        assert!(AmpBankPrefix::decode(&schema, &raw_frame()).is_ok());
        assert_eq!(schema, before);
        assert_eq!(
            schema["requests"]["get_guitar_amp_configs"]["returns"]["count"],
            1
        );
        for pointer in [
            "/header/ext3",
            "/returns/count",
            "/returns/fields/16/1",
            "/params/fields/0/0",
        ] {
            let mut wrong = schema.clone();
            *wrong["requests"]["get_guitar_amp_configs"]
                .pointer_mut(pointer)
                .unwrap() = json!(99);
            assert!(
                AmpBankPrefix::decode(&wrong, &raw_frame()).is_err(),
                "{pointer}"
            );
        }
    }

    #[test]
    fn captured_amp_zero_one_are_now_qualified_but_daw_gets_and_sets_remain_excluded() {
        let survey = survey();
        for query in &survey["queries"].as_array().unwrap()[2..6] {
            let request = hex::decode(query["report_hex"].as_str().unwrap()).unwrap();
            assert!(ac_device::validate_hydration_get_report(&request).is_ok());
        }
        for command in [0x74_u32, 0x70] {
            let mut request: Vec<u8> = [command, 16, 19, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            request.resize(320, 0);
            assert!(ac_device::validate_hydration_get_report(&request).is_err());
        }
    }
}
