use crate::hid::{open_discrete4_observer, DeviceInfo, HidError, ReadOnlyHidTransport};
use ac_proto::Protocol;
use ac_schema::bitpack::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use thiserror::Error;

pub const MAIN_STATUS_BODY_LEN: usize = 228;
pub const CYCLIC_HEADER_LEN: usize = 16;
pub const MAIN_STATUS_REPORT_LEN: usize = MAIN_STATUS_BODY_LEN + CYCLIC_HEADER_LEN;
pub const AFX_METERS_BODY_LEN: usize = 304;
pub const AFX_METERS_REPORT_LEN: usize = AFX_METERS_BODY_LEN + CYCLIC_HEADER_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CyclicReportKind {
    MainStatus,
    AfxMeters,
}

#[derive(Debug, Error)]
pub enum ObserverError {
    #[error(transparent)]
    Hid(#[from] HidError),
    #[error(transparent)]
    Proto(#[from] ac_proto::ProtoError),
    #[error("unexpected cyclic command 0x{0:02X}")]
    UnexpectedCommand(u8),
    #[error("invalid 0x73 report length {actual}; expected {expected} bytes")]
    InvalidMainStatusLength { actual: usize, expected: usize },
    #[error("invalid 0x83 report length {actual}; expected {expected} bytes")]
    InvalidAfxMetersLength { actual: usize, expected: usize },
}

pub fn validate_cyclic_report(raw: &[u8]) -> Result<CyclicReportKind, ObserverError> {
    match strip_report_id(raw).first().copied() {
        Some(0x73) => {
            split_main_status_report(raw)?;
            Ok(CyclicReportKind::MainStatus)
        }
        Some(0x83) => {
            split_afx_meters_report(raw)?;
            Ok(CyclicReportKind::AfxMeters)
        }
        Some(command) => Err(ObserverError::UnexpectedCommand(command)),
        None => Err(ObserverError::UnexpectedCommand(0)),
    }
}

fn split_main_status_report(raw: &[u8]) -> Result<(&[u8], &[u8]), ObserverError> {
    let report = strip_report_id(raw);
    let command = report
        .first()
        .copied()
        .ok_or(ObserverError::UnexpectedCommand(0))?;
    if command != 0x73 {
        return Err(ObserverError::UnexpectedCommand(command));
    }
    if report.len() == MAIN_STATUS_BODY_LEN + 1 {
        return Ok((&report[1..], &[]));
    }
    if report.len() < MAIN_STATUS_REPORT_LEN {
        return Err(ObserverError::InvalidMainStatusLength {
            actual: report.len(),
            expected: MAIN_STATUS_REPORT_LEN,
        });
    }
    Ok((
        &report[CYCLIC_HEADER_LEN..MAIN_STATUS_REPORT_LEN],
        &report[MAIN_STATUS_REPORT_LEN..],
    ))
}

fn split_afx_meters_report(raw: &[u8]) -> Result<(&[u8], &[u8]), ObserverError> {
    let report = strip_report_id(raw);
    let command = report
        .first()
        .copied()
        .ok_or(ObserverError::UnexpectedCommand(0))?;
    if command != 0x83 {
        return Err(ObserverError::UnexpectedCommand(command));
    }
    if report.len() == AFX_METERS_BODY_LEN + 1 {
        return Ok((&report[1..], &[]));
    }
    if report.len() < AFX_METERS_REPORT_LEN {
        return Err(ObserverError::InvalidAfxMetersLength {
            actual: report.len(),
            expected: AFX_METERS_REPORT_LEN,
        });
    }
    Ok((
        &report[CYCLIC_HEADER_LEN..AFX_METERS_REPORT_LEN],
        &report[AFX_METERS_REPORT_LEN..],
    ))
}

fn strip_report_id(raw: &[u8]) -> &[u8] {
    if raw.len() > 1 && raw[0] == 0 && matches!(raw[1], 0x73 | 0x83) {
        &raw[1..]
    } else {
        raw
    }
}

// Stock IncomingReport.HeaderStruct is four packed uint32 words (cmd, seq,
// ext2, ext3). The offline compact codec takes cmd+body instead.
fn decode_main_body(
    protocol: &Protocol,
    body: &[u8],
) -> Result<BTreeMap<String, Value>, ObserverError> {
    let mut compact = Vec::with_capacity(body.len() + 1);
    compact.push(0x73);
    compact.extend_from_slice(body);
    Ok(protocol.decode_status_0x73(&compact)?)
}

#[derive(Debug, Clone)]
pub struct MainStatusEvent {
    pub raw: Vec<u8>,
    pub decoded: BTreeMap<String, Value>,
    /// Bytes delivered by HID after the schema-defined 0x73 prefix. They are
    /// preserved for qualification and never interpreted optimistically.
    pub unmodeled_trailing: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct AfxMetersEvent {
    pub raw: Vec<u8>,
    /// Exact 304-byte schema-declared payload. Semantics remain intentionally opaque.
    pub schema_data: Vec<u8>,
    /// Bytes delivered after the 0x83 schema prefix, preserved without interpretation.
    pub unmodeled_trailing: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum CyclicEvent {
    MainStatus(MainStatusEvent),
    AfxMeters(AfxMetersEvent),
}

/// Classify and decode one raw input frame as a cyclic 0x73/0x83 event.
///
/// Public seam for single-owner transports that must both serve transactions
/// and monitor unsolicited cyclic frames on the same HID endpoint: any frame
/// that is not a well-formed cyclic report is rejected with a typed error so
/// callers can discard stale responses without a second reader.
pub fn decode_cyclic_event(protocol: &Protocol, raw: &[u8]) -> Result<CyclicEvent, ObserverError> {
    match validate_cyclic_report(raw)? {
        CyclicReportKind::MainStatus => {
            let (normalized, trailing) = split_main_status_report(raw)?;
            Ok(CyclicEvent::MainStatus(MainStatusEvent {
                raw: raw.to_vec(),
                decoded: decode_main_body(protocol, normalized)?,
                unmodeled_trailing: trailing.to_vec(),
            }))
        }
        CyclicReportKind::AfxMeters => {
            let (normalized, trailing) = split_afx_meters_report(raw)?;
            Ok(CyclicEvent::AfxMeters(AfxMetersEvent {
                raw: raw.to_vec(),
                schema_data: normalized.to_vec(),
                unmodeled_trailing: trailing.to_vec(),
            }))
        }
    }
}

pub struct DiscreteObserver {
    protocol: Protocol,
    transport: ReadOnlyHidTransport,
}

impl DiscreteObserver {
    pub fn connect_exact(
        report_format: impl AsRef<Path>,
        serial: &str,
        usage: u16,
    ) -> Result<Self, ObserverError> {
        Ok(Self {
            protocol: Protocol::load(report_format)?,
            transport: open_discrete4_observer(serial, usage)?,
        })
    }

    pub fn device_info(&self) -> &DeviceInfo {
        self.transport.info()
    }

    pub fn poll_main_status(
        &self,
        timeout: Duration,
    ) -> Result<Option<MainStatusEvent>, ObserverError> {
        let Some(raw) = self.transport.read_timeout(timeout)? else {
            return Ok(None);
        };
        let (normalized, trailing) = split_main_status_report(&raw)?;
        let decoded = decode_main_body(&self.protocol, normalized)?;
        let unmodeled_trailing = trailing.to_vec();
        Ok(Some(MainStatusEvent {
            raw,
            decoded,
            unmodeled_trailing,
        }))
    }

    pub fn poll_cyclic(&self, timeout: Duration) -> Result<Option<CyclicEvent>, ObserverError> {
        let Some(raw) = self.transport.read_timeout(timeout)? else {
            return Ok(None);
        };
        decode_cyclic_event(&self.protocol, &raw).map(Some)
    }
}

#[cfg(test)]
mod golden_tests {
    use super::*;

    #[test]
    fn stock_1_9_22_capture_qualifies_both_cyclic_prefixes_and_preserves_tails() {
        let capture =
            include_str!("../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl");
        let reports: Vec<Vec<u8>> = capture
            .lines()
            .skip(1)
            .map(|line| {
                let row: serde_json::Value = serde_json::from_str(line).unwrap();
                hex::decode(row["hex"].as_str().unwrap()).unwrap()
            })
            .collect();
        let main = reports
            .iter()
            .find(|raw| raw.first() == Some(&0x73))
            .unwrap();
        let afx = reports
            .iter()
            .find(|raw| raw.first() == Some(&0x83))
            .unwrap();

        assert_eq!(main.len(), 320);
        assert_eq!(
            validate_cyclic_report(main).unwrap(),
            CyclicReportKind::MainStatus
        );
        assert_eq!(
            validate_cyclic_report(afx).unwrap(),
            CyclicReportKind::AfxMeters
        );
        let (afx_schema_prefix, afx_trailing) = split_afx_meters_report(afx).unwrap();
        assert_eq!(afx_schema_prefix.len(), AFX_METERS_BODY_LEN);
        assert_eq!(afx_schema_prefix[0], 0x60);
        assert_eq!(afx_schema_prefix[..32], [0x60; 32]);
        assert_eq!(afx_trailing.len(), 0);
        let (schema_prefix, trailing) = split_main_status_report(main).unwrap();
        assert_eq!(schema_prefix.len(), MAIN_STATUS_BODY_LEN);
        assert_eq!(trailing.len(), 76);

        let protocol = Protocol::load(crate::default_report_format_path()).unwrap();
        let CyclicEvent::AfxMeters(event) = decode_cyclic_event(&protocol, afx).unwrap() else {
            panic!("expected opaque AFX meter event");
        };
        assert_eq!(event.schema_data.len(), AFX_METERS_BODY_LEN);
        assert_eq!(event.schema_data[..32], [0x60; 32]);
        assert_eq!(event.unmodeled_trailing.len(), 0);
        assert_eq!(event.raw, *afx);

        let decoded = decode_main_body(&protocol, schema_prefix).unwrap();
        assert_eq!(decoded.get("power_on"), Some(&Value::UInt(1)));
        let stock: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/cyclic_stock_decoding_1.9.22.json"
        ))
        .unwrap();
        let expected = stock["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["command"] == 0x73)
            .unwrap();
        // Value's serde shape is tagged; compare through scalar/array conversion below.
        fn plain(v: &Value) -> serde_json::Value {
            match v {
                Value::UInt(n) => serde_json::json!(n),
                Value::Int(n) => serde_json::json!(n),
                Value::Float(n) => serde_json::json!(n),
                Value::Array(a) => serde_json::Value::Array(a.iter().map(plain).collect()),
                Value::Object(o) => serde_json::json!(o
                    .iter()
                    .map(|(k, v)| (k.clone(), plain(v)))
                    .collect::<BTreeMap<_, _>>()),
            }
        }
        assert_eq!(
            serde_json::json!(decoded
                .iter()
                .map(|(k, v)| (k.clone(), plain(v)))
                .collect::<BTreeMap<_, _>>()),
            expected["decoded"]["contents"]
        );
        assert_eq!(decoded.len(), 49);
        assert!(matches!(
            decoded.get("preamp_gains"),
            Some(Value::Array(values)) if values.len() == 4
        ));
    }
}
