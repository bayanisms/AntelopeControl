//! Offline stock APP framing for Thunderbolt latency. No transport or readback.
use crate::Protocol;
use ac_schema::{FieldDef, FieldType, ReportFormat, Value};
use std::collections::BTreeMap;
use thiserror::Error;

const FIELDS: [&str; 5] = [
    "mode",
    "buffer_adjust_in",
    "buffer_adjust_out",
    "latency_adjust_in",
    "latency_adjust_out",
];

#[derive(Debug, Error)]
pub enum TbLatencyError {
    #[error("{0}: schema differs from the stock Thunderbolt latency wire layout")]
    Schema(String),
    #[error("Thunderbolt latency SET requires mode")]
    MissingMode,
    #[error("Thunderbolt latency field '{0}' must be a signed 32-bit integer")]
    InvalidField(String),
    #[error("unknown Thunderbolt latency parameter '{0}'")]
    UnknownField(String),
}

fn validate(protocol: &Protocol, name: &str, command: u8, get: bool) -> Result<(), TbLatencyError> {
    let invalid = || TbLatencyError::Schema(name.into());
    let spec = protocol.format.request(name).ok_or_else(invalid)?;
    if ReportFormat::report_id_u8(&spec.header) != Some(command)
        || spec.header.ext2 != 0
        || spec.header.ext3 != 0
    {
        return Err(invalid());
    }
    let fields: &[FieldDef] = if get {
        if spec.params.is_some() {
            return Err(invalid());
        }
        let returns = spec
            .returns
            .as_ref()
            .filter(|r| r.count.is_none())
            .ok_or_else(invalid)?;
        &returns.fields
    } else {
        if spec.returns.is_some() {
            return Err(invalid());
        }
        let params = spec
            .params
            .as_ref()
            .filter(|p| p.payload_id.is_none())
            .ok_or_else(invalid)?;
        &params.fields
    };
    if fields.len() != FIELDS.len()
        || !fields.iter().zip(FIELDS).all(|(field, name)| {
            field.as_simple().is_some_and(|field| {
                field.name == name && matches!(field.ty, FieldType::Int { bits: 32 })
            })
        })
    {
        return Err(invalid());
    }
    Ok(())
}

impl Protocol {
    /// Construct the stock 16-byte 0xE2 APP request, offline only.
    /// Generic live queries remain limited to their existing 0x74 path.
    pub fn encode_tb_latency_get(&self) -> Result<Vec<u8>, TbLatencyError> {
        validate(self, "get_tb_latency", 0xe2, true)?;
        Ok([0xe2u32, 16, 0, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect())
    }

    /// Construct the stock 36-byte 0xE0 APP request, offline only.
    /// The five int32 fields follow the header directly, without a SET marker.
    /// Mode is required; stock defaults each omitted adjustment to zero.
    /// Wire ranges do not qualify firmware modes or latency units.
    pub fn encode_tb_latency_set(
        &self,
        values: &BTreeMap<String, Value>,
    ) -> Result<Vec<u8>, TbLatencyError> {
        validate(self, "set_tb_latency", 0xe0, false)?;
        if let Some(name) = values.keys().find(|name| !FIELDS.contains(&name.as_str())) {
            return Err(TbLatencyError::UnknownField(name.clone()));
        }
        if !values.contains_key("mode") {
            return Err(TbLatencyError::MissingMode);
        }
        let mut packet: Vec<u8> = [0xe0u32, 36, 0, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        for name in FIELDS {
            let value = match values.get(name) {
                Some(value) => value
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| TbLatencyError::InvalidField(name.into()))?,
                None => 0,
            };
            packet.extend_from_slice(&value.to_le_bytes());
        }
        Ok(packet)
    }
}
