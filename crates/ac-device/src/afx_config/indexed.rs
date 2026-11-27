//! Offline model of stock single-instance AFX GETs. No transport or scheduler
//! uses this module. The seq=17/full-flagged-type header was observed on the
//! pinned unit; selected-instance configuration semantics remain unqualified.
use serde_json::{json, Map, Value};

#[path = "indexed_catalog.rs"]
mod indexed_catalog;
use indexed_catalog::INDEXED_LAYOUTS;

#[derive(Debug, Clone, Copy)]
enum WireType {
    U8,
    I8,
    F32,
}

#[derive(Debug)]
struct Field {
    name: &'static str,
    schema_type: &'static str,
    kind: WireType,
}

#[derive(Debug)]
struct Layout {
    type_id: u8,
    request: &'static str,
    record_bytes: usize,
    stock_single_mode: bool,
    fields: &'static [Field],
}

#[derive(Debug, Clone, Copy)]
pub struct IndexedConfig {
    layout: &'static Layout,
    instance: u8,
}

#[derive(Debug)]
pub struct DecodedIndexedConfig {
    pub fields: Map<String, Value>,
    /// Preserve the original IEEE-754 representation, including signed zero.
    pub float_bits: Map<String, Value>,
}

impl IndexedConfig {
    pub fn new(type_id: u8, instance: u8) -> Result<Self, String> {
        let layout = INDEXED_LAYOUTS
            .iter()
            .find(|layout| layout.type_id == type_id)
            .ok_or_else(|| format!("AFX type {type_id} has no audited indexed layout"))?;
        if instance >= 16 {
            return Err("indexed AFX instance outside 0..16".into());
        }
        Ok(Self { layout, instance })
    }

    pub fn request(&self) -> &'static str {
        self.layout.request
    }

    pub fn ext3(&self) -> u32 {
        0x8000_0000 | u32::from(self.layout.type_id)
    }

    pub fn stock_single_mode(&self) -> bool {
        self.layout.stock_single_mode
    }

    /// Validate the ORIGINAL JSON, not the generic integer schema projection:
    /// that projection does not represent cabinet float types.
    pub fn validate_schema(&self, schema: &Value) -> Result<(), String> {
        let fields: Vec<_> = self
            .layout
            .fields
            .iter()
            .map(|field| json!([field.name, field.schema_type]))
            .collect();
        let expected = json!({
            "header":{"report_id":"0x74","ext2":7,"ext3":self.layout.type_id},
            "params":{"fields":[["id","ubyte"]]},
            "returns":{"count":1,"fields":fields}
        });
        if schema["requests"][self.layout.request] != expected {
            return Err(format!(
                "{}: schema differs from the audited indexed AFX layout",
                self.layout.request
            ));
        }
        Ok(())
    }

    /// Stock APP-mode Request._filter uses 16 + payload.bytesize. The GET has
    /// no payload_id prefix: its entire body is the single raw id byte.
    pub fn encode_get(&self, schema: &Value) -> Result<Vec<u8>, String> {
        self.validate_schema(schema)?;
        let mut output = Vec::with_capacity(17);
        for word in [0x74_u32, 17, 7, self.ext3()] {
            output.extend_from_slice(&word.to_le_bytes());
        }
        output.push(self.instance);
        Ok(output)
    }

    /// Legacy seq=16 hypothesis, retained for the original survey diagnostic.
    /// Current offline consumers must use `decode_observed_reply`. This does
    /// not accept the observed seq=17 header or authorize any hardware I/O.
    pub fn decode(&self, schema: &Value, frame: &[u8]) -> Result<DecodedIndexedConfig, String> {
        self.decode_at_sequence(schema, frame, 16)
    }

    /// Exact header observed for IDs 0/15 of types 3/4/63/64 on the pinned
    /// Discrete4: [0x75,17,7,0x80000000|type]. No instance echo exists. Decoding
    /// raw fields does not establish selected-instance state or write authority.
    pub fn decode_observed_reply(
        &self,
        schema: &Value,
        frame: &[u8],
    ) -> Result<DecodedIndexedConfig, String> {
        self.decode_at_sequence(schema, frame, 17)
    }

    fn decode_at_sequence(
        &self,
        schema: &Value,
        frame: &[u8],
        sequence: u32,
    ) -> Result<DecodedIndexedConfig, String> {
        self.validate_schema(schema)?;
        if frame.len() < 16 + self.layout.record_bytes || frame.len() > 320 {
            return Err("indexed AFX response is truncated or exceeds one HID frame".into());
        }
        let mut words = [0_u32; 4];
        for (word, bytes) in words.iter_mut().zip(frame[..16].chunks_exact(4)) {
            *word = u32::from_le_bytes(bytes.try_into().expect("four-byte header word"));
        }
        let expected = [0x75, sequence, 7, self.ext3()];
        if words[0] == expected[0] | 0x8000_0000 && words[1..] == expected[1..] {
            return Err("device rejected indexed AFX GET (offline frame)".into());
        }
        if words != expected {
            return Err(if sequence == 17 {
                "indexed AFX reply does not match the observed seq17/full-flagged-type identity"
            } else {
                "indexed AFX reply does not match the strict offline candidate identity; live reply identity remains unverified"
            }.into());
        }
        let mut fields = Map::new();
        let mut float_bits = Map::new();
        let mut offset = 16;
        for field in self.layout.fields {
            let value = match field.kind {
                WireType::U8 => {
                    let value = json!(frame[offset]);
                    offset += 1;
                    value
                }
                WireType::I8 => {
                    let value = json!(frame[offset] as i8);
                    offset += 1;
                    value
                }
                WireType::F32 => {
                    let bytes = frame[offset..offset + 4]
                        .try_into()
                        .expect("validated packed float field width");
                    let bits = u32::from_le_bytes(bytes);
                    let value = f32::from_bits(bits);
                    if !value.is_finite() {
                        return Err(format!("non-finite cabinet float {}", field.name));
                    }
                    float_bits.insert(field.name.into(), json!(bits));
                    offset += 4;
                    json!(f64::from(value))
                }
            };
            fields.insert(field.name.into(), value);
        }
        if offset != 16 + self.layout.record_bytes {
            return Err("indexed AFX catalog record width drift".into());
        }
        Ok(DecodedIndexedConfig { fields, float_bits })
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
            "../../../../devices/discrete4/fixtures/afx_indexed_reads_1.9.22.json"
        ))
        .unwrap()
    }

    #[test]
    fn independent_vectors_cover_every_index_and_full_word_get_address() {
        let schema = schema();
        let fixture = fixture();
        let examples = fixture["examples"].as_array().unwrap();
        assert_eq!(examples.len(), 64);
        for example in examples {
            let id = example["type_id"].as_u64().unwrap() as u8;
            let instance = example["instance"].as_u64().unwrap() as u8;
            let query = IndexedConfig::new(id, instance).unwrap();
            assert_eq!(query.stock_single_mode(), matches!(id, 63 | 64));
            assert_eq!(
                hex::encode(query.encode_get(&schema).unwrap()),
                example["get_hex"].as_str().unwrap()
            );
            let raw = hex::decode(example["response_hex"].as_str().unwrap()).unwrap();
            let decoded = query.decode_observed_reply(&schema, &raw).unwrap();
            assert_eq!(Value::Object(decoded.fields), example["fields"]);
            assert_eq!(Value::Object(decoded.float_bits), example["float_bits"]);
            let mut padded = raw;
            padded.resize(320, 0);
            assert!(query.decode_observed_reply(&schema, &padded).is_ok());
        }
    }

    #[test]
    fn reply_identity_rejection_size_and_schema_drift_fail_closed() {
        let schema = schema();
        let fixture = fixture();
        let raw = hex::decode(fixture["examples"][0]["response_hex"].as_str().unwrap()).unwrap();
        let query = IndexedConfig::new(3, 0).unwrap();
        for offset in 0..16 {
            let mut wrong = raw.clone();
            wrong[offset] ^= 1;
            assert!(
                query.decode_observed_reply(&schema, &wrong).is_err(),
                "offset {offset}"
            );
        }
        let mut rejected = raw.clone();
        rejected[3] = 0x80;
        assert!(query
            .decode_observed_reply(&schema, &rejected)
            .unwrap_err()
            .contains("rejected"));
        for size in 0..raw.len() {
            assert!(query.decode_observed_reply(&schema, &raw[..size]).is_err());
        }
        assert!(query.decode_observed_reply(&schema, &[0; 321]).is_err());
        for id in [0, 1, 2, 46, 77, 255] {
            assert!(IndexedConfig::new(id, 0).is_err());
        }
        assert!(IndexedConfig::new(3, 16).is_err());
        let mut drift = schema;
        drift["requests"][query.request()]["params"]["payload_id"] = json!(0);
        assert!(query.encode_get(&drift).is_err());
        assert!(query.decode_observed_reply(&drift, &raw).is_err());
    }

    #[test]
    fn cabinet_floats_preserve_finite_ieee_bits_and_reject_nan_and_infinity() {
        let schema = schema();
        let fixture = fixture();
        let example = &fixture["examples"][16];
        let raw = hex::decode(example["response_hex"].as_str().unwrap()).unwrap();
        let query = IndexedConfig::new(4, 0).unwrap();
        // Three leading bytes place the first float at an unaligned offset.
        for bits in [
            0_u32,
            0x8000_0000,
            1,
            0x007f_ffff,
            0x0080_0000,
            0x7f7f_ffff,
            0xff7f_ffff,
        ] {
            let mut frame = raw.clone();
            frame[19..23].copy_from_slice(&bits.to_le_bytes());
            let decoded = query.decode_observed_reply(&schema, &frame).unwrap();
            assert_eq!(decoded.float_bits["mic_a_x"], json!(bits));
            let value = decoded.fields["mic_a_x"].as_f64().unwrap() as f32;
            assert_eq!(value.to_bits(), bits);
        }
        for offset in [19, 23, 27, 34, 38, 42] {
            for bits in [0x7f80_0000_u32, 0xff80_0000, 0x7fc0_0001, 0x7f80_0001] {
                let mut frame = raw.clone();
                frame[offset..offset + 4].copy_from_slice(&bits.to_le_bytes());
                assert!(query
                    .decode_observed_reply(&schema, &frame)
                    .unwrap_err()
                    .contains("non-finite"));
            }
        }
        let mut drift = schema;
        drift["requests"][query.request()]["returns"]["fields"][3][1] = json!("uint32");
        assert!(query.decode_observed_reply(&drift, &raw).is_err());
    }

    #[test]
    fn all_saved_hardware_frames_decode_as_raw_fields_without_rewriting_headers() {
        let schema = schema();
        let fixture = fixture();
        let recorded = fixture["recorded_examples"].as_array().unwrap();
        assert_eq!(recorded.len(), 8);
        for row in recorded {
            let query = IndexedConfig::new(
                row["type_id"].as_u64().unwrap() as u8,
                row["instance"].as_u64().unwrap() as u8,
            )
            .unwrap();
            let raw = hex::decode(row["response_hex"].as_str().unwrap()).unwrap();
            let before = raw.clone();
            let decoded = query.decode_observed_reply(&schema, &raw).unwrap();
            assert_eq!(raw, before);
            assert_eq!(Value::Object(decoded.fields), row["fields"]);
            assert_eq!(Value::Object(decoded.float_bits), row["float_bits"]);
            assert_eq!(row["instance_correlation_verified"], false);
            assert_eq!(row["loaded_in_rack"], false);
            assert!(query.decode(&schema, &raw).is_err());
        }
    }

    #[test]
    fn observed_and_legacy_hypotheses_are_separate_and_neither_accepts_both_sequences() {
        let schema = schema();
        let fixture = fixture();
        let query = IndexedConfig::new(3, 0).unwrap();
        let raw = hex::decode(fixture["examples"][0]["response_hex"].as_str().unwrap()).unwrap();
        assert!(query.decode_observed_reply(&schema, &raw).is_ok());
        assert!(query.decode(&schema, &raw).is_err());
        let mut legacy = raw;
        legacy[4..8].copy_from_slice(&16_u32.to_le_bytes());
        assert!(query.decode(&schema, &legacy).is_ok());
        assert!(query.decode_observed_reply(&schema, &legacy).is_err());
    }
}
