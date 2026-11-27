//! Narrow, supervised Reel To Reel qualification transport.
//!
//! Production writes are isolated behind `QualificationIo` and the tested
//! state machine below. The state machine never sends a captured full-config
//! fixture: each SET is read-modify-write from the immediately preceding live
//! GET. The only permitted sequence is:
//!
//! `GET → SET(meter_select=0) → GET → SET(meter_select=1) → GET`
//!
//! That is five HID transmissions, one request in flight, no retry. A
//! persistent atomic latch is acquired before the first GET and is never
//! removed by this code, so a failed or interrupted qualification cannot be
//! silently retried.

use crate::{
    enumerate_discrete4, select_control_interface, DeviceInfo, HidError, DISCRETE4_INTERFACE,
};
use ac_proto::{pad_output_report, Protocol, ReelToReel, ReelToReelGetState};
use ac_schema::bitpack::Value;
use hidapi::{HidApi, HidDevice};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// User must type this exact token to authorize the qualification command.
pub const QUALIFICATION_TOKEN: &str = "QUALIFY_REEL_RTT";

const HID_REPORT_SIZE: usize = 320;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_DRAIN_REPORTS: usize = 200;

#[derive(Debug, Clone)]
pub struct QualificationConfig {
    pub serial: String,
    pub usage: u16,
    pub schema_path: PathBuf,
    pub latch_path: PathBuf,
}

#[derive(Debug)]
pub struct QualificationResult {
    pub get_response_hex: String,
    pub set_reports_hex: Vec<String>,
    pub set_transmitted: bool,
    pub set_acknowledged: bool,
    pub final_get_response_hex: String,
    pub transmissions: usize,
    pub initial_state: ReelToReelGetState,
    pub restored_state: ReelToReelGetState,
    pub elapsed_ms: u64,
    pub started_at_ms: u128,
    pub completed_at_ms: u128,
}

#[derive(Debug, Error)]
pub enum QualificationError {
    #[error(transparent)]
    Hid(#[from] HidError),
    #[error(transparent)]
    Protocol(#[from] ac_proto::ProtoError),
    #[error(transparent)]
    Reel(#[from] ac_proto::ReelRttError),
    #[error("qualification latch already exists at {0}; refusing a second run")]
    AlreadyLatched(PathBuf),
    #[error("qualification latch I/O at {path}: {source}")]
    LatchIo {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("short HID write: wrote {actual} bytes, expected {expected}")]
    ShortWrite { actual: usize, expected: usize },
    #[error("qualification I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("timed out waiting for a valid Reel To Reel GET response")]
    ResponseTimeout,
    #[error("received a Reel To Reel response, but identity was invalid: {0}")]
    InvalidResponse(String),
    #[error("{stage}: expected meter_select={expected}, received {actual}")]
    StateMismatch {
        stage: &'static str,
        expected: u8,
        actual: u8,
    },
    #[error("restoration readback differs from initial state")]
    RestorationMismatch {
        expected: ReelToReelGetState,
        actual: ReelToReelGetState,
    },
    #[error("qualification invariant failed: {0}")]
    Invariant(&'static str),
    #[error("{0}")]
    Generic(String),
}

/// Exactly-once transport seam used by the state machine and scripted tests.
pub trait QualificationIo {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError>;
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError>;
    fn drain_pending(&mut self) -> Result<(), HidError> {
        Ok(())
    }
    /// Hook for a frame read during a transaction window that fails the
    /// expected response identity (typically unsolicited cyclic traffic).
    /// Default: discard. The persistent live owner forwards these so
    /// unsolicited cyclic state is not lost while a GET/SET is in flight.
    fn forward_unsolicited(&mut self, _frame: &[u8]) {}
}

/// Persistent one-shot latch. `create_new` makes acquisition atomic across
/// concurrent processes; the file is intentionally never deleted by library
/// code, including on failure or process termination.
#[derive(Debug)]
pub struct QualificationLatch {
    path: PathBuf,
}

impl QualificationLatch {
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, QualificationError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| QualificationError::LatchIo {
                path: path.clone(),
                source,
            })?;
        }
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(QualificationError::AlreadyLatched(path));
            }
            Err(source) => {
                return Err(QualificationError::LatchIo { path, source });
            }
        };
        file.write_all(b"ANTelopeControl qualification latch\n")
            .and_then(|_| file.sync_all())
            .map_err(|source| QualificationError::LatchIo {
                path: path.clone(),
                source,
            })?;
        Ok(Self { path })
    }

    pub fn is_latched(&self) -> bool {
        self.path.exists()
    }

    pub fn write_recovery_receipt(
        &self,
        receipt: &serde_json::Value,
    ) -> Result<(), QualificationError> {
        let output = self.path.with_extension("json");
        let temporary = self.path.with_extension("json.tmp");
        let bytes =
            serde_json::to_vec_pretty(receipt).map_err(|source| QualificationError::LatchIo {
                path: output.clone(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
            })?;
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&temporary)
                .map_err(|source| QualificationError::LatchIo {
                    path: temporary.clone(),
                    source,
                })?;
            file.write_all(&bytes)
                .and_then(|_| file.write_all(b"\n"))
                .and_then(|_| file.sync_all())
                .map_err(|source| QualificationError::LatchIo {
                    path: temporary.clone(),
                    source,
                })?;
        }
        std::fs::rename(&temporary, &output).map_err(|source| QualificationError::LatchIo {
            path: output,
            source,
        })
    }
}

#[derive(Debug)]
pub struct QualificationCycleResult {
    pub transmissions: usize,
    pub initial_state: ReelToReelGetState,
    pub restored_state: ReelToReelGetState,
    pub set_reports: Vec<Vec<u8>>,
    pub first_get_report: Vec<u8>,
    pub final_get_report: Vec<u8>,
}

/// Run the only allowed five-transmission Reel To Reel cycle against an
/// already-open exact HID interface. The caller must have performed the
/// manifest/hash/stock-process/token gates before reaching this function.
pub fn run_reel_rtt_cycle<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    latch: &QualificationLatch,
) -> Result<QualificationCycleResult, QualificationError> {
    if !latch.is_latched() {
        return Err(QualificationError::Invariant(
            "latch must be persistent before I/O",
        ));
    }

    let mut transmissions = 0usize;
    let (initial_state, first_get_report) = get_state(io, protocol, &mut transmissions)?;
    if initial_state.meter_select != 1 {
        return Err(QualificationError::StateMismatch {
            stage: "initial live readback",
            expected: 1,
            actual: initial_state.meter_select,
        });
    }

    let (set_zero, _) = ReelToReel::rmw(protocol, &initial_state, 0)?;
    send_set(io, &set_zero, &mut transmissions)?;
    let (after_zero, _) = get_state(io, protocol, &mut transmissions)?;
    if after_zero.meter_select != 0 {
        return Err(QualificationError::StateMismatch {
            stage: "post-SET meter_select=0 readback",
            expected: 0,
            actual: after_zero.meter_select,
        });
    }

    let (set_one, _) = ReelToReel::rmw(protocol, &after_zero, 1)?;
    send_set(io, &set_one, &mut transmissions)?;
    let (restored_state, final_get_report) = get_state(io, protocol, &mut transmissions)?;
    if restored_state.meter_select != 1 {
        return Err(QualificationError::StateMismatch {
            stage: "restore readback",
            expected: 1,
            actual: restored_state.meter_select,
        });
    }
    if restored_state != initial_state {
        return Err(QualificationError::RestorationMismatch {
            expected: initial_state,
            actual: restored_state,
        });
    }
    if transmissions != 5 {
        return Err(QualificationError::Invariant(
            "cycle must use exactly five transmissions",
        ));
    }

    Ok(QualificationCycleResult {
        transmissions,
        initial_state,
        restored_state,
        set_reports: vec![set_zero, set_one],
        first_get_report,
        final_get_report,
    })
}

/// Live adapter: exact interface selection is done before opening, and this
/// adapter exposes only the two operations needed by the qualification core.
struct HidQualificationIo {
    device: HidDevice,
}

impl QualificationIo for HidQualificationIo {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        self.device.write(report).map_err(HidError::Api)
    }

    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        let mut buffer = [0u8; 512];
        let milliseconds = timeout.as_millis().min(i32::MAX as u128) as i32;
        match self.device.read_timeout(&mut buffer, milliseconds) {
            Ok(0) => Ok(None),
            Ok(length) => Ok(Some(buffer[..length].to_vec())),
            Err(error) => {
                let message = error.to_string().to_ascii_lowercase();
                if message.contains("timed out")
                    || message.contains("timeout")
                    || message.contains("would block")
                {
                    Ok(None)
                } else {
                    Err(HidError::Api(error))
                }
            }
        }
    }

    fn drain_pending(&mut self) -> Result<(), HidError> {
        for _ in 0..MAX_DRAIN_REPORTS {
            if self.read_timeout(Duration::ZERO)?.is_none() {
                break;
            }
        }
        Ok(())
    }
}

/// Full live entry point used only by the supervised CLI after its external gates have passed.
/// No corpus bytes are accepted here by design.
pub fn run_qualification(
    config: &QualificationConfig,
) -> Result<QualificationResult, QualificationError> {
    let started = Instant::now();
    let started_at_ms = unix_time_ms();
    let api = HidApi::new().map_err(HidError::Api)?;
    let devices = enumerate_discrete4()?;
    let info: DeviceInfo =
        select_control_interface(&devices, &config.serial, config.usage, DISCRETE4_INTERFACE)?;
    let descriptor = api
        .device_list()
        .find(|candidate| {
            candidate.vendor_id() == info.vid
                && candidate.product_id() == info.pid
                && candidate.usage_page() == info.usage_page
                && candidate.usage() == info.usage
                && candidate.interface_number() == info.interface_number
                && candidate.serial_number() == info.serial.as_deref()
        })
        .ok_or(HidError::NotFound)?;
    let device = descriptor.open_device(&api).map_err(|error| {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("busy") || message.contains("in use") || message.contains("permission")
        {
            HidError::Busy
        } else {
            HidError::Api(error)
        }
    })?;
    device.set_blocking_mode(false).map_err(HidError::Api)?;

    // Acquire before the first GET. A timeout, malformed response, or process
    // interruption consumes the run and cannot be retried implicitly.
    let latch = QualificationLatch::acquire(&config.latch_path)?;
    latch.write_recovery_receipt(&serde_json::json!({
        "status": "started",
        "serial": config.serial,
        "usage": config.usage,
        "started_at_ms": started_at_ms,
        "transmissions": [],
        "acknowledged": false
    }))?;
    let mut protocol = Protocol::load(&config.schema_path)?;
    let mut io = HidQualificationIo { device };
    let cycle = match run_reel_rtt_cycle(&mut io, &mut protocol, &latch) {
        Ok(cycle) => cycle,
        Err(error) => {
            let _ = latch.write_recovery_receipt(&serde_json::json!({
                "status": "failed",
                "serial": config.serial,
                "started_at_ms": started_at_ms,
                "completed_at_ms": unix_time_ms(),
                "error": error.to_string(),
                "acknowledged": false
            }));
            return Err(error);
        }
    };
    latch.write_recovery_receipt(&serde_json::json!({
        "status": "readback_complete_ack_unproven",
        "serial": config.serial,
        "started_at_ms": started_at_ms,
        "completed_at_ms": unix_time_ms(),
        "transmissions": cycle.transmissions,
        "set_reports": cycle.set_reports,
        "initial_state": cycle.initial_state,
        "restored_state": cycle.restored_state,
        "final_get_response": hex::encode(&cycle.final_get_report),
        "acknowledged": false
    }))?;

    Ok(QualificationResult {
        get_response_hex: hex::encode(&cycle.first_get_report),
        set_reports_hex: cycle.set_reports.iter().map(hex::encode).collect(),
        set_transmitted: true,
        set_acknowledged: false,
        final_get_response_hex: hex::encode(&cycle.final_get_report),
        transmissions: cycle.transmissions,
        initial_state: cycle.initial_state,
        restored_state: cycle.restored_state,
        elapsed_ms: started.elapsed().as_millis() as u64,
        started_at_ms,
        completed_at_ms: unix_time_ms(),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Governed qualification plans
//
// Reference 1 hardening: the generic cycle may only run plans on this list.
// Each entry pins the exact GET/SET pair, the field, its wire type, and the
// safe target range. The daemon-side fake qualification does not widen this:
// live hardware writes stay narrower than fake-mode coverage by design.
// ─────────────────────────────────────────────────────────────────────────────

/// Wire type of a governed plan field (drives value validation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanFieldType {
    U8,
    I8,
    U32,
}

/// One approved reversible-write plan.
#[derive(Debug, Clone, Copy)]
pub struct GovernedPlan {
    pub get_request: &'static str,
    pub set_request: &'static str,
    pub field: &'static str,
    pub field_type: PlanFieldType,
    /// Inclusive safe range for the qualification TARGET value.
    pub min: i64,
    pub max: i64,
    /// Human-readable safety note surfaced at authorization time.
    pub note: &'static str,
}

/// The complete allowlist. Adding an entry is a governance decision.
///
/// NOTE: Reel To Reel is deliberately NOT here. Its responses use raw `0x75`
/// framing that the generic decoder (`decode_get_response_named`) does not
/// support; RTT keeps its dedicated audited cycle (`run_reel_rtt_cycle`).
pub const GOVERNED_PLANS: &[GovernedPlan] = &[GovernedPlan {
    get_request: "get_panning_law",
    set_request: "set_panning_law",
    field: "panning",
    field_type: PlanFieldType::U8,
    min: 0,
    max: 3,
    note: "panning law selector; governed range 0..=3 (schema), reversible via RMW restore",
    },
    GovernedPlan {
        get_request: "get_daw_mode",
        set_request: "set_daw_mode",
        field: "enabled",
        field_type: PlanFieldType::U32,
        min: 0,
        max: 1,
        note: "DAW mode boolean selector; live value surveyed 2026-08-24 as enabled=0; reversible via RMW restore",
    },
    GovernedPlan {
        get_request: "get_reverb_config",
        set_request: "set_reverb_config",
        field: "predelay",
        field_type: PlanFieldType::U8,
        min: 0,
        max: 255,
        note: "reverb predelay ubyte (full range); live value surveyed 2026-08-24 as predelay=0 on mixer 0; reversible via RMW restore",
    },
    GovernedPlan {
        get_request: "get_routing",
        set_request: "set_routing",
        field: "bank_configs[3]",
        field_type: PlanFieldType::U32,
        min: 0,
        max: 63,
        note: "routing bank entry 3: SCOPE = periph-0 channel only (in_periph_id preserved from live state; only in_chann is edited despite the packed-range naming). DOMAIN: periph0=PREAMP has chann 0..=3 only (out-of-domain targets are normalized by firmware, e.g. periph9=MUTE); single entry changes, other 63 restored from live state",
    },
];

impl QualifiedWriteCapability {
    /// Readback key suffix for the baseline GET of this scope
    /// (e.g. "get_routing#0" for bank 0).
    pub fn bank_key(&self) -> usize {
        self.address
    }

    /// The periph byte that must be preserved for RoutingEntry scopes
    /// (per archived evidence: PREAMP0 / periph 0).
    pub fn preserve_periph_id_value(&self) -> u8 {
        match self.kind {
            CapabilityKind::RoutingEntry => 0,
            _ => 0,
        }
    }
}

/// Resolve a plan by (get, set, field) triple.
pub fn lookup_plan(
    get_request: &str,
    set_request: &str,
    field: &str,
) -> Option<&'static GovernedPlan> {
    GOVERNED_PLANS
        .iter()
        .find(|p| p.get_request == get_request && p.set_request == set_request && p.field == field)
}

/// One hardware-qualified write capability derived from ARCHIVED supervised
/// qualification evidence (receipts in devices/discrete4/qualification_evidence/).
///
/// This is deliberately separate from [`GOVERNED_PLANS`]: a governed plan means
/// "reversible-write attempt is permitted under supervision"; only plans whose
/// cycle COMPLETED with target verified and state restored earn a capability.
/// daw_mode is governed but its live write FAILED on hardware — it must never
/// appear here.
/// Shape of one qualified mutation. The variant determines which sibling
/// fields/addresses are preserved verbatim during RMW.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityKind {
    /// Single named field within one request.
    Scalar,
    /// Mixer-0 reverb config: ONLY the qualified field may change; all other
    /// schema fields preserved from live state.
    ReverbField,
    /// Routing bank entry: ONLY `in_chann` on that entry may change;
    /// `in_periph_id` and all sibling entries preserved from live state.
    RoutingEntry,
}

#[derive(Debug, Clone, Copy)]
pub struct QualifiedWriteCapability {
    /// IPC/Tauri intent name the frontend invokes (NOT necessarily the schema
    /// request name — e.g. routing is `set_routing_bank`).
    pub intent: &'static str,
    /// Schema SET request backing the intent.
    pub set_request: &'static str,
    /// Schema GET request used for baseline + verification.
    pub get_request: &'static str,
    /// Evidence tier (always T4_WRITE_QUALIFIED today; widened only by new
    /// archived receipts).
    pub evidence: &'static str,
    /// Mutation shape (drives sibling preservation during RMW).
    pub kind: CapabilityKind,
    /// Address qualifier: mixer id for ReverbField, bank id for RoutingEntry.
    pub address: usize,
    /// Entry index within the address (RoutingEntry only; else 0).
    pub entry: usize,
    /// Inclusive safe range for the mutable value.
    pub min: i64,
    pub max: i64,
}

/// The complete hardware-qualified surface. Adding an entry requires an
/// archived receipt from a completed supervised reversible cycle.
pub const WRITE_QUALIFIED_CAPABILITIES: &[QualifiedWriteCapability] = &[
    // set_panning_law_receipt_20260823T2312Z.json:
    // GET(3)→SET(2)→GET(2)→SET(3)→GET(3), restored confirmed.
    QualifiedWriteCapability {
        intent: "set_panning_law",
        set_request: "set_panning_law",
        get_request: "get_panning_law",
        evidence: "T4_WRITE_QUALIFIED",
        kind: CapabilityKind::Scalar,
        address: 0,
        entry: 0,
        min: 0,
        max: 3,
    },
    // set_reverb_config_predelay_receipt_20260824T1057Z.json:
    // predelay-only mutation on mixer 0, siblings preserved, restored confirmed.
    QualifiedWriteCapability {
        intent: "set_reverb_config",
        set_request: "set_reverb_config",
        get_request: "get_reverb_config",
        evidence: "T4_WRITE_QUALIFIED",
        kind: CapabilityKind::ReverbField,
        address: 0, // mixer 0
        entry: 0,
        min: 0,
        max: 255,
    },
    // set_routing_receipt_20260824T2205Z.json:
    // bank_configs[3] chann 3→2→3, all 64 entries equality-checked;
    // firmware normalizes out-of-domain channels to MUTE — hence 0..=3.
    // IPC intent is set_routing_bank (schema request is set_routing).
    QualifiedWriteCapability {
        intent: "set_routing_bank",
        set_request: "set_routing",
        get_request: "get_routing",
        evidence: "T4_WRITE_QUALIFIED",
        kind: CapabilityKind::RoutingEntry,
        address: 0, // bank 0
        entry: 3,
        min: 0,
        max: 3,
    },
];

impl GovernedPlan {
    /// Validate a caller-supplied target against wire type + safe range.
    /// Rejects negatives for unsigned fields BEFORE any cast (no blind casts).
    pub fn validate_target(&self, target: i64) -> Result<(), GenericCycleError> {
        match self.field_type {
            PlanFieldType::U8 => {
                if target < 0 || target > u8::MAX as i64 {
                    return Err(GenericCycleError::PlanValueOutOfRange {
                        field: self.field.to_string(),
                        target,
                        wire_type: "u8",
                    });
                }
            }
            PlanFieldType::I8 => {
                if target < i8::MIN as i64 || target > i8::MAX as i64 {
                    return Err(GenericCycleError::PlanValueOutOfRange {
                        field: self.field.to_string(),
                        target,
                        wire_type: "i8",
                    });
                }
            }
            PlanFieldType::U32 => {
                if target < 0 || target > u32::MAX as i64 {
                    return Err(GenericCycleError::PlanValueOutOfRange {
                        field: self.field.to_string(),
                        target,
                        wire_type: "u32",
                    });
                }
            }
        }
        if target < self.min || target > self.max {
            return Err(GenericCycleError::PlanOutsideSafeRange {
                field: self.field.to_string(),
                target,
                min: self.min,
                max: self.max,
            });
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Generic reversible qualification cycle (any qualified family)
//
// Same safety skeleton as the Reel To Reel cycle — GET → SET(target) → GET →
// SET(restore) → GET, five transmissions max, one in flight, latch first — but
// parameterized by request name + field so any fake-qualified family can be
// promoted against the physical device with the same audited machinery.
// ─────────────────────────────────────────────────────────────────────────────

/// One reversible write: which field of which request moves where.
#[derive(Debug, Clone)]
pub struct GenericCyclePlan {
    /// The get_* request used to read authoritative live state.
    pub get_request: String,
    /// The set_* request used to apply the change (read-modify-write only).
    pub set_request: String,
    /// The field being toggled (e.g. "meter_select", "volume").
    pub field: String,
    /// Value to write during qualification.
    pub target_value: i64,
    /// Value to restore afterwards (normally captured from the initial GET,
    /// but pinned here for families whose restore value is fixed).
    pub restore_value: Option<i64>,
}

/// Result of a generic cycle: full evidence trail for the receipt ledger.
#[derive(Debug)]
pub struct GenericCycleResult {
    pub transmissions: usize,
    pub initial_fields: BTreeMap<String, Value>,
    pub target_fields: BTreeMap<String, Value>,
    pub restored_fields: BTreeMap<String, Value>,
    pub set_reports: Vec<Vec<u8>>,
}

/// Errors from the device-level read-only survey wrapper.
#[derive(Debug, thiserror::Error)]
pub enum SurveyError {
    #[error(transparent)]
    Hid(#[from] HidError),
    #[error(transparent)]
    Cycle(#[from] GenericCycleError),
    #[error(transparent)]
    Query(#[from] crate::GetError),
}

/// Errors specific to the generic cycle (reuses HID/Protocol variants).
#[derive(Debug, Error)]
pub enum GenericCycleError {
    #[error(transparent)]
    Query(#[from] crate::GetError),
    #[error("{0} returns counted records; use the value-preserving GET query API")]
    ExpectedObject(String),
    #[error("field {field} not present in live readback")]
    MissingField { field: String },
    #[error("target value equals current value; nothing to qualify")]
    NoChange,
    #[error("{stage}: field {field} expected {expected}, got {actual}")]
    VerifyMismatch {
        stage: &'static str,
        field: String,
        expected: i64,
        actual: i64,
    },
    #[error("restored state differs from initial state")]
    RestorationMismatch,
    #[error(transparent)]
    Protocol(#[from] ac_proto::ProtoError),
    #[error("HID I/O: {0}")]
    Hid(#[from] HidError),
    #[error("plan field '{field}': value {target} invalid for wire type {wire_type}")]
    PlanValueOutOfRange {
        field: String,
        target: i64,
        wire_type: &'static str,
    },
    #[error("plan field '{field}': target {target} outside safe range {min}..={max}")]
    PlanOutsideSafeRange {
        field: String,
        target: i64,
        min: i64,
        max: i64,
    },
    #[error("plan '{get_request}/{set_request}/{field}' is not on the governed allowlist")]
    PlanNotGoverned {
        get_request: String,
        set_request: String,
        field: String,
    },
    #[error("timed out waiting for a `{0}` response (read-only survey)")]
    ReadOnlyGetTimeout(String),
    #[error("target unverified on '{field}' (expected {expected}, read {actual}); {restore_note}")]
    VerifyMismatchWithRestore {
        field: String,
        expected: i64,
        actual: i64,
        restore_note: String,
        /// True only when a follow-up GET reproduced the exact initial state.
        restored_confirmed_marker: bool,
    },
}

fn generic_get<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    get_request: &str,
    transmissions: &mut usize,
) -> Result<BTreeMap<String, Value>, GenericCycleError> {
    if *transmissions >= 5 {
        return Err(GenericCycleError::Protocol(
            ac_proto::ProtoError::IncompleteRequest(format!(
                "{get_request}: transmission budget exceeded"
            )),
        ));
    }
    *transmissions += 1;
    let reply = match crate::run_read_only_query(io, protocol, get_request, None, RESPONSE_TIMEOUT)
    {
        Ok(reply) => reply,
        Err(error @ crate::GetError::Timeout { .. }) => {
            return Err(GenericCycleError::ReadOnlyGetTimeout(error.to_string()));
        }
        Err(error) => return Err(error.into()),
    };
    match reply.value {
        Value::Object(fields) => Ok(fields),
        _ => Err(GenericCycleError::ExpectedObject(get_request.into())),
    }
}

/// Scalar/object compatibility API for qualification's read-modify-write
/// paths. Counted responses fail explicitly; surveys/hydration use the query
/// API to retain arrays instead of silently dropping them until timeout.
pub fn run_read_only_get<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    get_request: &str,
) -> Result<BTreeMap<String, Value>, GenericCycleError> {
    generic_get(io, protocol, get_request, &mut 0)
}

/// Device-level read-only survey: opens the control interface using the
/// SAME exact-identity selection as the write qualification (serial +
/// usage + interface pinned), performs ONE bounded GET transmission, and
/// closes. No latch, no SET bytes, no retries.
pub fn run_read_only_get_on_device(
    serial: &str,
    usage: u16,
    protocol: &mut Protocol,
    get_request: &str,
) -> Result<BTreeMap<String, Value>, SurveyError> {
    let reply = run_read_only_query_on_device(serial, usage, protocol, get_request, None)?;
    match reply.value {
        Value::Object(fields) => Ok(fields),
        _ => Err(GenericCycleError::ExpectedObject(get_request.into()).into()),
    }
}

/// Address-aware survey retaining counted GET responses. Not invoked at
/// daemon startup; actual device surveys still require an operator action.
pub fn run_read_only_query_on_device(
    serial: &str,
    usage: u16,
    protocol: &mut Protocol,
    get_request: &str,
    ext3: Option<u8>,
) -> Result<crate::GetReply, SurveyError> {
    protocol
        .encode_get_named(get_request, ext3)
        .map_err(crate::GetError::from)?;
    let api = HidApi::new().map_err(HidError::Api)?;
    let devices = enumerate_discrete4()?;
    let info = select_control_interface(&devices, serial, usage, DISCRETE4_INTERFACE)?;
    let descriptor = api
        .device_list()
        .find(|candidate| {
            candidate.vendor_id() == info.vid
                && candidate.product_id() == info.pid
                && candidate.usage_page() == info.usage_page
                && candidate.usage() == info.usage
                && candidate.interface_number() == info.interface_number
                && candidate.serial_number() == info.serial.as_deref()
        })
        .ok_or(HidError::NotFound)?;
    let device = descriptor.open_device(&api).map_err(|error| {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("busy") || message.contains("in use") || message.contains("permission")
        {
            HidError::Busy
        } else {
            HidError::Api(error)
        }
    })?;
    device.set_blocking_mode(false).map_err(HidError::Api)?;
    let mut io = HidQualificationIo { device };
    Ok(crate::run_read_only_query(
        &mut io,
        protocol,
        get_request,
        ext3,
        RESPONSE_TIMEOUT,
    )?)
}

fn generic_set<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    set_request: &str,
    values: &BTreeMap<String, Value>,
    transmissions: &mut usize,
) -> Result<Vec<u8>, GenericCycleError> {
    let packet = protocol.encode_set_named(set_request, values)?;
    let report = pad_output_report(&packet, HID_REPORT_SIZE)
        .map_err(|e| GenericCycleError::Protocol(ac_proto::ProtoError::from(e)))?;
    if *transmissions >= 5 {
        return Err(GenericCycleError::Protocol(
            ac_proto::ProtoError::IncompleteRequest("transmission budget exceeded".into()),
        ));
    }
    let actual = io.write_report(&report)?;
    if actual != report.len() {
        return Err(GenericCycleError::Protocol(
            ac_proto::ProtoError::IncompleteRequest(format!(
                "short write {actual}/{}",
                report.len()
            )),
        ));
    }
    *transmissions += 1;
    Ok(packet)
}

/// Parse a governed plan field path of the form `name[idx]` (array entry).
fn split_array_field(field: &str) -> Option<(&str, usize)> {
    let open = field.find('[')?;
    let close = field.rfind(']')?;
    if close != field.len() - 1 || open == 0 {
        return None;
    }
    let idx: usize = field[open + 1..close].parse().ok()?;
    Some((&field[..open], idx))
}

/// Extract i64 from an array entry inside `fields[name][idx]` where each
/// element is an Object whose FIRST numeric value is the payload (routing
/// entries are {in_periph_id, in_chann}; the encoded target packs both).
fn array_entry_i64(fields: &BTreeMap<String, Value>, name: &str, idx: usize) -> Option<i64> {
    match fields.get(name)? {
        Value::Array(items) => match items.get(idx)? {
            Value::Object(obj) => {
                // Pack the two ubytes: (in_periph_id << 8) | in_chann
                let periph = obj.get("in_periph_id").and_then(|v| match v {
                    Value::UInt(u) => Some(*u),
                    _ => None,
                })?;
                let chann = obj.get("in_chann").and_then(|v| match v {
                    Value::UInt(u) => Some(*u),
                    _ => None,
                })?;
                Some(((periph as i64) << 8) | chann as i64)
            }
            _ => None,
        },
        _ => None,
    }
}

/// Convert a GET-decoded routing bank (Array of Objects with in_periph_id /
/// in_chann) into the SET wire shape (Array of Array[periph, chann]) that the
/// `ubyte * 2` encoder requires.
fn routing_bank_to_wire(v: &Value) -> Option<Value> {
    match v {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Object(obj) => {
                        let periph = obj.get("in_periph_id")?.as_u64()?;
                        let chann = obj.get("in_chann")?.as_u64()?;
                        out.push(Value::Array(vec![Value::UInt(periph), Value::UInt(chann)]));
                    }
                    // Already wire-shaped — pass through.
                    other @ Value::Array(_) => out.push(other.clone()),
                    _ => return None,
                }
            }
            Some(Value::Array(out))
        }
        _ => None,
    }
}

fn field_i64(fields: &BTreeMap<String, Value>, field: &str) -> Option<i64> {
    fields.get(field).and_then(|v| match v {
        Value::UInt(u) => Some(*u as i64),
        Value::Int(i) => Some(*i),
        _ => None,
    })
}

/// Run the reversible five-transmission cycle for an arbitrary qualified
/// family. `baseline` must be the live GET decoded immediately before this
/// call — never a captured fixture. The restore SET rewrites every field from
/// the initial live readback with only `field` returned to its original value.
pub fn run_generic_cycle<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    plan: &GenericCyclePlan,
) -> Result<GenericCycleResult, GenericCycleError> {
    // Governance gate: only plans on the GOVERNED_PLANS allowlist may touch
    // hardware. This runs before any I/O; an ungoverned plan never transmits.
    let governed =
        lookup_plan(&plan.get_request, &plan.set_request, &plan.field).ok_or_else(|| {
            GenericCycleError::PlanNotGoverned {
                get_request: plan.get_request.clone(),
                set_request: plan.set_request.clone(),
                field: plan.field.clone(),
            }
        })?;
    governed.validate_target(plan.target_value)?;

    let mut transmissions = 0usize;

    // 1. GET: capture authoritative live state.
    let initial = generic_get(io, protocol, &plan.get_request, &mut transmissions)?;
    let array_ref = split_array_field(&plan.field);
    let current = match array_ref {
        Some((name, idx)) => {
            array_entry_i64(&initial, name, idx).ok_or_else(|| GenericCycleError::MissingField {
                field: plan.field.clone(),
            })?
        }
        None => {
            field_i64(&initial, &plan.field).ok_or_else(|| GenericCycleError::MissingField {
                field: plan.field.clone(),
            })?
        }
    };

    // Refuse a no-op plan BEFORE any SET: if target equals live, there is
    // nothing to qualify and no reversible change to make.
    let restore_value = match plan.restore_value {
        Some(v) => v,
        None => current,
    };
    if plan.target_value == current || plan.target_value == restore_value {
        return Err(GenericCycleError::NoChange);
    }

    // 2. RMW: rewrite ALL fields from live state, changing only `field`.
    // Wire-type preservation: clone the ORIGINAL decoded Value for `field`
    // and overwrite only its numeric payload, so signed/unsigned/other
    // schema types re-encode as their own type instead of being coerced
    // through UInt.
    let original_field_value = initial.get(&plan.field).cloned();
    let retyped = |n: i64| -> Value {
        match original_field_value.as_ref() {
            Some(Value::Int(_)) => Value::Int(n),
            _ => Value::UInt(n as u64),
        }
    };
    let mut set_values = initial.clone();
    if let Some((name, idx)) = array_ref {
        // Array-entry RMW: clone the live array, rewrite ONLY the targeted
        // entry's in_chann byte (in_periph_id preserved), all other entries
        // untouched from live state.
        let mut arr = match initial.get(name).cloned() {
            Some(a @ Value::Array(_)) => a,
            _ => {
                return Err(GenericCycleError::MissingField {
                    field: name.to_string(),
                })
            }
        };
        if let Value::Array(ref mut items) = arr {
            let entry = items
                .get_mut(idx)
                .ok_or_else(|| GenericCycleError::MissingField {
                    field: plan.field.clone(),
                })?;
            if let Value::Object(obj) = entry {
                obj.insert(
                    "in_chann".to_string(),
                    Value::UInt((plan.target_value & 0xFF) as u64),
                );
            } else {
                return Err(GenericCycleError::MissingField {
                    field: plan.field.clone(),
                });
            }
        }
        set_values.insert(
            name.to_string(),
            routing_bank_to_wire(&arr).ok_or_else(|| GenericCycleError::MissingField {
                field: name.to_string(),
            })?,
        );
    } else {
        set_values.insert(plan.field.clone(), retyped(plan.target_value));
    }
    let report = generic_set(
        io,
        protocol,
        &plan.set_request,
        &set_values,
        &mut transmissions,
    )?;

    // 3. GET: verify the target took.
    let after_target = generic_get(io, protocol, &plan.get_request, &mut transmissions)?;
    let got = match array_ref {
        Some((name, idx)) => array_entry_i64(&after_target, name, idx).ok_or_else(|| {
            GenericCycleError::MissingField {
                field: plan.field.clone(),
            }
        })?,
        None => field_i64(&after_target, &plan.field).ok_or_else(|| {
            GenericCycleError::MissingField {
                field: plan.field.clone(),
            }
        })?,
    };
    if got != plan.target_value {
        // The SET may have partially applied or been ignored — we cannot know.
        // Hardware safety: attempt a BEST-EFFORT restore of the original live
        // state within the transmission budget, then surface the original
        // error augmented with the restore outcome.
        let mut restore_values = initial.clone();
        if let Some((name, idx)) = array_ref {
            let mut arr = match initial.get(name).cloned() {
                Some(a @ Value::Array(_)) => a,
                _ => {
                    return Err(GenericCycleError::MissingField {
                        field: name.to_string(),
                    })
                }
            };
            if let Value::Array(ref mut items) = arr {
                if let Some(Value::Object(obj)) = items.get_mut(idx) {
                    obj.insert("in_chann".to_string(), Value::UInt((current & 0xFF) as u64));
                }
            }
            restore_values.insert(
                name.to_string(),
                routing_bank_to_wire(&arr).ok_or_else(|| GenericCycleError::MissingField {
                    field: name.to_string(),
                })?,
            );
        } else {
            restore_values.insert(plan.field.clone(), Value::UInt(current as u64));
        }
        let mut restored_confirmed = false;
        let mut restore_note = String::from("restore not attempted");
        if transmissions < 5 {
            let set_res = generic_set(
                io,
                protocol,
                &plan.set_request,
                &restore_values,
                &mut transmissions,
            );
            if set_res.is_ok() && transmissions < 5 {
                match generic_get(io, protocol, &plan.get_request, &mut transmissions) {
                    Ok(restored) => {
                        restored_confirmed = restored == initial;
                        restore_note = if restored_confirmed {
                            "best-effort restore TRANSMITTED and CONFIRMED".into()
                        } else {
                            "best-effort restore transmitted but NOT confirmed".into()
                        };
                    }
                    Err(_) => {
                        restore_note = "restore transmitted; confirm GET failed".into();
                    }
                }
            } else {
                restore_note = "restore SET failed (budget/I/O)".into();
            }
        }
        return Err(GenericCycleError::VerifyMismatchWithRestore {
            field: plan.field.clone(),
            expected: plan.target_value,
            actual: got,
            restore_note,
            restored_confirmed_marker: restored_confirmed,
        });
    }

    // 4. RMW restore: all fields from the post-target readback, `field` back
    //    to its ORIGINAL live value. Same wire-type preservation as the
    //    target SET above.
    let mut restore_values = after_target.clone();
    if let Some((name, idx)) = array_ref {
        let mut arr = match after_target.get(name).cloned() {
            Some(a @ Value::Array(_)) => a,
            _ => {
                return Err(GenericCycleError::MissingField {
                    field: name.to_string(),
                })
            }
        };
        if let Value::Array(ref mut items) = arr {
            let entry = items
                .get_mut(idx)
                .ok_or_else(|| GenericCycleError::MissingField {
                    field: plan.field.clone(),
                })?;
            if let Value::Object(obj) = entry {
                obj.insert(
                    "in_chann".to_string(),
                    Value::UInt((restore_value & 0xFF) as u64),
                );
            } else {
                return Err(GenericCycleError::MissingField {
                    field: plan.field.clone(),
                });
            }
        }
        restore_values.insert(
            name.to_string(),
            routing_bank_to_wire(&arr).ok_or_else(|| GenericCycleError::MissingField {
                field: name.to_string(),
            })?,
        );
    } else {
        restore_values.insert(plan.field.clone(), retyped(restore_value));
    }
    let restore_report = generic_set(
        io,
        protocol,
        &plan.set_request,
        &restore_values,
        &mut transmissions,
    )?;

    // 5. GET: verify restoration matches the original live state exactly.
    let restored = generic_get(io, protocol, &plan.get_request, &mut transmissions)?;
    if restored != initial {
        return Err(GenericCycleError::RestorationMismatch);
    }

    Ok(GenericCycleResult {
        transmissions,
        initial_fields: initial,
        target_fields: after_target,
        restored_fields: restored,
        set_reports: vec![report, restore_report],
    })
}

/// Live entry point for the supervised generic cycle: opens the exact pinned
/// control interface, acquires the persistent latch before any I/O, then runs
/// the reversible five-transmission cycle. Mirrors `run_qualification`'s
/// ownership and recovery-receipt behavior.
pub fn run_generic_qualification(
    config: &QualificationConfig,
    plan: &GenericCyclePlan,
) -> Result<GenericCycleResult, QualificationError> {
    let api = HidApi::new().map_err(HidError::Api)?;
    let devices = enumerate_discrete4()?;
    let info: DeviceInfo =
        select_control_interface(&devices, &config.serial, config.usage, DISCRETE4_INTERFACE)?;
    let descriptor = api
        .device_list()
        .find(|candidate| {
            candidate.vendor_id() == info.vid
                && candidate.product_id() == info.pid
                && candidate.usage_page() == info.usage_page
                && candidate.usage() == info.usage
                && candidate.interface_number() == info.interface_number
                && candidate.serial_number() == info.serial.as_deref()
        })
        .ok_or(HidError::NotFound)?;
    let device = descriptor.open_device(&api).map_err(|error| {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("busy") || message.contains("in use") || message.contains("permission")
        {
            HidError::Busy
        } else {
            HidError::Api(error)
        }
    })?;
    device.set_blocking_mode(false).map_err(HidError::Api)?;

    // Latch acquired before the first GET; never removed by library code.
    let latch = QualificationLatch::acquire(&config.latch_path)?;
    let started_at_ms = unix_time_ms();
    latch.write_recovery_receipt(&serde_json::json!({
        "status": "started",
        "kind": "generic",
        "serial": config.serial,
        "plan": {
            "get": plan.get_request,
            "set": plan.set_request,
            "field": plan.field,
            "target": plan.target_value,
        },
        "started_at_ms": started_at_ms,
    }))?;

    let mut protocol = Protocol::load(&config.schema_path)?;
    let mut io = HidQualificationIo { device };
    let cycle_result = run_generic_cycle(&mut io, &mut protocol, plan);
    // Hardened evidence: bind the receipt to exact schema bytes and the
    // transmitted SET reports so a receipt alone proves what ran.
    let schema_sha256 = {
        let bytes = std::fs::read(&config.schema_path).map_err(QualificationError::Io)?;
        hex_encode_sha256(&bytes)
    };
    match &cycle_result {
        Ok(result) => {
            latch.write_recovery_receipt(&serde_json::json!({
                "status": "completed",
                "kind": "generic",
                "serial": config.serial,
                "get_request": plan.get_request,
                "set_request": plan.set_request,
                "field": plan.field,
                "schema_sha256": schema_sha256,
                "transmissions": result.transmissions,
                "initial_fields": fields_to_json(&result.initial_fields),
                "target_fields": fields_to_json(&result.target_fields),
                "restored_fields": fields_to_json(&result.restored_fields),
                "set_report_sha256": result
                    .set_reports
                    .iter()
                    .map(|r| hex_encode_sha256(r))
                    .collect::<Vec<_>>(),
                "completed_at_ms": unix_time_ms(),
            }))?;
        }
        Err(error) => {
            latch.write_recovery_receipt(&serde_json::json!({
                "status": "failed",
                "kind": "generic",
                "serial": config.serial,
                "get_request": plan.get_request,
                "set_request": plan.set_request,
                "field": plan.field,
                "schema_sha256": schema_sha256,
                "error": error.to_string(),
                "completed_at_ms": unix_time_ms(),
            }))?;
        }
    }
    cycle_result.map_err(|e| match e {
        GenericCycleError::Protocol(p) => QualificationError::Protocol(p),
        GenericCycleError::Hid(h) => QualificationError::Hid(h),
        other => QualificationError::Generic(other.to_string()),
    })
}

/// Convert a decoded bitpack field map into JSON for recovery receipts.
/// Hex-encoded SHA-256 of raw bytes (receipt evidence binding).
fn hex_encode_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn fields_to_json(
    fields: &std::collections::BTreeMap<String, ac_schema::bitpack::Value>,
) -> serde_json::Value {
    use ac_schema::bitpack::Value as BV;
    serde_json::Value::Object(
        fields
            .iter()
            .map(|(k, v)| {
                let jv = match v {
                    BV::Float(f) => serde_json::json!(f),
                    BV::Int(i) => serde_json::json!(i),
                    BV::UInt(u) => serde_json::json!(u),
                    BV::Array(a) => {
                        serde_json::Value::Array(a.iter().map(field_scalar_to_json).collect())
                    }
                    BV::Object(o) => {
                        let mut m = serde_json::Map::new();
                        for (ok, ov) in o {
                            m.insert(ok.clone(), field_scalar_to_json(ov));
                        }
                        serde_json::Value::Object(m)
                    }
                };
                (k.clone(), jv)
            })
            .collect(),
    )
}

fn field_scalar_to_json(v: &ac_schema::bitpack::Value) -> serde_json::Value {
    use ac_schema::bitpack::Value as BV;
    match v {
        BV::Int(i) => serde_json::json!(i),
        BV::Float(f) => serde_json::json!(f),
        BV::UInt(u) => serde_json::json!(u),
        BV::Array(a) => serde_json::Value::Array(a.iter().map(field_scalar_to_json).collect()),
        BV::Object(o) => {
            let mut m = serde_json::Map::new();
            for (ok, ov) in o {
                m.insert(ok.clone(), field_scalar_to_json(ov));
            }
            serde_json::Value::Object(m)
        }
    }
}

fn unix_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn get_state<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    transmissions: &mut usize,
) -> Result<(ReelToReelGetState, Vec<u8>), QualificationError> {
    io.drain_pending()?;
    let logical = protocol.encode_get_named("get_reel_to_reel_conf", None)?;
    let report = pad_output_report(&logical, HID_REPORT_SIZE)
        .map_err(|error| QualificationError::InvalidResponse(error.to_string()))?;
    send_report(io, &report, transmissions)?;
    read_valid_response(io)
}

fn send_set<I: QualificationIo>(
    io: &mut I,
    logical: &[u8],
    transmissions: &mut usize,
) -> Result<(), QualificationError> {
    let report = pad_output_report(logical, HID_REPORT_SIZE)
        .map_err(|error| QualificationError::InvalidResponse(error.to_string()))?;
    send_report(io, &report, transmissions)
}

fn send_report<I: QualificationIo>(
    io: &mut I,
    report: &[u8],
    transmissions: &mut usize,
) -> Result<(), QualificationError> {
    if *transmissions >= 5 {
        return Err(QualificationError::Invariant(
            "transmission budget exceeded",
        ));
    }
    let actual = io.write_report(report)?;
    if actual != report.len() {
        return Err(QualificationError::ShortWrite {
            actual,
            expected: report.len(),
        });
    }
    *transmissions += 1;
    Ok(())
}

fn read_valid_response<I: QualificationIo>(
    io: &mut I,
) -> Result<(ReelToReelGetState, Vec<u8>), QualificationError> {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut reports_read = 0usize;
    let mut invalid_response: Option<String> = None;
    while Instant::now() < deadline && reports_read < MAX_DRAIN_REPORTS {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(POLL_INTERVAL);
        let Some(report) = io.read_timeout(remaining)? else {
            continue;
        };
        reports_read += 1;
        match ReelToReel::decode_response(&report) {
            Ok(state) => return Ok((state, report)),
            Err(error) => {
                let looks_like_rtt_response =
                    report.first() == Some(&0x75) || report.get(1) == Some(&0x75);
                if looks_like_rtt_response {
                    invalid_response = Some(error.to_string());
                }
            }
        }
    }
    if let Some(error) = invalid_response {
        Err(QualificationError::InvalidResponse(error))
    } else {
        Err(QualificationError::ResponseTimeout)
    }
}

#[cfg(test)]
mod generic_cycle_tests {
    use super::*;

    // ── Generic reversible cycle tests (scripted IO, no hardware) ──────────

    fn test_schema() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../devices/discrete4/report_format.json")
    }

    use std::collections::VecDeque;

    /// Build a valid framed 0x75 GetResponse for a named request using the
    /// real schema identity (ext2/ext3), body = raw bytes given.
    fn framed_response(get_request: &str, body: &[u8]) -> Vec<u8> {
        let protocol = Protocol::load(test_schema()).unwrap();
        let spec = protocol.request_spec(get_request).unwrap();
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&0x75u32.to_le_bytes()); // cmd
        pkt.extend_from_slice(&16u32.to_le_bytes()); // declared len / seq slot
        pkt.extend_from_slice(&(spec.header.ext2 as u32).to_le_bytes());
        pkt.extend_from_slice(&(spec.header.ext3 as u32).to_le_bytes());
        pkt.extend_from_slice(body);
        let mut report = pkt;
        report.resize(320, 0);
        report
    }

    struct CycleIo {
        responses: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl QualificationIo for CycleIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            self.writes.push(report.to_vec());
            Ok(report.len())
        }
        fn read_timeout(&mut self, _t: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.responses.pop_front())
        }
    }

    fn panning_law_plan(target: i64, restore: Option<i64>) -> GenericCyclePlan {
        GenericCyclePlan {
            get_request: "get_panning_law".into(),
            set_request: "set_panning_law".into(),
            field: "panning".into(),
            target_value: target,
            restore_value: restore,
        }
    }

    #[test]
    fn generic_cycle_full_reversible_sequence() {
        let mut protocol = Protocol::load(test_schema()).unwrap();
        let plan = panning_law_plan(2, Some(5)); // live=5 → target=2 → restore=5

        // GET(5) → SET(2) → GET(2) → SET(5) → GET(5)
        let mut io = CycleIo {
            responses: VecDeque::from(vec![
                framed_response("get_panning_law", &[5]),
                framed_response("get_panning_law", &[2]),
                framed_response("get_panning_law", &[5]),
            ]),
            writes: Vec::new(),
        };

        let result = run_generic_cycle(&mut io, &mut protocol, &plan)
            .expect("cycle must succeed against honest scripted responses");

        assert_eq!(result.transmissions, 5, "GET SET GET SET GET");
        assert_eq!(io.writes.len(), 5);
        assert_eq!(result.initial_fields.get("panning"), Some(&Value::UInt(5)));
        assert_eq!(result.restored_fields.get("panning"), Some(&Value::UInt(5)));
    }

    #[test]
    fn read_only_get_decodes_identity_and_budgets_one_transmission() {
        let mut io = CycleIo {
            responses: VecDeque::from(vec![framed_response("get_panning_law", &[2])]),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(test_schema()).unwrap();

        let result = run_read_only_get(&mut io, &mut protocol, "get_panning_law");
        let fields = result.expect("read-only get must succeed on matching identity");
        assert_eq!(fields.get("panning"), Some(&Value::UInt(2)));

        // Exactly ONE output report (the GET request) left the process.
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn read_only_get_times_out_bounded_without_retry() {
        // No queued responses at all: bounded timeout, single transmission,
        // typed error, NO retry loop.
        let mut io = CycleIo {
            responses: VecDeque::new(),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(test_schema()).unwrap();
        let err = run_read_only_get(&mut io, &mut protocol, "get_panning_law")
            .expect_err("empty bus must time out");
        assert!(matches!(err, GenericCycleError::ReadOnlyGetTimeout(_)));
        // Still exactly one transmission — never retried.
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn routing_bank_entry_change_is_representable() {
        // Governed plan review: set_routing/get_routing. The write payload is
        // (bank_idx ubyte, bank_configs: 64 x {in_periph_id, in_chann}).
        // Qualification semantics: change ONE entry of the live bank and
        // restore it — never transmit a captured full-config fixture.
        let plan = lookup_plan("get_routing", "set_routing", "bank_configs[3]")
            .expect("routing bank-entry plan must be governed");
        assert_eq!(plan.min, 0);
        assert_eq!(plan.max, 63);
        plan.validate_target(3)
            .expect("entry index 3 must be valid");
        assert!(plan.validate_target(64).is_err());
    }

    #[test]
    fn reverb_predelay_is_a_governed_plan() {
        // Governed plan review: set_reverb_config/get_reverb_config, field
        // `predelay`, ubyte wire type (full 0..=255). Live value surveyed
        // 2026-08-24 as predelay=0; smallest reversible target is 1.
        let plan = lookup_plan("get_reverb_config", "set_reverb_config", "predelay")
            .expect("reverb predelay plan must be governed");
        assert_eq!(plan.min, 0);
        assert_eq!(plan.max, 255);
        plan.validate_target(1).expect("target 1 must be in range");
        assert!(plan.validate_target(256).is_err());
        assert!(plan.validate_target(-1).is_err());
    }

    #[test]
    fn daw_mode_is_a_governed_plan_with_boolean_range() {
        // Governed plan review: set_daw_mode/get_daw_mode, field `enabled`,
        // uint32 wire type. Safe range pinned to {0,1}: it is a boolean
        // mode selector, not an arbitrary u32.
        let plan = lookup_plan("get_daw_mode", "set_daw_mode", "enabled")
            .expect("daw_mode plan must be governed");
        assert_eq!(plan.min, 0);
        assert_eq!(plan.max, 1);
        plan.validate_target(0).expect("0 must be in range");
        plan.validate_target(1).expect("1 must be in range");
        assert!(plan.validate_target(2).is_err());
        assert!(plan.validate_target(-1).is_err());
    }

    #[test]
    fn generic_cycle_refuses_noop_target() {
        // Live=2 and target=2 (both inside the governed 0..=3 selector range):
        // the cycle must detect no-change at the target verification stage and
        // never send the second (restore) SET.
        let mut protocol = Protocol::load(test_schema()).unwrap();
        let plan = panning_law_plan(2, None); // target == live

        let mut io = CycleIo {
            responses: VecDeque::from(vec![
                framed_response("get_panning_law", &[2]), // initial
                framed_response("get_panning_law", &[2]), // after SET — unchanged
            ]),
            writes: Vec::new(),
        };

        let err = run_generic_cycle(&mut io, &mut protocol, &plan)
            .expect_err("no-op write must be refused");
        assert!(
            matches!(err, GenericCycleError::NoChange),
            "must detect target==current before transmitting a SET, got: {err}"
        );
        assert_eq!(
            io.writes.len(),
            1,
            "only the initial GET may be transmitted for a no-op plan"
        );
    }

    #[test]
    fn generic_cycle_aborts_when_set_does_not_take() {
        let mut protocol = Protocol::load(test_schema()).unwrap();
        let plan = panning_law_plan(2, Some(5));

        // Device ignores the SET: initial GET(5), post-SET GET(5). The cycle
        // must fail closed AND attempt a best-effort restore within budget,
        // confirming via a follow-up GET that state returned to 5.
        let mut io = CycleIo {
            responses: VecDeque::from(vec![
                framed_response("get_panning_law", &[5]), // initial
                framed_response("get_panning_law", &[5]), // after target SET — unchanged
                framed_response("get_panning_law", &[5]), // after restore GET — confirms
            ]),
            writes: Vec::new(),
        };

        let err =
            run_generic_cycle(&mut io, &mut protocol, &plan).expect_err("failed write must abort");
        match &err {
            GenericCycleError::VerifyMismatchWithRestore {
                restored_confirmed_marker,
                restore_note,
                ..
            } => {
                assert!(
                    *restored_confirmed_marker,
                    "restore must be confirmed by the scripted GET"
                );
                assert!(restore_note.contains("CONFIRMED"), "{restore_note}");
            }
            other => panic!("expected VerifyMismatchWithRestore, got: {other:?}"),
        }
        // GET SET GET SET(restore) GET(confirm) — still inside the 5 budget.
        assert_eq!(io.writes.len(), 5);
    }
}

#[cfg(test)]
mod hardened_tests {
    use super::*;
    use std::collections::VecDeque;

    struct ScriptedIo {
        responses: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl QualificationIo for ScriptedIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            self.writes.push(report.to_vec());
            Ok(report.len())
        }

        fn read_timeout(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.responses.pop_front())
        }
    }

    fn response(meter_select: u8) -> Vec<u8> {
        let mut report = hex::decode(
            "7500000010000000070000002e00000001320101000000003201000132000101020000290100",
        )
        .unwrap();
        report[25] = meter_select;
        report.resize(320, 0);
        report
    }

    fn test_schema() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../devices/discrete4/report_format.json")
    }

    fn latch_path(suffix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "anteloped-qualification-{suffix}-{}",
            std::process::id()
        ))
    }

    #[test]
    fn scripted_cycle_reads_live_state_and_changes_only_meter_select() {
        let path = latch_path("cycle");
        let _ = std::fs::remove_file(&path);
        let mut io = ScriptedIo {
            responses: [response(1), response(0), response(1)].into(),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(test_schema()).unwrap();
        let latch = QualificationLatch::acquire(&path).unwrap();
        let result = run_reel_rtt_cycle(&mut io, &mut protocol, &latch).unwrap();

        assert_eq!(result.transmissions, 5);
        assert_eq!(result.initial_state.meter_select, 1);
        assert_eq!(result.restored_state.meter_select, 1);
        assert_eq!(io.writes.len(), 5);
        assert_eq!(io.writes[1][28], 0, "first SET must target meter_select=0");
        assert_eq!(
            io.writes[3][28], 1,
            "restore SET must target meter_select=1"
        );
        assert_eq!(io.writes[1].len(), 320);
        assert_eq!(io.writes[3].len(), 320);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn scripted_cycle_aborts_before_set_when_initial_state_is_not_expected() {
        let path = latch_path("abort");
        let _ = std::fs::remove_file(&path);
        let mut io = ScriptedIo {
            responses: [response(0)].into(),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(test_schema()).unwrap();
        let latch = QualificationLatch::acquire(&path).unwrap();

        let error = run_reel_rtt_cycle(&mut io, &mut protocol, &latch).unwrap_err();
        assert!(error.to_string().contains("expected meter_select=1"));
        assert_eq!(io.writes.len(), 1, "only the initial GET may be sent");
        assert!(latch.is_latched());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn restoration_requires_full_state_equality() {
        let path = latch_path("restore-mismatch");
        let _ = std::fs::remove_file(&path);
        let mut changed_final = response(1);
        changed_final[17] = 51;
        let mut io = ScriptedIo {
            responses: [response(1), response(0), changed_final].into(),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(test_schema()).unwrap();
        let latch = QualificationLatch::acquire(&path).unwrap();
        let error = run_reel_rtt_cycle(&mut io, &mut protocol, &latch).unwrap_err();
        assert!(matches!(
            error,
            QualificationError::RestorationMismatch { .. }
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qualification_latch_writes_an_atomic_recovery_receipt() {
        let path = latch_path("receipt");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json"));
        let latch = QualificationLatch::acquire(&path).unwrap();
        latch
            .write_recovery_receipt(&serde_json::json!({
                "status": "started",
                "transmissions": []
            }))
            .unwrap();
        let receipt: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path.with_extension("json")).unwrap())
                .unwrap();
        assert_eq!(receipt["status"], "started");
        let _ = std::fs::remove_file(path.with_extension("json"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qualification_latch_is_atomic_and_persistent() {
        let path = latch_path("latch");
        let _ = std::fs::remove_file(&path);
        let first = QualificationLatch::acquire(&path).unwrap();
        assert!(first.is_latched());
        assert!(QualificationLatch::acquire(&path).is_err());
        drop(first);
        assert!(QualificationLatch::acquire(&path).is_err());
        let _ = std::fs::remove_file(path);
    }
}

/// Capability-contract tests (Reference resume order step 2): the hardware-
/// qualified surface is derived from ARCHIVED receipts only — never from
/// GOVERNED_PLANS membership.
#[cfg(test)]
mod write_qualified_capability_tests {
    use super::*;

    #[test]
    fn exactly_three_capabilities() {
        assert_eq!(
            WRITE_QUALIFIED_CAPABILITIES.len(),
            3,
            "capability list must match archived receipts exactly (panning, reverb predelay, routing entry 3)"
        );
    }

    #[test]
    fn daw_mode_is_absent() {
        // daw_mode is GOVERNED but its live write FAILED on hardware
        // (set_daw_mode_FAILED_receipt_20260824T1030Z.json) — it must never
        // produce a T4 capability.
        assert!(
            WRITE_QUALIFIED_CAPABILITIES
                .iter()
                .all(|c| c.set_request != "set_daw_mode" && c.intent != "set_daw_mode"),
            "daw_mode must not be hardware-write-qualified"
        );
    }

    #[test]
    fn routing_intent_name_is_set_routing_bank() {
        let routing = WRITE_QUALIFIED_CAPABILITIES
            .iter()
            .find(|c| c.get_request == "get_routing")
            .expect("routing capability must exist");
        assert_eq!(
            routing.intent, "set_routing_bank",
            "IPC/Tauri intent must be set_routing_bank (schema request stays set_routing)"
        );
        assert_eq!(routing.set_request, "set_routing");
        assert_eq!(routing.kind, CapabilityKind::RoutingEntry);
        assert_eq!(routing.address, 0, "qualified bank is 0");
        assert_eq!(routing.entry, 3, "qualified entry is 3");
        assert_eq!(routing.min, 0);
        assert_eq!(
            routing.max, 3,
            "in_chann range matches archived evidence (firmware normalizes out-of-domain to MUTE)"
        );
    }

    #[test]
    fn panning_matches_archived_evidence() {
        let panning = WRITE_QUALIFIED_CAPABILITIES
            .iter()
            .find(|c| c.intent == "set_panning_law")
            .expect("panning capability must exist");
        assert_eq!(panning.kind, CapabilityKind::Scalar);
        assert_eq!(panning.min, 0);
        assert_eq!(panning.max, 3);
        assert_eq!(panning.evidence, "T4_WRITE_QUALIFIED");
    }

    #[test]
    fn reverb_predelay_mixer0_only() {
        let reverb = WRITE_QUALIFIED_CAPABILITIES
            .iter()
            .find(|c| c.intent == "set_reverb_config")
            .expect("reverb capability must exist");
        assert_eq!(reverb.kind, CapabilityKind::ReverbField);
        assert_eq!(reverb.address, 0, "qualified mixer is 0");
        assert_eq!(reverb.min, 0);
        assert_eq!(
            reverb.max, 255,
            "predelay full ubyte range per archived receipt"
        );
        assert_eq!(reverb.entry, 0);
    }

    #[test]
    fn every_capability_carries_t4_evidence() {
        for cap in WRITE_QUALIFIED_CAPABILITIES {
            assert_eq!(
                cap.evidence, "T4_WRITE_QUALIFIED",
                "{}: only T4 evidence may back a capability",
                cap.intent
            );
        }
    }

    #[test]
    fn every_capability_has_matching_governed_plan() {
        // A capability without a governed plan would mean the RMW cycle cannot
        // run; keep the two sources consistent by construction.
        for cap in WRITE_QUALIFIED_CAPABILITIES {
            let plan = lookup_plan(cap.get_request, cap.set_request, "")
                .or_else(|| {
                    GOVERNED_PLANS.iter().find(|p| {
                        p.set_request == cap.set_request && p.get_request == cap.get_request
                    })
                })
                .unwrap_or_else(|| {
                    panic!("{}: capability has no backing governed plan", cap.intent)
                });
            // Range must be within (or equal to) the governed plan's schema range.
            assert!(
                cap.min >= plan.min && cap.max <= plan.max,
                "{}: capability range {}..={} exceeds governed range {}..={}",
                cap.intent,
                cap.min,
                cap.max,
                plan.min,
                plan.max
            );
        }
    }
}
