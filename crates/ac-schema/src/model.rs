use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportFormat {
    #[serde(default)]
    pub authorative: bool,
    pub cyclic_reports: BTreeMap<String, Vec<FieldDef>>,
    pub requests: BTreeMap<String, RequestSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSpec {
    #[serde(default)]
    pub header: HeaderSpec,
    #[serde(default)]
    pub params: Option<ParamsSpec>,
    #[serde(default)]
    pub returns: Option<ReturnsSpec>,
    #[serde(default)]
    pub auto_send_notification: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeaderSpec {
    #[serde(default)]
    pub report_id: Option<String>,
    #[serde(default)]
    pub ext2: u8,
    #[serde(default)]
    pub ext3: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamsSpec {
    #[serde(default)]
    pub payload_id: Option<u8>,
    #[serde(default)]
    pub fields: Vec<FieldDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReturnsSpec {
    #[serde(default)]
    pub fields: Vec<FieldDef>,
    #[serde(default)]
    pub count: Option<u32>,
}

/// Field definition as stored in report_format.
///
/// Formats seen in the wild:
/// - `["name", "ubyte"]`
/// - `["name", "ubyte", 3]`  (bit width)
/// - `["name", "byte * 4"]`
/// - `["name", { "fields": [...], "count": N }]`
/// - `["name", { "elem_type": "ubyte * 2", "count": 32 }]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FieldDef {
    Simple(SimpleField),
    /// Fallback for unexpected shapes
    Raw(serde_json::Value),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "SimpleFieldSerde", into = "SimpleFieldSerde")]
pub struct SimpleField {
    pub name: String,
    pub ty: FieldType,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum SimpleFieldSerde {
    Pair(String, FieldTypeSerde),
    Triple(String, FieldTypeSerde, u8),
    /// Schema fields may carry a [min, max] documentation range after the
    /// type (e.g. ["density","ubyte",8,100]). The range constrains UI input
    /// but not the wire encoding, so it maps to the plain named type.
    Quad(String, FieldTypeSerde, i64, i64),
}

impl From<SimpleFieldSerde> for SimpleField {
    fn from(value: SimpleFieldSerde) -> Self {
        match value {
            SimpleFieldSerde::Pair(name, ty) => SimpleField {
                name,
                ty: ty.into_type(None),
            },
            SimpleFieldSerde::Triple(name, ty, width) => SimpleField {
                name,
                ty: ty.into_type(Some(width)),
            },
            SimpleFieldSerde::Quad(name, ty, _min, _max) => SimpleField {
                name,
                ty: ty.into_type(None),
            },
        }
    }
}

impl From<SimpleField> for SimpleFieldSerde {
    fn from(value: SimpleField) -> Self {
        match &value.ty {
            FieldType::UInt { bits } | FieldType::Int { bits } if *bits != 8 => {
                SimpleFieldSerde::Triple(
                    value.name,
                    FieldTypeSerde::from_type(&value.ty),
                    *bits as u8,
                )
            }
            _ => SimpleFieldSerde::Pair(value.name, FieldTypeSerde::from_type(&value.ty)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum FieldTypeSerde {
    Named(String),
    Nested(NestedType),
}

impl FieldTypeSerde {
    fn into_type(self, width_override: Option<u8>) -> FieldType {
        match self {
            FieldTypeSerde::Named(s) => parse_named_type(&s, width_override),
            FieldTypeSerde::Nested(n) => {
                if let Some(elem) = n.elem_type {
                    FieldType::Array {
                        elem: Box::new(elem.into_type(None)),
                        count: n.count.unwrap_or(1),
                    }
                } else {
                    FieldType::Struct {
                        fields: n
                            .fields
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|f| match f {
                                FieldDef::Simple(s) => Some(s),
                                FieldDef::Raw(_) => None,
                            })
                            .collect(),
                        count: n.count.unwrap_or(1),
                    }
                }
            }
        }
    }

    fn from_type(ty: &FieldType) -> Self {
        match ty {
            FieldType::UInt { bits } if *bits == 8 => FieldTypeSerde::Named("ubyte".into()),
            FieldType::UInt { bits } if *bits == 16 => FieldTypeSerde::Named("uint16".into()),
            FieldType::Int { bits } if *bits == 8 => FieldTypeSerde::Named("byte".into()),
            FieldType::Int { bits } if *bits == 16 => FieldTypeSerde::Named("short".into()),
            FieldType::Float32 => FieldTypeSerde::Named("float".into()),
            FieldType::UInt { bits } => FieldTypeSerde::Named(format!("ubyte/{bits}")),
            FieldType::Int { bits } => FieldTypeSerde::Named(format!("byte/{bits}")),
            FieldType::Array { elem, count } => FieldTypeSerde::Nested(NestedType {
                fields: None,
                elem_type: Some(Box::new(FieldTypeSerde::from_type(elem))),
                count: Some(*count),
            }),
            FieldType::Struct { fields, count } => FieldTypeSerde::Nested(NestedType {
                fields: Some(fields.iter().cloned().map(FieldDef::Simple).collect()),
                elem_type: None,
                count: Some(*count),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NestedType {
    #[serde(default)]
    fields: Option<Vec<FieldDef>>,
    #[serde(default)]
    elem_type: Option<Box<FieldTypeSerde>>,
    #[serde(default)]
    count: Option<u32>,
}

#[derive(Debug, Clone)]
pub enum FieldType {
    UInt {
        bits: u32,
    },
    Int {
        bits: u32,
    },
    Float32,
    Array {
        elem: Box<FieldType>,
        count: u32,
    },
    Struct {
        fields: Vec<SimpleField>,
        count: u32,
    },
}

fn parse_named_type(s: &str, width_override: Option<u8>) -> FieldType {
    let s = s.trim();
    if let Some((base, n)) = s.split_once('*') {
        let count: u32 = n.trim().parse().unwrap_or(1);
        let elem = parse_named_type(base.trim(), None);
        return FieldType::Array {
            elem: Box::new(elem),
            count,
        };
    }
    let lower = s.to_ascii_lowercase();
    match lower.as_str() {
        "ubyte" | "uint8" | "u8" => FieldType::UInt {
            bits: width_override.map(|w| w as u32).unwrap_or(8),
        },
        "byte" | "int8" | "i8" => FieldType::Int {
            bits: width_override.map(|w| w as u32).unwrap_or(8),
        },
        "uint16" | "u16" => FieldType::UInt { bits: 16 },
        "uint32" | "u32" => FieldType::UInt { bits: 32 },
        "short" | "int16" | "i16" => FieldType::Int { bits: 16 },
        "int32" | "i32" => FieldType::Int { bits: 32 },
        "float" => FieldType::Float32,
        other if other.starts_with("ubyte/") => {
            let bits = other.trim_start_matches("ubyte/").parse().unwrap_or(8);
            FieldType::UInt { bits }
        }
        other if other.starts_with("byte/") => {
            let bits = other.trim_start_matches("byte/").parse().unwrap_or(8);
            FieldType::Int { bits }
        }
        _ => FieldType::UInt {
            bits: width_override.map(|w| w as u32).unwrap_or(8),
        },
    }
}

impl FieldType {
    pub fn bit_width(&self) -> u32 {
        match self {
            FieldType::UInt { bits } | FieldType::Int { bits } => *bits,
            FieldType::Float32 => 32,
            FieldType::Array { elem, count } => elem.bit_width() * *count,
            FieldType::Struct { fields, count } => {
                fields.iter().map(|f| f.ty.bit_width()).sum::<u32>() * *count
            }
        }
    }
}

impl FieldDef {
    pub fn as_simple(&self) -> Option<&SimpleField> {
        match self {
            FieldDef::Simple(s) => Some(s),
            FieldDef::Raw(_) => None,
        }
    }
}

impl ReportFormat {
    pub fn cyclic_fields(&self, report_id: u8) -> Option<&[FieldDef]> {
        let key = format!("0x{report_id:02x}");
        let key_upper = format!("0x{report_id:02X}");
        self.cyclic_reports
            .get(&key)
            .or_else(|| self.cyclic_reports.get(&key_upper))
            .map(|v| v.as_slice())
    }

    pub fn request(&self, name: &str) -> Option<&RequestSpec> {
        self.requests.get(name)
    }

    pub fn report_id_u8(header: &HeaderSpec) -> Option<u8> {
        header.report_id.as_ref().and_then(|s| parse_hex_u8(s))
    }
}

pub fn parse_hex_u8(s: &str) -> Option<u8> {
    let t = s.trim();
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u8::from_str_radix(h, 16).ok()
    } else {
        t.parse().ok()
    }
}

/// Discrete4 USB identifiers and known constants.
#[derive(Debug, Clone, Copy)]
pub struct DeviceIds {
    pub vid: u16,
    pub pid: u16,
}

impl Default for DeviceIds {
    fn default() -> Self {
        Self {
            vid: crate::DISCRETE4_VID,
            pid: crate::DISCRETE4_PID,
        }
    }
}
