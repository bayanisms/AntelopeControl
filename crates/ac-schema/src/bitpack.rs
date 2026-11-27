use crate::model::{FieldDef, FieldType, SimpleField};
use bitvec::order::Lsb0;
use bitvec::prelude::*;
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BitpackError {
    #[error("not enough bits: need {need}, have {have}")]
    Underflow { need: usize, have: usize },
    #[error("value {value} does not fit in {bits} bits")]
    Overflow { value: i64, bits: u32 },
    #[error("missing field '{0}'")]
    MissingField(String),
    #[error("type mismatch for field '{0}'")]
    TypeMismatch(String),
    #[error("unsupported field shape")]
    Unsupported,
    #[error("field '{0}' is not a finite float32")]
    InvalidFloat(String),
}

/// JSON-friendly value tree used for encode/decode.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    UInt(u64),
    /// JSON numbers use f64; wire float fields round once to IEEE-754 binary32.
    Float(f64),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl Value {
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(v) => Some(*v),
            Value::UInt(v) => i64::try_from(*v).ok(),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::UInt(v) => Some(*v),
            Value::Int(v) if *v >= 0 => Some(*v as u64),
            _ => None,
        }
    }
}

pub struct BitWriter {
    bits: BitVec<u8, Lsb0>,
}

impl BitWriter {
    pub fn new() -> Self {
        Self {
            bits: BitVec::new(),
        }
    }

    pub fn push_u(&mut self, value: u64, bits: u32) -> Result<(), BitpackError> {
        if bits == 0 {
            return Ok(());
        }
        if bits < 64 && value >= (1u64 << bits) {
            return Err(BitpackError::Overflow {
                value: value as i64,
                bits,
            });
        }
        for i in 0..bits {
            let bit = ((value >> i) & 1) == 1;
            self.bits.push(bit);
        }
        Ok(())
    }

    pub fn push_i(&mut self, value: i64, bits: u32) -> Result<(), BitpackError> {
        if bits == 0 {
            return Ok(());
        }
        let min = -(1i64 << (bits - 1));
        let max = (1i64 << (bits - 1)) - 1;
        if value < min || value > max {
            return Err(BitpackError::Overflow { value, bits });
        }
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        self.push_u((value as u64) & mask, bits)
    }

    pub fn finish(self) -> Vec<u8> {
        let out = self.bits.into_vec();
        // into_vec already packs Lsb0 into bytes
        out
    }

    pub fn bit_len(&self) -> usize {
        self.bits.len()
    }
}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

pub struct BitReader<'a> {
    bits: &'a BitSlice<u8, Lsb0>,
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            bits: data.view_bits::<Lsb0>(),
            pos: 0,
        }
    }

    pub fn remaining(&self) -> usize {
        self.bits.len().saturating_sub(self.pos)
    }

    pub fn read_u(&mut self, bits: u32) -> Result<u64, BitpackError> {
        let bits = bits as usize;
        if self.remaining() < bits {
            return Err(BitpackError::Underflow {
                need: bits,
                have: self.remaining(),
            });
        }
        let mut v = 0u64;
        for i in 0..bits {
            if self.bits[self.pos + i] {
                v |= 1u64 << i;
            }
        }
        self.pos += bits;
        Ok(v)
    }

    pub fn read_i(&mut self, bits: u32) -> Result<i64, BitpackError> {
        let u = self.read_u(bits)?;
        if bits == 0 {
            return Ok(0);
        }
        let sign_bit = 1u64 << (bits - 1);
        if u & sign_bit != 0 {
            // sign extend
            let mask = if bits == 64 {
                u64::MAX
            } else {
                (1u64 << bits) - 1
            };
            let neg = (u | !mask) as i64;
            Ok(neg)
        } else {
            Ok(u as i64)
        }
    }
}

pub fn encode_fields(
    fields: &[FieldDef],
    values: &BTreeMap<String, Value>,
) -> Result<Vec<u8>, BitpackError> {
    let mut w = BitWriter::new();
    for f in fields {
        let s = f.as_simple().ok_or(BitpackError::Unsupported)?;
        let val = values
            .get(&s.name)
            .ok_or_else(|| BitpackError::MissingField(s.name.clone()))?;
        encode_type(&mut w, &s.ty, val, &s.name)?;
    }
    // pad to full byte
    let pad = (8 - (w.bit_len() % 8)) % 8;
    if pad > 0 {
        w.push_u(0, pad as u32)?;
    }
    Ok(w.finish())
}

pub fn encode_simple_fields(
    fields: &[SimpleField],
    values: &BTreeMap<String, Value>,
) -> Result<Vec<u8>, BitpackError> {
    let defs: Vec<FieldDef> = fields.iter().cloned().map(FieldDef::Simple).collect();
    encode_fields(&defs, values)
}

fn encode_type(
    w: &mut BitWriter,
    ty: &FieldType,
    val: &Value,
    name: &str,
) -> Result<(), BitpackError> {
    match ty {
        FieldType::UInt { bits } => {
            let v = val
                .as_u64()
                .ok_or_else(|| BitpackError::TypeMismatch(name.into()))?;
            w.push_u(v, *bits)
        }
        FieldType::Int { bits } => {
            let v = val
                .as_i64()
                .ok_or_else(|| BitpackError::TypeMismatch(name.into()))?;
            w.push_i(v, *bits)
        }
        FieldType::Float32 => {
            let number = match val {
                Value::Float(v) => *v,
                Value::Int(v) => *v as f64,
                Value::UInt(v) => *v as f64,
                _ => return Err(BitpackError::TypeMismatch(name.into())),
            };
            let wire = number as f32;
            if !number.is_finite() || !wire.is_finite() {
                return Err(BitpackError::InvalidFloat(name.into()));
            }
            w.push_u(u64::from(wire.to_bits()), 32)
        }
        FieldType::Array { elem, count } => {
            let arr = match val {
                Value::Array(a) => a,
                _ => return Err(BitpackError::TypeMismatch(name.into())),
            };
            for i in 0..*count as usize {
                let item = arr
                    .get(i)
                    .ok_or_else(|| BitpackError::MissingField(format!("{name}[{i}]")))?;
                encode_type(w, elem, item, name)?;
            }
            Ok(())
        }
        FieldType::Struct { fields, count } => match val {
            Value::Array(items) => {
                for i in 0..*count as usize {
                    let obj = match items.get(i) {
                        Some(Value::Object(m)) => m,
                        Some(_) => return Err(BitpackError::TypeMismatch(name.into())),
                        None => return Err(BitpackError::MissingField(format!("{name}[{i}]"))),
                    };
                    for f in fields {
                        let v = obj.get(&f.name).ok_or_else(|| {
                            BitpackError::MissingField(format!("{name}.{}", f.name))
                        })?;
                        encode_type(w, &f.ty, v, &f.name)?;
                    }
                }
                Ok(())
            }
            Value::Object(m) if *count == 1 => {
                for f in fields {
                    let v = m
                        .get(&f.name)
                        .ok_or_else(|| BitpackError::MissingField(f.name.clone()))?;
                    encode_type(w, &f.ty, v, &f.name)?;
                }
                Ok(())
            }
            _ => Err(BitpackError::TypeMismatch(name.into())),
        },
    }
}

pub fn decode_fields(
    fields: &[FieldDef],
    data: &[u8],
) -> Result<BTreeMap<String, Value>, BitpackError> {
    let mut r = BitReader::new(data);
    let mut out = BTreeMap::new();
    for f in fields {
        let s = f.as_simple().ok_or(BitpackError::Unsupported)?;
        let v = decode_type(&mut r, &s.ty, &s.name)?;
        out.insert(s.name.clone(), v);
    }
    Ok(out)
}

pub fn decode_fields_counted(
    fields: &[FieldDef],
    count: u32,
    data: &[u8],
) -> Result<Value, BitpackError> {
    let mut r = BitReader::new(data);
    let mut items = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let mut obj = BTreeMap::new();
        for f in fields {
            let s = f.as_simple().ok_or(BitpackError::Unsupported)?;
            obj.insert(s.name.clone(), decode_type(&mut r, &s.ty, &s.name)?);
        }
        items.push(Value::Object(obj));
    }
    Ok(Value::Array(items))
}

fn decode_type(r: &mut BitReader<'_>, ty: &FieldType, name: &str) -> Result<Value, BitpackError> {
    match ty {
        FieldType::UInt { bits } => Ok(Value::UInt(r.read_u(*bits)?)),
        FieldType::Int { bits } => Ok(Value::Int(r.read_i(*bits)?)),
        FieldType::Float32 => {
            let wire = f32::from_bits(r.read_u(32)? as u32);
            if !wire.is_finite() {
                return Err(BitpackError::InvalidFloat(name.into()));
            }
            Ok(Value::Float(f64::from(wire)))
        }
        FieldType::Array { elem, count } => {
            let mut arr = Vec::with_capacity(*count as usize);
            for _ in 0..*count {
                arr.push(decode_type(r, elem, name)?);
            }
            Ok(Value::Array(arr))
        }
        FieldType::Struct { fields, count } => {
            let mut items = Vec::with_capacity(*count as usize);
            for _ in 0..*count {
                let mut obj = BTreeMap::new();
                for f in fields {
                    obj.insert(f.name.clone(), decode_type(r, &f.ty, &f.name)?);
                }
                items.push(Value::Object(obj));
            }
            if *count == 1 {
                // still return array of 1 for consistency with cyclic nested structs that have count
                // callers can unwrap; for count==1 struct used as single object in some places
            }
            Ok(Value::Array(items))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FieldDef, FieldType, SimpleField};

    #[test]
    fn roundtrip_mixer_packed() {
        // level:u8, pan:6, mute:1, solo:1
        let fields = vec![
            FieldDef::Simple(SimpleField {
                name: "level".into(),
                ty: FieldType::UInt { bits: 8 },
            }),
            FieldDef::Simple(SimpleField {
                name: "pan".into(),
                ty: FieldType::UInt { bits: 6 },
            }),
            FieldDef::Simple(SimpleField {
                name: "mute".into(),
                ty: FieldType::UInt { bits: 1 },
            }),
            FieldDef::Simple(SimpleField {
                name: "solo".into(),
                ty: FieldType::UInt { bits: 1 },
            }),
        ];
        let mut vals = BTreeMap::new();
        vals.insert("level".into(), Value::UInt(0x5A));
        vals.insert("pan".into(), Value::UInt(0x02));
        vals.insert("mute".into(), Value::UInt(1));
        vals.insert("solo".into(), Value::UInt(0));
        let bytes = encode_fields(&fields, &vals).unwrap();
        assert_eq!(bytes.len(), 2);
        let decoded = decode_fields(&fields, &bytes).unwrap();
        assert_eq!(decoded.get("level").unwrap().as_u64(), Some(0x5A));
        assert_eq!(decoded.get("pan").unwrap().as_u64(), Some(0x02));
        assert_eq!(decoded.get("mute").unwrap().as_u64(), Some(1));
        assert_eq!(decoded.get("solo").unwrap().as_u64(), Some(0));
    }
}
