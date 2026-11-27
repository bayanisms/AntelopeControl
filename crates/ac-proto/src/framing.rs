use crate::{CMD_AFX_METERS, CMD_GET, CMD_GET_RSP, CMD_SET, CMD_STATUS};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("empty packet")]
    Empty,
    #[error("packet too short for header")]
    TooShort,
    #[error("unexpected command 0x{0:02X}")]
    UnexpectedCmd(u8),
    #[error("logical packet is {actual} bytes, larger than output report size {report_size}")]
    OutputReportTooSmall { actual: usize, report_size: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    /// Host → device parameter write.
    Set {
        ext2: u8,
        ext3: u8,
        payload_id: u8,
        nparams: u8,
        body: Vec<u8>,
    },
    /// Host → device query.
    Get { seq: u8, ext2: u8, ext3: u8 },
    /// Device → host query response.
    GetResponse {
        seq: u8,
        ext2: u8,
        ext3: u8,
        /// Full words are needed to detect rejection flags and address aliases.
        raw_header: [u32; 4],
        body: Vec<u8>,
    },
    /// Cyclic main status / meters (0x73).
    Status { body: Vec<u8> },
    /// Cyclic AFX meters (0x83).
    AfxMeters { body: Vec<u8> },
    /// Unknown / pass-through.
    Raw(Vec<u8>),
}

/// Encode a SET request in the unpadded format constructed by the stock
/// ManagerServer `RequestStruct`.
///
/// The first 16 bytes are four packed little-endian `c_uint32` values:
/// report ID, request length, ext2, and ext3. The payload packs `payload_id`
/// into the low six bits of its first byte. `nparams` occupies the high two
/// bits and is derived by the stock `Payload` builder from encoded body size.
/// HID transport padding remains intentionally outside this function.
pub fn encode_set(ext2: u8, ext3: u8, payload_id: u8, body: &[u8]) -> Vec<u8> {
    let has_nbytes = body.len() >= 4;
    let nparams = if body.is_empty() || has_nbytes {
        3
    } else {
        (body.len() - 1) as u8
    };
    let payload_len = 1 + usize::from(has_nbytes) + body.len();
    let mut pkt = Vec::with_capacity(16 + payload_len);
    pkt.extend_from_slice(&(CMD_SET as u32).to_le_bytes());
    pkt.extend_from_slice(&((16 + payload_len) as u32).to_le_bytes());
    pkt.extend_from_slice(&(ext2 as u32).to_le_bytes());
    pkt.extend_from_slice(&(ext3 as u32).to_le_bytes());
    pkt.push((payload_id & 0x3f) | (nparams << 6));
    if has_nbytes {
        pkt.push(body.len() as u8);
    }
    pkt.extend_from_slice(body);
    pkt
}

/// Encode a GET request in the stock ManagerServer `RequestStruct` format.
/// The current application mode uses a constant 16-byte request length rather
/// than a sequence counter.
pub fn encode_get(request_len: u8, ext2: u8, ext3: u8) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(16);
    pkt.extend_from_slice(&(CMD_GET as u32).to_le_bytes());
    pkt.extend_from_slice(&(request_len as u32).to_le_bytes());
    pkt.extend_from_slice(&(ext2 as u32).to_le_bytes());
    pkt.extend_from_slice(&(ext3 as u32).to_le_bytes());
    pkt
}

/// Pad an already encoded logical request to the descriptor-reported HID
/// output size. This is an offline byte-construction helper; it performs no I/O.
pub fn pad_output_report(logical: &[u8], report_size: usize) -> Result<Vec<u8>, FrameError> {
    if logical.len() > report_size {
        return Err(FrameError::OutputReportTooSmall {
            actual: logical.len(),
            report_size,
        });
    }
    let mut report = vec![0; report_size];
    report[..logical.len()].copy_from_slice(logical);
    Ok(report)
}

pub fn decode_packet(data: &[u8]) -> Result<Packet, FrameError> {
    if data.is_empty() {
        return Err(FrameError::Empty);
    }
    // Some HID stacks prefix a report ID byte. If first byte is 0x00 and second is a known cmd, skip it.
    let data = if data.len() > 1 && data[0] == 0x00 && is_cmd(data[1]) {
        &data[1..]
    } else {
        data
    };
    match data[0] {
        CMD_SET => {
            let header = structured_header(data).ok_or(FrameError::TooShort)?;
            let data = declared_packet(data, header.1);
            if data.len() < 17 {
                return Err(FrameError::TooShort);
            }
            let payload = &data[16..];
            let payload_id = payload[0] & 0x3f;
            let nparams = payload[0] >> 6;
            let body_offset = if nparams == 3 { 2 } else { 1 };
            if payload.len() < body_offset {
                return Err(FrameError::TooShort);
            }
            let body_len = if nparams == 3 {
                usize::from(payload[1])
            } else {
                payload.len() - body_offset
            };
            if payload.len() < body_offset + body_len {
                return Err(FrameError::TooShort);
            }
            Ok(Packet::Set {
                ext2: header.2 as u8,
                ext3: header.3 as u8,
                payload_id,
                nparams,
                body: payload[body_offset..body_offset + body_len].to_vec(),
            })
        }
        CMD_GET => {
            let header = structured_header(data).ok_or(FrameError::TooShort)?;
            Ok(Packet::Get {
                seq: header.1 as u8,
                ext2: header.2 as u8,
                ext3: header.3 as u8,
            })
        }
        CMD_GET_RSP => {
            let header = structured_header(data).ok_or(FrameError::TooShort)?;
            // Stock ManagerServer GET responses use a constant declared_len of 16
            // (the header size). The body extends past 16 bytes, so we must
            // preserve the full report data beyond the header boundary.
            // The declared_len field is metadata, not a body-length hint for RSPs.
            if data.len() < 16 {
                return Err(FrameError::TooShort);
            }
            Ok(Packet::GetResponse {
                seq: header.1 as u8,
                ext2: header.2 as u8,
                ext3: header.3 as u8,
                raw_header: [header.0, header.1, header.2, header.3],
                body: data[16..].to_vec(),
            })
        }
        CMD_STATUS => Ok(Packet::Status {
            body: data[1..].to_vec(),
        }),
        CMD_AFX_METERS => Ok(Packet::AfxMeters {
            body: data[1..].to_vec(),
        }),
        _ => Ok(Packet::Raw(data.to_vec())),
    }
}

fn structured_header(data: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let fields = data.get(..16)?;
    Some((
        u32::from_le_bytes(fields[0..4].try_into().ok()?),
        u32::from_le_bytes(fields[4..8].try_into().ok()?),
        u32::from_le_bytes(fields[8..12].try_into().ok()?),
        u32::from_le_bytes(fields[12..16].try_into().ok()?),
    ))
}

fn declared_packet(data: &[u8], declared_len: u32) -> &[u8] {
    usize::try_from(declared_len)
        .ok()
        .filter(|len| *len >= 16 && *len <= data.len())
        .and_then(|len| data.get(..len))
        .unwrap_or(data)
}

fn is_cmd(b: u8) -> bool {
    matches!(
        b,
        CMD_SET | CMD_GET | CMD_GET_RSP | CMD_STATUS | CMD_AFX_METERS
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_volume_payload_header_matches_stock_bit_layout() {
        let pkt = encode_set(0, 0, 0x07, &[0x01, 0x5F]);
        assert_eq!(pkt.len(), 0x13);
        assert_eq!(pkt[16], 0x47);
        assert_eq!(&pkt[17..], &[0x01, 0x5F]);
    }

    #[test]
    fn stock_set_volume_uses_decompiled_32bit_request_header() {
        let pkt = encode_set(0, 0, 0x07, &[0x01, 0x5F]);
        assert_eq!(
            pkt,
            vec![
                0x70, 0x00, 0x00, 0x00, // report_id: c_uint32
                0x13, 0x00, 0x00, 0x00, // packet length: 16-byte header + 3-byte payload
                0x00, 0x00, 0x00, 0x00, // ext2: c_uint32
                0x00, 0x00, 0x00, 0x00, // ext3: c_uint32
                0x47, // payload_id=7 (low 6 bits), nparams=1 (high 2 bits)
                0x01, 0x5F,
            ]
        );
    }

    #[test]
    fn set_mixer_uses_extended_payload_count() {
        let pkt = encode_set(0, 0, 0x14, &[0x01, 0x02, 0x7F, 0x3F]);
        assert_eq!(pkt.len(), 0x16);
        assert_eq!(&pkt[16..], &[0xD4, 0x04, 0x01, 0x02, 0x7F, 0x3F]);
    }

    #[test]
    fn empty_set_body_uses_the_stock_two_bit_negative_one_encoding() {
        let pkt = encode_set(0, 0, 0x01, &[]);
        assert_eq!(pkt.len(), 0x11);
        assert_eq!(pkt[16], 0xC1);
    }

    #[test]
    fn output_report_padding_matches_the_live_320_byte_descriptor() {
        let logical = vec![0x70, 0x01, 0x02, 0x03];
        let padded = pad_output_report(&logical, 320).unwrap();

        assert_eq!(padded.len(), 320);
        assert_eq!(&padded[..4], logical);
        assert!(padded[4..].iter().all(|byte| *byte == 0));
        assert!(pad_output_report(&vec![0; 321], 320).is_err());
    }

    #[test]
    fn get_request_uses_decompiled_32bit_request_header() {
        let pkt = encode_get(0x10, 3, 7);
        assert_eq!(
            pkt,
            vec![
                0x74, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x07, 0x00,
                0x00, 0x00,
            ]
        );
    }

    #[test]
    fn structured_get_response_uses_the_sixteen_byte_header_boundary() {
        let response = [
            0x75, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x07, 0x00,
            0x00, 0x00, 0xAA, 0xBB,
        ];

        assert_eq!(
            decode_packet(&response).unwrap(),
            Packet::GetResponse {
                seq: 0x12,
                ext2: 0x03,
                ext3: 0x07,
                raw_header: [0x75, 0x12, 0x03, 0x07],
                body: vec![0xAA, 0xBB],
            }
        );
    }
}
