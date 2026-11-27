//! Offline inspection of four schema-sized blocks observed in empty-rack
//! cabinet replies. Block positions have no qualified instance-ID mapping.
use ac_device::afx_config::indexed::IndexedConfig;
use serde::Serialize;
use serde_json::{json, Map, Value};

pub const FRAME_BYTES: usize = 320;
pub const RECORD_BYTES: usize = 40;
pub const PREFIX_BLOCKS: usize = 4;
pub const OPAQUE_TAIL_OFFSET: usize = 16 + RECORD_BYTES * PREFIX_BLOCKS;

#[derive(Clone, Copy)]
enum Kind {
    U8,
    I8,
    F32,
}

const FIELDS: &[(&str, Kind)] = &[
    ("enabled", Kind::U8),
    ("model", Kind::U8),
    ("mic_a_model", Kind::U8),
    ("mic_a_x", Kind::F32),
    ("mic_a_y", Kind::F32),
    ("mic_a_dist", Kind::F32),
    ("mic_a_spkr", Kind::U8),
    ("mic_a_phase_inv", Kind::U8),
    ("mic_b_model", Kind::U8),
    ("mic_b_x", Kind::F32),
    ("mic_b_y", Kind::F32),
    ("mic_b_dist", Kind::F32),
    ("mic_b_spkr", Kind::U8),
    ("mic_b_phase_inv", Kind::U8),
    ("mic_a_level", Kind::I8),
    ("mic_b_level", Kind::I8),
    ("rear_mic_level", Kind::I8),
    ("mic_45_deg_level", Kind::I8),
    ("respire", Kind::U8),
    ("hpf", Kind::U8),
    ("lpf", Kind::U8),
    ("level", Kind::I8),
];

#[derive(Debug, Serialize)]
pub struct CabinetBlock {
    pub block_index: usize,
    pub frame_byte_offset: usize,
    pub raw_record_hex: String,
    pub fields: Map<String, Value>,
    pub float_bits: Map<String, Value>,
}

#[derive(Debug, Serialize)]
pub struct CabinetBankPrefix {
    pub header_words: [u32; 4],
    pub raw_frame_hex: String,
    pub prefix_blocks: Vec<CabinetBlock>,
    pub opaque_tail_hex: String,
    pub opaque_tail_has_nonzero_bytes: bool,
}

impl CabinetBankPrefix {
    /// Exact saved frame only. No GET construction, identity selection, frame
    /// normalization, float rounding or assumptions about enabled/bypass.
    pub fn decode(schema: &Value, frame: &[u8]) -> Result<Self, String> {
        IndexedConfig::new(4, 0)?.validate_schema(schema)?;
        if frame.len() != FRAME_BYTES {
            return Err("offline cabinet-bank profile requires an exact 320-byte frame".into());
        }
        let mut header_words = [0; 4];
        for (word, bytes) in header_words.iter_mut().zip(frame[..16].chunks_exact(4)) {
            *word = u32::from_le_bytes(bytes.try_into().expect("four-byte header word"));
        }
        if header_words == [0x8000_0075, 17, 7, 0x8000_0004] {
            return Err("device rejected cabinet GET in supplied offline frame".into());
        }
        if header_words != [0x75, 17, 7, 0x8000_0004] {
            return Err(
                "offline cabinet-bank reply requires cmd75/seq17/ext2=7/full flagged type4".into(),
            );
        }
        let mut prefix_blocks = Vec::with_capacity(PREFIX_BLOCKS);
        for block_index in 0..PREFIX_BLOCKS {
            let frame_byte_offset = 16 + block_index * RECORD_BYTES;
            let raw = &frame[frame_byte_offset..frame_byte_offset + RECORD_BYTES];
            let mut fields = Map::new();
            let mut float_bits = Map::new();
            let mut offset = 0;
            for &(name, kind) in FIELDS {
                let value = match kind {
                    Kind::U8 => {
                        let value = json!(raw[offset]);
                        offset += 1;
                        value
                    }
                    Kind::I8 => {
                        let value = json!(raw[offset] as i8);
                        offset += 1;
                        value
                    }
                    Kind::F32 => {
                        let bits = u32::from_le_bytes(raw[offset..offset + 4].try_into().unwrap());
                        let value = f32::from_bits(bits);
                        if !value.is_finite() {
                            return Err(format!("non-finite cabinet float {name} in block {block_index} at frame offset {}", frame_byte_offset + offset));
                        }
                        float_bits.insert(name.into(), json!(bits));
                        offset += 4;
                        json!(f64::from(value))
                    }
                };
                fields.insert(name.into(), value);
            }
            if offset != RECORD_BYTES {
                return Err("offline cabinet record width drift".into());
            }
            prefix_blocks.push(CabinetBlock {
                block_index,
                frame_byte_offset,
                raw_record_hex: hex::encode(raw),
                fields,
                float_bits,
            });
        }
        Ok(Self {
            header_words,
            raw_frame_hex: hex::encode(frame),
            prefix_blocks,
            opaque_tail_hex: hex::encode(&frame[OPAQUE_TAIL_OFFSET..]),
            opaque_tail_has_nonzero_bytes: frame[OPAQUE_TAIL_OFFSET..].iter().any(|b| *b != 0),
        })
    }

    pub fn offline_json(&self) -> Value {
        json!({
            "profile":"discrete4_empty_rack_cabinet_prefix_v1", "type_id":4,
            "decoded":self, "stock_schema_records":1, "candidate_selection":null,
            "evidence_kind":"caller_supplied_offline_frame",
            "reference_capture":{
                "survey":"devices/discrete4/captures/indexed-afx-get-verification-20261022T221204Z/hardware/survey.json",
                "serial":"0000000000000", "request_ids_context_only":[0,15],
                "rack_loaded_effects":0, "replies_identical":true,
                "correlated_instance_ids":[]
            },
            "instance_echo_present":false, "instance_correlation_verified":false,
            "configuration_authoritative":false, "general_bank_layout_verified":false,
            "total_bank_size_known":false, "enabled_semantics_qualified":false,
            "hardware_qualified":false, "hardware_io":false, "hardware_writes_enabled":false,
            "new_gets_added_to_hydration":false, "automatic_hydration_changed":false,
            "daw_mode_gets_enabled":false, "vendor_code_executed":false, "computer_use":false
        })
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

    fn fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx_cabinet_bank_1.9.22.json"
        ))
        .unwrap()
    }

    fn frame() -> Vec<u8> {
        hex::decode(
            fixture()["recorded_examples"][0]["response_hex"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn both_archived_replies_reproduce_four_blocks_and_every_float_bit() {
        for example in fixture()["recorded_examples"].as_array().unwrap() {
            let raw = hex::decode(example["response_hex"].as_str().unwrap()).unwrap();
            let bank = CabinetBankPrefix::decode(&schema(), &raw).unwrap();
            assert_eq!(
                serde_json::to_value(&bank.prefix_blocks).unwrap(),
                example["expected_prefix_blocks"]
            );
            assert_eq!(bank.opaque_tail_hex, example["expected_opaque_tail_hex"]);
            assert_eq!(hex::decode(bank.raw_frame_hex).unwrap(), raw);
            assert_eq!(bank.prefix_blocks.len(), 4);
            assert!(bank
                .prefix_blocks
                .iter()
                .all(|block| block.fields.len() == 22 && block.float_bits.len() == 6));
            assert_eq!(bank.prefix_blocks[0].fields, bank.prefix_blocks[3].fields);
        }
    }

    #[test]
    fn no_block_position_or_enabled_flag_grants_instance_authority() {
        let bank = CabinetBankPrefix::decode(&schema(), &frame()).unwrap();
        let output = bank.offline_json();
        assert!(output["candidate_selection"].is_null());
        assert_eq!(
            output["reference_capture"]["correlated_instance_ids"],
            json!([])
        );
        for key in [
            "instance_echo_present",
            "instance_correlation_verified",
            "configuration_authoritative",
            "general_bank_layout_verified",
            "total_bank_size_known",
            "enabled_semantics_qualified",
            "hardware_qualified",
            "hardware_io",
            "hardware_writes_enabled",
            "new_gets_added_to_hydration",
            "automatic_hydration_changed",
            "daw_mode_gets_enabled",
        ] {
            assert_eq!(output[key], false, "{key}");
        }
    }

    #[test]
    fn all_blocks_preserve_signed_levels_finite_float_bits_and_opaque_tail() {
        let mut raw = frame();
        let values = [
            0x8000_0000_u32,
            1,
            0x007f_ffff,
            0x0080_0000,
            0x7f7f_ffff,
            0xbf00_0000,
        ];
        for block in 0..4 {
            let start = 16 + block * 40;
            raw[start] = 255; // Raw enabled byte, never a bool or a loaded-ID test.
            raw[start + 1] = block as u8;
            for (offset, bits) in [3, 7, 11, 18, 22, 26].into_iter().zip(values) {
                raw[start + offset..start + offset + 4].copy_from_slice(&bits.to_le_bytes());
            }
            for (offset, byte) in [32, 33, 34, 35, 39]
                .into_iter()
                .zip([0_u8, 127, 128, 255, 196])
            {
                raw[start + offset] = byte;
            }
        }
        raw[176..].fill(0xff); // Opaque bytes can contain non-finite-looking bit patterns.
        let bank = CabinetBankPrefix::decode(&schema(), &raw).unwrap();
        for (block, record) in bank.prefix_blocks.iter().enumerate() {
            assert_eq!(record.fields["enabled"], 255);
            assert_eq!(record.fields["model"], block);
            for (name, value) in [
                "mic_a_level",
                "mic_b_level",
                "rear_mic_level",
                "mic_45_deg_level",
                "level",
            ]
            .into_iter()
            .zip([0, 127, -128, -1, -60])
            {
                assert_eq!(record.fields[name], value);
            }
            for (name, bits) in [
                "mic_a_x",
                "mic_a_y",
                "mic_a_dist",
                "mic_b_x",
                "mic_b_y",
                "mic_b_dist",
            ]
            .into_iter()
            .zip(values)
            {
                assert_eq!(record.float_bits[name], bits);
                assert_eq!(
                    (record.fields[name].as_f64().unwrap() as f32).to_bits(),
                    bits
                );
            }
        }
        assert!(bank.opaque_tail_has_nonzero_bytes);
        assert_eq!(bank.opaque_tail_hex, hex::encode(&raw[176..]));
        assert_eq!(bank.prefix_blocks.len(), 4);
        assert_eq!(hex::decode(bank.raw_frame_hex).unwrap(), raw);
    }

    #[test]
    fn nonfinite_values_in_any_float_of_any_block_fail_closed() {
        for block in 0..4 {
            for offset in [3, 7, 11, 18, 22, 26] {
                for bits in [0x7f80_0000_u32, 0xff80_0000, 0x7fc0_0001, 0x7f80_0001] {
                    let mut raw = frame();
                    let start = 16 + block * 40 + offset;
                    raw[start..start + 4].copy_from_slice(&bits.to_le_bytes());
                    let error = CabinetBankPrefix::decode(&schema(), &raw).unwrap_err();
                    assert!(error.contains(&format!("block {block}")));
                    assert!(error.contains(&format!("offset {start}")));
                }
            }
        }
    }

    #[test]
    fn lengths_all_header_words_and_schema_drift_are_rejected() {
        let raw = frame();
        for length in [0, 15, 16, 55, 56, 175, 176, 319] {
            assert!(CabinetBankPrefix::decode(&schema(), &raw[..length]).is_err());
        }
        let mut longer = raw.clone();
        longer.push(0);
        assert!(CabinetBankPrefix::decode(&schema(), &longer).is_err());
        for (index, value) in [
            (0, 0x74_u32),
            (0, 0x8000_0075),
            (1, 16),
            (1, 56),
            (2, 19),
            (3, 4),
            (3, 0x8000_0003),
            (3, 0x8000_003f),
        ] {
            let mut wrong = raw.clone();
            wrong[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
            assert!(CabinetBankPrefix::decode(&schema(), &wrong).is_err());
        }
        let mut prefixed = vec![0];
        prefixed.extend_from_slice(&raw);
        assert!(CabinetBankPrefix::decode(&schema(), &prefixed).is_err());
        for (pointer, replacement) in [
            ("/returns/count", json!(4)),
            ("/returns/fields/3/1", json!("uint32")),
            ("/returns/fields/21/1", json!("ubyte")),
            ("/params/fields/0/0", json!("instance")),
        ] {
            let mut changed = schema();
            *changed["requests"]["get_guitar_cab_configs"]
                .pointer_mut(pointer)
                .unwrap() = replacement;
            assert!(CabinetBankPrefix::decode(&changed, &raw).is_err());
        }
        let mut changed = schema();
        changed["requests"]["get_guitar_cab_configs"]["returns"]["fields"]
            .as_array_mut()
            .unwrap()
            .swap(3, 4);
        assert!(CabinetBankPrefix::decode(&changed, &raw).is_err());
    }
}
