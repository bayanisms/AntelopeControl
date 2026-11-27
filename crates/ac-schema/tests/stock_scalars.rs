use ac_schema::bitpack::{decode_fields, encode_fields, BitpackError, Value};
use ac_schema::{FieldDef, FieldType};
use std::collections::BTreeMap;

fn fields(json: &str) -> Vec<FieldDef> {
    serde_json::from_str(json).unwrap()
}

#[test]
fn stock_float_and_short_names_roundtrip_with_correct_widths() {
    let fields = fields(r#"[["position","float"],["total_size","short"]]"#);
    assert!(matches!(
        fields[0].as_simple().unwrap().ty,
        FieldType::Float32
    ));
    assert!(matches!(
        fields[1].as_simple().unwrap().ty,
        FieldType::Int { bits: 16 }
    ));
    let saved = serde_json::to_string(&fields).unwrap();
    let roundtrip: Vec<FieldDef> = serde_json::from_str(&saved).unwrap();
    assert_eq!(roundtrip[0].as_simple().unwrap().ty.bit_width(), 32);
    assert_eq!(roundtrip[1].as_simple().unwrap().ty.bit_width(), 16);
    let values = BTreeMap::from([
        ("position".into(), Value::Float(-0.0)),
        ("total_size".into(), Value::Int(-32768)),
    ]);
    assert_eq!(
        encode_fields(&roundtrip, &values).unwrap(),
        [0, 0, 0, 128, 0, 128]
    );
}

#[test]
fn float32_bits_survive_packed_fields_and_array_roundtrips() {
    let fields = fields(r#"[["prefix","ubyte",3],["values","float * 2"],["suffix","ubyte",5]]"#);
    for bits in [
        0, 0x80000000, 1, 0x007fffff, 0x00800000, 0x3dcccccd, 0x7f7fffff, 0xff7fffff,
    ] {
        let number = f64::from(f32::from_bits(bits));
        let values = BTreeMap::from([
            ("prefix".into(), Value::UInt(5)),
            ("values".into(), Value::Array(vec![Value::Float(number); 2])),
            ("suffix".into(), Value::UInt(29)),
        ]);
        let raw = encode_fields(&fields, &values).unwrap();
        assert_eq!(raw.len(), 9);
        let decoded = decode_fields(&fields, &raw).unwrap();
        assert_eq!(decoded, values);
        let Value::Array(items) = &decoded["values"] else {
            panic!("array expected")
        };
        for item in items {
            let Value::Float(value) = item else {
                panic!("float expected")
            };
            assert_eq!((*value as f32).to_bits(), bits);
        }
        assert!(decode_fields(&fields, &raw[..8]).is_err());
    }
}

#[test]
fn float32_rejects_nonfinite_and_overflow_without_coercing_integer_fields() {
    let floats = fields(r#"[["value","float"]]"#);
    for value in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MAX,
        -f64::MAX,
    ] {
        assert!(matches!(
            encode_fields(
                &floats,
                &BTreeMap::from([("value".into(), Value::Float(value))])
            ),
            Err(BitpackError::InvalidFloat(_))
        ));
    }
    for bits in [0x7f800000u32, 0xff800000, 0x7fc00001] {
        assert!(matches!(
            decode_fields(&floats, &bits.to_le_bytes()),
            Err(BitpackError::InvalidFloat(_))
        ));
    }
    for value in [Value::Int(-1), Value::UInt(1)] {
        let raw = encode_fields(&floats, &BTreeMap::from([("value".into(), value)])).unwrap();
        assert_eq!(raw.len(), 4);
    }
    let raw = encode_fields(
        &floats,
        &BTreeMap::from([("value".into(), Value::Float(0.1))]),
    )
    .unwrap();
    assert_eq!(raw, 0x3dcccccdu32.to_le_bytes());
    let integers = fields(r#"[["value","short"]]"#);
    assert!(encode_fields(
        &integers,
        &BTreeMap::from([("value".into(), Value::UInt(u64::MAX))])
    )
    .is_err());
    assert!(matches!(
        encode_fields(
            &integers,
            &BTreeMap::from([("value".into(), Value::Float(1.5))])
        ),
        Err(BitpackError::TypeMismatch(_))
    ));
    for value in [-32769, 32768] {
        assert!(matches!(
            encode_fields(
                &integers,
                &BTreeMap::from([("value".into(), Value::Int(value))])
            ),
            Err(BitpackError::Overflow { .. })
        ));
    }
}
