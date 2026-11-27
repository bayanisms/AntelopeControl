//! Reel To Reel (AFX type 46) read-modify-write codec.
//!
//! The qualification transport must never transmit a captured full-config
//! fixture: it decodes the live baseline GET, changes ONLY `meter_select`,
//! and re-encodes. Captured stock vectors are test vectors only.
//!
//! Body layouts (stock-verified 2026-08-18, panel 1.9.22, ManagerServer 1.8.20):
//!
//! ```text
//! GET response body (11 bytes per instance, instance 0 starts at offset 16):
//!   [0]  enabled      0..=1
//!   [1]  input     0..=100
//!   [2]  speed       0..=1
//!   [3]  eq          0..=1
//!   [4]  bias        0..=2
//!   [5]  tape_type   0..=3
//!   [6]  modulation  0..=20
//!   [7]  hiss        0..=20
//!   [8]  output    0..=100
//!   [9]  meter_select 0..=1
//!   [10] linked    0..=1
//!
//! SET request body (12 bytes, starts at logical byte 18):
//!   [0]  type_id   (= 46)
//!   [1]  inst_id
//!   [2]  input     0..=100
//!   [3]  speed       0..=1
//!   [4]  eq          0..=1
//!   [5]  bias        0..=2
//!   [6]  tape_type   0..=3
//!   [7]  modulation  0..=20
//!   [8]  hiss        0..=20
//!   [9]  output    0..=100
//!   [10] meter_select 0..=1
//!   [11] linked    0..=1
//!
//! The SET body has NO `enabled` field. `meter_select` is at SET body offset
//! 10, i.e. logical packet/report byte 28 (16 header + payload_id + nbytes + 10).
//!
//! Framing separation: this module returns the logical 30-byte SET packet
//! (matching the immutable stock golden vector). Padding to the 320-byte HID
//! report happens in ac-device immediately before transport.

use crate::codec::ProtoError;
use ac_schema::bitpack::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Pinned Reel To Reel identity (stock-verified).
pub const REEL_RTT_TYPE_ID: u8 = 46;
pub const REEL_RTT_SET_REQUEST: &str = "set_reel_to_reel_conf";
pub const REEL_RTT_GET_REQUEST: &str = "get_reel_to_reel_conf";
pub const REEL_RTT_GET_CMD: u32 = 0x75;
pub const REEL_RTT_GET_EXT2: u32 = 7;
pub const REEL_RTT_GET_EXT3: u32 = REEL_RTT_TYPE_ID as u32;
pub const REEL_RTT_SET_PACKET_LEN: usize = 30;

/// Instance-0 state as reported by the device in a GET response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReelToReelGetState {
    pub enabled: u8,
    pub input: u8,
    pub speed: u8,
    pub eq: u8,
    pub bias: u8,
    pub tape_type: u8,
    pub modulation: u8,
    pub hiss: u8,
    pub output: u8,
    pub meter_select: u8,
    pub linked: u8,
}

/// The fields the SET body can express. `enabled` is deliberately absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReelToReelSetState {
    pub inst_id: u8,
    pub input: u8,
    pub speed: u8,
    pub eq: u8,
    pub bias: u8,
    pub tape_type: u8,
    pub modulation: u8,
    pub hiss: u8,
    pub output: u8,
    pub meter_select: u8,
    pub linked: u8,
}

impl ReelToReelGetState {
    /// Convert to the SET-representable state. `inst_id` is pinned to 0
    /// (single-instance slot qualification); every SET-representable live
    /// field is preserved.
    pub fn to_set_state(&self) -> ReelToReelSetState {
        ReelToReelSetState {
            inst_id: 0,
            input: self.input,
            speed: self.speed,
            eq: self.eq,
            bias: self.bias,
            tape_type: self.tape_type,
            modulation: self.modulation,
            hiss: self.hiss,
            output: self.output,
            meter_select: self.meter_select,
            linked: self.linked,
        }
    }
}

impl ReelToReelSetState {
    /// Convert back, restoring `enabled` from the previously decoded live
    /// state (the SET body cannot express it).
    pub fn to_get_state(&self, live: &ReelToReelGetState) -> ReelToReelGetState {
        ReelToReelGetState {
            enabled: live.enabled,
            input: self.input,
            speed: self.speed,
            eq: self.eq,
            bias: self.bias,
            tape_type: self.tape_type,
            modulation: self.modulation,
            hiss: self.hiss,
            output: self.output,
            meter_select: self.meter_select,
            linked: self.linked,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReelRttError {
    #[error("GET response identity mismatch: {0}")]
    IdentityMismatch(String),
    #[error("body too short: {0} bytes, need {1}")]
    BodyTooShort(usize, usize),
    #[error("target meter_select {0} equals the decoded live value — no change to make")]
    NoChange(u8),
    #[error("field out of range: {field}={value}")]
    OutOfRange { field: &'static str, value: u8 },
    #[error("codec error: {0}")]
    Codec(#[from] ProtoError),
}

pub struct ReelToReel;

impl ReelToReel {
    /// Decode instance 0 of a Reel To Reel GET response.
    ///
    /// Accepts the full padded 320-byte report (or any report starting at the
    /// 16-byte header). Full response identity is validated: command `0x75`,
    /// `ext2=7`, `ext3=46`, and at least 11 body bytes.
    pub fn decode_response(report: &[u8]) -> Result<ReelToReelGetState, ReelRttError> {
        let data = strip_report_id(report);
        let data = Self::check_min(data, 16)?;
        let cmd = u32::from_le_bytes(data[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let ext2 = u32::from_le_bytes(data[8..12].try_into().unwrap());
        let ext3 = u32::from_le_bytes(data[12..16].try_into().unwrap());
        if cmd != Self::GET_CMD {
            return Err(ReelRttError::IdentityMismatch(format!(
                "cmd=0x{cmd:02x}, expected 0x{:02x}",
                Self::GET_CMD
            )));
        }
        if len != 16 {
            return Err(ReelRttError::IdentityMismatch(format!(
                "len={len}, expected 16"
            )));
        }
        if ext2 != Self::GET_EXT2 {
            return Err(ReelRttError::IdentityMismatch(format!(
                "ext2={ext2}, expected {:#x}",
                Self::GET_EXT2
            )));
        }
        if ext3 != Self::GET_EXT3 {
            return Err(ReelRttError::IdentityMismatch(format!(
                "ext3=0x{ext3:02x}, expected 0x{:02x}",
                Self::GET_EXT3
            )));
        }
        let body = Self::check_min(&data[16..], 11)?;
        Self::validate_ranges(body)?;
        Ok(ReelToReelGetState {
            enabled: body[0],
            input: body[1],
            speed: body[2],
            eq: body[3],
            bias: body[4],
            tape_type: body[5],
            modulation: body[6],
            hiss: body[7],
            output: body[8],
            meter_select: body[9],
            linked: body[10],
        })
    }

    /// Decode a 12-byte Reel To Reel SET body (type_id + inst_id + 10 fields).
    pub fn decode_set_body(body: &[u8]) -> Result<ReelToReelSetState, ReelRttError> {
        let body = Self::check_min(body, 12)?;
        if body[0] != REEL_RTT_TYPE_ID {
            return Err(ReelRttError::IdentityMismatch(format!(
                "type_id={:#x}, expected {:#x}",
                body[0], REEL_RTT_TYPE_ID
            )));
        }
        Self::validate_set_fields(body[2..12].try_into().unwrap())?;
        Ok(ReelToReelSetState {
            inst_id: body[1],
            input: body[2],
            speed: body[3],
            eq: body[4],
            bias: body[5],
            tape_type: body[6],
            modulation: body[7],
            hiss: body[8],
            output: body[9],
            meter_select: body[10],
            linked: body[11],
        })
    }

    /// Read-modify-write: change only `meter_select` on the live baseline and
    /// produce the logical 30-byte SET packet (header + payload_id + nbytes
    /// + 12-byte body) that matches the immutable stock golden vector.
    ///
    /// Returns `(packet, changed_fields)` where `changed_fields` is exactly
    /// `["meter_select"]`.
    pub fn rmw(
        protocol: &crate::Protocol,
        baseline: &ReelToReelGetState,
        target_meter_select: u8,
    ) -> Result<(Vec<u8>, Vec<String>), ReelRttError> {
        if target_meter_select > 1 {
            return Err(ReelRttError::OutOfRange {
                field: "meter_select",
                value: target_meter_select,
            });
        }
        if target_meter_select == baseline.meter_select {
            return Err(ReelRttError::NoChange(target_meter_select));
        }
        let live = baseline.to_set_state();
        let values = BTreeMap::from([
            ("type_id".to_string(), Value::UInt(REEL_RTT_TYPE_ID.into())),
            ("inst_id".to_string(), Value::UInt(live.inst_id.into())),
            ("input".to_string(), Value::UInt(live.input.into())),
            ("speed".to_string(), Value::UInt(live.speed.into())),
            ("eq".to_string(), Value::UInt(live.eq.into())),
            ("bias".to_string(), Value::UInt(live.bias.into())),
            ("tape_type".to_string(), Value::UInt(live.tape_type.into())),
            (
                "modulation".to_string(),
                Value::UInt(live.modulation.into()),
            ),
            ("hiss".to_string(), Value::UInt(live.hiss.into())),
            ("output".to_string(), Value::UInt(live.output.into())),
            (
                "meter_select".to_string(),
                Value::UInt(target_meter_select.into()),
            ),
            ("linked".to_string(), Value::UInt(live.linked.into())),
        ]);
        let packet = protocol.encode_set_named(REEL_RTT_SET_REQUEST, &values)?;
        if packet.len() != REEL_RTT_SET_PACKET_LEN {
            return Err(ReelRttError::BodyTooShort(
                packet.len(),
                REEL_RTT_SET_PACKET_LEN,
            ));
        }
        Ok((packet, vec!["meter_select".to_string()]))
    }

    fn check_min(data: &[u8], min: usize) -> Result<&[u8], ReelRttError> {
        if data.len() < min {
            Err(ReelRttError::BodyTooShort(data.len(), min))
        } else {
            Ok(data)
        }
    }

    fn validate_ranges(body: &[u8]) -> Result<(), ReelRttError> {
        Self::check("enabled", body[0], 1)?;
        Self::check("input", body[1], 100)?;
        Self::check("speed", body[2], 1)?;
        Self::check("eq", body[3], 1)?;
        Self::check("bias", body[4], 2)?;
        Self::check("tape_type", body[5], 3)?;
        Self::check("modulation", body[6], 20)?;
        Self::check("hiss", body[7], 20)?;
        Self::check("output", body[8], 100)?;
        Self::check("meter_select", body[9], 1)?;
        Self::check("linked", body[10], 1)?;
        Ok(())
    }

    fn validate_set_fields(f: [u8; 10]) -> Result<(), ReelRttError> {
        Self::check("input", f[0], 100)?;
        Self::check("speed", f[1], 1)?;
        Self::check("eq", f[2], 1)?;
        Self::check("bias", f[3], 2)?;
        Self::check("tape_type", f[4], 3)?;
        Self::check("modulation", f[5], 20)?;
        Self::check("hiss", f[6], 20)?;
        Self::check("output", f[7], 100)?;
        Self::check("meter_select", f[8], 1)?;
        Self::check("linked", f[9], 1)?;
        Ok(())
    }

    fn check(field: &'static str, value: u8, max: u8) -> Result<(), ReelRttError> {
        if value > max {
            Err(ReelRttError::OutOfRange { field, value })
        } else {
            Ok(())
        }
    }

    const GET_CMD: u32 = REEL_RTT_GET_CMD;
    const GET_EXT2: u32 = REEL_RTT_GET_EXT2;
    const GET_EXT3: u32 = REEL_RTT_GET_EXT3;
}

fn strip_report_id(report: &[u8]) -> &[u8] {
    if report.len() > 1
        && report[0] == 0x00
        && matches!(report[1], 0x70 | 0x74 | 0x75 | 0x73 | 0x83)
    {
        &report[1..]
    } else {
        report
    }
}
