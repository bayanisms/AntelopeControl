//! HID packet framing for Discrete control protocol.
//!
//! Observed on-wire shapes (from ManagerServer logs):
//! - GET:  `0x74 | seq | ext2 | ext3`
//! - RSP:  `0x75 | seq | ext2 | ext3 | payload...`
//! - SET:  `0x70 | len | ext2 | ext3 | payload_id | nparams | field_bytes...`
//! - CYC:  `0x73 | status_payload...` and `0x83 | afx_meters...`
//!
//! Framing details are reverse-engineered and may need live HID tuning.

mod codec;
mod commands;
mod framing;
mod get_response;
mod reel;
mod tb_latency;

pub use codec::{ProtoError, Protocol};
pub use framing::*;
pub use get_response::{OfflineGetError, OfflineGetResponse, MAX_OFFLINE_GET_BYTES};
pub use reel::{
    ReelRttError, ReelToReel, ReelToReelGetState, ReelToReelSetState, REEL_RTT_GET_REQUEST,
    REEL_RTT_SET_REQUEST, REEL_RTT_TYPE_ID,
};
pub use tb_latency::TbLatencyError;

pub const CMD_SET: u8 = 0x70;
pub const CMD_GET: u8 = 0x74;
pub const CMD_GET_RSP: u8 = 0x75;
pub const CMD_STATUS: u8 = 0x73;
pub const CMD_AFX_METERS: u8 = 0x83;
pub mod addressing;
