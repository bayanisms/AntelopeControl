//! Offline stock macOS/x86_64 AFX2DAW control framing, not HID framing.
//! Pure byte/JSON operations only; no pipe creation, listeners or device I/O.
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

pub const HEADER_BYTES: usize = 5;
pub const CONTROL_EVENT: u8 = 4;
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("control frame needs a five-byte header")]
    Header,
    #[error("control payload exceeds the offline endpoint limit")]
    TooLarge,
    #[error("control frame length does not match exactly one complete message")]
    Length,
    #[error("unexpected event type for this endpoint")]
    EventType,
    #[error("control command must be UTF-8")]
    Utf8,
    #[error("unsupported offline command or invalid arguments")]
    Command,
    #[error("channel must be a canonical decimal dedicated strip ID (4..35)")]
    Channel,
    #[error("settings JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum StockCommand {
    Ping,
    Close,
    GetSplitInfo,
    GetAllParameters,
    GetDialogConf,
    GetAfxChannel { posix: bool },
    GetAfxPair { posix: bool },
    PutAfxChannel { strip: u8 },
    PutAfxPair { strip: u8 },
    GetSettings { strip: u8 },
    SetSettings { strip: u8, memento: Value },
}

fn channel(value: Option<&str>) -> Result<u8, WireError> {
    let raw = value.ok_or(WireError::Channel)?;
    let number: u8 = raw.parse().map_err(|_| WireError::Channel)?;
    if !(4..=35).contains(&number) || number.to_string() != raw {
        return Err(WireError::Channel);
    }
    Ok(number)
}

/// Stock's @IB struct on macOS/x86_64 is little-endian u32 payload length
/// followed by one event byte, with no trailing alignment padding. This decoder
/// deliberately rejects concatenation, non-control events and unsupported verbs.
pub fn decode_control_frame(frame: &[u8]) -> Result<StockCommand, WireError> {
    let payload = decode_payload(frame, CONTROL_EVENT)?;
    let text = std::str::from_utf8(payload).map_err(|_| WireError::Utf8)?;
    decode_control_text(text)
}

/// Shared bounded envelope validation. Event IDs are checked without masking.
pub(super) fn decode_payload(frame: &[u8], event: u8) -> Result<&[u8], WireError> {
    decode_payload_with_limit(frame, event, MAX_PAYLOAD_BYTES)
}

pub(super) fn decode_payload_with_limit(
    frame: &[u8],
    event: u8,
    limit: usize,
) -> Result<&[u8], WireError> {
    if frame.len() < HEADER_BYTES {
        return Err(WireError::Header);
    }
    let length = u32::from_le_bytes(frame[..4].try_into().expect("checked header")) as usize;
    if length > limit {
        return Err(WireError::TooLarge);
    }
    if frame.len() != HEADER_BYTES + length {
        return Err(WireError::Length);
    }
    if frame[4] != event {
        return Err(WireError::EventType);
    }
    Ok(&frame[HEADER_BYTES..])
}

fn decode_control_text(text: &str) -> Result<StockCommand, WireError> {
    // Stock uses split(' ', 2), not split_whitespace: settings JSON is one
    // untouched final argument even when it includes spaces or newlines.
    let mut fields = text.splitn(3, ' ');
    let verb = fields.next().ok_or(WireError::Command)?;
    let first = fields.next();
    let rest = fields.next();
    match (verb, first, rest) {
        ("ping", None, None) => Ok(StockCommand::Ping),
        ("close", None, None) => Ok(StockCommand::Close),
        ("get_split_info", None, None) => Ok(StockCommand::GetSplitInfo),
        ("get_all_parameters", None, None) => Ok(StockCommand::GetAllParameters),
        ("get_dialog_conf", None, None) => Ok(StockCommand::GetDialogConf),
        ("get_afx_channel" | "get_afx_pair", None | Some("posix"), None) => {
            let posix = first.is_some();
            if verb == "get_afx_channel" {
                Ok(StockCommand::GetAfxChannel { posix })
            } else {
                Ok(StockCommand::GetAfxPair { posix })
            }
        }
        ("put_afx_channel", _, None) => Ok(StockCommand::PutAfxChannel {
            strip: channel(first)?,
        }),
        ("put_afx_pair", _, None) => Ok(StockCommand::PutAfxPair {
            strip: channel(first)?,
        }),
        ("get_settings", _, None) => Ok(StockCommand::GetSettings {
            strip: channel(first)?,
        }),
        ("set_settings", _, Some(settings)) => Ok(StockCommand::SetSettings {
            strip: channel(first)?,
            memento: serde_json::from_str(settings)?,
        }),
        _ => Err(WireError::Command),
    }
}

/// Panel-side tunnel probe: event 64 carries JSON {"command":"ping"}; the
/// response is a control-event byte 1. No other tunnel/UI command is dispatched.
pub fn decode_tunnel_ping_frame(frame: &[u8]) -> Result<(), WireError> {
    let payload = decode_payload(frame, 64)?;
    let command: Value = serde_json::from_slice(payload)?;
    if command != serde_json::json!({"command":"ping"}) {
        return Err(WireError::Command);
    }
    Ok(())
}

/// Construct a synthetic control reply in memory. Never sends the resulting
/// bytes anywhere, and does not encode any hardware report or command.
pub fn encode_control_reply(payload: &[u8]) -> Result<Vec<u8>, WireError> {
    encode_reply_with_limit(payload, MAX_PAYLOAD_BYTES)
}

pub(super) fn encode_reply_with_limit(payload: &[u8], limit: usize) -> Result<Vec<u8>, WireError> {
    if payload.len() > limit {
        return Err(WireError::TooLarge);
    }
    let mut result = Vec::with_capacity(HEADER_BYTES + payload.len());
    result.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    result.push(CONTROL_EVENT);
    result.extend_from_slice(payload);
    Ok(result)
}

impl StockCommand {
    pub(super) fn reply_limit(&self) -> usize {
        if matches!(self, Self::GetAllParameters) {
            super::metadata::MAX_CATALOG_BYTES
        } else {
            MAX_PAYLOAD_BYTES
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(text: &str) -> Vec<u8> {
        encode_control_reply(text.as_bytes()).unwrap()
    }

    #[test]
    fn five_byte_header_matches_stock_native_struct_without_trailing_padding() {
        assert_eq!(frame("ping"), [4, 0, 0, 0, 4, b'p', b'i', b'n', b'g']);
        assert_eq!(
            decode_control_frame(&frame("ping")).unwrap(),
            StockCommand::Ping
        );
        assert_eq!(encode_control_reply(&[1]).unwrap(), [1, 0, 0, 0, 4, 1]);
    }

    #[test]
    fn parses_only_explicit_supported_control_verbs_and_exact_channel_addresses() {
        for (text, expected) in [
            ("close", StockCommand::Close),
            ("get_split_info", StockCommand::GetSplitInfo),
            ("get_all_parameters", StockCommand::GetAllParameters),
            ("get_dialog_conf", StockCommand::GetDialogConf),
            (
                "get_afx_channel",
                StockCommand::GetAfxChannel { posix: false },
            ),
            (
                "get_afx_pair posix",
                StockCommand::GetAfxPair { posix: true },
            ),
            (
                "put_afx_channel 35",
                StockCommand::PutAfxChannel { strip: 35 },
            ),
            ("put_afx_pair 4", StockCommand::PutAfxPair { strip: 4 }),
            ("get_settings 34", StockCommand::GetSettings { strip: 34 }),
        ] {
            assert_eq!(decode_control_frame(&frame(text)).unwrap(), expected);
        }
        for text in [
            "get_daw_mode",
            "get_split_info ",
            "get_all_parameters 4",
            "get_dialog_conf 0",
            "load_session abc",
            "close_panel",
            "run_memtest",
            "_cmd_ping",
            "ping ",
            "get_afx_pair POSIX",
            "get_afx_pair posix extra",
            "put_afx_channel -1",
            "get_settings 3",
            "get_settings 36",
            "get_settings 260",
            "get_settings 04",
            "get_settings +4",
            "put_afx_channel 4 extra",
        ] {
            assert!(decode_control_frame(&frame(text)).is_err(), "{text}");
        }
    }

    #[test]
    fn retains_settings_json_spaces_unicode_and_opaque_metadata() {
        let text = "set_settings 4 {\"effects\": [], \"VERSION\": \"1.1.0\", \"note\": \"two spaces:  é\"}";
        let command = decode_control_frame(&frame(text)).unwrap();
        assert_eq!(
            command,
            StockCommand::SetSettings {
                strip: 4,
                memento: serde_json::json!({"effects":[], "VERSION":"1.1.0", "note":"two spaces:  é"})
            }
        );
        for text in [
            "set_settings 4",
            "set_settings 4 {",
            "set_settings 4 {} garbage",
            "set_settings 4 {\"x\": NaN}",
        ] {
            assert!(decode_control_frame(&frame(text)).is_err());
        }
    }

    #[test]
    fn rejects_partial_extra_huge_non_control_or_invalid_utf8_frames() {
        let good = frame("ping");
        for stop in 0..good.len() {
            assert!(decode_control_frame(&good[..stop]).is_err());
        }
        let mut extra = good.clone();
        extra.push(0);
        assert!(matches!(
            decode_control_frame(&extra),
            Err(WireError::Length)
        ));
        let joined = [good.clone(), good.clone()].concat();
        assert!(decode_control_frame(&joined).is_err());
        for event in [0, 1, 2, 32, 64, 0x84, 255] {
            let mut bad = good.clone();
            bad[4] = event;
            assert!(matches!(
                decode_control_frame(&bad),
                Err(WireError::EventType)
            ));
        }
        let mut huge = good;
        huge[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            decode_control_frame(&huge),
            Err(WireError::TooLarge)
        ));
        assert!(matches!(
            decode_control_frame(&[1, 0, 0, 0, 4, 255]),
            Err(WireError::Utf8)
        ));
        assert!(matches!(
            encode_control_reply(&vec![0; MAX_PAYLOAD_BYTES + 1]),
            Err(WireError::TooLarge)
        ));
    }
}
