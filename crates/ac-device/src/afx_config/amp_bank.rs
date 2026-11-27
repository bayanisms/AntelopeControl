//! Type-3 amp banks: automatic reads map qualified IDs 0/1. Explicit candidate
//! selection covers four records; loaded IDs 2/3 remain hardware-unqualified.
use crate::{validate_hydration_get_report, HidError, QualificationIo};
use ac_proto::Protocol;
use ac_schema::FieldType;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use thiserror::Error;

pub const REQUEST: &str = "get_guitar_amp_configs";
pub const HYDRATION_KEY: &str = "get_guitar_amp_configs#loaded_bank";
const NAMES: [&str; 17] = [
    "enabled", "model", "gain", "bass", "mid", "midfreq", "treble", "density", "presence",
    "volume", "boost", "mode1", "mode2", "mode3", "mode4", "mode5", "level",
];

#[derive(Debug, Error)]
pub enum AmpBankError {
    #[error(transparent)]
    Transport(#[from] HidError),
    #[error("amp-bank short GET transmission: {0}/320")]
    ShortWrite(usize),
    #[error("amp-bank GET: {0}")]
    Invalid(String),
}

#[derive(Debug)]
pub struct AmpBankReply {
    pub records: [BTreeMap<String, Value>; 2],
    pub raw_response: Vec<u8>,
}

pub fn validate_schema(protocol: &Protocol) -> Result<(), AmpBankError> {
    let spec = protocol
        .request_spec(REQUEST)
        .map_err(|e| AmpBankError::Invalid(e.to_string()))?;
    let params = spec
        .params
        .as_ref()
        .ok_or_else(|| AmpBankError::Invalid("missing params".into()))?;
    let returns = spec
        .returns
        .as_ref()
        .ok_or_else(|| AmpBankError::Invalid("missing returns".into()))?;
    let id = params.fields.first().and_then(|f| f.as_simple());
    let good_fields = returns.fields.len() == NAMES.len()
        && returns
            .fields
            .iter()
            .zip(NAMES)
            .enumerate()
            .all(|(index, (field, name))| {
                field.as_simple().is_some_and(|field| {
                    field.name == name
                        && match field.ty {
                            FieldType::UInt { bits: 8 } => index < 16,
                            FieldType::Int { bits: 8 } => index == 16,
                            _ => false,
                        }
                })
            });
    if spec.header.report_id.as_deref() != Some("0x74")
        || spec.header.ext2 != 7
        || spec.header.ext3 != 3
        || params.payload_id.is_some()
        || params.fields.len() != 1
        || !id.is_some_and(|id| id.name == "id" && matches!(id.ty, FieldType::UInt { bits: 8 }))
        || returns.count != Some(1)
        || !good_fields
    {
        return Err(AmpBankError::Invalid(
            "stock amp schema differs from the qualified layout".into(),
        ));
    }
    Ok(())
}

/// Explicit loaded-bank profile. This does not change startup eligibility.
pub fn explicit_report(protocol: &Protocol, loaded_instance: u8) -> Result<Vec<u8>, AmpBankError> {
    validate_schema(protocol)?;
    if loaded_instance >= 4 {
        return Err(AmpBankError::Invalid(
            "amp instance outside four-record device profile".into(),
        ));
    }
    let mut report: Vec<_> = [0x74_u32, 17, 7, 0x8000_0003]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    report.push(loaded_instance);
    report.resize(320, 0);
    Ok(report)
}
pub fn report(protocol: &Protocol, loaded_instance: u8) -> Result<Vec<u8>, AmpBankError> {
    if loaded_instance > 1 {
        return Err(AmpBankError::Invalid(
            "only loaded amp IDs 0/1 are qualified for automatic hydration".into(),
        ));
    }
    let report = explicit_report(protocol, loaded_instance)?;
    validate_hydration_get_report(&report)?;
    Ok(report)
}

/// Exact captured identity and length; no header rewriting, report-ID removal,
/// padding repair, or interpretation of the unused bank bytes.
pub fn decode(protocol: &Protocol, raw: &[u8]) -> Result<AmpBankReply, AmpBankError> {
    validate_schema(protocol)?;
    if raw.len() != 320 {
        return Err(AmpBankError::Invalid(
            "expected exact 320-byte amp-bank reply".into(),
        ));
    }
    let header: Vec<_> = raw[..16]
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    if header != [0x75, 17, 7, 0x8000_0003] {
        return Err(AmpBankError::Invalid(
            "rejected or unexpected amp-bank reply identity".into(),
        ));
    }
    let records = std::array::from_fn(|instance| {
        NAMES
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let byte = raw[16 + instance * 17 + i];
                let value = if i == 16 {
                    Value::from(byte as i8)
                } else {
                    Value::from(byte)
                };
                ((*name).to_owned(), value)
            })
            .collect()
    });
    Ok(AmpBankReply {
        records,
        raw_response: raw.to_vec(),
    })
}

impl AmpBankReply {
    /// Selected explicit record only; unused records remain uninterpreted.
    pub fn record(&self, instance: u8) -> Result<BTreeMap<String, Value>, AmpBankError> {
        if instance >= 4
            || self.raw_response.len() != 320
            || self.raw_response[..16]
                != [0x75_u32, 17, 7, 0x80000003]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>()
        {
            return Err(AmpBankError::Invalid(
                "invalid explicit amp bank/address".into(),
            ));
        }
        Ok(NAMES
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let b = self.raw_response[16 + usize::from(instance) * 17 + i];
                (
                    (*name).to_owned(),
                    if i == 16 {
                        Value::from(b as i8)
                    } else {
                        Value::from(b)
                    },
                )
            })
            .collect())
    }
}

pub(crate) const DUPLICATE_WINDOW: Duration = Duration::from_millis(120);

fn command(frame: &[u8]) -> Option<u32> {
    frame
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

/// One qualified GET with a bounded observation window. Reject stale controls,
/// duplicate replies and foreign controls rather than assigning an
/// uncorrelated record. The sole owner retains all cyclic frames. Once the
/// reply arrives the window shrinks to DUPLICATE_WINDOW so a duplicate is
/// still caught without holding every read for the full timeout.
pub fn read<I: QualificationIo>(
    io: &mut I,
    protocol: &Protocol,
    loaded_instance: u8,
    timeout: Duration,
) -> Result<AmpBankReply, AmpBankError> {
    read_impl(io, protocol, loaded_instance, timeout, false)
}
/// Explicit user-controlled read of one currently loaded ID; no automatic caller.
pub fn read_explicit<I: QualificationIo>(
    io: &mut I,
    protocol: &Protocol,
    loaded_instance: u8,
    timeout: Duration,
) -> Result<AmpBankReply, AmpBankError> {
    read_impl(io, protocol, loaded_instance, timeout, true)
}
fn read_impl<I: QualificationIo>(
    io: &mut I,
    protocol: &Protocol,
    loaded_instance: u8,
    timeout: Duration,
    explicit: bool,
) -> Result<AmpBankReply, AmpBankError> {
    if timeout.is_zero() || timeout > Duration::from_secs(2) {
        return Err(AmpBankError::Invalid("timeout must be in (0, 2s]".into()));
    }
    let report = if explicit {
        explicit_report(protocol, loaded_instance)?
    } else {
        report(protocol, loaded_instance)?
    };
    let started = Instant::now();
    let mut drained = false;
    for _ in 0..256 {
        if started.elapsed() >= Duration::from_millis(100) {
            break;
        }
        match io.read_timeout(Duration::ZERO)? {
            None => {
                drained = true;
                break;
            }
            Some(frame) if matches!(command(&frame), Some(0x73 | 0x83)) => {
                io.forward_unsolicited(&frame)
            }
            Some(_) => {
                return Err(AmpBankError::Invalid(
                    "stale control before GET; no retry".into(),
                ))
            }
        }
    }
    if !drained {
        return Err(AmpBankError::Invalid(
            "pre-GET drain did not become empty".into(),
        ));
    }
    if started.elapsed() >= timeout {
        return Err(AmpBankError::Invalid("budget exhausted before GET".into()));
    }
    let actual = io.write_report(&report)?;
    if actual != 320 {
        return Err(AmpBankError::ShortWrite(actual));
    }
    let mut deadline = started + timeout;
    let mut result = None;
    let mut count = 0;
    while Instant::now() < deadline {
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(10));
        if let Some(frame) = io.read_timeout(wait)? {
            count += 1;
            if count > 4096 {
                return Err(AmpBankError::Invalid("reply frame budget exceeded".into()));
            }
            if matches!(command(&frame), Some(0x73 | 0x83)) {
                io.forward_unsolicited(&frame);
                continue;
            }
            let reply = decode(protocol, &frame)?;
            if result.replace(reply).is_some() {
                return Err(AmpBankError::Invalid(
                    "duplicate amp-bank reply; no retry".into(),
                ));
            }
            deadline = deadline.min(Instant::now() + DUPLICATE_WINDOW);
        }
    }
    result.ok_or_else(|| {
        AmpBankError::Invalid(format!("reply timeout; received {count} frames; no retry"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    fn protocol() -> Protocol {
        Protocol::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../devices/discrete4/report_format.json"),
        )
        .unwrap()
    }
    fn fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx_amp_bank_1.9.22.json"
        ))
        .unwrap()
    }
    fn raw() -> Vec<u8> {
        hex::decode(
            fixture()["recorded_examples"][0]["response_hex"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    }
    struct FakeIo {
        pending: VecDeque<Vec<u8>>,
        after_send: Vec<Vec<u8>>,
        writes: Vec<Vec<u8>>,
        forwarded: usize,
        short: bool,
    }
    impl QualificationIo for FakeIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            validate_hydration_get_report(report)?;
            self.writes.push(report.to_vec());
            self.pending.extend(self.after_send.clone());
            Ok(report.len() - usize::from(self.short))
        }
        fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.pending.pop_front())
        }
        fn forward_unsolicited(&mut self, _: &[u8]) {
            self.forwarded += 1;
        }
    }
    fn io(frames: Vec<Vec<u8>>) -> FakeIo {
        FakeIo {
            pending: VecDeque::new(),
            after_send: frames,
            writes: vec![],
            forwarded: 0,
            short: false,
        }
    }

    #[test]
    fn all_captured_replies_match_independent_golden_records_without_exposing_unused_ids() {
        for example in fixture()["recorded_examples"].as_array().unwrap() {
            let raw = hex::decode(example["response_hex"].as_str().unwrap()).unwrap();
            let reply = decode(&protocol(), &raw).unwrap();
            assert_eq!(reply.raw_response, raw);
            assert_eq!(reply.records.len(), 2);
            for instance in 0..2 {
                assert_eq!(
                    serde_json::to_value(&reply.records[instance]).unwrap(),
                    example["expected_prefix_records"][instance]["fields"]
                );
            }
        }
        let mut raw = raw();
        raw[16] = 255;
        raw[32] = 128;
        raw[49] = 255;
        raw[319] = 0xa5;
        let reply = decode(&protocol(), &raw).unwrap();
        assert_eq!(reply.records[0]["enabled"], 255);
        assert_eq!(reply.records[0]["level"], -128);
        assert_eq!(reply.records[1]["level"], -1);
        assert_eq!(reply.raw_response, raw);
    }

    #[test]
    fn exact_two_get_addresses_are_allowed_and_other_indices_types_aliases_and_sets_fail() {
        let protocol = protocol();
        for id in 0..=1 {
            let good = report(&protocol, id).unwrap();
            assert_eq!(good[16], id);
            for offset in 0..16 {
                let mut wrong = good.clone();
                wrong[offset] ^= 1;
                assert!(
                    validate_hydration_get_report(&wrong).is_err(),
                    "byte {offset}"
                );
            }
            let mut tail = good.clone();
            tail[17] = 1;
            assert!(validate_hydration_get_report(&tail).is_err());
            for id in 2..=255 {
                let mut wrong = good.clone();
                wrong[16] = id;
                assert!(validate_hydration_get_report(&wrong).is_err());
            }
        }
        for id in 2..=255 {
            assert!(report(&protocol, id).is_err());
        }
        for size in 0..320 {
            assert!(decode(&protocol, &raw()[..size]).is_err());
        }
        let mut prefixed = vec![0];
        prefixed.extend(raw());
        assert!(decode(&protocol, &prefixed).is_err());
        for offset in 0..16 {
            let mut wrong = raw();
            wrong[offset] ^= 1;
            assert!(decode(&protocol, &wrong).is_err());
        }
        let mut drift = protocol;
        drift
            .format
            .requests
            .get_mut(REQUEST)
            .unwrap()
            .returns
            .as_mut()
            .unwrap()
            .count = Some(4);
        let mut no_io = io(vec![]);
        assert!(read(&mut no_io, &drift, 0, Duration::from_millis(2)).is_err());
        assert!(no_io.writes.is_empty());
    }

    #[test]
    fn one_get_observation_preserves_cyclic_and_rejects_duplicate_stale_wrong_and_missing_controls()
    {
        let mut good = io(vec![vec![0x73, 0, 0, 0], raw(), vec![0x83, 0, 0, 0]]);
        let reply = read(&mut good, &protocol(), 1, Duration::from_millis(3)).unwrap();
        assert_eq!(reply.records[1]["gain"], 33);
        assert_eq!(good.writes.len(), 1);
        assert_eq!(good.writes[0][16], 1);
        assert_eq!(good.forwarded, 2);
        for frames in [
            vec![],
            vec![raw(), raw()],
            vec![vec![0x75; 320]],
            vec![raw()[..33].to_vec()],
        ] {
            let mut failed = io(frames);
            assert!(read(&mut failed, &protocol(), 0, Duration::from_millis(2)).is_err());
            assert_eq!(failed.writes.len(), 1);
        }
        let mut stale = io(vec![raw()]);
        stale.pending.push_back(raw());
        assert!(read(&mut stale, &protocol(), 0, Duration::from_millis(2)).is_err());
        assert!(stale.writes.is_empty());
        let mut short = io(vec![raw()]);
        short.short = true;
        assert!(matches!(
            read(&mut short, &protocol(), 0, Duration::from_millis(2)),
            Err(AmpBankError::ShortWrite(319))
        ));
        assert_eq!(short.writes.len(), 1);
    }
    #[test]
    fn explicit_four_record_selection_does_not_expand_automatic_get_eligibility() {
        let p = protocol();
        let f: Value = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/guitar_four_stock_1.9.22.json"
        ))
        .unwrap();
        let raw = hex::decode(f["amp_bank_reply_hex"].as_str().unwrap()).unwrap();
        let reply = decode(&p, &raw).unwrap();
        assert_eq!(reply.records.len(), 2);
        assert_eq!(reply.raw_response, raw);
        for id in 0..4 {
            assert_eq!(
                serde_json::to_value(reply.record(id).unwrap()).unwrap(),
                f["amp"][id as usize]["record"]
            );
            let report = explicit_report(&p, id).unwrap();
            assert_eq!(report[16], id);
            assert!(report[17..].iter().all(|b| *b == 0));
            assert_eq!(validate_hydration_get_report(&report).is_ok(), id < 2);
            assert_eq!(super::report(&p, id).is_ok(), id < 2);
        }
        assert!(explicit_report(&p, 4).is_err());
        assert!(reply.record(4).is_err());
        let short = AmpBankReply {
            records: std::array::from_fn(|_| BTreeMap::new()),
            raw_response: vec![],
        };
        assert!(short.record(0).is_err());
    }
}
