//! Explicit request/reply correlation for offline stock response comparisons.
//! No transport, hydration policy, header repair or live decoder fallback.
use crate::Protocol;
use ac_schema::{
    decode_fields, decode_fields_counted, FieldDef, FieldType, ReportFormat, SimpleField, Value,
};
use thiserror::Error;

pub const MAX_OFFLINE_GET_BYTES: usize = 4096;

#[derive(Debug, Error)]
pub enum OfflineGetError {
    #[error("invalid offline GET context: {0}")]
    Context(String),
    #[error("offline GET response identity mismatch: expected {expected:?}, got {actual:?}")]
    Identity {
        expected: [u32; 4],
        actual: [u32; 4],
    },
    #[error("offline GET response has its rejection bit set")]
    Rejected,
    #[error("offline GET response is short: need {need} bytes, have {have}")]
    ShortResponse { need: usize, have: usize },
    #[error(transparent)]
    Fields(#[from] ac_schema::bitpack::BitpackError),
}

#[derive(Debug)]
pub struct OfflineGetResponse {
    pub value: Value,
    pub header: [u32; 4],
    pub consumed_bytes: usize,
    /// Stock consumes only the declared schema prefix; do not infer padding,
    /// extra bank records or instance identity from this uninterpreted suffix.
    pub opaque_tail: Vec<u8>,
}

fn invalid(message: &str) -> OfflineGetError {
    OfflineGetError::Context(message.into())
}

fn header(bytes: &[u8]) -> Result<[u32; 4], OfflineGetError> {
    let bytes = bytes
        .get(..16)
        .ok_or_else(|| invalid("missing 16-byte header"))?;
    Ok(std::array::from_fn(|i| {
        u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
    }))
}

fn simple_bits(fields: &[SimpleField], depth: usize) -> Result<usize, OfflineGetError> {
    if fields.is_empty() || fields.len() > 128 {
        return Err(invalid("unsupported field count"));
    }
    fields.iter().try_fold(0usize, |total, field| {
        total
            .checked_add(type_bits(&field.ty, depth)?)
            .filter(|v| *v <= MAX_OFFLINE_GET_BYTES * 8)
            .ok_or_else(|| invalid("schema bit budget exceeded"))
    })
}

fn type_bits(ty: &FieldType, depth: usize) -> Result<usize, OfflineGetError> {
    if depth > 8 {
        return Err(invalid("schema nesting budget exceeded"));
    }
    match ty {
        FieldType::UInt { bits } | FieldType::Int { bits } if (1..=64).contains(bits) => {
            Ok(*bits as usize)
        }
        FieldType::Float32 => Ok(32),
        FieldType::Array { elem, count } => repeated_bits(type_bits(elem, depth + 1)?, *count),
        FieldType::Struct { fields, count } => {
            repeated_bits(simple_bits(fields, depth + 1)?, *count)
        }
        _ => Err(invalid("unsupported scalar width")),
    }
}

fn repeated_bits(bits: usize, count: u32) -> Result<usize, OfflineGetError> {
    if !(1..=4096).contains(&count) {
        return Err(invalid("schema count budget exceeded"));
    }
    bits.checked_mul(count as usize)
        .filter(|v| *v <= MAX_OFFLINE_GET_BYTES * 8)
        .ok_or_else(|| invalid("schema bit budget exceeded"))
}

fn field_bits(fields: &[FieldDef]) -> Result<usize, OfflineGetError> {
    let simple = fields
        .iter()
        .map(|field| field.as_simple().cloned())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid("unsupported schema shape"))?;
    simple_bits(&simple, 0)
}

impl Protocol {
    /// Decode supplied APP GET bytes against their supplied request, offline.
    /// Supports stock 0x75 and Thunderbolt 0xE3 replies, full uint32 identities,
    /// parameterized request lengths and declared schema-prefix consumption.
    /// This API does not alter live response acceptance or GET eligibility.
    pub fn decode_get_response_offline(
        &self,
        name: &str,
        request: &[u8],
        response: &[u8],
    ) -> Result<OfflineGetResponse, OfflineGetError> {
        if request.len() > MAX_OFFLINE_GET_BYTES || response.len() > MAX_OFFLINE_GET_BYTES {
            return Err(invalid("frame byte budget exceeded"));
        }
        if name == "get_daw_mode" {
            return Err(invalid("DAW responses excluded"));
        }
        let spec = self
            .format
            .request(name)
            .ok_or_else(|| invalid("unknown GET"))?;
        let command = ReportFormat::report_id_u8(&spec.header)
            .filter(|v| matches!(v, 0x74 | 0xe2))
            .ok_or_else(|| invalid("not a supported GET report"))?;
        let returns = spec
            .returns
            .as_ref()
            .ok_or_else(|| invalid("missing return layout"))?;
        let sent = header(request)?;
        let request_bits = match spec.params.as_ref() {
            Some(params) if !params.fields.is_empty() => field_bits(&params.fields)?,
            _ => 0,
        };
        if sent[0] != u32::from(command)
            || sent[1] as usize != request.len()
            || sent[2] != u32::from(spec.header.ext2)
            || request.len() != 16 + request_bits.div_ceil(8)
        {
            return Err(invalid(
                "request command, APP length, address or parameter size mismatch",
            ));
        }
        let actual = header(response)?;
        if actual[0] & 0x80000000 != 0 {
            return Err(OfflineGetError::Rejected);
        }
        let expected = [sent[0] + 1, sent[1], sent[2], sent[3]];
        if actual != expected {
            return Err(OfflineGetError::Identity { expected, actual });
        }
        let record_bits = field_bits(&returns.fields)?;
        let bits = repeated_bits(record_bits, returns.count.unwrap_or(1))?;
        let consumed_bytes = 16 + bits.div_ceil(8);
        if consumed_bytes > MAX_OFFLINE_GET_BYTES {
            return Err(invalid("return byte budget exceeded"));
        }
        if response.len() < consumed_bytes {
            return Err(OfflineGetError::ShortResponse {
                need: consumed_bytes,
                have: response.len(),
            });
        }
        let body = &response[16..consumed_bytes];
        let value = match returns.count {
            Some(count) => decode_fields_counted(&returns.fields, count, body)?,
            None => Value::Object(decode_fields(&returns.fields, body)?),
        };
        Ok(OfflineGetResponse {
            value,
            header: actual,
            consumed_bytes,
            opaque_tail: response[consumed_bytes..].to_vec(),
        })
    }
}
