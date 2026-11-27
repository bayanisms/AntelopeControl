use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;

pub mod afx2daw;
pub mod close_quiescence;
pub mod epoch;
pub mod retry_quiescence;
pub mod session_activity;

pub const DEFAULT_SOCKET_PATH: &str = "/tmp/anteloped.sock";
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: u64,
    pub method: RpcMethod,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum RpcMethod {
    Ping,
    RetryQuiescence {
        operation: retry_quiescence::Operation,
    },
    CloseQuiescence {
        operation: close_quiescence::Operation,
    },
    Afx2dawStatus,
    Afx2dawHost {
        operation: afx2daw::HostOperation,
    },
    Afx2dawAtEpoch {
        #[serde(with = "epoch")]
        device_epoch: u64,
        operation: afx2daw::ChannelOperation,
    },
    GetSnapshot,
    /// Cached cyclic readings alone, cheap enough to poll at display rate.
    GetMeters,
    /// Coherent cached state paired with daemon-owned mutation accounting.
    SessionObservation,
    /// Explicit bounded refresh of existing verified reads by their sole owner.
    RefreshReads {
        #[serde(with = "epoch")]
        device_epoch: u64,
    },
    Control(ControlIntent),
    ControlAtEpoch {
        #[serde(with = "epoch")]
        device_epoch: u64,
        intent: ControlIntent,
    },
    /// Explicit, single loaded-instance read. Never added to startup hydration.
    ReadAfxParameters {
        #[serde(with = "epoch")]
        device_epoch: u64,
        type_id: u8,
        inst_id: u8,
    },
    ReadAfxRack {
        #[serde(with = "epoch")]
        device_epoch: u64,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadRefreshPhase {
    #[default]
    Unavailable,
    Startup,
    Ready,
    Queued,
    Running,
    Partial,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRefreshStatus {
    #[serde(with = "epoch")]
    pub device_epoch: u64,
    pub request_id: u32,
    pub phase: ReadRefreshPhase,
    pub retry_after_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlIntent {
    SetPower {
        enabled: bool,
    },
    SetMonitorTrim {
        attenuation_db: u8,
    },
    SetOscillator {
        freq_left: u8,
        freq_right: u8,
        level: u8,
        mute_left: bool,
        mute_right: bool,
    },
    RecallPreset {
        preset: u8,
    },
    SavePreset {
        preset: u8,
    },
    SetPreGain {
        channel: u8,
        gain_raw: i8,
    },
    SetPrePhantom {
        channel: u8,
        enabled: bool,
    },
    SetPrePhase {
        channel: u8,
        inverted: bool,
    },
    SetPreType {
        channel: u8,
        pre_type: u8,
    },
    SetAdatGain {
        channel: u8,
        gain_raw: i8,
    },
    SetSpdifGain {
        channel: u8,
        gain_raw: i8,
    },
    SetMixer {
        mixer: u8,
        /// Wire record: 0 is the master, 1..=32 are routed inputs 0..=31.
        channel: u8,
        level: u8,
        pan: u8,
        muted: bool,
        soloed: bool,
    },
    /// Interactive field edits resolved against the owner's fresh GET.
    /// Full-record SetMixer remains available for explicit session recall.
    EditMixer {
        mixer: u8,
        channel: u8,
        changes: MixerEdit,
    },
    SetVolume {
        output: u8,
        volume: u8,
    },
    SetOutputMute {
        output: u8,
        muted: bool,
    },
    SetOutputDim {
        output: u8,
        dimmed: bool,
    },
    SetSampleRate {
        index: u8,
    },
    SetSyncSource {
        index: u8,
    },
    SetBrightness {
        value: u8,
    },
    /// Discrete4 line-output attenuation in hundredths of a dB (0..600).
    /// Stock displays the reference level as 20 dBu minus attenuation.
    SetLineOutTrim {
        control: u8,
        levels_centi_db: [u16; 4],
    },
    /// Select what a stock dynamic meter bank shows; never changes audio
    /// routing. Only bank 0 (USER_BANK_A, `peaks_meters`) is writable; the
    /// daemon refuses bank 1 (MIXER), which stock never writes.
    SetMeterSource {
        #[serde(default)]
        bank: u8,
        source: u8,
    },
    SetMicEmulation {
        preamp: u8,
        target: u8,
        model: u8,
        channel_swap: bool,
        pattern: u8,
    },
    /// S/PDIF input source selection (single-instance).
    SetSpdifSrc {
        src: u8,
    },
    /// Monitor output source selection (single-instance).
    SetMonitorOut {
        out: u8,
    },
    /// Panning law (single-instance).
    SetPanningLaw {
        panning: u8,
    },
    /// Reverb unit configuration for one mixer (keyed by mixer_id).
    SetReverbConfig {
        mixer_id: u8,
        room_size: u8,
        color: u8,
        predelay: u8,
        density: u8,
        early_ref_gain: u8,
        late_ref_delay: u8,
        richness: u8,
        reverb_time: u8,
        reverb_level: u8,
        on: bool,
    },
    /// Reverb return level for one mixer (keyed by mixer_id).
    SetReverbReturn {
        mixer_id: u8,
        level: u8,
        muted: bool,
    },
    /// Reverb send for one mixer channel (composite keyed mixer:channel).
    SetReverbSend {
        mixer_id: u8,
        channel: u8,
        level: i8,
        pan: u8,
        muted: bool,
        soloed: bool,
    },
    /// Routing destination bank 0..=13: a complete fixed-width 32-entry SET.
    /// GET returns 64 entries; only the group's configured width is labeled.
    /// Address validity does not expand the hardware-qualified bank-0 scope.
    SetRouting {
        bank_idx: u8,
        /// 32 entries of (source periph_id, source channel).
        assignments: Vec<(u8, u8)>,
    },
    /// Interactive patchbay changes. The sole owner preserves every unedited
    /// entry, including both fixed-width SET and GET-only tails, from a fresh GET.
    EditRouting {
        bank_idx: u8,
        changes: Vec<RoutingChange>,
    },
    /// AFX plugin configuration. `plugin` is the governed schema request stem
    /// (e.g. "neve_1073" → set_neve_1073_conf); the daemon validates the name
    /// and every field against the governed schema before encoding. Keyed per
    /// plugin instance: `set_<plugin>_conf#<inst_id>`.
    SetStereoLink {
        /// Stock GET family: preamps, mixer or afx. AFX requires matched chains.
        family: String,
        record: u8,
        linked: bool,
    },
    SetAfxConf {
        plugin: String,
        inst_id: u8,
        values: BTreeMap<String, i64>,
    },
    /// Cabinet settings use float32 mic positions. The daemon authors the
    /// command selectors and renders/uploads the stock DSP kernel.
    SetCabinetConf {
        inst_id: u8,
        values: BTreeMap<String, f64>,
    },
    /// Edit one freshly observed chain. The daemon owns instance allocation.
    EditAfxRack {
        strip: u8,
        expected: Vec<AfxSlotIdentity>,
        edit: AfxRackEdit,
    },
    SetAfxBypass {
        type_id: u8,
        inst_id: u8,
        bypassed: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MixerEdit {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pan: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solo: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingChange {
    pub entry_index: u8,
    pub in_periph_id: u8,
    pub in_chann: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum AfxRackEdit {
    Load { type_id: u8 },
    Remove { slot: u8 },
    Move { from: u8, to: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub serial: String,
    pub product: String,
    pub usage_page: u16,
    pub usage: u16,
    pub interface_number: i32,
}

/// A versioned committed readback for one control family, scoped by device epoch.
/// This is daemon-side authoritative state: it exists only after the scheduler
/// reached `StateCommitted` with a validated readback. It is distinct from any
/// UI intent or optimistic local value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlReadback {
    pub command: String,
    /// Decoded field values from the converged readback, keyed by schema field name.
    pub fields: BTreeMap<String, Value>,
    #[serde(with = "epoch")]
    pub device_epoch: u64,
    pub readback_revision: Option<u64>,
}

/// GET-derived state, separate from write receipts and their revisions. Record
/// indices retain the wire ordering; no physical channel mapping is implied.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReadHydration {
    #[serde(default)]
    pub progress: HydrationProgress,
    #[serde(with = "epoch")]
    pub device_epoch: u64,
    pub mixers: BTreeMap<u8, Vec<MixerRecord>>,
    /// Full 64-record replies, keyed by destination bank 0..=13.
    /// Production automatic reads cover all 14 verified banks.
    /// Independent of write readbacks and the complete patchbay domain.
    #[serde(default)]
    pub routing_banks: BTreeMap<u8, Vec<RoutingSource>>,
    /// Raw schema link records, keyed by family; no physical pair join implied.
    #[serde(default)]
    pub stereo_links: BTreeMap<String, Vec<bool>>,
    /// Default-address config only. This is never a committed write baseline.
    #[serde(default)]
    pub reverb_config: Option<BTreeMap<String, u8>>,
    #[serde(default)]
    pub reverb_returns: Option<Vec<ReverbReturn>>,
    /// Default-address sends, retaining wire record indices and raw units.
    #[serde(default)]
    pub reverb_sends: Option<Vec<MixerRecord>>,
    /// Four raw records in stock preamp order. Independent of cyclic status.
    #[serde(default)]
    pub mic_emulations: Option<Vec<MicEmulationRecord>>,
    /// Default GET address only; payload trim_id is not the request address.
    #[serde(default)]
    pub trim_configs: Option<Vec<TrimConfig>>,
    /// Raw device configuration GETs, separate from any write baseline.
    #[serde(default)]
    pub panning_law: Option<u8>,
    #[serde(default)]
    pub daw_mode: Option<DawModeReadback>,
    /// Exactly 200 uninterpreted bytes; does not assert licensing/capabilities.
    #[serde(default)]
    pub feature_mask: Option<Vec<u8>>,
    /// Stock-derived processing scope from the same epoch's feature mask.
    /// Does not grant per-effect licensing or hardware capacity.
    #[serde(default)]
    pub afx_limits: Option<ac_schema::AfxLimits>,
    /// Explicit marker for synthetic, reconstructed offline replay.
    #[serde(default)]
    pub fixture_origin: Option<String>,
    pub afx_strips: BTreeMap<u8, Vec<AfxSlotIdentity>>,
    /// Bulk reply record offsets disagree with addressed strip GETs on the
    /// current firmware. These candidates are not physical strip authority.
    #[serde(default)]
    pub afx_bulk_unverified: bool,
    #[serde(default)]
    pub afx_addressed: BTreeSet<u8>,
    pub afx_available: Option<Vec<AfxInstanceCount>>,
    pub afx_remaining_featured: Option<Vec<AfxInstanceCount>>,
    /// Only explicitly requested loaded instances, keyed by `type_id#instance`.
    pub afx_configs: BTreeMap<String, BTreeMap<String, Value>>,
    /// Per-target failures; a failed refresh removes that target's prior value.
    pub errors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingSource {
    pub in_periph_id: u8,
    pub in_chann: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicEmulationRecord {
    pub target: u8,
    pub emu_model: u8,
    pub ch_swap: u8,
    pub pattern: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DawModeReadback {
    pub enabled: u32,
    pub split_point: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimLevel {
    pub whole: u8,
    pub fract: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimConfig {
    pub trim_id: u8,
    pub control: u8,
    /// Four GET levels, never a baseline for the 32-level SET layout.
    pub levels: Vec<TrimLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReverbReturn {
    pub level: u8,
    /// The schema uses a signed one-bit field: mute is 0 or -1.
    pub mute: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HydrationProgress {
    pub phase: HydrationPhase,
    pub attempted_gets: u8,
    pub completed_gets: u8,
    pub planned_gets: u8,
    pub max_gets: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HydrationPhase {
    #[default]
    NotStarted,
    Hydrating,
    Ready,
    Partial,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MixerRecord {
    pub level: u8,
    pub pan: u8,
    pub mute: bool,
    pub solo: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AfxSlotIdentity {
    pub type_id: u8,
    pub inst: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AfxInstanceCount {
    pub type_id: u8,
    /// Featured availability is a signed schema byte (negative is preserved).
    pub count: i16,
}

/// The cyclic readings of a `DaemonSnapshot` and the identity needed to trust
/// them, without the state the meters do not depend on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeterSnapshot {
    pub connected: bool,
    pub hydrated: bool,
    pub transport_mode: String,
    pub hydrated_domains: Vec<String>,
    /// Only the meter fields of the decoded 0x73 frame.
    pub decoded_0x73: Option<Value>,
    pub afx_meters: Option<Box<Value>>,
    #[serde(with = "epoch")]
    pub device_epoch: u64,
    #[serde(with = "epoch")]
    pub read_hydration_epoch: u64,
    pub fixture_origin: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    /// Cached ownership only. None means a transaction currently holds the
    /// owner lock; clients must defer conflicting edits until the next snapshot.
    #[serde(default)]
    pub afx2daw_ownership: Option<Box<afx2daw::ChannelStatus>>,
    #[serde(default)]
    pub afx2daw_host: Option<Box<Value>>,
    #[serde(default)]
    pub read_refresh: Box<ReadRefreshStatus>,
    #[serde(default)]
    pub read_hydration: Box<ReadHydration>,
    pub connected: bool,
    pub hydrated: bool,
    pub hydration_state: String,
    /// Active backend: encode_only, read_only, fake_transport, or live_write.
    pub transport_mode: String,
    pub hydrated_domains: Vec<String>,
    pub state_source: String,
    pub writes_enabled: bool,
    /// User-authorized typed controls; distinct from historical qualification.
    #[serde(default)]
    pub control_commands: Vec<String>,
    pub device: Option<DeviceIdentity>,
    pub decoded_0x73: Option<Value>,
    pub decoded_frames: u64,
    pub afx_0x83_frames: u64,
    pub afx_0x83_payload_bytes: usize,
    pub afx_0x83_unmodeled_trailing_bytes: usize,
    /// Primary owner's epoch/layout-bound cyclic readings. None until a
    /// complete addressed rack and an observed empty input queue agree.
    #[serde(default)]
    pub afx_meters: Option<Box<Value>>,
    pub rejected_frames: u64,
    pub unmodeled_trailing_bytes: usize,
    pub last_error: Option<String>,
    /// Committed control readbacks keyed by command name (e.g. "set_adat_gain").
    /// Populated only by scheduler-committed fake/hardware writes; empty in encode-only mode.
    #[serde(default)]
    pub control_readbacks: BTreeMap<String, ControlReadback>,
    /// Active device epoch for the current connection generation.
    /// Frontend uses this as the authoritative generation marker even when no
    /// individual control has changed since a reconnect.
    #[serde(default)]
    #[serde(with = "epoch")]
    pub device_epoch: u64,
    /// Field/address-scoped write capabilities generated from the governed
    /// qualification evidence (GOVERNED_PLANS). The frontend enforces these
    /// exactly — command-level gating is insufficient because T4 evidence is
    /// narrower than the request surface.
    #[serde(default)]
    pub write_capabilities: Vec<WriteCapability>,
}

/// One field/address-scoped write capability derived from supervised
/// qualification evidence.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WriteCapability {
    /// IPC intent name (e.g. "set_panning_law").
    pub intent: String,
    /// Evidence tier backing this capability (always T4_WRITE_QUALIFIED today).
    pub evidence: String,
    /// True only when the corresponding live readback has been hydrated in
    /// this session (the UI must not enable controls before that).
    pub ready: bool,
    /// Scope details — shape depends on `kind`.
    pub scope: WriteScope,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WriteScope {
    /// Single scalar field with an inclusive range.
    Scalar { field: String, min: i64, max: i64 },
    /// One mixer's reverb config; only `mutable_fields` may change, all other
    /// schema fields must be preserved from live state.
    ReverbField {
        mixer_id: u8,
        mutable_fields: Vec<String>,
        min: i64,
        max: i64,
    },
    /// One routing bank entry; only `mutable_field` on that entry may change,
    /// `preserve_periph_id` must be kept, all sibling entries preserved.
    RoutingEntry {
        bank: u8,
        entry: usize,
        preserve_periph_id: u8,
        mutable_field: String,
        min: i64,
        max: i64,
    },
}

impl Default for DaemonSnapshot {
    fn default() -> Self {
        Self {
            afx2daw_ownership: Some(Box::default()),
            afx2daw_host: None,
            read_refresh: Default::default(),
            read_hydration: Box::default(),
            connected: false,
            hydrated: false,
            hydration_state: "awaiting_authoritative_state".into(),
            transport_mode: "encode_only".into(),
            hydrated_domains: Vec::new(),
            state_source: "daemon_starting".into(),
            writes_enabled: false,
            control_commands: Vec::new(),
            write_capabilities: Vec::new(),
            device: None,
            decoded_0x73: None,
            decoded_frames: 0,
            afx_0x83_frames: 0,
            afx_0x83_payload_bytes: 0,
            afx_0x83_unmodeled_trailing_bytes: 0,
            afx_meters: None,
            rejected_frames: 0,
            unmodeled_trailing_bytes: 0,
            last_error: None,
            control_readbacks: BTreeMap::new(),
            device_epoch: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStage {
    Accepted,
    Encoded,
    Transmitted,
    Acknowledged,
    ReadbackConfirmed,
    StateCommitted,
    Failed,
}

/// Raw wire shape of a control receipt before lifecycle validation. Deserializing
/// into this type alone never enforces the promotion invariant; converting to
/// [`ControlReceipt`] via `TryFrom` does. This is what makes a retro-promoted
/// receipt impossible to construct across the serde/RPC boundary.
#[derive(Debug, Deserialize)]
struct UncheckedControlReceipt {
    name: String,
    encoded_hex: String,
    #[serde(default)]
    supporting_encoded_hex: Vec<String>,
    transmitted: bool,
    state_committed: bool,
    reason: String,
    operation_id: u64,
    #[serde(with = "epoch")]
    device_epoch: u64,
    stage: ReceiptStage,
    readback_revision: Option<u64>,
    expected_response: Option<String>,
    failure_stage: Option<String>,
}

/// A control receipt whose promotion flags are guaranteed to be a consistent
/// projection of its lifecycle stage. Constructed either via
/// [`ControlReceipt::encoded_only`] or by deserializing from the wire (which
/// routes through [`UncheckedControlReceipt`] and validates on conversion).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "UncheckedControlReceipt")]
pub struct ControlReceipt {
    pub name: String,
    pub encoded_hex: String,
    /// Additional stock DSP packets transmitted in this operation, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supporting_encoded_hex: Vec<String>,
    pub transmitted: bool,
    pub state_committed: bool,
    pub reason: String,
    pub operation_id: u64,
    #[serde(with = "epoch")]
    pub device_epoch: u64,
    pub stage: ReceiptStage,
    pub readback_revision: Option<u64>,
    pub expected_response: Option<String>,
    pub failure_stage: Option<String>,
}

impl TryFrom<UncheckedControlReceipt> for ControlReceipt {
    type Error = ReceiptConsistencyError;

    fn try_from(raw: UncheckedControlReceipt) -> Result<Self, Self::Error> {
        let receipt = Self {
            name: raw.name,
            encoded_hex: raw.encoded_hex,
            supporting_encoded_hex: raw.supporting_encoded_hex,
            transmitted: raw.transmitted,
            state_committed: raw.state_committed,
            reason: raw.reason,
            operation_id: raw.operation_id,
            device_epoch: raw.device_epoch,
            stage: raw.stage,
            readback_revision: raw.readback_revision,
            expected_response: raw.expected_response,
            failure_stage: raw.failure_stage,
        };
        receipt.assert_consistent()?;
        Ok(receipt)
    }
}

/// Why a receipt's promotion flags disagree with its recorded lifecycle stage.
/// These are exactly the "retro-promotion" violations the evidence policy forbids:
/// claiming transmission or commitment without a stage that actually reached it.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReceiptConsistencyError {
    /// `state_committed` is true while `transmitted` is false.
    #[error("receipt claims state committed but was never transmitted")]
    CommittedWithoutTransmit,
    /// `transmitted` is true but `stage` has not reached the Transmitted stage.
    #[error("receipt claims transmission before reaching the transmitted stage (stage: {0:?})")]
    TransmitBeforeTransmittedStage(ReceiptStage),
    /// `state_committed` is true but `stage` is not StateCommitted.
    #[error("receipt claims commit but stage is not state_committed (stage: {0:?})")]
    CommitWithoutStateCommittedStage(ReceiptStage),
    /// A stage that has passed the transmission point carries `transmitted:false`.
    #[error("stage {0:?} implies transmission, but the receipt does not claim it")]
    StageRequiresTransmission(ReceiptStage),
    /// Reaching StateCommitted means `state_committed` must be set; a missing flag contradicts it.
    #[error("receipt reached the state_committed stage but the commit flag is not set")]
    StateCommittedStageWithoutCommitFlag,
    /// A committed readback revision may only exist once the lifecycle actually committed.
    #[error(
        "a committed readback revision is present but stage is not state_committed (stage: {0:?})"
    )]
    ReadbackRevisionBeforeStateCommitted(ReceiptStage),
    /// A committed receipt must carry the revision assigned at commit.
    #[error("stage is state_committed but no committed readback revision was assigned")]
    StateCommittedWithoutReadbackRevision,
}

impl ControlReceipt {
    pub fn encoded_only(name: impl Into<String>, encoded_hex: impl Into<String>) -> Self {
        let receipt = Self {
            name: name.into(),
            encoded_hex: encoded_hex.into(),
            supporting_encoded_hex: Vec::new(),
            transmitted: false,
            state_committed: false,
            reason: "hardware writes are locked: SET framing, ACK, and readback remain unqualified"
                .into(),
            operation_id: 0,
            device_epoch: 0,
            stage: ReceiptStage::Encoded,
            readback_revision: None,
            expected_response: None,
            failure_stage: None,
        };
        receipt
            .assert_consistent()
            .expect("encoded_only() must produce a lifecycle-consistent receipt");
        receipt
    }

    /// Lifecycle invariant: the boolean promotion flags must be a consistent
    /// projection of `stage`. Enforcing this is what prevents retro-promoting an
    /// unacknowledged write — you cannot claim transmission or commitment unless
    /// the recorded stage has actually reached (or passed) that point.
    pub fn assert_consistent(&self) -> Result<(), ReceiptConsistencyError> {
        // ── Pre-existing checks (kept first so existing error-variant assertions stay stable) ──
        // Commitment implies transmission: a state cannot be committed if it was
        // never transmitted to the device.
        if self.state_committed && !self.transmitted {
            return Err(ReceiptConsistencyError::CommittedWithoutTransmit);
        }
        // Transmission claims require a stage at or past Transmitted. The only
        // pre-transmission stages are Accepted and Encoded; anything else
        // (including Failed, where the failure came after the bytes went out)
        // truthfully includes transmission.
        if self.transmitted && !reached_transmitted(self.stage) {
            return Err(ReceiptConsistencyError::TransmitBeforeTransmittedStage(
                self.stage,
            ));
        }
        // Commitment is the terminal success stage — no other stage may carry it.
        if self.state_committed && self.stage != ReceiptStage::StateCommitted {
            return Err(ReceiptConsistencyError::CommitWithoutStateCommittedStage(
                self.stage,
            ));
        }

        // ── Bidirectional flag/stage agreement ───────────────────────────────
        // Reaching any post-transmission stage necessarily means the bytes went out, so
        // transmitted must be set. Failed is exempt (the enum does not encode where it
        // failed); Accepted/Encoded never do. This closes the reverse direction of the
        // transmit flag that the forward checks above left open.
        let past_transmission = matches!(
            self.stage,
            ReceiptStage::Transmitted
                | ReceiptStage::Acknowledged
                | ReceiptStage::ReadbackConfirmed
                | ReceiptStage::StateCommitted
        );
        if past_transmission && !self.transmitted {
            return Err(ReceiptConsistencyError::StageRequiresTransmission(
                self.stage,
            ));
        }
        // Commitment is bidirectional: reaching StateCommitted means the commit flag is set.
        if self.stage == ReceiptStage::StateCommitted && !self.state_committed {
            return Err(ReceiptConsistencyError::StateCommittedStageWithoutCommitFlag);
        }

        // ── Committed readback revision: assigned exactly once, right at commit ──
        // Aligns with the scheduler, which allocates ReadbackRevision immediately before
        // pushing StateCommitted — so a revision may exist only on a committed receipt, and
        // a committed receipt must carry one.
        if self.readback_revision.is_some() && self.stage != ReceiptStage::StateCommitted {
            return Err(ReceiptConsistencyError::ReadbackRevisionBeforeStateCommitted(self.stage));
        }
        if self.stage == ReceiptStage::StateCommitted && self.readback_revision.is_none() {
            return Err(ReceiptConsistencyError::StateCommittedWithoutReadbackRevision);
        }
        Ok(())
    }
}

/// True when `stage` has passed through the Transmitted point in the lifecycle.
fn reached_transmitted(stage: ReceiptStage) -> bool {
    matches!(
        stage,
        ReceiptStage::Transmitted
            | ReceiptStage::Acknowledged
            | ReceiptStage::ReadbackConfirmed
            | ReceiptStage::StateCommitted
            | ReceiptStage::Failed
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum RpcResult {
    Pong,
    RetryQuiescence(retry_quiescence::Reply),
    CloseQuiescence(close_quiescence::Reply),
    Afx2dawStatus(afx2daw::ChannelStatus),
    Afx2dawHost(Value),
    Afx2daw(afx2daw::ChannelReply),
    Snapshot(DaemonSnapshot),
    Meters(MeterSnapshot),
    SessionObservation(session_activity::Observation),
    ReadRefresh(ReadRefreshStatus),
    Control(ControlReceipt),
    AfxParameters(BTreeMap<String, Value>),
    AfxRack(BTreeMap<String, Value>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: u64,
    pub result: Option<RpcResult>,
    pub error: Option<String>,
}

impl RpcResponse {
    pub fn success(id: u64, result: RpcResult) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(error.into()),
        }
    }
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("daemon response exceeded the limit for this request")]
    MessageTooLarge,
    #[error("daemon closed the socket without a response")]
    EmptyResponse,
    #[error("mismatched response id: expected {expected}, got {actual}")]
    MismatchedId { expected: u64, actual: u64 },
}

#[cfg(unix)]
pub fn call(
    socket_path: impl AsRef<Path>,
    request: &RpcRequest,
    timeout: Duration,
) -> Result<RpcResponse, IpcError> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut response_line = Vec::new();
    let limit = response_limit(&request.method);
    BufReader::new(stream)
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut response_line)?;
    if response_line.is_empty() {
        return Err(IpcError::EmptyResponse);
    }
    if response_line.len() > limit {
        return Err(IpcError::MessageTooLarge);
    }
    let response: RpcResponse = serde_json::from_slice(&response_line)?;
    if response.id != request.id {
        return Err(IpcError::MismatchedId {
            expected: request.id,
            actual: response.id,
        });
    }
    Ok(response)
}

pub const MAX_SNAPSHOT_RESPONSE_BYTES: usize = 1024 * 1024;

pub fn response_limit(method: &RpcMethod) -> usize {
    match method {
        RpcMethod::GetSnapshot | RpcMethod::GetMeters | RpcMethod::SessionObservation => {
            MAX_SNAPSHOT_RESPONSE_BYTES
        }
        RpcMethod::CloseQuiescence { .. } => MAX_SNAPSHOT_RESPONSE_BYTES,
        _ => MAX_MESSAGE_BYTES,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip_preserves_exact_control_intent() {
        let request = RpcRequest {
            id: 7,
            method: RpcMethod::Control(ControlIntent::SetPreGain {
                channel: 0,
                gain_raw: 12,
            }),
        };

        let encoded = serde_json::to_string(&request).unwrap();
        let decoded: RpcRequest = serde_json::from_str(&encoded).unwrap();

        assert_eq!(decoded, request);
    }

    #[test]
    fn refresh_rpc_preserves_exact_epochs_and_old_snapshots_still_decode() {
        for epoch in [1, 9_007_199_254_740_993, u64::MAX] {
            let request = RpcRequest {
                id: 19,
                method: RpcMethod::RefreshReads {
                    device_epoch: epoch,
                },
            };
            let value = serde_json::to_value(&request).unwrap();
            assert_eq!(value["method"]["params"]["device_epoch"], epoch.to_string());
            assert_eq!(
                serde_json::from_value::<RpcRequest>(value).unwrap(),
                request
            );
        }
        let mut value = serde_json::to_value(DaemonSnapshot::default()).unwrap();
        value.as_object_mut().unwrap().remove("read_refresh");
        assert_eq!(
            serde_json::from_value::<DaemonSnapshot>(value)
                .unwrap()
                .read_refresh
                .phase,
            ReadRefreshPhase::Unavailable
        );
    }

    #[test]
    fn default_snapshot_is_not_hydrated_and_writes_remain_locked() {
        let snapshot = DaemonSnapshot::default();
        assert!(!snapshot.hydrated);
        assert_eq!(snapshot.hydration_state, "awaiting_authoritative_state");
        assert!(snapshot.hydrated_domains.is_empty());
        assert!(!snapshot.writes_enabled);
    }

    #[test]
    fn encoded_control_receipt_cannot_claim_transmission() {
        let receipt = ControlReceipt::encoded_only("set_pre_gain", "7000000010010c");

        assert_eq!(receipt.stage, ReceiptStage::Encoded);
        assert_eq!(receipt.operation_id, 0);
        assert_eq!(receipt.device_epoch, 0);
        assert!(receipt.readback_revision.is_none());
        assert!(receipt.expected_response.is_none());
        assert!(receipt.failure_stage.is_none());
    }

    fn receipt(
        stage: ReceiptStage,
        transmitted: bool,
        state_committed: bool,
        readback_revision: Option<u64>,
    ) -> ControlReceipt {
        ControlReceipt {
            name: "set_pre_gain".into(),
            encoded_hex: "70aa".into(),
            supporting_encoded_hex: Vec::new(),
            transmitted,
            state_committed,
            reason: "test".into(),
            operation_id: 1,
            device_epoch: 7,
            stage,
            readback_revision,
            expected_response: None,
            failure_stage: None,
        }
    }

    #[test]
    fn consistent_encoded_receipt_is_accepted() {
        let r = receipt(ReceiptStage::Encoded, false, false, None);
        assert_eq!(r.assert_consistent(), Ok(()));
    }

    #[test]
    fn fully_qualified_receipt_is_accepted() {
        // A committed receipt must carry the revision assigned at commit.
        let r = receipt(ReceiptStage::StateCommitted, true, true, Some(1));
        assert_eq!(r.assert_consistent(), Ok(()));
    }

    #[test]
    fn transmitted_then_failed_receipt_may_claim_transmission_only() {
        // Failed is the only exempt stage (the enum does not encode where it failed).
        let r = receipt(ReceiptStage::Failed, true, false, None);
        assert_eq!(r.assert_consistent(), Ok(()));
    }

    #[test]
    fn committed_receipt_requires_transmission() {
        let r = receipt(ReceiptStage::StateCommitted, false, true, Some(1));
        assert_eq!(
            r.assert_consistent(),
            Err(ReceiptConsistencyError::CommittedWithoutTransmit)
        );
    }

    #[test]
    fn transmit_flag_cannot_precede_transmitted_stage() {
        let r = receipt(ReceiptStage::Encoded, true, false, None);
        assert_eq!(
            r.assert_consistent(),
            Err(ReceiptConsistencyError::TransmitBeforeTransmittedStage(
                ReceiptStage::Encoded
            ))
        );
    }

    #[test]
    fn commit_flag_requires_state_committed_stage() {
        let r = receipt(ReceiptStage::ReadbackConfirmed, true, true, None);
        assert_eq!(
            r.assert_consistent(),
            Err(ReceiptConsistencyError::CommitWithoutStateCommittedStage(
                ReceiptStage::ReadbackConfirmed
            ))
        );
    }

    #[test]
    fn state_committed_stage_without_commit_flag_is_rejected() {
        // Reverse direction of the commitment invariant: reaching StateCommitted means the
        // commit flag is set. (Pinned as a named test per the invariant.)
        let r = receipt(ReceiptStage::StateCommitted, true, false, Some(1));
        assert_eq!(
            r.assert_consistent(),
            Err(ReceiptConsistencyError::StateCommittedStageWithoutCommitFlag)
        );
    }

    // ── Wire-boundary enforcement (row 9: trust boundary) ───────────────
    // The invariant must hold when a receipt crosses the serde/RPC boundary,
    // not only when a caller voluntarily calls assert_consistent(). A public
    // opt-in method is bypassable; these tests pin the actual deserialization
    // path so a retro-promoted receipt cannot even be constructed from JSON.

    #[test]
    fn wire_boundary_rejects_retro_promoted_receipt() {
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":true,"state_committed":false,"reason":"x","operation_id":1,"device_epoch":7,"stage":"encoded","readback_revision":null,"expected_response":null,"failure_stage":null}}"#;
        let parsed: Result<RpcResult, _> = serde_json::from_str(json);
        assert!(
            parsed.is_err(),
            "a transmitted:true / stage:encoded receipt must be rejected at the wire boundary, got {:?}",
            parsed
        );
    }

    #[test]
    fn wire_boundary_rejects_commit_without_transmit() {
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":false,"state_committed":true,"reason":"x","operation_id":1,"device_epoch":7,"stage":"state_committed","readback_revision":3,"expected_response":null,"failure_stage":null}}"#;
        let parsed: Result<RpcResult, _> = serde_json::from_str(json);
        assert!(
            parsed.is_err(),
            "a state_committed:true / transmitted:false receipt must be rejected at the wire boundary, got {:?}",
            parsed
        );
    }

    #[test]
    fn wire_boundary_accepts_consistent_encoded_receipt() {
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":false,"state_committed":false,"reason":"offline encode","operation_id":0,"device_epoch":0,"stage":"encoded","readback_revision":null,"expected_response":null,"failure_stage":null}}"#;
        match serde_json::from_str::<RpcResult>(json) {
            Ok(RpcResult::Control(receipt)) => {
                assert!(!receipt.transmitted);
                assert!(!receipt.state_committed);
                assert_eq!(receipt.stage, ReceiptStage::Encoded);
            }
            other => panic!(
                "consistent encoded receipt should deserialize, got {:?}",
                other
            ),
        }
    }

    // ── Revision consistency (item 4): a committed readback revision may only exist once the
    //    lifecycle actually committed — and a committed receipt must carry one. Aligns the wire
    //    invariant with the scheduler, which allocates ReadbackRevision exactly once, right
    //    before StateCommitted. These are RED against the current flag-only invariant. ──

    #[test]
    fn rejects_readback_revision_before_commit() {
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":false,"state_committed":false,"reason":"x","operation_id":1,"device_epoch":7,"stage":"encoded","readback_revision":3,"expected_response":null,"failure_stage":null}}"#;
        let parsed: Result<RpcResult, _> = serde_json::from_str(json);
        assert!(
            parsed.is_err(),
            "an encoded-stage receipt carrying readback_revision:3 must be rejected, got {:?}",
            parsed
        );
    }

    #[test]
    fn rejects_readback_revision_at_acknowledged_stage() {
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":true,"state_committed":false,"reason":"x","operation_id":1,"device_epoch":7,"stage":"acknowledged","readback_revision":3,"expected_response":null,"failure_stage":null}}"#;
        let parsed: Result<RpcResult, _> = serde_json::from_str(json);
        assert!(
            parsed.is_err(),
            "an acknowledged-stage receipt carrying a revision must be rejected (revision is only assigned at commit), got {:?}",
            parsed
        );
    }

    #[test]
    fn rejects_committed_receipt_without_revision() {
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":true,"state_committed":true,"reason":"x","operation_id":1,"device_epoch":7,"stage":"state_committed","readback_revision":null,"expected_response":null,"failure_stage":null}}"#;
        let parsed: Result<RpcResult, _> = serde_json::from_str(json);
        assert!(
            parsed.is_err(),
            "a state_committed receipt must carry a readback revision, but this one has none: {parsed:?}"
        );
    }

    #[test]
    fn accepts_committed_receipt_with_revision() {
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":true,"state_committed":true,"reason":"ok","operation_id":1,"device_epoch":7,"stage":"state_committed","readback_revision":5,"expected_response":null,"failure_stage":null}}"#;
        match serde_json::from_str::<RpcResult>(json) {
            Ok(RpcResult::Control(receipt)) => {
                assert!(receipt.transmitted);
                assert!(receipt.state_committed);
                assert_eq!(receipt.readback_revision, Some(5));
            }
            other => panic!(
                "a committed receipt with a revision should deserialize, got {:?}",
                other
            ),
        }
    }

    #[test]
    fn rejects_acknowledged_stage_without_transmit_flag() {
        // Reaching Acknowledged necessarily means the bytes went out; transmitted:false at that
        // stage is a bidirectional flag/stage disagreement (Failed is the only free stage).
        let json = r#"{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":false,"state_committed":false,"reason":"x","operation_id":1,"device_epoch":7,"stage":"acknowledged","readback_revision":null,"expected_response":null,"failure_stage":null}}"#;
        let parsed: Result<RpcResult, _> = serde_json::from_str(json);
        assert!(
            parsed.is_err(),
            "an acknowledged-stage receipt with transmitted:false must be rejected: {parsed:?}"
        );
    }

    // ── Full RpcResponse envelope: the actual wire type carries these receipts. Pin that the
    //    invariant propagates through the envelope (not just the bare RpcResult) and that a
    //    valid receipt's serialized field shape stays stable across a round-trip. ──

    #[test]
    fn wire_envelope_rejects_nested_contradictory_receipt() {
        let json = r#"{"id":42,"result":{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":true,"state_committed":true,"reason":"x","operation_id":1,"device_epoch":7,"stage":"acknowledged","readback_revision":3,"expected_response":null,"failure_stage":null}},"error":null}"#;
        let parsed: Result<RpcResponse, _> = serde_json::from_str(json);
        assert!(
            parsed.is_err(),
            "a state_committed:true / stage:acknowledged receipt nested in an RpcResponse must be rejected at the wire boundary, got {:?}",
            parsed
        );
    }

    #[test]
    fn wire_envelope_accepts_nested_consistent_receipt_and_preserves_fields() {
        let json = r#"{"id":7,"result":{"type":"control","value":{"name":"set_pre_gain","encoded_hex":"70aa","transmitted":false,"state_committed":false,"reason":"offline encode","operation_id":0,"device_epoch":0,"stage":"encoded","readback_revision":null,"expected_response":null,"failure_stage":null}},"error":null}"#;
        match serde_json::from_str::<RpcResponse>(json) {
            Ok(response) => {
                assert_eq!(response.id, 7);
                assert!(response.error.is_none());
                match response.result.expect("a control result is present") {
                    RpcResult::Control(receipt) => {
                        assert!(!receipt.transmitted);
                        assert!(!receipt.state_committed);
                        assert_eq!(receipt.stage, ReceiptStage::Encoded);
                        assert_eq!(receipt.readback_revision, None);
                    }
                    other => panic!("expected a Control result, got {:?}", other),
                }
            }
            Err(error) => panic!(
                "consistent nested receipt should deserialize, got {}",
                error
            ),
        }
    }

    #[test]
    fn receipt_serialization_roundtrip_preserves_field_shape() {
        let receipt = ControlReceipt::encoded_only("set_pre_gain", "70aa");
        let serialized = serde_json::to_value(&receipt).expect("a receipt serializes to JSON");
        // The wire field shape the daemon/UI rely on must remain present and stable.
        for key in [
            "name",
            "encoded_hex",
            "transmitted",
            "state_committed",
            "stage",
            "readback_revision",
        ] {
            assert!(
                serialized.get(key).is_some(),
                "serialized receipt lost field `{key}`"
            );
        }
        let restored: ControlReceipt =
            serde_json::from_value(serialized).expect("a valid receipt round-trips");
        assert_eq!(receipt, restored);
    }
}
