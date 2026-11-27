//! Schema loader and bit-level field codec for Antelope `report_format.json`.

mod afx_limits;
pub mod bitpack;
mod model;
mod parse;

pub use afx_limits::AfxLimits;
pub use bitpack::{
    decode_fields, decode_fields_counted, encode_fields, BitReader, BitWriter, BitpackError, Value,
};
pub use model::*;
pub use parse::{load_report_format, SchemaError};

pub const DISCRETE4_VID: u16 = 0x23e5;
pub const DISCRETE4_PID: u16 = 0xa270; // product 41584

/// HID usage page observed on live units (0xFFA0) with 0xFF70 fallback.
pub const DISCRETE4_USAGE_PAGE: u16 = 0xFFA0;
pub const DISCRETE4_USAGE: u16 = 0x0001;
