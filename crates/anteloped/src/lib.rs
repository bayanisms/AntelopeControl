use ac_ipc::{
    ControlIntent, ControlReadback, ControlReceipt, DaemonSnapshot, DeviceIdentity, ReceiptStage,
    RpcMethod, RpcRequest, RpcResponse, RpcResult,
};
use ac_proto::{decode_packet, Packet, Protocol};
use ac_schema::bitpack::{decode_fields, Value as SchemaValue};
use parking_lot::{Mutex, RwLock};
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub mod afx2daw_channels;
pub mod afx2daw_host;
mod afx_meters;
mod afx_rack_control;
pub mod afx_registry;
pub mod close_quiescence;
pub mod device_control;
pub mod hydration;
mod ipc_transport;
pub mod offline_hydration;
pub mod read_only;
mod read_refresh;
pub mod retry_quiescence;
#[cfg(test)]
mod retry_quiescence_tests;
pub mod scheduler;
pub mod session_activity;
mod session_observation;

use scheduler::{
    DeviceEpoch, IoError, OperationRequest, Response, ResponseIdentity, Scheduler, SchedulerIo,
};

/// Explicit transport backend mode for the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportMode {
    /// Production default: encode and return `encoded_only` receipts. No stateful scheduler.
    EncodeOnly,
    /// Sole GET-only owner; verified startup/reconnect hydration, no SET path.
    ReadOnlyHydration,
    /// User-authorized typed writes on the startup/reconnect owner.
    DeviceControl,
    /// Fake/simulated transport: route through a stateful scheduler with deterministic IO.
    /// Only controls explicitly qualified for fake writes will commit; others remain encode-only.
    FakeTransport,
    /// Live hardware writes over a single persistent HID owner worker. Entry is
    /// type-gated by [`ac_device::LiveGuard`]; only WRITE_QUALIFIED_CAPABILITIES
    /// scopes may commit, validated by [`validate_live_write_scope`] against a
    /// current-epoch baseline before any transmission.
    LiveWrite,
}

/// Injectable policy controlling what the fake device returns on readback.
/// Each variant exercises the same daemon→scheduler→IO route as success;
/// they never bypass validation or fabricate receipts directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FakeReadbackPolicy {
    /// Readback converges: the decoded transmitted body is returned (success path).
    #[default]
    Converged,
    /// No readback arrives (ACK-only / MissingResponse).
    Missing,
    /// Readback arrives with a corrupted payload (mismatch → MalformedResponse).
    Mismatch,
    /// Readback arrives tagged with an old device epoch (StaleResponse).
    StaleEpoch,
}

/// Deterministic fake device IO that derives readback from transmitted bytes
/// via the real framing decoder. Never opens a real HID connection.
struct FakeDeviceIo {
    last_transmitted: Vec<u8>,
    policy: FakeReadbackPolicy,
}

impl FakeDeviceIo {
    fn new() -> Self {
        Self {
            last_transmitted: Vec::new(),
            policy: FakeReadbackPolicy::default(),
        }
    }

    /// Decode the transmitted SET frame using the production framing parser
    /// to extract the body. This exercises the same code path that will
    /// parse real device responses in production.
    fn decoded_body(&self) -> Vec<u8> {
        match decode_packet(&self.last_transmitted) {
            Ok(Packet::Set { body, .. }) => body,
            _ => Vec::new(),
        }
    }
}

impl SchedulerIo for FakeDeviceIo {
    fn encode(&mut self, operation: &scheduler::ScheduledOperation) -> Result<Vec<u8>, IoError> {
        Ok(operation.request.payload.clone())
    }

    fn transmit(&mut self, _expected: &ResponseIdentity, encoded: &[u8]) -> Result<usize, IoError> {
        self.last_transmitted = encoded.to_vec();
        Ok(encoded.len())
    }

    fn receive_ack(
        &mut self,
        expected: &ResponseIdentity,
        _timeout: Duration,
    ) -> Result<Option<Response>, IoError> {
        // The fake device always acknowledges (the readback stage is where policies diverge).
        Ok(Some(Response::new(expected.clone(), Vec::new())))
    }

    fn readback(
        &mut self,
        expected: &ResponseIdentity,
        _timeout: Duration,
    ) -> Result<Option<Response>, IoError> {
        match self.policy {
            FakeReadbackPolicy::Converged => {
                let body = self.decoded_body();
                Ok(Some(Response::new(expected.clone(), body)))
            }
            FakeReadbackPolicy::Missing => Ok(None),
            FakeReadbackPolicy::Mismatch => {
                let mut body = self.decoded_body();
                if body.is_empty() {
                    body.push(0xFF);
                } else {
                    body[0] ^= 0xFF;
                }
                Ok(Some(Response::new(expected.clone(), body)))
            }
            FakeReadbackPolicy::StaleEpoch => {
                let mut stale_identity = expected.clone();
                stale_identity.device_epoch =
                    scheduler::DeviceEpoch::new(expected.device_epoch.get().saturating_sub(1));
                let body = self.decoded_body();
                Ok(Some(Response::new(stale_identity, body)))
            }
        }
    }
}

/// Controls explicitly qualified for fake-write in `FakeTransport` mode.
/// Adding a control here is a deliberate governance decision, not an accident.
const FAKE_WRITE_QUALIFIED_COMMANDS: &[&str] = &[
    "set_adat_gain",
    "set_volume",
    "set_mute",
    "set_dim",
    "set_samp_rate",
    "set_sync_source",
    "set_spdif_gain",
    "set_pre_gain",
    "set_pre_type",
    "set_pre_phase_inv",
    "set_mixer",
    "set_brightness",
    "set_mic_emulation",
    "set_spdif_src",
    "set_monitor_out",
    "set_panning_law",
    "preset_recall",
    "set_reverb_config",
    "set_reverb_return",
    "set_reverb_send",
    "preset_save",
    "set_routing",
    // NOTE: set_pre_phantom deliberately ABSENT. Phantom +48V is a hardware-risk
    // control; it qualifies only in a supervised T4 session on the physical
    // device, never through the deterministic fake backend.
];

/// Intent-aware qualification: the command must be in the explicit allowlist
/// AND fall within this slice's qualified control set. The first slices
/// qualify ADAT channel 0 and main output volume (output id 0); siblings stay
/// encode-only until their readback-keying contract lands (otherwise `fields.id`
/// from a different channel could confirm the wrong store entry).
fn is_fake_write_qualified(intent: &ControlIntent) -> bool {
    // AFX confs are qualified as a family via the governed registry: the
    // plugin stem must resolve, which the executor validates again at encode.
    if matches!(intent, ControlIntent::SetAfxConf { .. }) {
        return true;
    }
    if !FAKE_WRITE_QUALIFIED_COMMANDS.contains(&command_name(intent)) {
        return false;
    }
    matches!(
        intent,
        ControlIntent::SetAdatGain { channel: 0, .. }
            | ControlIntent::SetVolume { .. }
            | ControlIntent::SetOutputMute { .. }
            | ControlIntent::SetOutputDim { .. }
            // Clock controls are single-instance (no id field), so no scoping needed.
            | ControlIntent::SetSampleRate { .. }
            | ControlIntent::SetSyncSource { .. }
            // S/PDIF channel 0 only; ch1 stays encode-only until its slice.
            | ControlIntent::SetSpdifGain { channel: 0, .. }
            // All ADAT channels are qualified now that readbacks key per
            // instance (`set_adat_gain#<id>`), so siblings cannot collide.
            | ControlIntent::SetAdatGain { .. }
            // Preamp channels 0–3 (per-instance keyed). Phantom intentionally
            // excluded: hardware-risk control, qualified last on the device.
            | ControlIntent::SetPreGain { .. }
            | ControlIntent::SetPreType { .. }
            | ControlIntent::SetPrePhase { .. }
            // Mixer strips (composite instance: mixer × channel).
            | ControlIntent::SetMixer { .. }
            // Panel brightness (single-instance) and mic emulation
            // (keyed by preamp_ch).
            | ControlIntent::SetBrightness { .. }
            | ControlIntent::SetMicEmulation { .. }
            // Single-instance selector controls.
            | ControlIntent::SetSpdifSrc { .. }
            | ControlIntent::SetMonitorOut { .. }
            | ControlIntent::SetPanningLaw { .. }
            // Scene recall: an action command; verify via 0x73 current_preset.
            | ControlIntent::RecallPreset { .. }
            | ControlIntent::SetReverbConfig { .. }
            | ControlIntent::SetReverbReturn { .. }
            | ControlIntent::SetReverbSend { .. }
            | ControlIntent::SavePreset { .. }
            | ControlIntent::SetRouting { .. }
    )
}

/// Typed current-epoch baseline state for one hardware-qualified scope.
///
/// Backend authority for live-write validation and RMW — deliberately NOT
/// derived from the loosely-keyed JSON `ControlReadback` map, whose keys and
/// shapes have drifted historically (`get_routing#0` vs `set_routing#0`,
/// routing arrays vs flattened `periph_id_N`/`channel_N`, GET baselines vs
/// committed SET readbacks). Generic JSON readbacks remain available for UI
/// serialization only.
#[derive(Debug, Clone, PartialEq)]
pub enum QualifiedBaseline {
    Panning {
        panning: u8,
    },
    ReverbConfig {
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
    RoutingBank {
        bank: u8,
        /// Exactly 32 entries of (in_periph_id, in_chann).
        entries: Vec<(u8, u8)>,
    },
}

impl QualifiedBaseline {
    /// The capability intent this baseline satisfies readiness for.
    pub fn capability_intent(&self) -> &'static str {
        match self {
            QualifiedBaseline::Panning { .. } => "set_panning_law",
            QualifiedBaseline::ReverbConfig { mixer_id, .. } if *mixer_id == 0 => {
                "set_reverb_config"
            }
            QualifiedBaseline::RoutingBank { bank, .. } if *bank == 0 => "set_routing_bank",
            _ => "",
        }
    }

    /// The `control_readbacks` key this baseline publishes under, carrying
    /// its own mixer or bank index so it can never land on another's key.
    pub fn readback_key(&self) -> String {
        match self {
            QualifiedBaseline::Panning { .. } => "set_panning_law".to_string(),
            QualifiedBaseline::ReverbConfig { mixer_id, .. } => {
                format!("set_reverb_config#{mixer_id}")
            }
            QualifiedBaseline::RoutingBank { bank, .. } => format!("set_routing#{bank}"),
        }
    }

    /// True when this baseline is complete enough to authorize its scope
    /// (routing requires exactly 32 entries; reverb requires mixer 0).
    pub fn is_complete(&self) -> bool {
        match self {
            QualifiedBaseline::Panning { .. } => true,
            QualifiedBaseline::ReverbConfig { mixer_id, .. } => *mixer_id == 0,
            QualifiedBaseline::RoutingBank { entries, .. } => entries.len() == 32,
        }
    }
}

/// A typed baseline bound to the device generation it was captured in.
#[derive(Debug, Clone, PartialEq)]
pub struct BaselineRecord {
    pub device_epoch: u64,
    pub readback_revision: u64,
    pub value: QualifiedBaseline,
}

impl BaselineRecord {
    /// True when this record belongs to the given epoch AND is complete.
    pub fn valid_for(&self, device_epoch: u64) -> bool {
        self.device_epoch == device_epoch && self.value.is_complete()
    }
}

/// Requests the persistent live worker accepts over its channel.
#[derive(Debug)]
pub enum LiveWorkerRequest {
    /// Internal read-only seam. No production startup or RPC caller enables
    /// these unqualified GETs; tests exercise it with scripted I/O only.
    HydrateReadDomains {
        targets: Vec<hydration::ReadTarget>,
        reply: std::sync::mpsc::Sender<Result<ac_ipc::ReadHydration, String>>,
    },
    /// Perform current-epoch baseline hydration for all qualified scopes
    /// (panning law GET, mixer-0 reverb config GET, bank-0 routing entries GET).
    HydrateQualifiedBaselines {
        reply: std::sync::mpsc::Sender<Result<BTreeMap<&'static str, BaselineRecord>, String>>,
    },
    /// Apply one validated intent through the transaction engine.
    Apply {
        intent: ControlIntent,
        reply: std::sync::mpsc::Sender<Result<LiveTransactionCommit, LiveTransactionError>>,
    },
    Shutdown,
}

pub struct DaemonCore {
    pub(crate) retry_admission: Arc<retry_quiescence::AdmissionGate>,
    pub(crate) session_activity: Arc<session_activity::Ledger>,
    afx2daw_channels: Mutex<afx2daw_channels::Channels>,
    native_host: Mutex<afx2daw_host::runtime::Manager<afx2daw_host::DeviceBackend>>,
    protocol: Mutex<Protocol>,
    snapshot: RwLock<DaemonSnapshot>,
    transport_mode: Mutex<TransportMode>,
    fake_scheduler: Mutex<Option<Scheduler<FakeDeviceIo>>>,
    /// Live-write device epoch (set by enable_live_writes after a verified HID
    /// open; zero while EncodeOnly/FakeTransport). The persistent HID-owner
    /// worker will own the handle; this tracks its generation.
    live_device_epoch: Mutex<u64>,
    read_only_epoch: Mutex<u64>,
    read_refresh: Mutex<read_refresh::ReadRefresh>,
    afx_meter_cache: Mutex<afx_meters::MeterCache>,
    /// Typed current-epoch baselines for hardware-qualified scopes. Backend
    /// authority for live-write validation and RMW — deliberately separate
    /// from the generic JSON control_readbacks map (which stays UI-only).
    /// Shared with the live worker: the worker is the writer, snapshot()/the
    /// validator are readers. Keyed by CAPABILITY intent (set_routing_bank).
    qualified_baselines: Arc<Mutex<BTreeMap<&'static str, BaselineRecord>>>,
    /// Schema source for the worker's own Protocol instance.
    report_format_path: PathBuf,
    /// Channel to the persistent live worker (present only in LiveWrite mode).
    live_worker: Mutex<Option<std::sync::mpsc::Sender<LiveWorkerRequest>>>,
    control_owner: Mutex<Option<std::sync::mpsc::SyncSender<device_control::OwnerJob>>>,
}

pub fn serve_connection(core: &DaemonCore, mut stream: UnixStream) -> anyhow::Result<()> {
    let request_line = ipc_transport::read_request(&mut stream)?;
    if request_line.is_empty() {
        anyhow::bail!("empty IPC request");
    }
    if request_line.len() > ac_ipc::MAX_MESSAGE_BYTES {
        anyhow::bail!("IPC request exceeded {} bytes", ac_ipc::MAX_MESSAGE_BYTES);
    }
    let request: RpcRequest = serde_json::from_slice(&request_line)?;
    let response = core.handle_request(request);
    let mut bytes = serde_json::to_vec(&response)?;
    bytes.push(b'\n');
    ipc_transport::write_response(&mut stream, &bytes)?;
    Ok(())
}

impl DaemonCore {
    pub fn new(report_format: impl AsRef<Path>) -> Result<Self, ac_proto::ProtoError> {
        let report_format_path = report_format.as_ref().to_path_buf();
        Ok(Self {
            retry_admission: retry_quiescence::AdmissionGate::new(),
            session_activity: session_activity::Ledger::new(),
            afx2daw_channels: Mutex::new(afx2daw_channels::Channels::default()),
            native_host: Mutex::new(Default::default()),
            protocol: Mutex::new(Protocol::load(&report_format_path)?),
            snapshot: RwLock::new(DaemonSnapshot::default()),
            transport_mode: Mutex::new(TransportMode::EncodeOnly),
            fake_scheduler: Mutex::new(None),
            live_device_epoch: Mutex::new(0),
            read_only_epoch: Mutex::new(0),
            read_refresh: Mutex::new(read_refresh::ReadRefresh::default()),
            afx_meter_cache: Mutex::new(Default::default()),
            qualified_baselines: Arc::new(Mutex::new(BTreeMap::new())),
            report_format_path,
            live_worker: Mutex::new(None),
            control_owner: Mutex::new(None),
        })
    }

    /// The active backend, its wire name and its epoch. `cached_epoch` stands
    /// when a fake transport has no scheduler to ask.
    fn transport_identity(&self, cached_epoch: u64) -> (TransportMode, &'static str, u64) {
        let mode = {
            let guard = self.transport_mode.lock();
            *guard
        };
        match mode {
            TransportMode::DeviceControl => (mode, "device_control", *self.read_only_epoch.lock()),
            TransportMode::ReadOnlyHydration => (mode, "read_only", *self.read_only_epoch.lock()),
            TransportMode::EncodeOnly => (mode, "encode_only", 0),
            TransportMode::FakeTransport => {
                let epoch = self
                    .fake_scheduler
                    .lock()
                    .as_ref()
                    .map_or(cached_epoch, |scheduler| scheduler.device_epoch().get());
                (mode, "fake_transport", epoch)
            }
            TransportMode::LiveWrite => (mode, "live_write", *self.live_device_epoch.lock()),
        }
    }

    fn afx_meter_reading(
        &self,
        connected: bool,
        mode: TransportMode,
        hydration: &ac_ipc::ReadHydration,
        device_epoch: u64,
    ) -> Option<Box<JsonValue>> {
        if !connected
            || !matches!(
                mode,
                TransportMode::ReadOnlyHydration | TransportMode::DeviceControl
            )
        {
            return None;
        }
        self.afx_meter_cache
            .lock()
            .snapshot(hydration, device_epoch, std::time::Instant::now())
            .map(Box::new)
    }

    /// The cached readings a display poll needs. Touches no device; each guard
    /// is scoped as in `snapshot`.
    pub fn meters(&self) -> ac_ipc::MeterSnapshot {
        let (connected, hydrated, hydrated_domains, hydration, decoded, cached_epoch) = {
            let guard = self.snapshot.read();
            (
                guard.connected,
                guard.hydrated,
                guard.hydrated_domains.clone(),
                guard.read_hydration.clone(),
                guard.decoded_0x73.as_ref().map(meter_fields),
                guard.device_epoch,
            )
        };
        let (mode, transport_mode, device_epoch) = self.transport_identity(cached_epoch);
        let afx_meters = self.afx_meter_reading(connected, mode, &hydration, device_epoch);
        ac_ipc::MeterSnapshot {
            connected,
            hydrated,
            transport_mode: transport_mode.into(),
            hydrated_domains,
            decoded_0x73: decoded,
            afx_meters,
            device_epoch,
            read_hydration_epoch: hydration.device_epoch,
            fixture_origin: hydration.fixture_origin.is_some(),
        }
    }

    /// Build a point-in-time `DaemonSnapshot`. `transport_mode` and the active
    /// `device_epoch` are derived from the typed internal state at read time so
    /// they cannot drift from what the scheduler actually holds — this is what
    /// keeps the frontend epoch logic honest instead of silently comparing
    /// against a serde-default zero.
    ///
    /// Lock order: each guard is scoped so no lock is held across another lock
    /// acquisition. `device_epoch` is explicitly zeroed in EncodeOnly mode to
    /// prevent a stale value leaking from a prior FakeTransport session.
    pub fn snapshot(&self) -> DaemonSnapshot {
        let mut snap = {
            let guard = self.snapshot.read();
            guard.clone()
        };

        let (mode, transport_mode, device_epoch) = self.transport_identity(snap.device_epoch);
        snap.transport_mode = transport_mode.into();
        snap.device_epoch = device_epoch;

        match mode {
            TransportMode::DeviceControl => {
                snap.writes_enabled = snap.connected
                    && snap.read_hydration.progress.phase == ac_ipc::HydrationPhase::Ready;
                snap.control_commands = if snap.writes_enabled {
                    device_control::COMMANDS
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                } else {
                    Vec::new()
                };
            }
            TransportMode::ReadOnlyHydration => snap.writes_enabled = false,
            TransportMode::EncodeOnly | TransportMode::FakeTransport | TransportMode::LiveWrite => {
            }
        }

        snap.afx_meters =
            self.afx_meter_reading(snap.connected, mode, &snap.read_hydration, device_epoch);

        // Field/address-scoped write capabilities come from the ARCHIVED
        // hardware-qualification evidence (WRITE_QUALIFIED_CAPABILITIES in
        // ac-device), NOT from GOVERNED_PLANS: a governed plan only permits a
        // supervised reversible attempt; a capability exists solely where the
        // cycle COMPLETED with the target verified. daw_mode is governed but
        // its live write failed — it must never appear here.
        //
        // `ready` is computed from TYPED current-epoch baseline state — never
        // from the generic JSON control_readbacks map, and never from command
        // names alone. Routing uses set_routing_bank (NOT schema set_routing).
        let baselines = self.qualified_baselines.lock();
        snap.write_capabilities = ac_device::WRITE_QUALIFIED_CAPABILITIES
            .iter()
            .copied()
            .map(|cap| {
                let mut wc = Self::write_capability_from_qualified(cap);
                wc.ready = mode != TransportMode::ReadOnlyHydration
                    && baselines
                        .get(cap.intent)
                        .map(|record| record.valid_for(snap.device_epoch))
                        .unwrap_or(false);
                wc
            })
            .collect();
        drop(baselines);

        let refresh = self.read_refresh.lock().status(std::time::Instant::now());
        snap.read_refresh = if matches!(
            mode,
            TransportMode::ReadOnlyHydration | TransportMode::DeviceControl
        ) && refresh.device_epoch == snap.device_epoch
        {
            Box::new(refresh)
        } else {
            Default::default()
        };
        // Device operations call snapshot while holding their owner lock.
        // Never block/re-enter either lock or synthesize an empty owner list.
        snap.afx2daw_ownership = self
            .afx2daw_channels
            .try_lock()
            .map(|c| Box::new(c.status()));
        snap.afx2daw_host = self
            .native_host
            .try_lock()
            .map(|mut h| Box::new(h.status()));
        snap
    }

    /// Derive one field/address-scoped UI capability from an archived
    /// hardware-qualified capability record. `ready` starts false; the live/
    /// fake readback path promotes it once a current-epoch baseline for the
    /// exact scope has been hydrated.
    pub fn write_capability_from_qualified(
        cap: ac_device::QualifiedWriteCapability,
    ) -> ac_ipc::WriteCapability {
        use ac_ipc::{WriteCapability, WriteScope};
        let evidence = cap.evidence.to_string();
        let scope = match cap.kind {
            ac_device::CapabilityKind::Scalar => WriteScope::Scalar {
                field: "panning".to_string(),
                min: cap.min,
                max: cap.max,
            },
            ac_device::CapabilityKind::ReverbField => WriteScope::ReverbField {
                mixer_id: cap.address as u8,
                mutable_fields: vec!["predelay".to_string()],
                min: cap.min,
                max: cap.max,
            },
            ac_device::CapabilityKind::RoutingEntry => WriteScope::RoutingEntry {
                bank: cap.address as u8,
                entry: cap.entry,
                preserve_periph_id: 0,
                mutable_field: "in_chann".to_string(),
                min: cap.min,
                max: cap.max,
            },
        };
        WriteCapability {
            intent: cap.intent.to_string(),
            evidence,
            ready: false,
            scope,
        }
    }

    pub fn set_connected_device(&self, device: &ac_device::DeviceInfo) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)
        else {
            return;
        };
        let Ok(_publication) = self.admit_generation_publication() else {
            return;
        };
        let mut snapshot = self.snapshot.write();
        snapshot.connected = true;
        snapshot.hydrated = false;
        snapshot.hydration_state = "awaiting_0x73_main_status".into();
        snapshot.state_source = "live_hid_observer".into();
        snapshot.device = Some(DeviceIdentity {
            serial: device.serial.clone().unwrap_or_default(),
            product: device.product.clone().unwrap_or_else(|| "Discrete4".into()),
            usage_page: device.usage_page,
            usage: device.usage,
            interface_number: device.interface_number,
        });
        snapshot.last_error = None;
    }

    /// New GET-only connection generation. All prior domain values and write
    /// receipts are discarded before the first request is sent.
    pub fn begin_read_only_session(&self, device: &ac_device::DeviceInfo) -> Result<u64, String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)?;
        let _publication = self.admit_generation_publication()?;
        let mut mode = self.transport_mode.lock();
        if *mode != TransportMode::EncodeOnly {
            return Err("cannot replace an active transport with a GET-only owner".into());
        }
        let mut active = self.read_only_epoch.lock();
        let mut snapshot = self.snapshot.write();
        let epoch = next_device_epoch();
        *snapshot = DaemonSnapshot {
            connected: true,
            device_epoch: epoch,
            transport_mode: "read_only".into(),
            state_source: "get_only_hid_owner".into(),
            hydration_state: "startup_get_hydrating".into(),
            device: Some(DeviceIdentity {
                serial: device.serial.clone().unwrap_or_default(),
                product: device.product.clone().unwrap_or_else(|| "Discrete4".into()),
                usage_page: device.usage_page,
                usage: device.usage,
                interface_number: device.interface_number,
            }),
            ..DaemonSnapshot::default()
        };
        *active = epoch;
        *mode = TransportMode::ReadOnlyHydration;
        self.read_refresh.lock().begin(epoch);
        Ok(epoch)
    }

    pub(crate) fn begin_control_session(
        &self,
        device: &ac_device::DeviceInfo,
        sender: std::sync::mpsc::SyncSender<device_control::OwnerJob>,
    ) -> Result<u64, String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)?;
        let _publication = self.admit_generation_publication()?;
        let epoch = self.begin_read_only_session(device)?;
        *self.control_owner.lock() = Some(sender);
        *self.transport_mode.lock() = TransportMode::DeviceControl;
        let mut snapshot = self.snapshot.write();
        snapshot.transport_mode = "device_control".into();
        snapshot.state_source = "user_authorized_hid_owner".into();
        Ok(epoch)
    }

    pub(crate) fn read_only_frame(&self, epoch: u64, protocol: &Protocol, frame: &[u8]) {
        let mode = self.transport_mode.lock();
        let active = self.read_only_epoch.lock();
        if !matches!(
            *mode,
            TransportMode::ReadOnlyHydration | TransportMode::DeviceControl
        ) || *active != epoch
        {
            return;
        }
        match classify_unsolicited_frame(protocol, frame) {
            Some(LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::MainStatus(event))) => {
                self.update_main_status(&event)
            }
            Some(LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::AfxMeters(event))) => {
                self.update_afx_meters(&event);
                self.afx_meter_cache.lock().observe(
                    epoch,
                    &event.schema_data,
                    std::time::Instant::now(),
                );
            }
            Some(LiveCyclicEvent::Rejected(error)) => {
                self.reject_frame(error);
                if frame.first() == Some(&0x83) || frame.get(..2) == Some(&[0, 0x83]) {
                    self.afx_meter_cache.lock().reject_sample(epoch);
                }
            }
            None => {}
        }
    }

    pub(crate) fn end_read_only_session(&self, epoch: u64, error: impl Into<String>) {
        let error = error.into();
        let mut mode = self.transport_mode.lock();
        let mut active = self.read_only_epoch.lock();
        if !matches!(
            *mode,
            TransportMode::ReadOnlyHydration | TransportMode::DeviceControl
        ) || *active != epoch
        {
            return;
        }
        let Ok(Some(_cleanup)) = self.retry_admission.admit_connection_cleanup() else {
            return;
        };
        self.afx2daw_channels.lock().invalidate(epoch, &error);
        let mut snapshot = self.snapshot.write();
        *snapshot = DaemonSnapshot {
            hydration_state: "disconnected".into(),
            state_source: "get_only_owner_disconnected".into(),
            last_error: Some(error),
            ..DaemonSnapshot::default()
        };
        *active = 0;
        *self.control_owner.lock() = None;
        *mode = TransportMode::EncodeOnly;
        self.read_refresh.lock().clear();
    }

    /// Publish a completed GET batch from the current owner only. GET data
    /// never grants write capabilities or creates committed write receipts.
    pub fn publish_read_hydration(&self, hydration: ac_ipc::ReadHydration) -> Result<(), String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)?;
        let mode = self.transport_mode.lock();
        match *mode {
            TransportMode::ReadOnlyHydration | TransportMode::DeviceControl => {
                let epoch = self.read_only_epoch.lock();
                self.install_read_hydration(hydration, *epoch)
            }
            TransportMode::LiveWrite => {
                let epoch = self.live_device_epoch.lock();
                self.install_read_hydration(hydration, *epoch)
            }
            TransportMode::FakeTransport => {
                let scheduler = self.fake_scheduler.lock();
                let epoch = scheduler
                    .as_ref()
                    .map(|s| s.device_epoch().get())
                    .unwrap_or(0);
                self.install_read_hydration(hydration, epoch)
            }
            TransportMode::EncodeOnly => Err("no active GET hydration owner".into()),
        }
    }

    fn install_read_hydration(
        &self,
        hydration: ac_ipc::ReadHydration,
        epoch: u64,
    ) -> Result<(), String> {
        if epoch == 0 || hydration.device_epoch != epoch {
            return Err("stale GET hydration device epoch".into());
        }
        let mut snapshot = self.snapshot.write();
        if !snapshot.connected {
            return Err("cannot publish GET hydration while disconnected".into());
        }
        // Authority is address-scoped in read_hydration; aggregate domains
        // are advertised only once their complete address set is present.
        for (domain, complete) in [
            ("mixers", (0..4).all(|i| hydration.mixers.contains_key(&i))),
            (
                "afx_order",
                (0..36).all(|i| hydration.afx_strips.contains_key(&i)),
            ),
            ("afx_available", hydration.afx_available.is_some()),
            ("mic_emulations", hydration.mic_emulations.is_some()),
            ("trim_configs", hydration.trim_configs.is_some()),
            ("panning_law_read", hydration.panning_law.is_some()),
            ("daw_mode_read", hydration.daw_mode.is_some()),
            ("feature_mask_read", hydration.feature_mask.is_some()),
            (
                "routing",
                (0..14).all(|bank| hydration.routing_banks.contains_key(&bank)),
            ),
            (
                "links",
                ["preamps", "adats", "spdifs", "mixer", "afx"]
                    .iter()
                    .all(|group| hydration.stereo_links.contains_key(*group)),
            ),
            (
                "reverb",
                hydration.reverb_config.is_some()
                    && hydration.reverb_returns.is_some()
                    && hydration.reverb_sends.is_some(),
            ),
            (
                "channel_sources",
                (9..=13).all(|bank| hydration.routing_banks.contains_key(&bank)),
            ),
        ] {
            snapshot.hydrated_domains.retain(|d| d != domain);
            if complete {
                snapshot.hydrated_domains.push(domain.into());
            }
        }
        let has_get_data = !hydration.mixers.is_empty()
            || !hydration.routing_banks.is_empty()
            || !hydration.afx_strips.is_empty()
            || hydration.afx_available.is_some()
            || hydration.afx_remaining_featured.is_some()
            || !hydration.afx_configs.is_empty()
            || !hydration.stereo_links.is_empty()
            || hydration.reverb_config.is_some()
            || hydration.reverb_returns.is_some()
            || hydration.reverb_sends.is_some()
            || hydration.mic_emulations.is_some()
            || hydration.trim_configs.is_some()
            || hydration.panning_law.is_some()
            || hydration.daw_mode.is_some()
            || hydration.feature_mask.is_some();
        let has_cyclic = snapshot
            .hydrated_domains
            .iter()
            .any(|d| d == "main_status_0x73");
        let has_baselines = snapshot
            .hydrated_domains
            .iter()
            .any(|d| d == "qualified_write_baselines");
        snapshot.hydrated = has_get_data || has_cyclic || has_baselines;
        if matches!(
            snapshot.transport_mode.as_str(),
            "read_only" | "device_control"
        ) {
            snapshot.hydration_state = match hydration.progress.phase {
                ac_ipc::HydrationPhase::Hydrating => "startup_get_hydrating",
                ac_ipc::HydrationPhase::Ready => "read_only_hydrated",
                ac_ipc::HydrationPhase::Partial => "partial_get_hydrated",
                ac_ipc::HydrationPhase::NotStarted => "awaiting_authoritative_state",
            }
            .into();
        } else if !has_cyclic && !has_baselines {
            snapshot.hydration_state = if has_get_data {
                "partial_get_hydrated"
            } else {
                "awaiting_authoritative_state"
            }
            .into();
        }
        *snapshot.read_hydration = hydration;
        self.afx_meter_cache
            .lock()
            .update_layout(&snapshot.read_hydration, epoch);
        Ok(())
    }

    pub(crate) fn meter_queue_needs_drain(&self, epoch: u64) -> bool {
        self.afx_meter_cache.lock().needs_drain(epoch)
    }

    pub(crate) fn meter_queue_drained(&self, epoch: u64) {
        self.afx_meter_cache.lock().queue_drained(epoch);
    }

    pub(crate) fn invalidate_meters_before_set(&self, epoch: u64) {
        self.afx_meter_cache.lock().invalidate_before_set(epoch);
    }

    pub fn update_main_status(&self, event: &ac_device::MainStatusEvent) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
        else {
            return;
        };
        let mut snapshot = self.snapshot.write();
        snapshot.connected = true;
        snapshot.hydrated = true;
        // Live-write mode's stronger "qualified_write_baselines_hydrated"
        // state must survive cyclic refreshes: demoting it would make the
        // UI write gate flap while the persistent owner is healthy.
        if snapshot.hydration_state != "qualified_write_baselines_hydrated"
            && !matches!(
                snapshot.transport_mode.as_str(),
                "read_only" | "device_control"
            )
        {
            snapshot.hydration_state = "partial_cyclic_hydrated".into();
        }
        if !snapshot
            .hydrated_domains
            .iter()
            .any(|domain| domain == "main_status_0x73")
        {
            snapshot.hydrated_domains.push("main_status_0x73".into());
        }
        snapshot.state_source = "live_hid_0x73_schema_prefix".into();
        snapshot.decoded_frames = snapshot.decoded_frames.saturating_add(1);
        snapshot.unmodeled_trailing_bytes = event.unmodeled_trailing.len();
        snapshot.decoded_0x73 = Some(schema_object_to_json(&event.decoded));
        snapshot.last_error = None;
    }

    pub fn update_afx_meters(&self, event: &ac_device::AfxMetersEvent) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
        else {
            return;
        };
        let mut snapshot = self.snapshot.write();
        snapshot.connected = true;
        snapshot.afx_0x83_frames = snapshot.afx_0x83_frames.saturating_add(1);
        snapshot.afx_0x83_payload_bytes = event.schema_data.len();
        snapshot.afx_0x83_unmodeled_trailing_bytes = event.unmodeled_trailing.len();
        snapshot.last_error = None;
    }

    pub fn reject_frame(&self, error: impl Into<String>) {
        let mut snapshot = self.snapshot.write();
        snapshot.rejected_frames = snapshot.rejected_frames.saturating_add(1);
        snapshot.last_error = Some(error.into());
    }

    pub fn disconnect(&self, error: impl Into<String>) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
        else {
            return;
        };
        if let Some(worker) = self.live_worker.lock().take() {
            let _ = worker.send(LiveWorkerRequest::Shutdown);
        }
        self.qualified_baselines.lock().clear();
        *self.live_device_epoch.lock() = 0;
        *self.read_only_epoch.lock() = 0;
        *self.control_owner.lock() = None;
        *self.transport_mode.lock() = TransportMode::EncodeOnly;
        self.read_refresh.lock().clear();
        let mut snapshot = self.snapshot.write();
        snapshot.connected = false;
        snapshot.device_epoch = 0;
        snapshot.hydrated = false;
        snapshot.writes_enabled = false;
        snapshot.hydration_state = "disconnected".into();
        snapshot.hydrated_domains.clear();
        snapshot.control_readbacks.clear();
        *snapshot.read_hydration = Default::default();
        snapshot.state_source = "observer_disconnected".into();
        snapshot.last_error = Some(error.into());
    }

    /// The owner loop enumerated USB and found no matching control interface.
    /// Records that as its own state so clients can say "device not found"
    /// instead of treating the absence like a connection still starting.
    /// Never touches a live session, and keeps the last disconnect error.
    /// Takes the same owner admission as `disconnect`, so it cannot overwrite
    /// a retry that is opening the device right now.
    pub fn note_device_absent(&self) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
        else {
            return;
        };
        let mut snapshot = self.snapshot.write();
        if snapshot.connected || snapshot.device_epoch != 0 {
            return;
        }
        snapshot.hydration_state = "device_absent".into();
        snapshot.state_source = "owner_device_absent".into();
    }

    pub fn attach_native_host_runtime(self: &Arc<Self>, renderer: PathBuf) -> Result<(), String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)?;
        self.native_host
            .lock()
            .attach(Arc::downgrade(self), renderer)
    }

    fn retry_admission_for_host(
        &self,
        read_only: bool,
    ) -> Result<Option<retry_quiescence::AdmissionPermit>, String> {
        if read_only {
            Ok(None)
        } else {
            self.retry_admission
                .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
                .map(Some)
        }
    }

    /// These locks must all be available behind a closed admission barrier.
    /// Unknown ownership is a refusal, never proof that a device worker is idle.
    fn inspect_retry_idle(&self) -> Result<(), String> {
        let mode = self
            .transport_mode
            .try_lock()
            .ok_or("Retry quiescence busy: transport state is locked")?;
        if *mode != TransportMode::EncodeOnly {
            return Err("Retry quiescence requires a disconnected production owner".into());
        }
        let active = self
            .read_only_epoch
            .try_lock()
            .ok_or("Retry quiescence busy: connection state is locked")?;
        let live = self
            .live_device_epoch
            .try_lock()
            .ok_or("Retry quiescence busy: live connection state is locked")?;
        let snapshot = self
            .snapshot
            .try_read()
            .ok_or("Retry quiescence busy: cached state is locked")?;
        if *active != 0 || *live != 0 || snapshot.connected || snapshot.device_epoch != 0 {
            return Err(
                "Retry quiescence scope changed: interface is connected or has an active epoch"
                    .into(),
            );
        }
        let worker = self
            .live_worker
            .try_lock()
            .ok_or("Retry quiescence busy: live owner state is locked")?;
        let owner = self
            .control_owner
            .try_lock()
            .ok_or("Retry quiescence busy: device owner state is locked")?;
        if worker.is_some() || owner.is_some() {
            return Err("Retry quiescence busy: a device owner remains installed".into());
        }
        let scheduler = self
            .fake_scheduler
            .try_lock()
            .ok_or("Retry quiescence busy: simulated owner state is locked")?;
        if scheduler.is_some() {
            return Err("Retry quiescence does not replace an installed simulated owner".into());
        }
        let channels = self
            .afx2daw_channels
            .try_lock()
            .ok_or("Retry quiescence busy: channel state is locked")?
            .status();
        if !channels.leases.is_empty() || !channels.orphaned_leases.is_empty() {
            return Err("Retry quiescence busy: AFX2DAW leases or recovery owners remain; channels were not cleared".into());
        }
        // Do not retain core locks while reaping a finished host's resources.
        drop(scheduler);
        drop(owner);
        drop(worker);
        drop(snapshot);
        drop(live);
        drop(active);
        drop(mode);
        let mut host = self
            .native_host
            .try_lock()
            .ok_or("Retry quiescence busy: native host state is locked")?;
        if !host.retry_is_idle() {
            return Err(
                "Retry quiescence busy: native plugin host or cleanup remains active".into(),
            );
        }
        Ok(())
    }

    fn retry_quiescence(
        &self,
        operation: ac_ipc::retry_quiescence::Operation,
    ) -> Result<ac_ipc::retry_quiescence::Reply, String> {
        use ac_ipc::retry_quiescence::Operation;
        operation.validate()?;
        match operation {
            Operation::Begin {
                request_id,
                expected_device_epoch,
            } => {
                // A finished thread retains its permit in its join result.
                // Reap only completed work; the closed barrier below provides
                // the actual proof and rechecks every other owner.
                if let Some(mut host) = self.native_host.try_lock() {
                    host.retry_is_idle();
                }
                self.retry_admission
                    .begin(&request_id, expected_device_epoch, || {
                        self.inspect_retry_idle()
                    })
            }
            Operation::Status { request_id } => self.retry_admission.status(&request_id),
            Operation::Commit { token } => self
                .retry_admission
                .commit(&token, || self.inspect_retry_idle()),
            Operation::Abort { token } => self.retry_admission.abort(&token),
        }
    }

    pub fn handle_request(&self, request: RpcRequest) -> RpcResponse {
        let result = match request.method {
            RpcMethod::CloseQuiescence { operation } => self
                .close_quiescence(operation)
                .map(RpcResult::CloseQuiescence),
            RpcMethod::SessionObservation => self
                .session_observation()
                .map(RpcResult::SessionObservation),
            RpcMethod::RetryQuiescence { operation } => self
                .retry_quiescence(operation)
                .map(RpcResult::RetryQuiescence),
            RpcMethod::Afx2dawHost { operation } => {
                let read_only = matches!(
                    &operation,
                    ac_ipc::afx2daw::HostOperation::Status
                        | ac_ipc::afx2daw::HostOperation::InspectRecovery { .. }
                );
                self.retry_admission_for_host(read_only)
                    .and_then(|_admission| self.native_host.lock().request(operation))
                    .map(RpcResult::Afx2dawHost)
            }
            RpcMethod::Afx2dawStatus => Ok(RpcResult::Afx2dawStatus(
                self.afx2daw_channels.lock().status(),
            )),
            RpcMethod::Afx2dawAtEpoch {
                device_epoch,
                operation,
            } => self
                .route_afx2daw(device_epoch, operation)
                .map(RpcResult::Afx2daw),
            RpcMethod::Ping => Ok(RpcResult::Pong),
            RpcMethod::GetSnapshot => Ok(RpcResult::Snapshot(self.snapshot())),
            RpcMethod::GetMeters => Ok(RpcResult::Meters(self.meters())),
            RpcMethod::RefreshReads { device_epoch } => self
                .request_read_refresh(device_epoch)
                .map(RpcResult::ReadRefresh),
            RpcMethod::Control(intent) => self.intent_handler(intent).map(RpcResult::Control),
            RpcMethod::ControlAtEpoch {
                device_epoch,
                intent,
            } => self
                .route_device_control(device_epoch, intent)
                .map(RpcResult::Control),
            RpcMethod::ReadAfxParameters {
                device_epoch,
                type_id,
                inst_id,
            } => self
                .route_afx_read(device_epoch, type_id, inst_id)
                .map(RpcResult::AfxParameters),
            RpcMethod::ReadAfxRack { device_epoch } => {
                self.route_afx_rack(device_epoch).map(RpcResult::AfxRack)
            }
        };
        match result {
            Ok(result) => RpcResponse::success(request.id, result),
            Err(error) => RpcResponse::error(request.id, error),
        }
    }

    fn request_read_refresh(&self, device_epoch: u64) -> Result<ac_ipc::ReadRefreshStatus, String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)?;
        let mode = self.transport_mode.lock();
        let active = self.read_only_epoch.lock();
        if !matches!(
            *mode,
            TransportMode::ReadOnlyHydration | TransportMode::DeviceControl
        ) || device_epoch == 0
            || *active != device_epoch
        {
            return Err("read refresh requires the active read-only device epoch".into());
        }
        self.read_refresh
            .lock()
            .request(device_epoch, std::time::Instant::now())
    }

    fn intent_handler(&self, intent: ControlIntent) -> Result<ControlReceipt, String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)?;
        let mode = *self.transport_mode.lock();
        if mode == TransportMode::DeviceControl {
            return Err("device control requires an explicit current epoch".into());
        }
        if mode == TransportMode::ReadOnlyHydration {
            return Err("hardware writes are disabled in read-only hydration mode".into());
        }
        if mode == TransportMode::LiveWrite {
            return self.route_live_transport(intent);
        }
        if mode == TransportMode::FakeTransport && is_fake_write_qualified(&intent) {
            return self.route_fake_transport(intent);
        }
        // Production default (and unqualified controls in fake mode): encode-only.
        self.encode_intent(intent)
    }

    fn route_live_transport(&self, intent: ControlIntent) -> Result<ControlReceipt, String> {
        let snapshot = self.snapshot();
        let baselines = self.qualified_baselines.lock().clone();
        if let ScopeCheck::Refused(reason) =
            validate_live_write_scope(&intent, &snapshot, &baselines)
        {
            // Pure validation refusal: nothing was transmitted, so the worker
            // and its current-epoch baselines stay authoritative.
            return Err(reason);
        }
        drop(baselines);

        let sender = match self.live_worker.lock().clone() {
            Some(sender) => sender,
            None => {
                let reason = "live-write mode has no persistent HID owner".to_string();
                self.revoke_live_authority(reason.clone());
                return Err(reason);
            }
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        if sender
            .send(LiveWorkerRequest::Apply {
                intent,
                reply: reply_tx,
            })
            .is_err()
        {
            let reason = "live HID owner stopped before accepting the operation".to_string();
            self.revoke_live_authority(reason.clone());
            return Err(reason);
        }
        let commit = match reply_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(commit)) => commit,
            // Refused before transmission: the owner stays healthy.
            Ok(Err(LiveTransactionError::Validation(reason))) => return Err(reason),
            // I/O or verification failure: the owner's state is no longer
            // trustworthy — revoke everything, fail closed.
            Ok(Err(LiveTransactionError::Transport(reason))) => {
                let detail = format!(
                    "{reason}; live write authority revoked — restart anteloped with --live-write to re-hydrate"
                );
                self.revoke_live_authority(detail.clone());
                return Err(detail);
            }
            Err(_) => {
                let detail = "live HID transaction timed out; live write authority revoked — restart anteloped with --live-write to re-hydrate".to_string();
                self.revoke_live_authority(detail.clone());
                return Err(detail);
            }
        };

        let capability_intent = commit.baseline.capability_intent();
        if capability_intent.is_empty() {
            return Err("worker returned an unqualified committed baseline".into());
        }
        let revision = commit
            .receipt
            .readback_revision
            .ok_or_else(|| "committed live receipt omitted its readback revision".to_string())?;
        let key = commit.baseline.readback_key();
        self.qualified_baselines.lock().insert(
            capability_intent,
            BaselineRecord {
                device_epoch: commit.receipt.device_epoch,
                readback_revision: revision,
                value: commit.baseline,
            },
        );

        self.snapshot.write().control_readbacks.insert(
            key,
            ControlReadback {
                command: commit.receipt.name.clone(),
                fields: commit.fields,
                device_epoch: commit.receipt.device_epoch,
                readback_revision: commit.receipt.readback_revision,
            },
        );
        Ok(commit.receipt)
    }

    /// Fail-closed revocation of ALL live-write authority. Transport or
    /// ownership failures mean the persistent owner's state can no longer be
    /// trusted: shut the worker down (releasing the endpoint), clear typed
    /// baselines and the epoch, and fall back to encode-only until the daemon
    /// is restarted in --live-write mode and baselines re-hydrate.
    fn revoke_live_authority(&self, reason: String) {
        tracing::error!(reason = %reason, "live write authority revoked");
        if let Some(worker) = self.live_worker.lock().take() {
            let _ = worker.send(LiveWorkerRequest::Shutdown);
        }
        self.qualified_baselines.lock().clear();
        *self.live_device_epoch.lock() = 0;
        *self.transport_mode.lock() = TransportMode::EncodeOnly;
        let mut snapshot = self.snapshot.write();
        // No transport owner survives revocation, and live mode has no
        // separate observer: `connected` must go down with it, or the
        // snapshot would advertise a healthy live owner that no longer exists.
        snapshot.connected = false;
        snapshot.writes_enabled = false;
        snapshot.hydrated = false;
        snapshot.hydration_state = "live_authority_revoked".into();
        snapshot.hydrated_domains.clear();
        snapshot.control_readbacks.clear();
        *snapshot.read_hydration = Default::default();
        snapshot.state_source = "live_owner_revoked".into();
        snapshot.last_error = Some(reason);
    }

    /// Epoch-guarded revocation for worker-exit supervision: only a worker
    /// that still owns the ACTIVE generation (its epoch equals the published
    /// device epoch) may revoke. Pre-publication exits (epoch not yet
    /// written, so the active epoch is still 0) are the setup path's
    /// responsibility — its aliveness check aborts publication instead — and
    /// a superseded generation must never clobber the newer owner's state.
    fn revoke_live_authority_if_current(&self, reason: String, worker_epoch: u64) {
        let active = *self.live_device_epoch.lock();
        if active != worker_epoch {
            return;
        }
        self.revoke_live_authority(reason);
    }

    /// Explicitly enable the deterministic fake-transport backend. The scheduler
    /// is installed BEFORE the mode flag flips, so a concurrent reader can never
    /// observe `fake_transport` without a live scheduler behind it.
    pub fn enable_fake_transport(&self) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)
        else {
            return;
        };
        let Ok(_publication) = self.admit_generation_publication() else {
            return;
        };
        let mut sched = self.fake_scheduler.lock();
        if sched.is_none() {
            *sched = Some(Scheduler::new(FakeDeviceIo::new(), 8, DeviceEpoch::new(1)));
        }
        drop(sched);
        *self.transport_mode.lock() = TransportMode::FakeTransport;
        let mut snapshot = self.snapshot.write();
        snapshot.transport_mode = "fake_transport".into();
    }

    /// Select which readback behavior the fake device exhibits for subsequent
    /// operations. All policies flow through the same daemon → scheduler → IO route.
    pub fn set_fake_readback_policy(&self, policy: FakeReadbackPolicy) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
        else {
            return;
        };
        if let Some(sched) = self.fake_scheduler.lock().as_mut() {
            sched.io_mut().policy = policy;
        }
    }

    /// Simulate a device disconnect + reconnect: the epoch advances and the
    /// committed-revision stream restarts from zero for the new generation.
    /// Prior fake readbacks are invalidated because they belong to the old epoch.
    pub fn reconnect_fake_device(&self) {
        let Ok(_admission) = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)
        else {
            return;
        };
        let Ok(_publication) = self.admit_generation_publication() else {
            return;
        };
        let mut sched = self.fake_scheduler.lock();
        if let Some(s) = sched.as_mut() {
            s.reconnect();
        }
        let mut snapshot = self.snapshot.write();
        snapshot.control_readbacks.clear();
        *snapshot.read_hydration = Default::default();
        snapshot
            .hydrated_domains
            .retain(|domain| !matches!(domain.as_str(), "mixers" | "afx_order" | "afx_available"));
    }

    /// Route one qualified control intent through the stateful scheduler with the
    /// deterministic fake IO backend, then convert the outcome into a canonical,
    /// lifecycle-consistent receipt.
    fn route_fake_transport(&self, intent: ControlIntent) -> Result<ControlReceipt, String> {
        let (name, values) = intent_values(intent)?;
        let encoded = self
            .protocol
            .lock()
            .encode_set_named(&name, &values)
            .map_err(|error| error.to_string())?;
        let encoded_hex = hex::encode(&encoded);
        // The converged readback must equal exactly what we transmitted as the body —
        // this is what makes Mismatch detectable (identity matches, payload differs).
        let expected_body = decoded_set_body(&encoded);

        let mut sched_guard = self.fake_scheduler.lock();
        let sched = sched_guard
            .as_mut()
            .expect("fake transport mode guarantees an installed scheduler");
        let request = OperationRequest::new(&name, encoded, ResponseIdentity::new(&name))
            .expect_readback_payload(expected_body);
        let _id = sched
            .submit(request)
            .map_err(|e| format!("submit failed: {e:?}"))?;
        let outcome = sched
            .run_next(Duration::from_millis(100))
            .expect("a submitted operation always produces an outcome");
        drop(sched_guard);

        let receipt = convert_outcome(&name, &outcome, &encoded_hex)?;
        if receipt.state_committed {
            let fields = decode_committed_fields(&self.protocol, &name, outcome.committed_state());
            // Multi-instance commands are keyed per instance so sibling writes
            // can never overwrite each other's committed state:
            //  - single id field      → `command#id`        (adat, pre, volume…)
            //  - periph_id field      → `command#periph_id` (set_dim)
            //  - mixer_id + channel   → `command#m:c`       (set_mixer composite)
            // Single-instance commands keep the bare command name.
            // set_dim is keyed by output index (like volume/mute), not wire periph.
            let dim_output = (name == "set_dim")
                .then(|| fields.get("periph_id").and_then(|v| v.as_u64()))
                .flatten()
                .and_then(|p| DIM_PERIPH.iter().position(|&w| u64::from(w) == p))
                .map(|o| serde_json::Value::from(o as u64));
            let instance = fields
                .get("id")
                .or(dim_output.as_ref())
                .or_else(|| fields.get("periph_id"))
                .or_else(|| fields.get("preamp_ch"))
                .or_else(|| fields.get("inst_id"))
                .or_else(|| fields.get("bank_idx"))
                .and_then(|v| v.as_u64())
                .map(|id| format!("#{id}"));
            let key = match (&instance, fields.get("mixer_id").and_then(|v| v.as_u64())) {
                (Some(inst), _) => format!("{name}{inst}"),
                (None, Some(m)) => match fields.get("channel").and_then(|v| v.as_u64()) {
                    Some(c) => format!("{name}#{m}:{c}"),
                    // mixer_id without a channel field (e.g. reverb config)
                    // is still per-mixer state.
                    None => format!("{name}#{m}"),
                },
                (None, None) => name.to_string(),
            };
            self.hydrate_control_readback(&key, &receipt, fields);
        }
        Ok(receipt)
    }

    fn encode_intent(&self, intent: ControlIntent) -> Result<ControlReceipt, String> {
        let (name, values) = intent_values(intent)?;
        let packet = self
            .protocol
            .lock()
            .encode_set_named(&name, &values)
            .map_err(|error| error.to_string())?;
        Ok(ControlReceipt::encoded_only(name, hex::encode(packet)))
    }

    /// Record a committed fake readback in the snapshot. Only called after
    /// `StateCommitted` with a validated outcome — never from failures or pending state.
    fn hydrate_control_readback(
        &self,
        key: &str,
        receipt: &ControlReceipt,
        fields: BTreeMap<String, JsonValue>,
    ) {
        let mut snapshot = self.snapshot.write();
        let entry = ControlReadback {
            command: receipt.name.clone(),
            fields,
            device_epoch: receipt.device_epoch,
            readback_revision: receipt.readback_revision,
        };
        snapshot.control_readbacks.insert(key.to_string(), entry);
    }
}

// ─── Centralized conversion helpers ──────────────────────────────────────────

/// The 0x73 fields behind the UI meters. `pm_bank_src` names the sources of the
/// `peaks_meters` (bank 0) and `peaks_mixer` (bank 1) bytes in the same frame,
/// so they always travel together.
const METER_FIELDS: [&str; 8] = [
    "pm_bank_src",
    "peaks_preamp",
    "peaks_meters",
    "peaks_mixer",
    "peaks_adat",
    "peaks_spdif",
    "peaks_reverb",
    "peaks_spdif_out",
];

fn meter_fields(decoded: &JsonValue) -> JsonValue {
    let fields = METER_FIELDS
        .iter()
        .filter_map(|field| Some(((*field).to_string(), decoded.get(*field)?.clone())))
        .collect();
    JsonValue::Object(fields)
}

/// Map an intent to its protocol command name without encoding.
fn command_name(intent: &ControlIntent) -> &'static str {
    use ControlIntent::*;
    match intent {
        SetPower { .. } => "set_power",
        SetMonitorTrim { .. } => "set_trim_config",
        SetOscillator { .. } => "set_sine_gen",
        RecallPreset { .. } => "preset_recall",
        SavePreset { .. } => "preset_save",
        SetPreGain { .. } => "set_pre_gain",
        SetPrePhantom { .. } => "set_pre_phantom",
        SetPrePhase { .. } => "set_pre_phase_inv",
        SetPreType { .. } => "set_pre_type",
        SetAdatGain { .. } => "set_adat_gain",
        SetSpdifGain { .. } => "set_spdif_gain",
        SetMixer { .. } | EditMixer { .. } => "set_mixer",
        SetVolume { .. } => "set_volume",
        SetOutputMute { .. } => "set_mute",
        SetOutputDim { .. } => "set_dim",
        SetSampleRate { .. } => "set_samp_rate",
        SetSyncSource { .. } => "set_sync_source",
        SetBrightness { .. } => "set_brightness",
        SetLineOutTrim { .. } => "set_trim_config",
        SetMeterSource { .. } => "set_peak_source",
        SetMicEmulation { .. } => "set_mic_emulation",
        SetSpdifSrc { .. } => "set_spdif_src",
        SetReverbConfig { .. } => "set_reverb_config",
        SetReverbReturn { .. } => "set_reverb_return",
        SetReverbSend { .. } => "set_reverb_send",
        SetMonitorOut { .. } => "set_monitor_out",
        SetPanningLaw { .. } => "set_panning_law",
        SetRouting { .. } | EditRouting { .. } => "set_routing",
        SetStereoLink { .. } => "set_stereo_link",
        EditAfxRack { .. } => "set_afx_order",
        SetAfxBypass { .. } => "set_afx_bypass",
        SetCabinetConf { .. } => "set_guitar_cab_conf",
        SetAfxConf { .. } => unreachable!("AFX resolves its own request name in intent_values"),
    }
}

/// Capability intent-name mapper. Deliberately separate from command_name():
/// routing's IPC intent is set_routing_bank while its schema request stays
/// set_routing. Never use command_name() for capability lookup.
pub fn capability_intent_name(intent: &ControlIntent) -> &'static str {
    use ControlIntent::*;
    match intent {
        SetPanningLaw { .. } => "set_panning_law",
        SetReverbConfig { .. } => "set_reverb_config",
        SetRouting { .. } => "set_routing_bank",
        _ => "",
    }
}

// ─── Live-write scope validation (backend authority) ─────────────────────────
//
// The browser-side scoped gate is defense-in-depth only. The daemon validates
// every live write against ARCHIVED qualification evidence
// (WRITE_QUALIFIED_CAPABILITIES) AND a TYPED current-epoch baseline diff: only
// fields/addresses that actually differ from the verified baseline may change,
// and only inside the qualified scope. Generic JSON readbacks are never the
// backend authority.

/// One routing-bank diff entry produced by scope validation:
/// (row index, proposed (periph, chann), baseline (periph, chann)).
pub type RoutingBankChange = (usize, (u8, u8), (u8, u8));

/// Outcome of a scope check. `changed_fields` lists the schema field names the
/// intent mutates relative to the current-epoch typed baseline.
#[derive(Debug, PartialEq)]
pub enum ScopeCheck {
    Allowed { changed_fields: Vec<&'static str> },
    Refused(String),
}

/// Validate one live-write intent against archived qualification evidence AND
/// the TYPED current-epoch baseline map. This is backend authority — command
/// names alone never authorize anything, and every mutation must be justified
/// by a real difference from the verified baseline inside the qualified scope.
///
/// Rejections: unqualified intents; missing/stale/wrong-epoch baselines;
/// incomplete baselines; panning outside 0..=3; reverb mixer != 0 or any
/// sibling besides predelay changed; routing bank != 0 / entry != 3 /
/// multiple entries changed / peripheral changes / channel outside 0..=3;
/// no-op writes (target equals baseline).
pub fn validate_live_write_scope(
    intent: &ControlIntent,
    snapshot: &ac_ipc::DaemonSnapshot,
    baselines: &BTreeMap<&'static str, BaselineRecord>,
) -> ScopeCheck {
    use ControlIntent::*;

    if snapshot.device_epoch == 0 {
        return ScopeCheck::Refused("device_epoch 0 (no verified device session)".into());
    }

    // Dedicated capability mapper: routing's IPC intent is set_routing_bank
    // while its schema request stays set_routing — command_name() would
    // resolve to the wrong key here.
    let cap_intent = capability_intent_name(intent);
    if cap_intent.is_empty() {
        return ScopeCheck::Refused(format!(
            "{} has no hardware-qualified scope",
            command_name(intent)
        ));
    }

    let cap = match ac_device::WRITE_QUALIFIED_CAPABILITIES
        .iter()
        .find(|c| c.intent == cap_intent)
    {
        Some(c) => *c,
        None => {
            return ScopeCheck::Refused(format!("{cap_intent} is not hardware-write-qualified"))
        }
    };

    // Capability readiness comes from the SNAPSHOT's computed list (typed
    // baseline state at snapshot time), never from ad-hoc lookups.
    match snapshot
        .write_capabilities
        .iter()
        .find(|c| c.intent == cap.intent)
    {
        Some(c) if c.ready => {}
        Some(_) => {
            return ScopeCheck::Refused(format!(
                "{cap_intent} capability not ready this epoch (no current-epoch baseline)"
            ))
        }
        None => return ScopeCheck::Refused("capability absent from snapshot".into()),
    }

    // The typed baseline must exist, belong to THIS epoch, and be complete.
    let record = match baselines.get(cap_intent) {
        Some(r) if r.device_epoch == snapshot.device_epoch => r,
        Some(_) => {
            return ScopeCheck::Refused(format!("{cap_intent} baseline is stale (wrong epoch)"))
        }
        None => {
            return ScopeCheck::Refused(format!("{cap_intent} has no hydrated baseline this epoch"))
        }
    };
    if !record.value.is_complete() {
        return ScopeCheck::Refused(format!("{cap_intent} baseline is incomplete"));
    }

    match (intent, &record.value) {
        (
            SetPanningLaw { panning },
            QualifiedBaseline::Panning {
                panning: base_panning,
            },
        ) => {
            if u64::from(*panning) < cap.min as u64 || u64::from(*panning) > cap.max as u64 {
                return ScopeCheck::Refused(format!(
                    "panning {panning} outside qualified range {}..={}",
                    cap.min, cap.max
                ));
            }
            if *panning == *base_panning {
                return ScopeCheck::Refused(format!("no-op write: panning already {panning}"));
            }
            ScopeCheck::Allowed {
                changed_fields: vec!["panning"],
            }
        }
        (
            SetReverbConfig {
                mixer_id,
                room_size,
                color,
                predelay,
                density,
                early_ref_gain,
                late_ref_delay,
                richness,
                reverb_time,
                reverb_level,
                on,
            },
            QualifiedBaseline::ReverbConfig {
                mixer_id: base_mixer,
                room_size: b_room_size,
                color: b_color,
                predelay: b_predelay,
                density: b_density,
                early_ref_gain: b_early_ref_gain,
                late_ref_delay: b_late_ref_delay,
                richness: b_richness,
                reverb_time: b_reverb_time,
                reverb_level: b_reverb_level,
                on: b_on,
            },
        ) => {
            if u64::from(*mixer_id) != cap.address as u64 || *base_mixer as usize != cap.address {
                return ScopeCheck::Refused(format!(
                    "set_reverb_config qualified for mixer {} only (got {mixer_id})",
                    cap.address
                ));
            }
            let siblings: [(&str, u64, u64); 10] = [
                ("room_size", u64::from(*room_size), u64::from(*b_room_size)),
                ("color", u64::from(*color), u64::from(*b_color)),
                ("predelay", u64::from(*predelay), u64::from(*b_predelay)),
                ("density", u64::from(*density), u64::from(*b_density)),
                (
                    "early_ref_gain",
                    u64::from(*early_ref_gain),
                    u64::from(*b_early_ref_gain),
                ),
                (
                    "late_ref_delay",
                    u64::from(*late_ref_delay),
                    u64::from(*b_late_ref_delay),
                ),
                ("richness", u64::from(*richness), u64::from(*b_richness)),
                (
                    "reverb_time",
                    u64::from(*reverb_time),
                    u64::from(*b_reverb_time),
                ),
                (
                    "reverb_level",
                    u64::from(*reverb_level),
                    u64::from(*b_reverb_level),
                ),
                ("on", u64::from(*on), u64::from(*b_on)),
            ];
            // Only predelay may differ from the verified baseline; every
            // sibling must equal it exactly.
            let out_of_scope: Vec<&str> = siblings
                .iter()
                .filter(|(name, new_v, base_v)| *name != "predelay" && new_v != base_v)
                .map(|(name, ..)| *name)
                .collect();
            if !out_of_scope.is_empty() {
                return ScopeCheck::Refused(format!(
                    "reverb fields outside qualified scope would change: {out_of_scope:?} (mutable: predelay only)"
                ));
            }
            let pd = u64::from(*predelay);
            if pd < cap.min as u64 || pd > cap.max as u64 {
                return ScopeCheck::Refused(format!(
                    "predelay {pd} outside qualified range {}..={}",
                    cap.min, cap.max
                ));
            }
            if pd == u64::from(*b_predelay) {
                return ScopeCheck::Refused(format!("no-op write: predelay already {pd}"));
            }
            ScopeCheck::Allowed {
                changed_fields: vec!["predelay"],
            }
        }
        (
            SetRouting {
                bank_idx,
                assignments,
            },
            QualifiedBaseline::RoutingBank {
                bank: base_bank,
                entries,
            },
        ) => {
            if u64::from(*bank_idx) != cap.address as u64 || *base_bank as usize != cap.address {
                return ScopeCheck::Refused(format!(
                    "set_routing qualified for bank {} only (got {bank_idx})",
                    cap.address
                ));
            }
            if assignments.len() != 32 || entries.len() != 32 {
                return ScopeCheck::Refused(format!(
                    "routing requires exactly 32 entries (intent: {}, baseline: {})",
                    assignments.len(),
                    entries.len()
                ));
            }
            let mut changed: Vec<RoutingBankChange> = Vec::new();
            for (i, (periph, chann)) in assignments.iter().enumerate() {
                let base = entries[i];
                if *periph != base.0 || *chann != base.1 {
                    changed.push((i, (*periph, *chann), base));
                }
            }
            if changed.is_empty() {
                return ScopeCheck::Refused("no-op write: routing matches baseline".into());
            }
            if changed.len() != 1 {
                return ScopeCheck::Refused(format!(
                    "routing qualified for single-entry change at {} only (changed: {:?})",
                    cap.entry,
                    changed.iter().map(|(i, ..)| i).collect::<Vec<_>>()
                ));
            }
            let (idx, (new_periph, new_chann), (base_periph, _)) = changed[0];
            if idx != cap.entry {
                return ScopeCheck::Refused(format!(
                    "routing change at entry {idx} outside qualified entry {}",
                    cap.entry
                ));
            }
            // Archived evidence: baseline entry 3 must be PREAMP (periph 0),
            // and the peripheral byte must remain unchanged.
            if base_periph != cap.preserve_periph_id_value() {
                return ScopeCheck::Refused(format!(
                    "baseline entry {} peripheral is {}; qualification assumed {}",
                    cap.entry,
                    base_periph,
                    cap.preserve_periph_id_value()
                ));
            }
            if new_periph != base_periph {
                return ScopeCheck::Refused(format!(
                    "in_periph_id changes are outside the qualified scope (must stay {base_periph})"
                ));
            }
            if u64::from(new_chann) < cap.min as u64 || u64::from(new_chann) > cap.max as u64 {
                return ScopeCheck::Refused(format!(
                    "in_chann {new_chann} outside qualified range {}..={} (firmware normalizes out-of-domain to MUTE)",
                    cap.min, cap.max
                ));
            }
            ScopeCheck::Allowed {
                changed_fields: vec!["in_chann"],
            }
        }
        _ => ScopeCheck::Refused(format!(
            "{} has no hardware-qualified scope",
            command_name(intent)
        )),
    }
}

#[derive(Debug)]
pub struct LiveTransactionCommit {
    pub receipt: ControlReceipt,
    pub baseline: QualifiedBaseline,
    pub fields: BTreeMap<String, JsonValue>,
}

/// Typed failure classification for one live transaction.
///
/// The distinction is load-bearing for fail-closed policy: a `Validation`
/// error was refused before any bytes left the process (bad range, no-op,
/// unqualified scope, encode failure) and leaves the persistent owner
/// healthy. A `Transport` error means I/O or verification failed — the
/// owner's state is no longer trustworthy and all live authority must be
/// revoked.
#[derive(Debug)]
pub enum LiveTransactionError {
    Validation(String),
    Transport(String),
}

fn schema_fields_to_json(fields: &BTreeMap<String, SchemaValue>) -> BTreeMap<String, JsonValue> {
    fields
        .iter()
        .map(|(name, value)| (name.clone(), schema_value_to_json(value)))
        .collect()
}

fn schema_u8(fields: &BTreeMap<String, SchemaValue>, name: &str) -> Result<u8, String> {
    match fields.get(name) {
        Some(SchemaValue::UInt(value)) => u8::try_from(*value)
            .map_err(|_| format!("{name} readback value {value} does not fit u8")),
        Some(SchemaValue::Int(value)) => u8::try_from(*value)
            .map_err(|_| format!("{name} readback value {value} does not fit u8")),
        Some(other) => Err(format!("{name} readback has non-scalar shape: {other:?}")),
        None => Err(format!("{name} missing from authoritative readback")),
    }
}

fn baseline_from_schema_fields(
    get_request: &str,
    fields: &BTreeMap<String, SchemaValue>,
) -> Result<QualifiedBaseline, String> {
    match get_request {
        "get_panning_law" => Ok(QualifiedBaseline::Panning {
            panning: schema_u8(fields, "panning")?,
        }),
        "get_reverb_config" => Ok(QualifiedBaseline::ReverbConfig {
            mixer_id: schema_u8(fields, "mixer_id")?,
            room_size: schema_u8(fields, "room_size")?,
            color: schema_u8(fields, "color")?,
            predelay: schema_u8(fields, "predelay")?,
            density: schema_u8(fields, "density")?,
            early_ref_gain: schema_u8(fields, "early_ref_gain")?,
            late_ref_delay: schema_u8(fields, "late_ref_delay")?,
            richness: schema_u8(fields, "richness")?,
            reverb_time: schema_u8(fields, "reverb_time")?,
            reverb_level: schema_u8(fields, "reverb_level")?,
            on: schema_u8(fields, "on")? != 0,
        }),
        "get_routing" => {
            let bank = schema_u8(fields, "bank_idx")?;
            let raw_entries = match fields.get("bank_configs") {
                Some(SchemaValue::Array(entries)) => entries,
                Some(other) => {
                    return Err(format!(
                        "bank_configs readback has non-array shape: {other:?}"
                    ))
                }
                None => return Err("bank_configs missing from authoritative readback".into()),
            };
            if raw_entries.len() < 32 {
                return Err(format!(
                    "routing readback is incomplete: expected at least 32 entries, got {}",
                    raw_entries.len()
                ));
            }
            let mut entries = Vec::with_capacity(32);
            for (index, entry) in raw_entries.iter().take(32).enumerate() {
                let object = match entry {
                    SchemaValue::Object(object) => object,
                    other => {
                        return Err(format!(
                            "routing entry {index} has non-object shape: {other:?}"
                        ))
                    }
                };
                entries.push((
                    schema_u8(object, "in_periph_id")?,
                    schema_u8(object, "in_chann")?,
                ));
            }
            Ok(QualifiedBaseline::RoutingBank { bank, entries })
        }
        _ => Err(format!("{get_request} has no qualified baseline decoder")),
    }
}

/// Convert a typed qualified baseline into the generic JSON field shape the
/// UI consumes (schema GET-return field names). Inverse of
/// [`baseline_from_schema_fields`].
fn baseline_to_json_fields(baseline: &QualifiedBaseline) -> BTreeMap<String, JsonValue> {
    match baseline {
        QualifiedBaseline::Panning { panning } => {
            BTreeMap::from([("panning".to_string(), JsonValue::from(*panning))])
        }
        QualifiedBaseline::ReverbConfig {
            mixer_id,
            room_size,
            color,
            predelay,
            density,
            early_ref_gain,
            late_ref_delay,
            richness,
            reverb_time,
            reverb_level,
            on,
        } => BTreeMap::from([
            ("mixer_id".to_string(), JsonValue::from(*mixer_id)),
            ("room_size".to_string(), JsonValue::from(*room_size)),
            ("color".to_string(), JsonValue::from(*color)),
            ("predelay".to_string(), JsonValue::from(*predelay)),
            ("density".to_string(), JsonValue::from(*density)),
            (
                "early_ref_gain".to_string(),
                JsonValue::from(*early_ref_gain),
            ),
            (
                "late_ref_delay".to_string(),
                JsonValue::from(*late_ref_delay),
            ),
            ("richness".to_string(), JsonValue::from(*richness)),
            ("reverb_time".to_string(), JsonValue::from(*reverb_time)),
            ("reverb_level".to_string(), JsonValue::from(*reverb_level)),
            ("on".to_string(), JsonValue::from(*on)),
        ]),
        QualifiedBaseline::RoutingBank { bank, entries } => {
            let configs = entries
                .iter()
                .map(|(periph, chann)| {
                    JsonValue::Array(vec![JsonValue::from(*periph), JsonValue::from(*chann)])
                })
                .collect();
            BTreeMap::from([
                ("bank_idx".to_string(), JsonValue::from(*bank)),
                ("bank_configs".to_string(), JsonValue::Array(configs)),
            ])
        }
    }
}

/// Seed the generic `control_readbacks` map from the hydrated typed
/// baselines at live startup. Without this, the UI's bulk-clobber guards
/// (reverb config, routing bank) see no confirmed complete readback and
/// refuse every FIRST write — the controls would deadlock until some other
/// client happened to commit once.
///
/// `readback_revision` stays `None`: hydration is an authoritative GET, not a
/// committed write. The bridge's monotonic guard therefore accepts these
/// seeds first (holder starts empty) and refuses them again after any real
/// commit carries a higher revision — stale seeds can never clobber
/// committed state.
pub fn seed_live_readback_map(
    baselines: &BTreeMap<&'static str, BaselineRecord>,
    device_epoch: u64,
) -> BTreeMap<String, ControlReadback> {
    let mut seeded = BTreeMap::new();
    for (intent, record) in baselines {
        let command = match *intent {
            "set_panning_law" => "set_panning_law",
            "set_reverb_config" => "set_reverb_config",
            "set_routing_bank" => "set_routing",
            _ => continue,
        };
        seeded.insert(
            record.value.readback_key(),
            ControlReadback {
                command: command.to_string(),
                fields: baseline_to_json_fields(&record.value),
                device_epoch,
                readback_revision: None,
            },
        );
    }
    seeded
}

pub fn hydrate_live_baselines<I: ac_device::QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    device_epoch: u64,
) -> Result<BTreeMap<&'static str, BaselineRecord>, String> {
    if device_epoch == 0 {
        return Err("baseline hydration requires a nonzero device epoch".into());
    }
    let scopes = [
        ("set_panning_law", "get_panning_law"),
        ("set_reverb_config", "get_reverb_config"),
        ("set_routing_bank", "get_routing"),
    ];
    let mut hydrated = BTreeMap::new();
    for (intent, get_request) in scopes {
        let fields = ac_device::run_read_only_get(io, protocol, get_request)
            .map_err(|error| format!("baseline {get_request} failed: {error}"))?;
        let value = baseline_from_schema_fields(get_request, &fields)?;
        if value.capability_intent() != intent || !value.is_complete() {
            return Err(format!(
                "baseline {get_request} did not hydrate the expected {intent} scope"
            ));
        }
        hydrated.insert(
            intent,
            BaselineRecord {
                device_epoch,
                readback_revision: 0,
                value,
            },
        );
    }
    Ok(hydrated)
}

/// Unsolicited cyclic frames drained by the live worker while idle.
///
/// The persistent HID owner is the SOLE reader of the control endpoint in
/// live-write mode: unsolicited 0x73/0x83 frames it drains between
/// transactions are forwarded here so the daemon keeps live cyclic state
/// without ever opening a second reader.
#[derive(Debug)]
pub enum LiveCyclicEvent {
    Cyclic(ac_device::CyclicEvent),
    Rejected(String),
}

pub fn run_live_worker<I: ac_device::QualificationIo>(
    mut io: I,
    report_format_path: PathBuf,
    device_epoch: u64,
    requests: std::sync::mpsc::Receiver<LiveWorkerRequest>,
    cyclic: std::sync::mpsc::SyncSender<LiveCyclicEvent>,
) -> Result<(), String> {
    if device_epoch == 0 {
        return Err("live worker requires a nonzero device epoch".into());
    }
    let mut protocol = Protocol::load(report_format_path).map_err(|error| error.to_string())?;
    let mut committed_revision = 0u64;
    let mut read_hydration = ac_ipc::ReadHydration::default();
    loop {
        match requests.recv_timeout(Duration::from_millis(50)) {
            Ok(LiveWorkerRequest::HydrateReadDomains { targets, reply }) => {
                let result = hydration::hydrate_read_domains(
                    &mut io,
                    &mut protocol,
                    &mut read_hydration,
                    device_epoch,
                    &targets,
                    Duration::from_secs(2),
                )
                .map(|()| read_hydration.clone());
                match result {
                    Err(hydration::HydrationError::Transport(reason)) => {
                        let _ = reply.send(Err(reason.clone()));
                        return Err(reason);
                    }
                    other => {
                        let _ = reply.send(other.map_err(|e| e.to_string()));
                    }
                }
            }
            Ok(LiveWorkerRequest::HydrateQualifiedBaselines { reply }) => {
                let result = hydrate_live_baselines(&mut io, &mut protocol, device_epoch);
                let _ = reply.send(result);
            }
            Ok(LiveWorkerRequest::Apply { intent, reply }) => {
                let Some(next_revision) = committed_revision.checked_add(1) else {
                    let _ = reply.send(Err(LiveTransactionError::Validation(
                        "live readback revision overflow".into(),
                    )));
                    continue;
                };
                let result = run_live_intent_transaction(
                    &mut io,
                    &mut protocol,
                    intent,
                    device_epoch,
                    next_revision,
                );
                if result.is_ok() {
                    committed_revision = next_revision;
                }
                let _ = reply.send(result);
            }
            Ok(LiveWorkerRequest::Shutdown) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Idle: this owner is also the sole cyclic reader. Drain any
                // unsolicited 0x73/0x83 frames and forward them; a dropped
                // send only means the consumer is behind (meter data
                // tolerates loss). A HID read error propagates and ends the
                // worker — the next Apply send then fails and the daemon
                // revokes live authority.
                while let Some(frame) = io
                    .read_timeout(Duration::ZERO)
                    .map_err(|error| format!("live cyclic drain failed: {error}"))?
                {
                    let event = ac_device::decode_cyclic_event(&protocol, &frame)
                        .map(LiveCyclicEvent::Cyclic)
                        .unwrap_or_else(|error| LiveCyclicEvent::Rejected(error.to_string()));
                    let _ = cyclic.try_send(event);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

struct LiveHidIo {
    transport: ac_device::HidTransport,
    /// Decode instance for classifying unsolicited frames forwarded during
    /// transaction windows; the worker's own Protocol handles transactions.
    protocol: Protocol,
    /// Forward target for unsolicited cyclic frames read inside a GET/SET
    /// window (the worker's idle drain covers the between-transaction case).
    cyclic: std::sync::mpsc::SyncSender<LiveCyclicEvent>,
}

impl ac_device::QualificationIo for LiveHidIo {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, ac_device::HidError> {
        self.transport.write(report)
    }

    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        self.transport.read_timeout(timeout)
    }

    /// The live owner is the SOLE reader of the endpoint: a frame read during
    /// a transaction window that fails response identity is forwarded rather
    /// than discarded, or its meter state would be silently lost.
    fn forward_unsolicited(&mut self, frame: &[u8]) {
        if let Some(event) = classify_unsolicited_frame(&self.protocol, frame) {
            let _ = self.cyclic.try_send(event);
        }
    }
}

/// Classify one frame read inside a transaction window that failed the
/// expected GET identity.
///
/// - `None` — ordinary non-cyclic traffic (e.g. a stale 0x75 response read
///   during a later GET's window): the identity filter already discarded it,
///   and publishing it as a rejected frame would pollute `last_error`.
/// - `Some(Cyclic)` — a decoded unsolicited 0x73/0x83 report, forwarded so
///   live cyclic state is not lost while a transaction is in flight.
/// - `Some(Rejected)` — only frames that CLAIM a cyclic prefix (0x73/0x83,
///   with the optional leading transport report-ID byte) but fail to decode.
fn classify_unsolicited_frame(protocol: &Protocol, frame: &[u8]) -> Option<LiveCyclicEvent> {
    let looks_cyclic = matches!(
        (frame.first().copied(), frame.get(1).copied()),
        (Some(0x73), _) | (Some(0x83), _) | (Some(0x00), Some(0x73)) | (Some(0x00), Some(0x83))
    );
    if !looks_cyclic {
        return None;
    }
    Some(
        ac_device::decode_cyclic_event(protocol, frame)
            .map(LiveCyclicEvent::Cyclic)
            .unwrap_or_else(|error| LiveCyclicEvent::Rejected(error.to_string())),
    )
}

/// Spawn the persistent live owner under supervision. An ABNORMAL worker
/// termination (for example an idle-drain HID failure) revokes ALL live
/// authority immediately and marks the connection down: the snapshot must
/// never advertise a healthy live owner that no longer exists. A clean exit
/// (Shutdown, or channel disconnect from revoke/disconnect/app exit) leaves
/// state untouched.
fn spawn_supervised_live_worker<I: ac_device::QualificationIo + Send + 'static>(
    core: Arc<DaemonCore>,
    io: I,
    report_format_path: PathBuf,
    device_epoch: u64,
    requests: std::sync::mpsc::Receiver<LiveWorkerRequest>,
    cyclic: std::sync::mpsc::SyncSender<LiveCyclicEvent>,
) -> Result<
    (
        std::thread::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ),
    String,
> {
    let admission = core
        .retry_admission
        .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)?;
    let work_admission = core
        .retry_admission
        .try_admit(retry_quiescence::AdmissionKind::OwnerJob)?;
    // Liveness flag the setup path checks around publication: false the
    // moment the worker returns, for ANY exit reason (error or clean).
    let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let alive_for_thread = std::sync::Arc::clone(&alive);
    std::thread::Builder::new()
        .name("anteloped-live-hid-owner".into())
        .spawn(move || {
            let _admission = admission;
            let _work_admission = work_admission;
            let outcome = run_live_worker(io, report_format_path, device_epoch, requests, cyclic);
            alive_for_thread.store(false, std::sync::atomic::Ordering::Release);
            if let Err(reason) = outcome {
                // Revoke only when this worker still owns the ACTIVE
                // generation: a stale exit (pre-publication, or superseded
                // by a newer owner) must not clobber current state.
                core.revoke_live_authority_if_current(
                    format!("live HID owner terminated: {reason}"),
                    device_epoch,
                );
            }
        })
        .map(|handle| (handle, alive))
        .map_err(|error| format!("starting live HID owner failed: {error}"))
}

/// OS-sourced random u64 for the device-epoch session nonce.
fn os_random_u64() -> u64 {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("OS entropy source unavailable");
    u64::from_ne_bytes(bytes)
}

/// Device-epoch session nonce: random, nonzero, and cross-process unique
/// without coordination (OS entropy). Epochs are equality tokens —
/// generation markers — NOT ordered revisions; `readback_revision` is the
/// ordered per-epoch counter. A cryptographic nonce is therefore the correct
/// uniqueness mechanism, unlike a timestamp (only process-unique) or a
/// counter (collides across restarts).
fn next_device_epoch() -> u64 {
    epoch_from_source(&mut os_random_u64)
}

/// Injectable entropy seam: draws until a nonzero candidate appears. Zero is
/// the reserved "no live session" marker and must never be issued.
fn epoch_from_source(source: &mut dyn FnMut() -> u64) -> u64 {
    loop {
        let candidate = source();
        if candidate != 0 {
            return candidate;
        }
    }
}

/// Execute one field/address-scoped hardware transaction against an injected
/// persistent transport: authoritative GET → qualified SET → verification GET.
/// The completed qualification cycles established fresh correlated GET
/// convergence, rather than a distinct SET ACK, as the commit policy.
pub fn run_live_intent_transaction<I: ac_device::QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    intent: ControlIntent,
    device_epoch: u64,
    readback_revision: u64,
) -> Result<LiveTransactionCommit, LiveTransactionError> {
    use LiveTransactionError::{Transport, Validation};
    if device_epoch == 0 {
        return Err(Validation(
            "live transaction requires a nonzero device epoch".into(),
        ));
    }
    if readback_revision == 0 {
        return Err(Validation(
            "live transaction requires a nonzero readback revision".into(),
        ));
    }

    let (get_request, expected_baseline) = match &intent {
        ControlIntent::SetPanningLaw { panning } => {
            if *panning > 3 {
                return Err(Validation(format!(
                    "panning {panning} outside qualified range 0..=3"
                )));
            }
            (
                "get_panning_law",
                QualifiedBaseline::Panning { panning: *panning },
            )
        }
        ControlIntent::SetReverbConfig {
            mixer_id,
            room_size,
            color,
            predelay,
            density,
            early_ref_gain,
            late_ref_delay,
            richness,
            reverb_time,
            reverb_level,
            on,
        } => (
            "get_reverb_config",
            QualifiedBaseline::ReverbConfig {
                mixer_id: *mixer_id,
                room_size: *room_size,
                color: *color,
                predelay: *predelay,
                density: *density,
                early_ref_gain: *early_ref_gain,
                late_ref_delay: *late_ref_delay,
                richness: *richness,
                reverb_time: *reverb_time,
                reverb_level: *reverb_level,
                on: *on,
            },
        ),
        ControlIntent::SetRouting {
            bank_idx,
            assignments,
        } => (
            "get_routing",
            QualifiedBaseline::RoutingBank {
                bank: *bank_idx,
                entries: assignments.clone(),
            },
        ),
        _ => {
            return Err(Validation(format!(
                "{} has no implemented live transaction",
                command_name(&intent)
            )));
        }
    };

    // Everything from the initial GET onward touches the live endpoint: any
    // failure there is a Transport failure (revoke-on-return), never a mere
    // validation refusal.
    let initial = ac_device::run_read_only_get(io, protocol, get_request)
        .map_err(|error| Transport(format!("initial {get_request} failed: {error}")))?;
    let current_baseline = baseline_from_schema_fields(get_request, &initial)
        .map_err(|error| Transport(format!("initial readback malformed: {error}")))?;
    if current_baseline == expected_baseline {
        return Err(Validation(
            "qualified write is a no-op against the live baseline".into(),
        ));
    }

    let cap_intent = capability_intent_name(&intent);
    let mut validation_snapshot = DaemonSnapshot {
        device_epoch,
        ..DaemonSnapshot::default()
    };
    validation_snapshot.write_capabilities = ac_device::WRITE_QUALIFIED_CAPABILITIES
        .iter()
        .copied()
        .map(|cap| {
            let mut published = DaemonCore::write_capability_from_qualified(cap);
            published.ready = cap.intent == cap_intent;
            published
        })
        .collect();
    let validation_baselines = BTreeMap::from([(
        cap_intent,
        BaselineRecord {
            device_epoch,
            readback_revision: readback_revision.saturating_sub(1),
            value: current_baseline,
        },
    )]);
    if let ScopeCheck::Refused(reason) =
        validate_live_write_scope(&intent, &validation_snapshot, &validation_baselines)
    {
        return Err(Validation(reason));
    }

    let (set_request, values) = intent_values(intent).map_err(Validation)?;
    let logical = protocol
        .encode_set_named(&set_request, &values)
        .map_err(|error| Validation(error.to_string()))?;
    let report = ac_proto::pad_output_report(&logical, 320)
        .map_err(|error| Validation(error.to_string()))?;
    let written = io
        .write_report(&report)
        .map_err(|error| Transport(format!("{set_request} transmission failed: {error}")))?;
    if written != report.len() {
        return Err(Transport(format!(
            "{set_request} short write: expected {}, wrote {written}",
            report.len()
        )));
    }

    let verified = ac_device::run_read_only_get(io, protocol, get_request)
        .map_err(|error| Transport(format!("verification {get_request} failed: {error}")))?;
    let actual = baseline_from_schema_fields(get_request, &verified)
        .map_err(|error| Transport(format!("verification readback malformed: {error}")))?;
    if actual != expected_baseline {
        return Err(Transport(format!(
            "{set_request} verification mismatch: expected {expected_baseline:?}, got {actual:?}"
        )));
    }

    let receipt = ControlReceipt {
        name: set_request,
        encoded_hex: hex::encode(logical),
        supporting_encoded_hex: Vec::new(),
        transmitted: true,
        state_committed: true,
        reason: "hardware write confirmed by authoritative GET readback".into(),
        operation_id: readback_revision,
        device_epoch,
        stage: ReceiptStage::StateCommitted,
        readback_revision: Some(readback_revision),
        expected_response: Some(get_request.into()),
        failure_stage: None,
    };
    receipt
        .assert_consistent()
        .map_err(|error| Transport(format!("committed receipt invariant violated: {error}")))?;

    Ok(LiveTransactionCommit {
        receipt,
        baseline: actual,
        fields: schema_fields_to_json(&verified),
    })
}

impl DaemonCore {
    /// Enable live hardware writes. TYPE-GATED: requires a constructed
    /// [`ac_device::LiveGuard`] (env token), plus an exact pinned serial.
    ///
    /// Opens the write-capable HID interface with identity selection and
    /// refuses contention (fail closed). On ANY failure the mode stays
    /// EncodeOnly. The persistent HID-owner worker (step 7) will own the handle;
    /// until that lands this only verifies the open succeeds and records device
    /// identity into the snapshot.
    pub fn enable_live_writes(
        self: &Arc<Self>,
        guard: ac_device::LiveGuard,
        serial: &str,
        usage: u16,
    ) -> Result<u64, String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)?;
        let _publication = self.admit_generation_publication()?;
        // Fail closed if already enabled or mid-transition.
        {
            let mode = self.transport_mode.lock();
            if *mode == TransportMode::ReadOnlyHydration {
                return Err("hardware writes are disabled in read-only hydration mode".into());
            }
            if matches!(*mode, TransportMode::LiveWrite) {
                return Err("live writes already enabled".into());
            }
        }
        let (mut transport, info) = ac_device::open_discrete4_exact(guard, serial, usage)
            .map_err(|error| format!("exact HID open failed: {error}"))?;
        transport.enable_writes(guard);
        if !transport.writes_enabled() {
            return Err("exact HID owner did not enter write-enabled state".into());
        }

        let epoch = next_device_epoch();
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        // Cyclic frames drained by the worker while idle. The persistent HID
        // owner is the SOLE reader of the endpoint in live mode; this bounded
        // channel forwards unsolicited 0x73/0x83 frames into the same snapshot
        // path the read-only observer used, so live mode keeps meters without
        // ever opening a second reader.
        let (cyclic_tx, cyclic_rx) = std::sync::mpsc::sync_channel::<LiveCyclicEvent>(256);
        let worker_path = self.report_format_path.clone();
        // The live owner decodes unsolicited cyclic frames it reads inside
        // transaction windows; it carries its own Protocol instance for that
        // (run_live_worker loads another for the transactions themselves).
        let worker_protocol = Protocol::load(&worker_path)
            .map_err(|error| format!("live owner protocol load failed: {error}"))?;
        // The forwarder thread needs shared access to the core's snapshot
        // writers; the Arc receiver guarantees the core outlives it.
        let cyclic_core = Arc::clone(self);
        let cyclic_admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)?;
        let cyclic_work_admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::OwnerJob)?;
        let (_owner_thread, alive) = spawn_supervised_live_worker(
            Arc::clone(self),
            LiveHidIo {
                transport,
                protocol: worker_protocol,
                cyclic: cyclic_tx.clone(),
            },
            worker_path,
            epoch,
            worker_rx,
            cyclic_tx,
        )?;

        // Cyclic forwarder: drains the bounded channel and applies events to
        // the shared snapshot. Exits when the worker drops its sender.
        std::thread::Builder::new()
            .name("anteloped-live-cyclic-forwarder".into())
            .spawn(move || {
                let _admission = cyclic_admission;
                let _work_admission = cyclic_work_admission;
                while let Ok(event) = cyclic_rx.recv() {
                    match event {
                        LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::MainStatus(status)) => {
                            cyclic_core.update_main_status(&status);
                        }
                        LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::AfxMeters(meters)) => {
                            cyclic_core.update_afx_meters(&meters);
                        }
                        LiveCyclicEvent::Rejected(reason) => {
                            cyclic_core.reject_frame(reason);
                        }
                    }
                }
            })
            .map_err(|error| format!("starting live cyclic forwarder failed: {error}"))?;

        let (hydrate_tx, hydrate_rx) = std::sync::mpsc::channel();
        worker_tx
            .send(LiveWorkerRequest::HydrateQualifiedBaselines { reply: hydrate_tx })
            .map_err(|_| "live HID owner stopped before baseline hydration".to_string())?;
        let baselines = hydrate_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "live baseline hydration timed out".to_string())??;
        if baselines.len() != ac_device::WRITE_QUALIFIED_CAPABILITIES.len() {
            let _ = worker_tx.send(LiveWorkerRequest::Shutdown);
            return Err(format!(
                "live baseline hydration incomplete: expected {}, got {}",
                ac_device::WRITE_QUALIFIED_CAPABILITIES.len(),
                baselines.len()
            ));
        }

        // Race-guarded publication: the worker may have died between its
        // hydration reply and this point; a dead owner must never be
        // advertised as live.
        self.publish_live_session(epoch, baselines, &info, worker_tx, &alive)?;
        Ok(epoch)
    }

    /// Publish the hydrated live-write session, then re-check worker
    /// aliveness so a worker that died mid-publication is fully revoked
    /// instead of being advertised live.
    ///
    /// This closes the startup race: the worker's exit supervisor only
    /// revokes when its own epoch is still the active one, so a
    /// pre-publication death (epoch not yet written) is caught HERE by the
    /// aliveness check rather than leaving a half-published dead owner.
    fn publish_live_session(
        &self,
        epoch: u64,
        baselines: BTreeMap<&'static str, BaselineRecord>,
        info: &ac_device::DeviceInfo,
        worker_tx: std::sync::mpsc::Sender<LiveWorkerRequest>,
        worker_alive: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        let _admission = self
            .retry_admission
            .try_admit(retry_quiescence::AdmissionKind::ConnectionAttempt)?;
        let _publication = self.admit_generation_publication()?;
        if !worker_alive.load(std::sync::atomic::Ordering::Acquire) {
            return Err("live HID owner exited before the live session was published".into());
        }
        // Seed the generic readback map from the hydrated typed baselines
        // BEFORE the baselines move into the typed store: the UI's
        // bulk-clobber guards (reverb/routing) need a confirmed complete
        // readback from the very first snapshot or every FIRST write is
        // refused. Seeds carry no readback revision (hydration is a GET, not
        // a commit), so any later commit still wins the monotonic guard.
        let seeded_readbacks = seed_live_readback_map(&baselines, epoch);
        *self.qualified_baselines.lock() = baselines;
        self.set_connected_device(info);
        *self.live_worker.lock() = Some(worker_tx);
        *self.live_device_epoch.lock() = epoch;
        *self.transport_mode.lock() = TransportMode::LiveWrite;
        let mut snapshot = self.snapshot.write();
        snapshot.writes_enabled = true;
        snapshot.hydrated = true;
        snapshot.hydration_state = "qualified_write_baselines_hydrated".into();
        snapshot.state_source = "live_hid_owner".into();
        if !snapshot
            .hydrated_domains
            .iter()
            .any(|domain| domain == "qualified_write_baselines")
        {
            snapshot
                .hydrated_domains
                .push("qualified_write_baselines".into());
        }
        snapshot.control_readbacks = seeded_readbacks;
        drop(snapshot);
        if !worker_alive.load(std::sync::atomic::Ordering::Acquire) {
            // Died mid-publication: fully revoke rather than advertise a
            // dead owner, even for the microsecond a client could observe.
            self.revoke_live_authority(
                "live HID owner exited during live session publication".into(),
            );
            return Err("live HID owner exited during live session publication".into());
        }
        Ok(())
    }
}

/// Resolve the AFX type_id + set request for a plugin stem from the
/// generated governed registry.
fn afx_resolve(plugin: &str) -> Result<(String, u8), String> {
    crate::afx_registry::afx_lookup(plugin)
        .map(|(req, tid)| (req.to_string(), tid))
        .ok_or_else(|| format!("unknown AFX plugin '{plugin}' (not in governed registry)"))
}

/// Map an intent to its protocol command name + field values.
/// Decode a committed readback body into named JSON values using the schema.
fn decode_committed_fields(
    protocol: &Mutex<Protocol>,
    command: &str,
    payload: Option<&[u8]>,
) -> BTreeMap<String, JsonValue> {
    let proto = protocol.lock();
    let body = match payload {
        Some(b) => b.to_vec(),
        None => return BTreeMap::new(),
    };
    if let Ok(spec) = proto.request_spec(command) {
        if let Some(params) = spec.params.as_ref() {
            if let Ok(map) = decode_fields(&params.fields, &body) {
                return map
                    .into_iter()
                    .map(|(k, v)| (k, schema_value_to_json(&v)))
                    .collect();
            }
        }
    }
    BTreeMap::new()
}

/// Stock discrete4.OUTPUT_MAPPER: dim `periph_id` for Monitor, HP1..HP4.
pub(crate) const DIM_PERIPH: [u8; 5] = [4, 0, 1, 2, 3];

fn intent_values(intent: ControlIntent) -> Result<(String, BTreeMap<String, SchemaValue>), String> {
    use ControlIntent::*;
    let mut values: BTreeMap<String, SchemaValue> = BTreeMap::new();
    let name = match intent {
        EditMixer { .. } => {
            return Err("mixer field edits require the fresh device-control owner".into());
        }
        EditRouting { .. } => {
            return Err("routing entry edits require the fresh device-control owner".into());
        }
        EditAfxRack {
            strip,
            expected,
            edit,
        } => {
            afx_rack_control::validate(strip, &expected, &edit)?;
            // Allocation requires a fresh complete rack; no provisional SET.
            return Err("AFX rack edits require the device-control owner".into());
        }
        SetAfxBypass {
            type_id,
            inst_id,
            bypassed,
        } => {
            values.insert("periph_type".into(), u(type_id));
            values.insert("periph_id".into(), u(inst_id));
            values.insert("enabled".into(), b(!bypassed));
            "set_afx_bypass"
        }
        RecallPreset { preset } => {
            values.insert("preset_idx".into(), u(preset));
            "preset_recall"
        }
        SavePreset { preset } => {
            values.insert("preset_idx".into(), u(preset));
            "preset_save"
        }
        SetPreGain { channel, gain_raw } => {
            ensure_max("preamp channel", channel, 3)?;
            values.insert("id".into(), u(channel));
            values.insert("gain".into(), SchemaValue::Int(gain_raw as i64));
            "set_pre_gain"
        }
        SetPrePhantom { channel, enabled } => {
            ensure_max("preamp channel", channel, 3)?;
            values.insert("id".into(), u(channel));
            values.insert("phantom".into(), b(enabled));
            "set_pre_phantom"
        }
        SetPrePhase { channel, inverted } => {
            ensure_max("preamp channel", channel, 3)?;
            values.insert("id".into(), u(channel));
            values.insert("phase_inv".into(), b(inverted));
            "set_pre_phase_inv"
        }
        SetPreType { channel, pre_type } => {
            ensure_max("preamp channel", channel, 3)?;
            ensure_max("preamp type", pre_type, 15)?;
            values.insert("id".into(), u(channel));
            values.insert("pretype".into(), u(pre_type));
            "set_pre_type"
        }
        SetAdatGain { channel, gain_raw } => {
            ensure_max("ADAT channel", channel, 7)?;
            values.insert("id".into(), u(channel));
            values.insert("gain".into(), SchemaValue::Int(gain_raw as i64));
            "set_adat_gain"
        }
        SetSpdifGain { channel, gain_raw } => {
            ensure_max("S/PDIF channel", channel, 1)?;
            values.insert("id".into(), u(channel));
            values.insert("gain".into(), SchemaValue::Int(gain_raw as i64));
            "set_spdif_gain"
        }
        SetMixer {
            mixer,
            channel,
            level,
            pan,
            muted,
            soloed,
        } => {
            ac_proto::addressing::MixerAddress::new(mixer, channel)?;
            ensure_max("pan", pan, 63)?;
            values.insert("mixer_id".into(), u(mixer));
            values.insert("channel".into(), u(channel));
            values.insert("level".into(), u(level));
            values.insert("pan".into(), u(pan));
            values.insert("mute".into(), b(muted));
            values.insert("solo".into(), b(soloed));
            "set_mixer"
        }
        SetVolume { output, volume } => {
            ensure_max("output", output, 5)?;
            values.insert("id".into(), u(output));
            values.insert("volume".into(), u(volume));
            "set_volume"
        }
        SetOutputMute { output, muted } => {
            ensure_max("output", output, 5)?;
            values.insert("id".into(), u(output));
            values.insert("mute".into(), b(muted));
            "set_mute"
        }
        SetOutputDim {
            output,
            dimmed: dim,
        } => {
            // Dim exists on Monitor and HP1..4 only. The wire id is stock
            // discrete4.OUTPUT_MAPPER[output], not the output index.
            ensure_max("output", output, 4)?;
            values.insert("periph_id".into(), u(DIM_PERIPH[usize::from(output)]));
            values.insert("dim".into(), b(dim));
            "set_dim"
        }
        SetSampleRate { index } => {
            ensure_max("sample-rate index", index, 6)?;
            values.insert("srate_idx".into(), u(index));
            "set_samp_rate"
        }
        SetSyncSource { index } => {
            values.insert("src_index".into(), u(index));
            "set_sync_source"
        }
        SetPower { enabled } => {
            values.insert("power".into(), b(enabled));
            "set_power"
        }
        SetMonitorTrim { attenuation_db } => {
            ensure_max("monitor attenuation", attenuation_db, 6)?;
            values.insert("trim_id".into(), u(0));
            values.insert("control".into(), u(1));
            let mut levels = vec![SchemaValue::Array(vec![u(attenuation_db), u(0)])];
            levels.resize(32, SchemaValue::Array(vec![u(0), u(0)]));
            values.insert("level".into(), SchemaValue::Array(levels));
            "set_trim_config"
        }
        SetOscillator {
            freq_left,
            freq_right,
            level,
            mute_left,
            mute_right,
        } => {
            ensure_max("oscillator left frequency", freq_left, 1)?;
            ensure_max("oscillator right frequency", freq_right, 1)?;
            ensure_max("oscillator level", level, 3)?;
            values.insert("freq_left".into(), u(freq_left));
            values.insert("freq_right".into(), u(freq_right));
            values.insert("level".into(), u(level));
            values.insert("mute_left".into(), b(mute_left));
            values.insert("mute_right".into(), b(mute_right));
            "set_sine_gen"
        }
        SetLineOutTrim {
            control,
            levels_centi_db,
        } => {
            ensure_max("trim control", control, 1)?;
            if levels_centi_db.iter().any(|v| *v > 600) {
                return Err("line-output attenuation must be 0..600 hundredths of a dB".into());
            }
            values.insert("trim_id".into(), u(1));
            values.insert("control".into(), u(control));
            // Original stock serializer pads four physical levels to 32 pairs.
            let mut levels = levels_centi_db
                .iter()
                .map(|v| {
                    SchemaValue::Array(vec![
                        SchemaValue::UInt(u64::from(v / 100)),
                        SchemaValue::UInt(u64::from(v % 100)),
                    ])
                })
                .collect::<Vec<_>>();
            levels.resize(32, SchemaValue::Array(vec![u(0), u(0)]));
            values.insert("level".into(), SchemaValue::Array(levels));
            "set_trim_config"
        }
        SetMeterSource { bank, source } => {
            // Stock only ever writes USER_BANK_A. Writing the MIXER bank
            // (/pm_bank_src/1) is unverified and faulted the firmware.
            ensure_max("meter bank", bank, 0)?;
            ensure_max("meter source", source, 22)?;
            values.insert("bank_id".into(), u(bank));
            values.insert("source_id".into(), u(source));
            "set_peak_source"
        }
        SetBrightness { value } => {
            values.insert("brightness".into(), u(value));
            "set_brightness"
        }
        SetMicEmulation {
            preamp,
            target,
            model,
            channel_swap,
            pattern,
        } => {
            ensure_max("preamp channel", preamp, 3)?;
            values.insert("preamp_ch".into(), u(preamp));
            values.insert("target".into(), u(target));
            values.insert("emu_model".into(), u(model));
            values.insert("ch_swap".into(), b(channel_swap));
            values.insert("pattern".into(), u(pattern));
            "set_mic_emulation"
        }
        SetSpdifSrc { src } => {
            values.insert("spdif_src".into(), u(src));
            "set_spdif_src"
        }
        SetMonitorOut { out } => {
            values.insert("monitor_out".into(), u(out));
            "set_monitor_out"
        }
        SetPanningLaw { panning } => {
            values.insert("panning".into(), u(panning));
            "set_panning_law"
        }
        SetReverbConfig {
            mixer_id,
            room_size,
            color,
            predelay,
            density,
            early_ref_gain,
            late_ref_delay,
            richness,
            reverb_time,
            reverb_level,
            on,
        } => {
            ensure_max("reverb mixer", mixer_id, 3)?;
            values.insert("mixer_id".into(), u(mixer_id));
            values.insert("room_size".into(), u(room_size));
            values.insert("color".into(), u(color));
            values.insert("predelay".into(), u(predelay));
            values.insert("density".into(), u(density));
            values.insert("early_ref_gain".into(), u(early_ref_gain));
            values.insert("late_ref_delay".into(), u(late_ref_delay));
            values.insert("richness".into(), u(richness));
            values.insert("reverb_time".into(), u(reverb_time));
            values.insert("reverb_level".into(), u(reverb_level));
            values.insert("on".into(), b(on));
            "set_reverb_config"
        }
        SetReverbReturn {
            mixer_id,
            level,
            muted,
        } => {
            ensure_max("reverb-return mixer", mixer_id, 3)?;
            values.insert("mixer_id".into(), SchemaValue::Int(mixer_id as i64));
            values.insert("level".into(), u(level));
            values.insert("mute".into(), b(muted));
            "set_reverb_return"
        }
        SetReverbSend {
            mixer_id,
            channel,
            level,
            pan,
            muted,
            soloed,
        } => {
            ensure_max("reverb-send mixer", mixer_id, 3)?;
            ensure_max("reverb-send channel", channel, 32)?;
            ensure_max("reverb-send pan", pan, 63)?;
            values.insert("mixer_id".into(), SchemaValue::Int(mixer_id as i64));
            values.insert("channel".into(), u(channel));
            values.insert("level".into(), SchemaValue::Int(level as i64));
            values.insert("pan".into(), u(pan));
            values.insert("mute".into(), b(muted));
            values.insert("solo".into(), b(soloed));
            "set_reverb_send"
        }
        SetRouting {
            bank_idx,
            assignments,
        } => {
            ac_proto::addressing::validate_routing_bank(bank_idx, &assignments)?;
            values.insert("bank_idx".into(), u(bank_idx));
            // bank_configs = Array(32) of Array(2) ubytes per the schema shape.
            let pairs: Vec<SchemaValue> = assignments
                .iter()
                .map(|(periph, chann)| {
                    SchemaValue::Array(vec![
                        SchemaValue::Int(*periph as i64),
                        SchemaValue::Int(*chann as i64),
                    ])
                })
                .collect();
            values.insert("bank_configs".into(), SchemaValue::Array(pairs));
            "set_routing"
        }
        SetStereoLink {
            family,
            record,
            linked,
        } => {
            let (peripheral, max) = match family.as_str() {
                "preamps" => (0, 1),
                "mixer" => (3, 63),
                "afx" => (4, 17),
                _ => return Err("unmapped stereo link family".into()),
            };
            ensure_max("stereo link record", record, max)?;
            values.insert("periph_id".into(), u(peripheral));
            values.insert("channel_id".into(), u(record));
            values.insert("linked".into(), b(linked));
            "set_stereo_link"
        }
        SetCabinetConf {
            inst_id,
            values: cabinet_values,
        } => {
            return Ok((
                "set_guitar_cab_conf".into(),
                ac_device::afx_config::cabinet::settings_values(inst_id, &cabinet_values)?,
            ));
        }
        SetAfxConf {
            plugin,
            inst_id,
            values: afx_values,
        } => {
            let (request, type_id) = afx_resolve(&plugin)?;
            let registry_fields = crate::afx_registry::afx_fields(&plugin)
                .ok_or_else(|| format!("unknown AFX plugin '{plugin}'"))?;

            values.insert("type_id".into(), u(type_id));
            values.insert("inst_id".into(), u(inst_id));

            for (fname, ftype, min, max) in registry_fields {
                let raw = afx_values
                    .get(*fname)
                    .ok_or_else(|| format!("AFX '{plugin}' missing value for '{fname}'"))?;
                if let Some(lo) = min {
                    if *raw < *lo {
                        return Err(format!(
                            "AFX '{plugin}' field '{fname}' value {raw} below minimum {lo}"
                        ));
                    }
                }
                if let Some(hi) = max {
                    if *raw > *hi {
                        return Err(format!(
                            "AFX '{plugin}' field '{fname}' value {raw} above maximum {hi}"
                        ));
                    }
                }
                // Stock ctypes wraps negative controls declared as c_ubyte.
                // Their documented range is validated before retaining bits.
                let wire = if matches!(*ftype, "ubyte" | "uint8") && *raw < 0 {
                    raw + 256
                } else {
                    *raw
                };
                values.insert((*fname).to_string(), SchemaValue::Int(wire));
            }
            for key in afx_values.keys() {
                if !registry_fields.iter().any(|(n, _, _, _)| n == key) {
                    return Err(format!("unknown field '{key}' for AFX plugin '{plugin}'"));
                }
            }
            return Ok((request, values));
        }
    };
    Ok((name.to_string(), values))
}

/// Extract the SET body from an encoded packet using the real framing decoder.
fn decoded_set_body(encoded: &[u8]) -> Vec<u8> {
    match decode_packet(encoded) {
        Ok(Packet::Set { body, .. }) => body,
        _ => Vec::new(),
    }
}

/// Convert a scheduler outcome into a canonical, lifecycle-consistent receipt.
/// The promotion invariant is enforced by `ControlReceipt::assert_consistent`
/// on the client side; here we only emit stages that actually happened.
fn convert_outcome(
    name: &str,
    outcome: &scheduler::OperationOutcome,
    encoded_hex: &str,
) -> Result<ControlReceipt, String> {
    use scheduler::LifecycleStage as Stage;
    let stage = match outcome.stages.last().copied().unwrap_or(Stage::Accepted) {
        Stage::Accepted => ReceiptStage::Accepted,
        Stage::Encoded => ReceiptStage::Encoded,
        Stage::Transmitted => ReceiptStage::Transmitted,
        Stage::Acknowledged => ReceiptStage::Acknowledged,
        Stage::ReadbackConfirmed => ReceiptStage::ReadbackConfirmed,
        Stage::StateCommitted => ReceiptStage::StateCommitted,
        Stage::Failed => ReceiptStage::Failed,
    };
    // Reason must reflect the ACTUAL terminal stage. Claiming convergence
    // without StateCommitted would make a receipt lie about device state.
    let success_reason = |stage: &ReceiptStage| -> String {
        if *stage == ReceiptStage::StateCommitted {
            "fake transport: simulated device acknowledged and readback converged".to_string()
        } else {
            format!("fake transport: operation ended at {stage:?} without commit")
        }
    };
    match &outcome.failure() {
        None => {
            let committed = outcome.stages.contains(&Stage::StateCommitted);
            Ok(ControlReceipt {
                name: name.to_string(),
                encoded_hex: encoded_hex.to_string(),
                supporting_encoded_hex: Vec::new(),
                transmitted: outcome.stages.contains(&Stage::Transmitted),
                state_committed: committed,
                reason: success_reason(&stage),
                operation_id: outcome.operation_id.get(),
                device_epoch: outcome.device_epoch.get(),
                stage,
                readback_revision: outcome.readback_revision().map(|r| r.get()),
                expected_response: None,
                failure_stage: None,
            })
        }
        Some(failure) => {
            let failed_at = outcome
                .stages
                .last()
                .map(|s| format!("{s:?}"))
                .unwrap_or_else(|| "unknown".into());
            Ok(ControlReceipt {
                name: name.to_string(),
                encoded_hex: encoded_hex.to_string(),
                supporting_encoded_hex: Vec::new(),
                transmitted: outcome.stages.contains(&Stage::Transmitted),
                state_committed: false,
                reason: format!("fake transport failure: {failure:?}"),
                operation_id: outcome.operation_id.get(),
                device_epoch: outcome.device_epoch.get(),
                stage: ReceiptStage::Failed,
                readback_revision: None,
                expected_response: None,
                failure_stage: Some(failed_at),
            })
        }
    }
}

fn ensure_max(label: &str, value: u8, max: u8) -> Result<(), String> {
    if value > max {
        Err(format!("{label} must be in 0..={max}, got {value}"))
    } else {
        Ok(())
    }
}

fn u(value: u8) -> SchemaValue {
    SchemaValue::UInt(value as u64)
}

fn b(value: bool) -> SchemaValue {
    SchemaValue::UInt(value as u64)
}

fn schema_object_to_json(values: &BTreeMap<String, SchemaValue>) -> serde_json::Value {
    serde_json::Value::Object(
        values
            .iter()
            .map(|(name, value)| (name.clone(), schema_value_to_json(value)))
            .collect(),
    )
}

fn schema_value_to_json(value: &SchemaValue) -> serde_json::Value {
    match value {
        SchemaValue::Int(value) => (*value).into(),
        SchemaValue::UInt(value) => (*value).into(),
        SchemaValue::Float(value) => (*value).into(),
        SchemaValue::Array(values) => {
            serde_json::Value::Array(values.iter().map(schema_value_to_json).collect())
        }
        SchemaValue::Object(values) => schema_object_to_json(values),
    }
}

#[cfg(test)]
mod live_write_tests {
    use super::*;
    use ac_device::{
        default_report_format_path, live_token_valid, HidError, LiveGuard, QualificationIo,
    };
    use ac_ipc::ControlIntent;
    use std::collections::VecDeque;

    struct ScriptedLiveIo {
        responses: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl QualificationIo for ScriptedLiveIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            self.writes.push(report.to_vec());
            Ok(report.len())
        }

        fn read_timeout(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.responses.pop_front())
        }
    }

    fn get_response(request: &str, body: &[u8]) -> Vec<u8> {
        let protocol = Protocol::load(default_report_format_path()).unwrap();
        let spec = protocol.request_spec(request).unwrap();
        let mut response = Vec::new();
        response.extend_from_slice(&0x75u32.to_le_bytes());
        response.extend_from_slice(&16u32.to_le_bytes());
        response.extend_from_slice(&(spec.header.ext2 as u32).to_le_bytes());
        response.extend_from_slice(&(spec.header.ext3 as u32).to_le_bytes());
        response.extend_from_slice(body);
        response.resize(320, 0);
        response
    }

    fn get_response_fields(request: &str, fields: BTreeMap<String, SchemaValue>) -> Vec<u8> {
        let protocol = Protocol::load(default_report_format_path()).unwrap();
        let spec = protocol.request_spec(request).unwrap();
        let returns = spec.returns.as_ref().unwrap();
        let body = ac_schema::bitpack::encode_fields(&returns.fields, &fields).unwrap();
        get_response(request, &body)
    }

    fn reverb_fields(predelay: u8) -> BTreeMap<String, SchemaValue> {
        BTreeMap::from([
            ("mixer_id".into(), SchemaValue::UInt(0)),
            ("room_size".into(), SchemaValue::UInt(81)),
            ("color".into(), SchemaValue::UInt(100)),
            ("predelay".into(), SchemaValue::UInt(predelay.into())),
            ("density".into(), SchemaValue::UInt(100)),
            ("early_ref_gain".into(), SchemaValue::UInt(11)),
            ("late_ref_delay".into(), SchemaValue::UInt(13)),
            ("richness".into(), SchemaValue::UInt(24)),
            ("reverb_time".into(), SchemaValue::UInt(66)),
            ("reverb_level".into(), SchemaValue::UInt(50)),
            ("on".into(), SchemaValue::UInt(1)),
        ])
    }

    fn routing_fields(entry_three_channel: u8) -> BTreeMap<String, SchemaValue> {
        let entries = (0..64)
            .map(|index| {
                let channel = if index == 3 {
                    entry_three_channel
                } else if index < 4 {
                    index as u8
                } else {
                    0
                };
                SchemaValue::Object(BTreeMap::from([
                    ("in_periph_id".into(), SchemaValue::UInt(0)),
                    ("in_chann".into(), SchemaValue::UInt(channel.into())),
                ]))
            })
            .collect();
        BTreeMap::from([
            ("bank_idx".into(), SchemaValue::UInt(0)),
            ("bank_configs".into(), SchemaValue::Array(entries)),
        ])
    }

    #[test]
    fn live_panning_transaction_gets_sets_verifies_and_commits() {
        let mut io = ScriptedLiveIo {
            responses: VecDeque::from(vec![
                get_response("get_panning_law", &[3]),
                get_response("get_panning_law", &[2]),
            ]),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(default_report_format_path()).unwrap();

        let commit = run_live_intent_transaction(
            &mut io,
            &mut protocol,
            ControlIntent::SetPanningLaw { panning: 2 },
            7,
            1,
        )
        .expect("qualified panning write must converge");

        assert_eq!(io.writes.len(), 3, "GET → SET → verification GET");
        assert_eq!(commit.receipt.stage, ReceiptStage::StateCommitted);
        assert!(commit.receipt.transmitted);
        assert!(commit.receipt.state_committed);
        assert_eq!(commit.receipt.device_epoch, 7);
        assert_eq!(commit.receipt.readback_revision, Some(1));
        assert_eq!(commit.baseline, QualifiedBaseline::Panning { panning: 2 });
    }

    #[test]
    fn live_reverb_transaction_preserves_siblings_and_commits_predelay_only() {
        let mut io = ScriptedLiveIo {
            responses: VecDeque::from(vec![
                get_response_fields("get_reverb_config", reverb_fields(0)),
                get_response_fields("get_reverb_config", reverb_fields(1)),
            ]),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(default_report_format_path()).unwrap();
        let commit = run_live_intent_transaction(
            &mut io,
            &mut protocol,
            ControlIntent::SetReverbConfig {
                mixer_id: 0,
                room_size: 81,
                color: 100,
                predelay: 1,
                density: 100,
                early_ref_gain: 11,
                late_ref_delay: 13,
                richness: 24,
                reverb_time: 66,
                reverb_level: 50,
                on: true,
            },
            8,
            4,
        )
        .expect("qualified predelay-only write must converge");

        assert_eq!(io.writes.len(), 3);
        assert_eq!(commit.receipt.stage, ReceiptStage::StateCommitted);
        assert!(matches!(
            commit.baseline,
            QualifiedBaseline::ReverbConfig { predelay: 1, .. }
        ));
    }

    #[test]
    fn live_routing_transaction_preserves_bank_and_commits_entry_three_only() {
        let mut assignments = vec![(0, 0); 32];
        assignments[1] = (0, 1);
        assignments[2] = (0, 2);
        assignments[3] = (0, 2);
        let mut io = ScriptedLiveIo {
            responses: VecDeque::from(vec![
                get_response_fields("get_routing", routing_fields(3)),
                get_response_fields("get_routing", routing_fields(2)),
            ]),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(default_report_format_path()).unwrap();
        let commit = run_live_intent_transaction(
            &mut io,
            &mut protocol,
            ControlIntent::SetRouting {
                bank_idx: 0,
                assignments,
            },
            9,
            5,
        )
        .expect("qualified routing-entry write must converge");

        assert_eq!(io.writes.len(), 3);
        match commit.baseline {
            QualifiedBaseline::RoutingBank { bank, entries } => {
                assert_eq!(bank, 0);
                assert_eq!(entries.len(), 32);
                assert_eq!(entries[3], (0, 2));
            }
            other => panic!("unexpected committed baseline: {other:?}"),
        }
    }

    #[test]
    fn live_worker_hydrates_all_three_qualified_baselines_for_current_epoch() {
        let mut io = ScriptedLiveIo {
            responses: VecDeque::from(vec![
                get_response("get_panning_law", &[3]),
                get_response_fields("get_reverb_config", reverb_fields(0)),
                get_response_fields("get_routing", routing_fields(3)),
            ]),
            writes: Vec::new(),
        };
        let mut protocol = Protocol::load(default_report_format_path()).unwrap();

        let baselines = hydrate_live_baselines(&mut io, &mut protocol, 11)
            .expect("all qualified baselines must hydrate");

        assert_eq!(io.writes.len(), 3, "one GET per qualified scope");
        assert_eq!(baselines.len(), 3);
        for intent in ["set_panning_law", "set_reverb_config", "set_routing_bank"] {
            let record = baselines.get(intent).expect("qualified baseline missing");
            assert_eq!(record.device_epoch, 11);
            assert!(record.value.is_complete());
        }
    }

    #[derive(Clone)]
    struct SharedScriptedIo {
        responses: Arc<Mutex<VecDeque<Vec<u8>>>>,
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl SharedScriptedIo {
        fn push(&self, frame: Vec<u8>) {
            self.responses.lock().push_back(frame);
        }
    }

    impl ac_device::QualificationIo for SharedScriptedIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, ac_device::HidError> {
            self.writes.lock().push(report.to_vec());
            Ok(report.len())
        }

        fn read_timeout(
            &mut self,
            _timeout: Duration,
        ) -> Result<Option<Vec<u8>>, ac_device::HidError> {
            Ok(self.responses.lock().pop_front())
        }
    }

    fn golden_cyclic_frames() -> (Vec<u8>, Vec<u8>) {
        let capture =
            include_str!("../../../devices/discrete4/captures/cyclic-golden-1.9.22.jsonl");
        let mut main = None;
        let mut afx = None;
        for line in capture.lines().skip(1) {
            let row: serde_json::Value = serde_json::from_str(line).expect("golden row");
            let frame = hex::decode(row["hex"].as_str().expect("hex field")).expect("hex");
            match frame.first() {
                Some(0x73) if main.is_none() => main = Some(frame),
                Some(0x83) if afx.is_none() => afx = Some(frame),
                _ => {}
            }
        }
        (
            main.expect("golden 0x73 frame"),
            afx.expect("golden 0x83 frame"),
        )
    }

    fn fake_device_info() -> ac_device::DeviceInfo {
        ac_device::DeviceInfo {
            path: "fake://discrete4".into(),
            vid: 0x23E5,
            pid: 0xA270,
            manufacturer: Some("Antelope Audio".into()),
            product: Some("Discrete4".into()),
            serial: Some("0000000000000".into()),
            usage_page: 0xFFA0,
            usage: 1,
            interface_number: 3,
        }
    }

    /// Serves the queued responses once, then fails every subsequent read:
    /// simulates a HID endpoint dying mid-session (after hydration).
    struct HydrateThenDieIo {
        responses: VecDeque<Vec<u8>>,
    }

    impl ac_device::QualificationIo for HydrateThenDieIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            Ok(report.len())
        }

        fn read_timeout(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
            match self.responses.pop_front() {
                Some(frame) => Ok(Some(frame)),
                None => Err(HidError::WriteDisabled(
                    "simulated endpoint failure after hydration",
                )),
            }
        }
    }

    /// Records every frame handed to the in-window `forward_unsolicited`
    /// hook so tests can assert exactly which non-matching frames were
    /// forwarded during a GET window (the trait default discards them).
    struct ForwardingRecorderIo {
        responses: VecDeque<Vec<u8>>,
        forwarded: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl ac_device::QualificationIo for ForwardingRecorderIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            Ok(report.len())
        }

        fn read_timeout(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.responses.pop_front())
        }

        fn forward_unsolicited(&mut self, frame: &[u8]) {
            self.forwarded.lock().push(frame.to_vec());
        }
    }

    #[test]
    fn classify_unsolicited_frame_separates_stale_responses_from_bad_cyclic() {
        let protocol = Protocol::load(default_report_format_path()).unwrap();
        let (main_frame, _afx_frame) = golden_cyclic_frames();

        // An ordinary stale GET response (0x75, wrong identity) read during
        // a later GET's window: ignored entirely. Publishing it as Rejected
        // would pollute last_error with a non-event.
        let stale = get_response_fields("get_reverb_config", reverb_fields(0));
        assert!(
            classify_unsolicited_frame(&protocol, &stale).is_none(),
            "stale non-cyclic responses must not become Rejected events"
        );

        // A well-formed unsolicited cyclic frame is forwarded as Cyclic.
        match classify_unsolicited_frame(&protocol, &main_frame) {
            Some(LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::MainStatus(_))) => {}
            other => panic!("expected forwarded MainStatus, got {other:?}"),
        }
        // ... including the 0x00-prefixed transport form.
        let mut prefixed = Vec::with_capacity(main_frame.len() + 1);
        prefixed.push(0u8);
        prefixed.extend_from_slice(&main_frame);
        match classify_unsolicited_frame(&protocol, &prefixed) {
            Some(LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::MainStatus(_))) => {}
            other => panic!("expected forwarded prefixed MainStatus, got {other:?}"),
        }

        // A frame that CLAIMS a cyclic prefix but fails to decode is a real
        // corruption event and must stay visible as Rejected.
        let broken = vec![0x73u8; 8];
        assert!(matches!(
            classify_unsolicited_frame(&protocol, &broken),
            Some(LiveCyclicEvent::Rejected(_))
        ));
    }

    #[test]
    fn in_window_unsolicited_frames_forward_and_get_still_completes() {
        // Cyclic traffic and a stale foreign response interleave BEFORE the
        // matching GET response. The identity filter must forward both
        // (exactly, in order) while the GET still completes from the third
        // frame — and only ONE transmission leaves the process.
        let (main_frame, _afx_frame) = golden_cyclic_frames();
        let stale_reverb = get_response_fields("get_reverb_config", reverb_fields(0));
        let forwarded: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let mut io = ForwardingRecorderIo {
            responses: VecDeque::from(vec![
                main_frame.clone(),
                stale_reverb.clone(),
                get_response("get_panning_law", &[2]),
            ]),
            forwarded: Arc::clone(&forwarded),
        };
        let mut protocol = Protocol::load(default_report_format_path()).unwrap();

        let fields = ac_device::run_read_only_get(&mut io, &mut protocol, "get_panning_law")
            .expect("GET must complete past interleaved unsolicited frames");
        assert_eq!(fields.get("panning"), Some(&SchemaValue::UInt(2)));
        assert_eq!(
            *forwarded.lock(),
            vec![main_frame, stale_reverb],
            "exactly the two non-matching frames are forwarded, in order"
        );
    }

    #[test]
    fn unexpected_worker_exit_after_publication_revokes_all_live_authority() {
        let core = Arc::new(DaemonCore::new(default_report_format_path()).unwrap());
        let io = HydrateThenDieIo {
            responses: VecDeque::from(vec![
                get_response("get_panning_law", &[3]),
                get_response_fields("get_reverb_config", reverb_fields(0)),
                get_response_fields("get_routing", routing_fields(3)),
            ]),
        };
        let epoch = 777u64;
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        let (cyclic_tx, _cyclic_rx) = std::sync::mpsc::sync_channel(64);
        let (_owner_thread, alive) = spawn_supervised_live_worker(
            Arc::clone(&core),
            io,
            default_report_format_path(),
            epoch,
            worker_rx,
            cyclic_tx,
        )
        .expect("supervised owner must spawn");

        // Hydration succeeds (the queued responses serve all three GETs).
        let (hydrate_tx, hydrate_rx) = std::sync::mpsc::channel();
        worker_tx
            .send(LiveWorkerRequest::HydrateQualifiedBaselines { reply: hydrate_tx })
            .unwrap();
        let baselines = hydrate_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("hydration must succeed while the endpoint is alive");
        assert_eq!(baselines.len(), 3);

        // Publication succeeds while the worker is alive.
        let info = fake_device_info();
        core.publish_live_session(epoch, baselines, &info, worker_tx, &alive)
            .expect("publication must succeed for a live worker");
        let snapshot = core.snapshot();
        assert!(snapshot.writes_enabled);
        assert_eq!(snapshot.device_epoch, epoch);

        // The worker's next idle drain hits the dead endpoint and exits
        // with an error; supervision must revoke EVERYTHING.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = core.snapshot();
            if !snapshot.writes_enabled && snapshot.hydration_state == "live_authority_revoked" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker exit never revoked live authority"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(*core.transport_mode.lock(), TransportMode::EncodeOnly);
        assert_eq!(*core.live_device_epoch.lock(), 0);
        assert!(core.live_worker.lock().is_none());
        assert!(core.qualified_baselines.lock().is_empty());
        let snapshot = core.snapshot();
        assert!(!snapshot.connected, "revocation must drop connected");
        assert!(!snapshot.writes_enabled);
        assert!(snapshot.control_readbacks.is_empty());
        assert!(snapshot.write_capabilities.iter().all(|cap| !cap.ready));
        let error = snapshot
            .last_error
            .expect("revocation must name the failure");
        assert!(error.contains("live HID owner terminated"), "{error}");
        assert!(error.contains("simulated endpoint failure"), "{error}");
    }

    #[test]
    fn clean_worker_shutdown_after_publication_publishes_no_error() {
        // Intentional Shutdown is NOT a failure: the worker returns Ok, so
        // no revocation and no last_error may appear.
        let core = Arc::new(DaemonCore::new(default_report_format_path()).unwrap());
        let io = SharedScriptedIo {
            responses: Arc::new(Mutex::new(VecDeque::from(vec![
                get_response("get_panning_law", &[3]),
                get_response_fields("get_reverb_config", reverb_fields(0)),
                get_response_fields("get_routing", routing_fields(3)),
            ]))),
            writes: Arc::new(Mutex::new(Vec::new())),
        };
        let epoch = 778u64;
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        let (cyclic_tx, _cyclic_rx) = std::sync::mpsc::sync_channel(64);
        let (_owner_thread, alive) = spawn_supervised_live_worker(
            Arc::clone(&core),
            io,
            default_report_format_path(),
            epoch,
            worker_rx,
            cyclic_tx,
        )
        .expect("supervised owner must spawn");

        let (hydrate_tx, hydrate_rx) = std::sync::mpsc::channel();
        worker_tx
            .send(LiveWorkerRequest::HydrateQualifiedBaselines { reply: hydrate_tx })
            .unwrap();
        let baselines = hydrate_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("hydration must succeed");
        let info = fake_device_info();
        core.publish_live_session(epoch, baselines, &info, worker_tx.clone(), &alive)
            .expect("publication must succeed");

        // Clean shutdown: the worker returns Ok(()) — alive flips false but
        // supervision publishes NO error and revokes NOTHING.
        worker_tx.send(LiveWorkerRequest::Shutdown).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "worker never exited after Shutdown"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let snapshot = core.snapshot();
        assert!(
            snapshot.writes_enabled,
            "intentional Shutdown must not revoke a healthy session"
        );
        assert_eq!(snapshot.device_epoch, epoch);
        assert!(
            snapshot.last_error.is_none(),
            "clean Shutdown must not publish an error: {:?}",
            snapshot.last_error
        );
    }

    #[test]
    fn worker_exit_before_publication_aborts_setup_without_publishing() {
        // Startup race, pre-publication half: the worker dies after its
        // hydration reply but before the session is published. Publication
        // must abort, and NO dead owner may be advertised as live.
        let core = Arc::new(DaemonCore::new(default_report_format_path()).unwrap());
        let io = HydrateThenDieIo {
            responses: VecDeque::from(vec![
                get_response("get_panning_law", &[3]),
                get_response_fields("get_reverb_config", reverb_fields(0)),
                get_response_fields("get_routing", routing_fields(3)),
            ]),
        };
        let epoch = 888u64;
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        let (cyclic_tx, _cyclic_rx) = std::sync::mpsc::sync_channel(64);
        let (_owner_thread, alive) = spawn_supervised_live_worker(
            Arc::clone(&core),
            io,
            default_report_format_path(),
            epoch,
            worker_rx,
            cyclic_tx,
        )
        .expect("supervised owner must spawn");

        let (hydrate_tx, hydrate_rx) = std::sync::mpsc::channel();
        worker_tx
            .send(LiveWorkerRequest::HydrateQualifiedBaselines { reply: hydrate_tx })
            .unwrap();
        let baselines = hydrate_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("hydration must succeed");

        // Wait for the worker to die on its idle drain.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "worker never exited after hydration"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Publication must now abort — the dead owner is never published.
        let info = fake_device_info();
        let error = core
            .publish_live_session(epoch, baselines, &info, worker_tx, &alive)
            .expect_err("publication after worker death must abort");
        assert!(error.contains("exited before"), "{error}");
        assert_eq!(*core.transport_mode.lock(), TransportMode::EncodeOnly);
        assert_eq!(*core.live_device_epoch.lock(), 0);
        assert!(core.live_worker.lock().is_none());
        let snapshot = core.snapshot();
        assert!(!snapshot.writes_enabled);
        assert!(!snapshot.connected);
    }

    #[test]
    fn stale_generation_worker_exit_does_not_revoke_newer_session() {
        // Epoch-guarded revocation: only the worker that still owns the
        // ACTIVE generation may revoke. A superseded generation's exit must
        // never clobber the newer owner's published state.
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        *core.transport_mode.lock() = TransportMode::LiveWrite;
        *core.live_device_epoch.lock() = 999;
        core.qualified_baselines.lock().insert(
            "set_panning_law",
            BaselineRecord {
                device_epoch: 999,
                readback_revision: 0,
                value: QualifiedBaseline::Panning { panning: 3 },
            },
        );
        core.snapshot.write().writes_enabled = true;

        // A SUPERSEDED worker (epoch 777) exits with an error: no revoke.
        core.revoke_live_authority_if_current("stale worker exited".into(), 777);
        assert_eq!(*core.transport_mode.lock(), TransportMode::LiveWrite);
        assert_eq!(*core.live_device_epoch.lock(), 999);
        assert!(core.snapshot().writes_enabled);
        assert!(core.snapshot().last_error.is_none());

        // The CURRENT generation's exit does revoke.
        core.revoke_live_authority_if_current("current worker exited".into(), 999);
        assert_eq!(*core.transport_mode.lock(), TransportMode::EncodeOnly);
        assert_eq!(*core.live_device_epoch.lock(), 0);
    }

    #[test]
    fn live_worker_forwards_idle_cyclic_frames_and_keeps_transactions_exact() {
        let (main_frame, afx_frame) = golden_cyclic_frames();
        let io = SharedScriptedIo {
            responses: Arc::new(Mutex::new(VecDeque::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
        };
        let observer = io.clone();
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        let (cyclic_tx, cyclic_rx) = std::sync::mpsc::sync_channel(64);
        let worker = std::thread::spawn(move || {
            run_live_worker(io, default_report_format_path(), 14, worker_rx, cyclic_tx)
        });

        // Unsolicited cyclic frames arrive while the worker is idle. They must
        // be forwarded (not lost) and must never be treated as transaction data.
        observer.push(main_frame.clone());
        observer.push(afx_frame.clone());
        match cyclic_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::MainStatus(_))) => {}
            other => panic!("expected forwarded 0x73 MainStatus, got {other:?}"),
        }
        match cyclic_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::AfxMeters(_))) => {}
            other => panic!("expected forwarded 0x83 AfxMeters, got {other:?}"),
        }
        assert!(
            observer.writes.lock().is_empty(),
            "idle cyclic drain must never transmit"
        );

        // A transaction after idle cyclic traffic must consume ONLY its own
        // GET responses: the drained cyclic frames cannot satisfy GET
        // verification. Responses are pushed only after the Apply is queued,
        // mirroring real request/response ordering.
        let (apply_tx, apply_rx) = std::sync::mpsc::channel();
        worker_tx
            .send(LiveWorkerRequest::Apply {
                intent: ControlIntent::SetPanningLaw { panning: 2 },
                reply: apply_tx,
            })
            .unwrap();
        observer.push(get_response("get_panning_law", &[3]));
        observer.push(get_response("get_panning_law", &[2]));
        let commit = apply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("transaction must commit after idle cyclic traffic");
        assert_eq!(commit.receipt.stage, ReceiptStage::StateCommitted);
        assert_eq!(
            observer.writes.lock().len(),
            3,
            "GET → SET → verification GET, nothing else"
        );

        // Late cyclic traffic after a transaction is still forwarded, not lost.
        observer.push(main_frame);
        match cyclic_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(LiveCyclicEvent::Cyclic(ac_device::CyclicEvent::MainStatus(_))) => {}
            other => panic!("expected late cyclic frame to be forwarded, got {other:?}"),
        }

        worker_tx.send(LiveWorkerRequest::Shutdown).unwrap();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn persistent_live_worker_hydrates_then_applies_on_one_serialized_owner() {
        let io = ScriptedLiveIo {
            responses: VecDeque::from(vec![
                get_response("get_panning_law", &[3]),
                get_response_fields("get_reverb_config", reverb_fields(0)),
                get_response_fields("get_routing", routing_fields(3)),
                get_response("get_panning_law", &[3]),
                get_response("get_panning_law", &[2]),
            ]),
            writes: Vec::new(),
        };
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let (cyclic_tx, _cyclic_rx) = std::sync::mpsc::sync_channel(64);
        let worker = std::thread::spawn(move || {
            run_live_worker(io, default_report_format_path(), 12, request_rx, cyclic_tx)
        });

        let (hydrate_tx, hydrate_rx) = std::sync::mpsc::channel();
        request_tx
            .send(LiveWorkerRequest::HydrateQualifiedBaselines { reply: hydrate_tx })
            .unwrap();
        let hydrated = hydrate_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("worker hydration must succeed");
        assert_eq!(hydrated.len(), 3);

        let (apply_tx, apply_rx) = std::sync::mpsc::channel();
        request_tx
            .send(LiveWorkerRequest::Apply {
                intent: ControlIntent::SetPanningLaw { panning: 2 },
                reply: apply_tx,
            })
            .unwrap();
        let commit = apply_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("worker transaction must commit");
        assert_eq!(commit.receipt.device_epoch, 12);
        assert_eq!(commit.receipt.readback_revision, Some(1));
        assert_eq!(commit.receipt.stage, ReceiptStage::StateCommitted);

        request_tx.send(LiveWorkerRequest::Shutdown).unwrap();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn daemon_core_routes_live_mode_intent_to_worker_and_publishes_commit() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        let io = ScriptedLiveIo {
            responses: VecDeque::from(vec![
                get_response("get_panning_law", &[3]),
                get_response("get_panning_law", &[2]),
            ]),
            writes: Vec::new(),
        };
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        let (cyclic_tx, _cyclic_rx) = std::sync::mpsc::sync_channel(64);
        let worker = std::thread::spawn(move || {
            run_live_worker(io, default_report_format_path(), 13, worker_rx, cyclic_tx)
        });
        *core.live_worker.lock() = Some(worker_tx.clone());
        *core.live_device_epoch.lock() = 13;
        *core.transport_mode.lock() = TransportMode::LiveWrite;
        core.qualified_baselines.lock().insert(
            "set_panning_law",
            BaselineRecord {
                device_epoch: 13,
                readback_revision: 0,
                value: QualifiedBaseline::Panning { panning: 3 },
            },
        );
        core.snapshot.write().writes_enabled = true;

        let response = core.handle_request(RpcRequest {
            id: 77,
            method: RpcMethod::Control(ControlIntent::SetPanningLaw { panning: 2 }),
        });
        let receipt = match response.result {
            Some(RpcResult::Control(receipt)) => receipt,
            other => panic!("expected committed live receipt, got {other:?}"),
        };
        assert!(receipt.transmitted);
        assert!(receipt.state_committed);
        assert_eq!(receipt.stage, ReceiptStage::StateCommitted);
        assert_eq!(receipt.device_epoch, 13);

        let snapshot = core.snapshot();
        // Epoch consistency: worker epoch, published snapshot epoch, typed
        // baseline record epoch, committed receipt epoch, and the generic
        // control_readback epoch must ALL be the same generation.
        assert_eq!(snapshot.device_epoch, 13);
        assert_eq!(
            core.qualified_baselines
                .lock()
                .get("set_panning_law")
                .map(|record| (record.device_epoch, record.readback_revision)),
            Some((13, 1))
        );
        let readback = snapshot
            .control_readbacks
            .get("set_panning_law")
            .expect("committed readback published");
        assert_eq!(readback.device_epoch, 13);
        assert_eq!(readback.readback_revision, Some(1));

        worker_tx.send(LiveWorkerRequest::Shutdown).unwrap();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn live_disconnect_revokes_worker_epoch_baselines_and_capabilities() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        *core.live_worker.lock() = Some(worker_tx);
        *core.live_device_epoch.lock() = 21;
        *core.transport_mode.lock() = TransportMode::LiveWrite;
        core.qualified_baselines.lock().insert(
            "set_panning_law",
            BaselineRecord {
                device_epoch: 21,
                readback_revision: 0,
                value: QualifiedBaseline::Panning { panning: 3 },
            },
        );
        core.snapshot.write().writes_enabled = true;

        core.disconnect("device unplugged");

        assert_eq!(*core.transport_mode.lock(), TransportMode::EncodeOnly);
        assert_eq!(*core.live_device_epoch.lock(), 0);
        assert!(core.live_worker.lock().is_none());
        assert!(core.qualified_baselines.lock().is_empty());
        let snapshot = core.snapshot();
        assert!(!snapshot.connected);
        assert!(!snapshot.writes_enabled);
        assert!(snapshot.write_capabilities.iter().all(|cap| !cap.ready));
        assert!(matches!(worker_rx.recv(), Ok(LiveWorkerRequest::Shutdown)));
    }

    #[test]
    fn device_absent_is_reported_only_while_nothing_is_connected() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        // Fresh daemon: absence replaces the "still starting" defaults.
        core.note_device_absent();
        let snapshot = core.snapshot();
        assert_eq!(snapshot.hydration_state, "device_absent");
        assert_eq!(snapshot.state_source, "owner_device_absent");
        assert!(!snapshot.connected);

        // After an unplug the disconnect error is kept for the UI.
        core.disconnect("device unplugged");
        core.note_device_absent();
        let snapshot = core.snapshot();
        assert_eq!(snapshot.hydration_state, "device_absent");
        assert_eq!(snapshot.last_error.as_deref(), Some("device unplugged"));

        // A connected session is never relabelled as absent.
        {
            let mut s = core.snapshot.write();
            s.connected = true;
            s.device_epoch = 4;
            s.hydration_state = "awaiting_0x73_main_status".into();
            s.state_source = "observer".into();
        }
        core.note_device_absent();
        let s = core.snapshot.read();
        assert_eq!(s.hydration_state, "awaiting_0x73_main_status");
        assert_eq!(s.state_source, "observer");
        drop(s);

        // A non-zero epoch without the connected flag is still a session.
        {
            let mut s = core.snapshot.write();
            s.connected = false;
            s.device_epoch = 4;
        }
        core.note_device_absent();
        assert_eq!(
            core.snapshot.read().hydration_state,
            "awaiting_0x73_main_status"
        );
    }

    /// Pure token validator: no environment mutation needed.
    #[test]
    fn token_validator_rejects_missing_and_wrong() {
        assert!(!live_token_valid(None), "missing token refused");
        assert!(
            !live_token_valid(Some(std::ffi::OsStr::new("WRONG"))),
            "wrong token refused"
        );
    }

    #[test]
    fn token_validator_accepts_exact_token_only() {
        assert!(live_token_valid(Some(std::ffi::OsStr::new(
            "I_ACCEPT_DEVICE_RISK"
        ))));
    }

    #[test]
    fn epoch_nonce_is_nonzero_and_unique() {
        // Epochs are random session nonces from OS entropy, not ordered
        // values: nonzero (zero is the reserved "no live session" marker)
        // and collision-free across the whole draw space.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let epoch = next_device_epoch();
            assert_ne!(epoch, 0, "zero must never be issued as an epoch");
            assert!(seen.insert(epoch), "epoch nonce collision: {epoch}");
        }
    }

    #[test]
    fn epoch_source_rejects_zero_and_redraws() {
        // Injectable entropy seam: zero candidates are rejected and
        // redrawn until a nonzero nonce appears.
        let mut draws = 0u32;
        let mut source = || {
            draws += 1;
            if draws < 3 {
                0
            } else {
                0xABCD
            }
        };
        let epoch = epoch_from_source(&mut source);
        assert_eq!(epoch, 0xABCD);
        assert_eq!(draws, 3, "zero candidates must be rejected and redrawn");
    }

    #[test]
    fn live_write_mode_refuses_without_hardware() {
        // Enabling live writes requires an actual HID open; with no device
        // attached this must fail closed rather than silently staying
        // encode-only while reporting success.
        std::env::set_var("AC_LIVE_HID", "I_ACCEPT_DEVICE_RISK");
        let core = Arc::new(DaemonCore::new(default_report_format_path()).unwrap());
        let guard = LiveGuard::from_env();
        let result = match guard {
            Ok(g) => core.enable_live_writes(g, "NO_SUCH_SERIAL_000", 1),
            Err(_) => panic!("token was set; guard must construct"),
        };
        std::env::remove_var("AC_LIVE_HID");
        assert!(result.is_err(), "missing device must fail closed");
        // Mode must remain EncodeOnly after the failed attempt.
        assert_eq!(*core.transport_mode.lock(), TransportMode::EncodeOnly);
    }

    /// Baseline-diff validation is backend authority. These probes use an
    /// empty snapshot: nothing can be ready, so every intent must be refused.
    #[test]
    fn scope_validator_refuses_without_current_epoch_baseline() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        let snap = core.snapshot();

        let checks = [
            ControlIntent::SetPanningLaw { panning: 2 },
            ControlIntent::SetPanningLaw { panning: 9 },
            ControlIntent::SetVolume {
                output: 0,
                volume: 50,
            },
            ControlIntent::SetPrePhantom {
                channel: 0,
                enabled: true,
            },
            ControlIntent::SetAfxConf {
                plugin: "neve_1073".into(),
                inst_id: 0,
                values: Default::default(),
            },
        ];
        for intent in &checks {
            let baselines: std::collections::BTreeMap<&'static str, BaselineRecord> =
                Default::default();
            assert!(
                matches!(
                    validate_live_write_scope(intent, &snap, &baselines),
                    ScopeCheck::Refused(_)
                ),
                "{intent:?} must be refused without baseline"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use ac_device::default_report_format_path;
    use ac_ipc::{ControlIntent, RpcMethod, RpcRequest, RpcResult};

    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn the_meter_rpc_carries_the_readings_without_the_rest_of_the_frame() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        {
            let mut snapshot = core.snapshot.write();
            snapshot.connected = true;
            snapshot.decoded_0x73 = Some(serde_json::json!({
                "pm_bank_src": 9,
                "peaks_preamp": [1, 2, 3, 4],
                "peaks_meters": [5, 6],
                "volumes": [{"level": 42}],
                "brightness": 99,
            }));
        }
        let response = core.handle_request(RpcRequest {
            id: 1,
            method: RpcMethod::GetMeters,
        });
        let RpcResult::Meters(meters) = response.result.unwrap() else {
            panic!()
        };
        assert!(meters.connected);
        let decoded = meters.decoded_0x73.unwrap();
        assert_eq!(decoded["pm_bank_src"], 9);
        assert_eq!(decoded["peaks_meters"], serde_json::json!([5, 6]));
        assert!(decoded.get("volumes").is_none() && decoded.get("brightness").is_none());
    }

    #[test]
    fn dim_encodes_stock_output_mapper_for_every_caller() {
        for (output, wire) in [(0u8, 4u64), (1, 0), (2, 1), (3, 2), (4, 3)] {
            let (name, values) = intent_values(ControlIntent::SetOutputDim {
                output,
                dimmed: true,
            })
            .unwrap();
            assert_eq!(name, "set_dim");
            assert_eq!(values["periph_id"], SchemaValue::UInt(wire));
        }
        // Line out (5) has no dim; it must not alias another output's periph.
        assert!(intent_values(ControlIntent::SetOutputDim {
            output: 5,
            dimmed: true
        })
        .is_err());
    }

    #[test]
    fn encode_only_rpc_accepts_stock_addresses_without_enabling_hardware_writes() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        for (bank, record) in [(0, 0), (0, 1), (3, 32)] {
            let response = core.handle_request(RpcRequest {
                id: 1,
                method: RpcMethod::Control(ControlIntent::SetMixer {
                    mixer: bank,
                    channel: record,
                    level: 42,
                    pan: 32,
                    muted: false,
                    soloed: false,
                }),
            });
            let RpcResult::Control(receipt) = response.result.unwrap() else {
                panic!()
            };
            assert!(!receipt.transmitted && !receipt.state_committed);
            let (name, values) = intent_values(ControlIntent::SetMixer {
                mixer: bank,
                channel: record,
                level: 42,
                pan: 32,
                muted: false,
                soloed: false,
            })
            .unwrap();
            assert_eq!(name, "set_mixer");
            assert_eq!(values["channel"], SchemaValue::UInt(u64::from(record)));
        }
        for bank in 0..14 {
            let response = core.handle_request(RpcRequest {
                id: 2,
                method: RpcMethod::Control(ControlIntent::SetRouting {
                    bank_idx: bank,
                    assignments: vec![(0, 0); 32],
                }),
            });
            let RpcResult::Control(receipt) = response.result.unwrap() else {
                panic!()
            };
            assert!(!receipt.transmitted && !receipt.state_committed);
        }
        for intent in [
            ControlIntent::SetMixer {
                mixer: 3,
                channel: 33,
                level: 42,
                pan: 32,
                muted: false,
                soloed: false,
            },
            ControlIntent::SetMixer {
                mixer: 4,
                channel: 0,
                level: 42,
                pan: 32,
                muted: false,
                soloed: false,
            },
            ControlIntent::SetRouting {
                bank_idx: 14,
                assignments: vec![(0, 0); 32],
            },
            ControlIntent::SetRouting {
                bank_idx: 13,
                assignments: vec![(0, 0); 64],
            },
        ] {
            assert!(core
                .handle_request(RpcRequest {
                    id: 3,
                    method: RpcMethod::Control(intent)
                })
                .error
                .is_some());
        }
        assert!(!core.snapshot().writes_enabled);
        assert!(core.snapshot().control_readbacks.is_empty());
    }

    #[test]
    fn daemon_core_answers_ping_and_encodes_without_transmitting() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();

        let ping = core.handle_request(RpcRequest {
            id: 1,
            method: RpcMethod::Ping,
        });
        assert_eq!(ping.result, Some(RpcResult::Pong));

        let response = core.handle_request(RpcRequest {
            id: 2,
            method: RpcMethod::Control(ControlIntent::SetPreGain {
                channel: 0,
                gain_raw: 12,
            }),
        });
        let Some(RpcResult::Control(receipt)) = response.result else {
            panic!("expected a control receipt: {response:?}");
        };
        assert_eq!(receipt.name, "set_pre_gain");
        assert!(receipt.encoded_hex.starts_with("70"));
        assert!(!receipt.transmitted);
        assert!(!receipt.state_committed);
    }

    #[test]
    fn unix_connection_serves_one_bounded_json_request() {
        let core = Arc::new(DaemonCore::new(default_report_format_path()).unwrap());
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_core = Arc::clone(&core);
        let worker = thread::spawn(move || serve_connection(&server_core, server).unwrap());

        serde_json::to_writer(
            &mut client,
            &RpcRequest {
                id: 99,
                method: RpcMethod::Ping,
            },
        )
        .unwrap();
        client.write_all(b"\n").unwrap();

        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).unwrap();
        let response: ac_ipc::RpcResponse = serde_json::from_str(&line).unwrap();
        assert_eq!(response.id, 99);
        assert_eq!(response.result, Some(RpcResult::Pong));
        worker.join().unwrap();
    }

    #[test]
    fn direct_ipc_rejects_generic_named_control_intents() {
        let request = serde_json::json!({
            "id": 101,
            "method": {
                "method": "control",
                "params": {
                    "type": "set_named",
                    "request": "set_routing",
                    "values": {"bank_idx": 0}
                }
            }
        });
        assert!(serde_json::from_value::<RpcRequest>(request).is_err());
    }

    #[test]
    fn valid_main_status_marks_partial_hydration_and_domain_once() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        let event = ac_device::MainStatusEvent {
            raw: vec![0x73; 320],
            decoded: std::collections::BTreeMap::new(),
            unmodeled_trailing: vec![0; 91],
        };

        core.update_main_status(&event);
        core.update_main_status(&event);

        let snapshot = core.snapshot();
        assert!(snapshot.hydrated);
        assert_eq!(snapshot.hydration_state, "partial_cyclic_hydrated");
        assert_eq!(
            snapshot
                .hydrated_domains
                .iter()
                .filter(|domain| domain.as_str() == "main_status_0x73")
                .count(),
            1
        );
    }

    #[test]
    fn opaque_afx_meter_event_updates_only_0x83_diagnostics() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        let event = ac_device::AfxMetersEvent {
            raw: vec![0x83; 320],
            schema_data: vec![0x60; ac_device::AFX_METERS_BODY_LEN],
            unmodeled_trailing: vec![0x32; 15],
        };

        core.update_afx_meters(&event);

        let snapshot = core.snapshot();
        assert_eq!(snapshot.afx_0x83_frames, 1);
        assert_eq!(snapshot.afx_0x83_payload_bytes, 304);
        assert_eq!(snapshot.afx_0x83_unmodeled_trailing_bytes, 15);
        assert!(snapshot.decoded_0x73.is_none());
        assert_eq!(snapshot.rejected_frames, 0);
    }

    // ────────────────────────────────────────────────────────────────────────
    // Fake-transport vertical slice: set_adat_gain through the scheduler.
    // These define the seam; they must fail semantically before the backend
    // routing exists (RED), then pass with it (GREEN).
    // ────────────────────────────────────────────────────────────────────────

    fn adat_intent(channel: u8, gain_raw: i8) -> RpcRequest {
        RpcRequest {
            id: 1,
            method: RpcMethod::Control(ControlIntent::SetAdatGain { channel, gain_raw }),
        }
    }

    #[test]
    fn fake_transport_commits_first_adat_gain_with_revision_one() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();

        let response = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(receipt)) = response.result else {
            panic!("expected a control receipt: {response:?}");
        };
        assert_eq!(receipt.stage, ReceiptStage::StateCommitted);
        assert!(
            receipt.transmitted,
            "committed receipt must claim transmission"
        );
        assert!(receipt.state_committed);
        assert_eq!(receipt.readback_revision, Some(1));
        assert!(
            receipt.device_epoch >= 1,
            "current device epoch must be present"
        );
        assert!(
            receipt.encoded_hex.starts_with("70"),
            "encoded bytes must come from the real protocol encoder, got {}",
            receipt.encoded_hex
        );
        assert!(
            receipt.reason.to_lowercase().contains("fake") || receipt.reason.contains("simulated"),
            "reason must say fake/simulated transport, not hardware-applied: {}",
            receipt.reason
        );
        // Hydration side effect: the simulated device state reflects the committed write.
        let snapshot = core.snapshot();
        assert_eq!(snapshot.transport_mode, "fake_transport");
        let readback = snapshot
            .control_readbacks
            .get("set_adat_gain#0")
            .expect("committed fake write must update the versioned control readback");
        assert_eq!(readback.device_epoch, receipt.device_epoch);
        assert_eq!(readback.readback_revision, receipt.readback_revision);
    }

    #[test]
    fn second_fake_commit_increments_the_revision_within_the_epoch() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();

        // Both commits are channel 0 — the only qualified control in this slice.
        // A second write must advance the revision within the same epoch.
        let first = core.handle_request(adat_intent(0, 12));
        let second = core.handle_request(adat_intent(0, -20));

        let Some(RpcResult::Control(r1)) = first.result else {
            panic!("expected a control receipt: {first:?}");
        };
        let Some(RpcResult::Control(r2)) = second.result else {
            panic!("expected a control receipt: {second:?}");
        };
        assert_eq!(r1.readback_revision, Some(1));
        assert_eq!(
            r2.readback_revision,
            Some(2),
            "revision must be strictly increasing"
        );
        assert_eq!(
            r1.device_epoch, r2.device_epoch,
            "same device-connection generation"
        );
    }

    #[test]
    fn ack_without_readback_never_commits() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();
        core.set_fake_readback_policy(FakeReadbackPolicy::Missing);

        let response = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(receipt)) = response.result else {
            panic!("expected a control receipt: {response:?}");
        };
        assert_eq!(receipt.stage, ReceiptStage::Failed);
        assert!(
            receipt.transmitted,
            "the frame was transmitted before the failure"
        );
        assert!(!receipt.state_committed);
        assert!(
            receipt.readback_revision.is_none(),
            "a failed operation consumes no committed revision"
        );
        assert!(
            receipt.failure_stage.is_some(),
            "the scheduler failure stage must be preserved on the receipt"
        );
    }

    #[test]
    fn readback_mismatch_never_commits() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();
        core.set_fake_readback_policy(FakeReadbackPolicy::Mismatch);

        let response = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(receipt)) = response.result else {
            panic!("expected a control receipt: {response:?}");
        };
        assert_eq!(receipt.stage, ReceiptStage::Failed);
        assert!(!receipt.state_committed);
        assert!(receipt.readback_revision.is_none());
        // The next healthy operation still commits at revision 1 (no revision was consumed).
        core.set_fake_readback_policy(FakeReadbackPolicy::Converged);
        let retry = core.handle_request(adat_intent(0, 30));
        let Some(RpcResult::Control(r2)) = retry.result else {
            panic!("expected a control receipt: {retry:?}");
        };
        assert_eq!(
            r2.readback_revision,
            Some(1),
            "failed op must not consume a revision"
        );
    }

    #[test]
    fn reconnect_advances_epoch_and_resets_the_revision_stream() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();

        let before = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(r_before)) = before.result else {
            panic!("expected a control receipt: {before:?}");
        };
        assert_eq!(r_before.readback_revision, Some(1));

        core.reconnect_fake_device();

        // Channel 0 (the qualified control) commits again at revision 1 under the new epoch.
        let after = core.handle_request(adat_intent(0, 5));
        let Some(RpcResult::Control(r_after)) = after.result else {
            panic!("expected a control receipt: {after:?}");
        };
        assert!(
            r_after.device_epoch > r_before.device_epoch,
            "reconnect must advance the device epoch"
        );
        assert_eq!(
            r_after.readback_revision,
            Some(1),
            "revision is scoped to the epoch and restarts on reconnect"
        );
    }

    #[test]
    fn stale_response_from_old_epoch_cannot_update_state() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();
        core.set_fake_readback_policy(FakeReadbackPolicy::StaleEpoch);

        let response = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(receipt)) = response.result else {
            panic!("expected a control receipt: {response:?}");
        };
        assert_eq!(receipt.stage, ReceiptStage::Failed);
        assert!(!receipt.state_committed);
        assert!(receipt.readback_revision.is_none());
        // The simulated device state must not carry the stale-epoch value.
        let snapshot = core.snapshot();
        assert!(
            !snapshot.control_readbacks.contains_key("set_adat_gain#0"),
            "a stale-epoch readback must not update committed control state"
        );
    }

    #[test]
    fn failure_preserves_prior_committed_value() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();

        let ok = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(r_ok)) = ok.result else {
            panic!("expected a control receipt: {ok:?}");
        };
        // Precondition for this test: the first write must have committed so
        // there is a prior value for the failure path to preserve.
        assert!(
            r_ok.state_committed,
            "seed commit must be state-committed before we assert preservation"
        );
        let prior = core
            .snapshot()
            .control_readbacks
            .get("set_adat_gain#0")
            .cloned()
            .unwrap();
        assert_eq!(prior.readback_revision, Some(1));

        core.set_fake_readback_policy(FakeReadbackPolicy::Missing);
        let failed = core.handle_request(adat_intent(0, 99));
        let Some(RpcResult::Control(r_failed)) = failed.result else {
            panic!("expected a control receipt: {failed:?}");
        };
        assert!(!r_failed.state_committed);

        let current = core
            .snapshot()
            .control_readbacks
            .get("set_adat_gain#0")
            .cloned()
            .unwrap();
        assert_eq!(
            current, prior,
            "a failed write must leave the last committed value untouched"
        );
    }

    #[test]
    fn encode_only_mode_retains_transmitted_false() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        // No enable_fake_transport(): production default.

        let response = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(receipt)) = response.result else {
            panic!("expected a control receipt: {response:?}");
        };
        assert_eq!(receipt.stage, ReceiptStage::Encoded);
        assert!(!receipt.transmitted);
        assert!(!receipt.state_committed);
        assert!(receipt.readback_revision.is_none());
        let snapshot = core.snapshot();
        assert_eq!(snapshot.transport_mode, "encode_only");
        assert!(!snapshot.control_readbacks.contains_key("set_adat_gain"));
    }

    // ────────────────────────────────────────────────────────────────────────
    // Channel qualification and epoch derivation (Reference 1 critical fixes)
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn fake_transport_qualifies_channel_zero_only() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();

        // Channel 0 commits.
        let r0 = core.handle_request(adat_intent(0, 12));
        let Some(RpcResult::Control(receipt0)) = r0.result else {
            panic!("channel 0 expected committed: {r0:?}");
        };
        assert_eq!(receipt0.stage, ReceiptStage::StateCommitted);
        assert!(receipt0.state_committed);

        // With per-instance readback keying, ALL channels commit — and each
        // lands in its own `set_adat_gain#<id>` slot.
        for ch in 1..8u8 {
            let rc = core.handle_request(adat_intent(ch, -5));
            let Some(RpcResult::Control(r)) = rc.result else {
                panic!("expected receipt for channel {ch}: {rc:?}");
            };
            assert_eq!(
                r.stage,
                ReceiptStage::StateCommitted,
                "channel {ch} must commit (per-instance keying)"
            );
            assert!(r.state_committed);
            let snapshot = core.snapshot();
            assert!(
                snapshot
                    .control_readbacks
                    .contains_key(&format!("set_adat_gain#{ch}")),
                "channel {ch} must have its own keyed readback"
            );
        }
        // And channel 0's entry is untouched by the sibling writes.
        let rb0 = core
            .snapshot()
            .control_readbacks
            .get("set_adat_gain#0")
            .cloned()
            .unwrap();
        assert_eq!(rb0.fields.get("gain").and_then(|v| v.as_i64()), Some(12));
    }

    // ── Qualification policy self-consistency ───────────────────────────────
    // The dual-source policy (FAKE_WRITE_QUALIFIED_COMMANDS + matches! gate)
    // has drifted twice (brightness, routing). This test pins the invariant:
    // an intent passes the gate IFF its command name is allowlisted (or it is
    // SetAfxConf/SetRouting which carry their own governance), and every
    // allowlist entry is reachable by at least one intent.

    #[test]
    fn qualification_gate_and_allowlist_agree_exactly() {
        use ac_ipc::ControlIntent as CI;
        // One representative intent per family. Order matters for the
        // allowlist-reachability check below.
        let samples: Vec<CI> = vec![
            CI::RecallPreset { preset: 0 },
            CI::SavePreset { preset: 0 },
            CI::SetPreGain {
                channel: 0,
                gain_raw: 0,
            },
            CI::SetPrePhantom {
                channel: 0,
                enabled: false,
            }, // must stay LOCKED
            CI::SetPrePhase {
                channel: 0,
                inverted: false,
            },
            CI::SetPreType {
                channel: 0,
                pre_type: 0,
            },
            CI::SetAdatGain {
                channel: 0,
                gain_raw: 0,
            },
            CI::SetSpdifGain {
                channel: 0,
                gain_raw: 0,
            },
            CI::SetMixer {
                mixer: 0,
                channel: 0,
                level: 0,
                pan: 0,
                muted: false,
                soloed: false,
            },
            CI::SetVolume {
                output: 0,
                volume: 0,
            },
            CI::SetOutputMute {
                output: 0,
                muted: false,
            },
            CI::SetOutputDim {
                output: 0,
                dimmed: false,
            },
            CI::SetSampleRate { index: 0 },
            CI::SetSyncSource { index: 0 },
            CI::SetBrightness { value: 0 },
            CI::SetMicEmulation {
                preamp: 0,
                target: 0,
                model: 0,
                channel_swap: false,
                pattern: 0,
            },
            CI::SetSpdifSrc { src: 0 },
            CI::SetMonitorOut { out: 0 },
            CI::SetPanningLaw { panning: 0 },
            CI::SetReverbConfig {
                mixer_id: 0,
                room_size: 8,
                color: 0,
                predelay: 0,
                density: 8,
                early_ref_gain: 0,
                late_ref_delay: 0,
                richness: 0,
                reverb_time: 0,
                reverb_level: 0,
                on: false,
            },
            CI::SetReverbReturn {
                mixer_id: 0,
                level: 0,
                muted: false,
            },
            CI::SetReverbSend {
                mixer_id: 0,
                channel: 0,
                level: 0,
                pan: 0,
                muted: false,
                soloed: false,
            },
            CI::SetRouting {
                bank_idx: 0,
                assignments: vec![(0, 0); 32],
            },
            CI::SetAfxConf {
                plugin: "neve_1073".into(),
                inst_id: 0,
                values: Default::default(),
            },
        ];

        let mut failures = Vec::new();

        // Invariant A: gate(intent) == allowlist.contains(command_name) for all
        // EXCEPT the two family-governed intents (AFX, Routing).
        for intent in &samples {
            if matches!(intent, CI::SetAfxConf { .. } | CI::SetRouting { .. }) {
                continue; // family-governed; validated separately
            }
            let name = command_name(intent);
            let gated = is_fake_write_qualified(intent);
            let listed = FAKE_WRITE_QUALIFIED_COMMANDS.contains(&name);
            if gated != listed {
                failures.push(format!("{name}: gate={gated} but allowlisted={listed}"));
            }
        }

        // Invariant B: phantom power can NEVER qualify through any path.
        if is_fake_write_qualified(&CI::SetPrePhantom {
            channel: 0,
            enabled: true,
        }) {
            failures.push("phantom power qualified — HARDWARE SAFETY VIOLATION".into());
        }
        if FAKE_WRITE_QUALIFIED_COMMANDS.contains(&"set_pre_phantom") {
            failures.push("set_pre_phantom present in fake allowlist".into());
        }

        // Invariant C: every allowlist entry reachable by ≥1 sample intent.
        for name in FAKE_WRITE_QUALIFIED_COMMANDS {
            let reachable = samples
                .iter()
                .any(|i| command_name(i) == *name && is_fake_write_qualified(i));
            if !reachable {
                failures.push(format!(
                    "allowlist entry '{name}' unreachable by any intent"
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "qualification policy drift:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn receipt_stages_are_honest_for_every_readback_policy() {
        use ac_ipc::ReceiptStage as RS;
        // Table: (policy, expected committed, expected transmitted, stage class)
        let cases: Vec<(FakeReadbackPolicy, bool, RS)> = vec![
            (FakeReadbackPolicy::Converged, true, RS::StateCommitted),
            (FakeReadbackPolicy::Missing, false, RS::Failed),
            (FakeReadbackPolicy::Mismatch, false, RS::Failed),
            (FakeReadbackPolicy::StaleEpoch, false, RS::Failed),
        ];
        for (policy, want_committed, want_stage) in cases {
            let core = DaemonCore::new(default_report_format_path()).unwrap();
            core.enable_fake_transport();
            core.set_fake_readback_policy(policy);
            let resp = core.handle_request(RpcRequest {
                id: 1,
                method: RpcMethod::Control(ControlIntent::SetVolume {
                    output: 0,
                    volume: 60,
                }),
            });
            let Some(RpcResult::Control(rc)) = resp.result else {
                panic!("{policy:?}: expected control receipt, got {resp:?}");
            };
            rc.assert_consistent()
                .unwrap_or_else(|e| panic!("{policy:?}: inconsistent receipt: {e}"));
            assert_eq!(
                rc.state_committed, want_committed,
                "{policy:?}: committed mismatch"
            );
            assert_eq!(rc.stage, want_stage, "{policy:?}: stage mismatch");
            if want_committed {
                assert!(
                    !rc.reason.contains("without commit"),
                    "{policy:?}: committed receipt must not carry non-commit reason"
                );
            } else {
                assert!(
                    rc.readback_revision.is_none() || !rc.state_committed,
                    "{policy:?}: failed writes must not carry revisions while uncommitted"
                );
                assert!(
                    !rc.reason.contains("readback converged"),
                    "{policy:?}: failed write must not claim convergence: {}",
                    rc.reason
                );
            }
        }
    }

    #[test]
    fn encode_only_intent_reports_encoded_stage_and_no_transmission() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        // NO fake transport enabled.
        let resp = core.handle_request(RpcRequest {
            id: 1,
            method: RpcMethod::Control(ControlIntent::SetVolume {
                output: 0,
                volume: 60,
            }),
        });
        let Some(RpcResult::Control(rc)) = resp.result else {
            panic!("expected control receipt, got {resp:?}");
        };
        assert_eq!(rc.stage, ReceiptStage::Encoded);
        assert!(!rc.transmitted && !rc.state_committed);
        assert!(rc.readback_revision.is_none());
    }

    #[test]
    fn snapshot_device_epoch_reflects_active_scheduler() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();

        // Before any write, epoch must already be >= 1 (not serde-default 0).
        let snap = core.snapshot();
        assert!(
            snap.device_epoch >= 1,
            "snapshot device_epoch must reflect the active scheduler, got {}",
            snap.device_epoch
        );

        // After a commit, epoch is consistent with the receipt.
        let response = core.handle_request(adat_intent(0, 8));
        let Some(RpcResult::Control(receipt)) = response.result else {
            panic!("expected committed: {response:?}");
        };
        assert_eq!(receipt.device_epoch, core.snapshot().device_epoch);
    }

    #[test]
    fn reconnect_advances_snapshot_epoch_and_clears_readbacks() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        core.enable_fake_transport();

        let pre = core.snapshot().device_epoch;
        core.handle_request(adat_intent(0, 5));
        assert!(!core.snapshot().control_readbacks.is_empty());

        core.reconnect_fake_device();

        let post_snap = core.snapshot();
        assert!(
            post_snap.device_epoch > pre,
            "reconnect must advance the top-level epoch: {} -> {}",
            pre,
            post_snap.device_epoch
        );
        assert!(
            post_snap.control_readbacks.is_empty(),
            "old-epoch readbacks must be cleared"
        );
    }

    #[test]
    fn transport_mode_derived_from_typed_enum_at_snapshot_time() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        // Encode-only is the default.
        assert_eq!(core.snapshot().transport_mode, "encode_only");

        core.enable_fake_transport();
        assert_eq!(core.snapshot().transport_mode, "fake_transport");
    }
}
