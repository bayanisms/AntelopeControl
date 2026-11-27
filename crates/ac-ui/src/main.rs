#![recursion_limit = "256"]

use parking_lot::Mutex;
use serde::Serialize;
use std::collections::BTreeMap;

mod afx2daw_service;
mod cabinet_setup;
mod channel_map;
#[cfg(test)]
#[allow(dead_code)]
mod commands;
mod daemon;
mod daemon_lifecycle;
mod link_reverb_map;
mod linux_setup;
mod local_scenes;
mod metering;
mod routing_labels;
#[cfg(test)]
mod session_activity_payload_tests;
mod session_close;
mod session_close_events;
mod session_file;
mod session_library;
mod session_picker;
mod session_receipts;
mod state;
mod stock_control;
#[cfg(test)]
mod tauri_invoke_tests;

use ac_ipc::{ControlIntent, DaemonSnapshot};
use daemon::DaemonClient;
use state::DeviceState;

#[derive(Clone, Serialize)]
pub struct LogEntry {
    pub name: String,
    pub summary: String,
    pub hex: String,
    pub ok: bool,
}

#[derive(Clone, Serialize)]
pub struct ControlReceipt {
    pub name: String,
    pub hex: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supporting_encoded_hex: Vec<String>,
    pub transmitted: bool,
    pub state_committed: bool,
    pub reason: String,
    pub operation_id: u64,
    #[serde(with = "ac_ipc::epoch")]
    pub device_epoch: u64,
    pub stage: ac_ipc::ReceiptStage,
    pub readback_revision: Option<u64>,
    pub expected_response: Option<String>,
    pub failure_stage: Option<String>,
}

fn unsupported(control: &str, reason: &str) -> Result<ControlReceipt, String> {
    Err(format!("{control} is fail-closed: {reason}"))
}

struct AppState {
    daemon: DaemonClient,
    dev_state: Mutex<DeviceState>,
    /// Lifecycle supervisor -- `None` until `.setup()` completes startup.
    lifecycle: Option<std::sync::Arc<daemon_lifecycle::LifecycleRuntime>>,
}

fn domain_is_authoritative(snapshot: &DaemonSnapshot, domain: &str) -> bool {
    domain_is_hydrated(
        snapshot.connected,
        snapshot.hydrated,
        &snapshot.hydrated_domains,
        domain,
    )
}

fn domain_is_hydrated(connected: bool, hydrated: bool, domains: &[String], domain: &str) -> bool {
    if !connected || !hydrated {
        return false;
    }
    domains.iter().any(|candidate| {
        candidate == domain || (domain == "main_status" && candidate == "main_status_0x73")
    })
}

/// AFX readings only mean something on a live session whose rack was read in
/// this same epoch.
fn afx_meters_trusted(
    connected: bool,
    device_epoch: u64,
    hydration_epoch: u64,
    from_fixture: bool,
    transport_mode: &str,
) -> bool {
    connected
        && device_epoch != 0
        && hydration_epoch == device_epoch
        && !from_fixture
        && matches!(transport_mode, "read_only" | "device_control")
}

/// The readings behind the UI meters, held to the same gates as `get_state`
/// so a display-rate poll can never show more than a full state read would.
fn meter_payload(snapshot: &ac_ipc::MeterSnapshot) -> serde_json::Value {
    let empty_decoded = serde_json::json!({});
    let decoded = snapshot.decoded_0x73.as_ref().unwrap_or(&empty_decoded);
    let main_status = domain_is_hydrated(
        snapshot.connected,
        snapshot.hydrated,
        &snapshot.hydrated_domains,
        "main_status",
    );
    let preamp_meters = decoded
        .get("peaks_preamp")
        .and_then(serde_json::Value::as_array)
        .filter(|_| main_status)
        .map(|peaks| {
            peaks
                .iter()
                .map(|peak| state::stock_peak_position(peak.as_u64().unwrap_or(60)))
                .collect::<Vec<_>>()
        });
    let afx_meters = afx_meters_trusted(
        snapshot.connected,
        snapshot.device_epoch,
        snapshot.read_hydration_epoch,
        snapshot.fixture_origin,
        &snapshot.transport_mode,
    )
    .then(|| snapshot.afx_meters.as_deref().cloned())
    .flatten();
    serde_json::json!({
        "device_epoch": snapshot.device_epoch.to_string(),
        "transport_mode": snapshot.transport_mode,
        "main_status": main_status,
        "metering": metering::payload(decoded, main_status),
        "preamp_meters": preamp_meters,
        "afx_meters": afx_meters,
    })
}

fn decoded_has(decoded: &serde_json::Value, field: &str) -> bool {
    decoded.get(field).is_some()
}

fn daemon_control(
    state: &AppState,
    guard: &Mutex<session_close::Guard>,
    intent: ControlIntent,
) -> Result<ControlReceipt, String> {
    let pinned = guard.lock().begin_legacy_write()?;
    let receipt = match pinned {
        None => state.daemon.control(intent)?,
        Some(device_epoch) => {
            let result = device_epoch
                .parse::<u64>()
                .map_err(|_| "invalid device epoch".to_string())
                .and_then(|epoch| state.daemon.control_at_epoch(epoch, intent));
            let mut guard = guard.lock();
            let confirmed = match &result {
                Ok(receipt) => guard.record_receipt(receipt).is_ok(),
                Err(error) => session_close::definitely_unwritten(error),
            };
            guard.finish_write(&device_epoch, confirmed);
            result?
        }
    };
    Ok(ControlReceipt {
        name: receipt.name,
        hex: receipt.encoded_hex,
        supporting_encoded_hex: receipt.supporting_encoded_hex,
        transmitted: receipt.transmitted,
        state_committed: receipt.state_committed,
        reason: receipt.reason,
        operation_id: receipt.operation_id,
        device_epoch: receipt.device_epoch,
        stage: receipt.stage,
        readback_revision: receipt.readback_revision,
        expected_response: receipt.expected_response,
        failure_stage: receipt.failure_stage,
    })
}

#[tauri::command(async)]
fn apply_control(
    device_epoch: String,
    intent: ControlIntent,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ac_ipc::ControlReceipt, String> {
    let epoch = device_epoch
        .parse::<u64>()
        .map_err(|_| "invalid device epoch")?;
    if epoch == 0 || epoch.to_string() != device_epoch {
        return Err("invalid device epoch".into());
    }
    if matches!(intent, ControlIntent::SetMeterSource { .. }) {
        guard.lock().begin_view_write(&device_epoch)?;
        let result = state.daemon.control_at_epoch(epoch, intent);
        guard.lock().finish_view_write();
        return result;
    }
    guard.lock().begin_write(&device_epoch)?;
    let result = state.daemon.control_at_epoch(epoch, intent);
    let mut guard = guard.lock();
    let confirmed = match &result {
        Ok(receipt) => guard.record_receipt(receipt).is_ok(),
        Err(error) => session_close::definitely_unwritten(error),
    };
    guard.finish_write(&device_epoch, confirmed);
    result
}

#[tauri::command(async)]
fn read_afx_rack(
    device_epoch: String,
    state: tauri::State<'_, AppState>,
) -> Result<std::collections::BTreeMap<String, serde_json::Value>, String> {
    let epoch = device_epoch
        .parse::<u64>()
        .map_err(|_| "invalid device epoch")?;
    if epoch == 0 || epoch.to_string() != device_epoch {
        return Err("invalid device epoch".into());
    }
    state.daemon.read_afx_rack(epoch)
}

#[tauri::command(async)]
fn afx2daw_status(
    state: tauri::State<'_, AppState>,
) -> Result<ac_ipc::afx2daw::ChannelStatus, String> {
    state.daemon.afx2daw_status()
}
#[tauri::command(async)]
fn afx2daw_service_action(
    app: tauri::AppHandle,
    device_epoch: String,
    action: afx2daw_service::Action,
    state: tauri::State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    use tauri::Manager;
    let epoch = device_epoch
        .parse::<u64>()
        .map_err(|_| "invalid device epoch")?;
    if epoch == 0 || epoch.to_string() != device_epoch {
        return Err("invalid device epoch".into());
    }
    let base = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    let operation = afx2daw_service::operation(&state.daemon.snapshot()?, epoch, &base, action)?;
    state.daemon.afx2daw_host(operation)
}
#[tauri::command]
fn afx2daw_saved_sessions(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<serde_json::Value>, String> {
    use tauri::Manager;
    let base = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for (id, directory) in afx2daw_service::candidates(&base)? {
        match state
            .daemon
            .afx2daw_host(ac_ipc::afx2daw::HostOperation::InspectRecovery { directory })
        {
            Ok(mut summary) => {
                if summary["closed"] == false {
                    summary["id"] = id.into();
                    rows.push(summary);
                }
            }
            Err(error) => {
                rows.push(serde_json::json!({"id":id,"inspection_error":error,"recoverable":false}))
            }
        }
    }
    Ok(rows)
}
#[tauri::command(async)]
fn afx2daw_channels(
    device_epoch: String,
    operation: ac_ipc::afx2daw::ChannelOperation,
    state: tauri::State<'_, AppState>,
) -> Result<ac_ipc::afx2daw::ChannelReply, String> {
    let epoch = device_epoch
        .parse::<u64>()
        .map_err(|_| "invalid device epoch")?;
    if epoch == 0 || epoch.to_string() != device_epoch {
        return Err("invalid device epoch".into());
    }
    state.daemon.afx2daw_channels(epoch, operation)
}

#[tauri::command(async)]
fn read_afx_parameters(
    device_epoch: String,
    type_id: u8,
    inst_id: u8,
    state: tauri::State<'_, AppState>,
) -> Result<std::collections::BTreeMap<String, serde_json::Value>, String> {
    let epoch = device_epoch
        .parse::<u64>()
        .map_err(|_| "invalid device epoch")?;
    if epoch == 0 || epoch.to_string() != device_epoch {
        return Err("invalid device epoch".into());
    }
    state.daemon.read_afx_parameters(epoch, type_id, inst_id)
}

#[tauri::command(async)]
fn set_named(
    _request: String,
    _values: serde_json::Value,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported(
        "generic named control",
        "SetNamed is offline-only and cannot enter the native transport path",
    )
}

fn json_object_to_schema(
    value: &serde_json::Value,
) -> Result<BTreeMap<String, ac_schema::Value>, String> {
    let serde_json::Value::Object(object) = value else {
        return Err("decoded daemon status must be a JSON object".into());
    };
    object
        .iter()
        .map(|(name, value)| Ok((name.clone(), json_to_schema(value)?)))
        .collect()
}

fn json_to_schema(value: &serde_json::Value) -> Result<ac_schema::Value, String> {
    match value {
        serde_json::Value::Bool(value) => Ok(ac_schema::Value::UInt(*value as u64)),
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_u64() {
                Ok(ac_schema::Value::UInt(value))
            } else if let Some(value) = value.as_i64() {
                Ok(ac_schema::Value::Int(value))
            } else {
                Err(format!("unsupported JSON number {value}"))
            }
        }
        serde_json::Value::Array(values) => values
            .iter()
            .map(json_to_schema)
            .collect::<Result<Vec<_>, _>>()
            .map(ac_schema::Value::Array),
        serde_json::Value::Object(values) => values
            .iter()
            .map(|(name, value)| Ok((name.clone(), json_to_schema(value)?)))
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map(ac_schema::Value::Object),
        serde_json::Value::Null | serde_json::Value::String(_) => {
            Err("decoded schema values cannot be null or strings".into())
        }
    }
}

#[tauri::command(async)]
fn get_state(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let snapshot = state.daemon.snapshot();
    let snapshot_error = snapshot.as_ref().err().cloned();
    let mut dev_state = state.dev_state.lock();
    let lifecycle = state.lifecycle.as_ref().map(|rt| rt.status());
    let mut payload = build_get_state_response(snapshot.ok(), &mut dev_state, lifecycle.as_ref())?;
    payload["device_snapshot_error"] = serde_json::json!(snapshot_error);
    Ok(payload)
}

#[tauri::command(async)]
fn get_meters(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    Ok(meter_payload(&state.daemon.meters()?))
}

#[tauri::command(async)]
fn refresh_reads(
    device_epoch: String,
    state: tauri::State<'_, AppState>,
) -> Result<ac_ipc::ReadRefreshStatus, String> {
    let epoch = device_epoch
        .parse::<u64>()
        .map_err(|_| "invalid device epoch")?;
    if epoch == 0 || epoch.to_string() != device_epoch {
        return Err("read refresh requires a canonical active device epoch".into());
    }
    state.daemon.refresh_reads(epoch)
}

#[tauri::command(async)]
fn get_session_snapshot(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    // Cached RPC state only: never requests a GET or installs imported values.
    session_snapshot_payload(&app, &state.daemon.snapshot()?)
}

#[tauri::command(async)]
fn get_session_activity_snapshot(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<serde_json::Value, String> {
    // The daemon pairs its actual work ledger with the cached device values;
    // the native lock additionally includes UI writes already acknowledged.
    let mut guard = guard.lock();
    let observation = state.daemon.session_observation()?;
    session_activity_payload(observation, &mut guard, |snapshot| {
        session_snapshot_payload(&app, snapshot)
    })
}

#[tauri::command]
async fn prepare_session_close_snapshot(
    app: tauri::AppHandle,
    request_id: String,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<AppState>();
        let guard = app.state::<Mutex<session_close::Guard>>();
        guard.lock().can_prepare(&request_id)?;
        let runtime = state.lifecycle.as_ref().ok_or("Service lifecycle unavailable")?;
        let capture = runtime.prepare_session_checkpoint(&request_id)?;
        let capture_id = capture.capture_id.clone();
        let result = (|| {
            let mut guard = guard.lock();
            guard.can_prepare(&request_id)?;
            let scope = capture.observation.as_ref().map(ac_ipc::close_quiescence::Scope::from_observation);
            let mut payload = match capture.observation {
                Some(observation) => session_activity_payload(observation, &mut guard, |snapshot| session_snapshot_payload(&app, snapshot))?,
                None => serde_json::json!({"snapshot":null,"daemon_activity":null,"write_revision":guard.write_revision(),"unconfirmed_control":guard.unconfirmed_control()}),
            };
            guard.prepared_close(&request_id, scope.as_ref())?;
            guard.bind_close_capture(&request_id, capture.capture_id.as_deref())?;
            payload["close_ownership"] = serde_json::to_value(capture.ownership).map_err(|e|e.to_string())?;
            payload["close_capture_id"] = serde_json::json!(capture.capture_id);
            Ok(payload)
        })();
        if result.is_err() {
            let _ = match capture_id {
                Some(id) => runtime.release_session_checkpoint_capture(&request_id, &id),
                None => runtime.release_session_checkpoint(&request_id),
            };
        }
        result
    }).await.map_err(|e|format!("Close preparation worker failed: {e}"))?
}

#[tauri::command]
async fn release_session_close_snapshot(
    app: tauri::AppHandle,
    request_id: String,
    close_capture: Option<String>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<AppState>();
        let guard = app.state::<Mutex<session_close::Guard>>();
        if !guard.lock().is_active(&request_id) {
            return Err("This close request is no longer active".into());
        }
        let runtime = state
            .lifecycle
            .as_ref()
            .ok_or("Service lifecycle unavailable")?;
        match close_capture {
            Some(id) => runtime.release_session_checkpoint_capture(&request_id, &id),
            None => runtime.release_session_checkpoint(&request_id),
        }
    })
    .await
    .map_err(|e| format!("Close release worker failed: {e}"))?
}

fn session_activity_payload(
    observation: ac_ipc::session_activity::Observation,
    guard: &mut session_close::Guard,
    project: impl FnOnce(&DaemonSnapshot) -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    observation.validate()?;
    guard.record_daemon_scope(&ac_ipc::close_quiescence::Scope::from_observation(
        &observation,
    ))?;
    let mut snapshot = observation.snapshot;
    guard.observation(&mut snapshot)?;
    let snapshot = project(&snapshot)?;
    let unconfirmed =
        guard.unconfirmed_control() || observation.activity.uncertain_since_revision.is_some();
    Ok(
        serde_json::json!({"snapshot":snapshot,"write_revision":guard.write_revision(),"unconfirmed_control":unconfirmed,"daemon_activity":observation.activity}),
    )
}

fn routing_labels_directory(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    app.path()
        .app_data_dir()
        .map(|path| path.join("routing-labels"))
        .map_err(|e| e.to_string())
}

fn session_snapshot_payload(
    app: &tauri::AppHandle,
    snapshot: &DaemonSnapshot,
) -> Result<serde_json::Value, String> {
    snapshot_with_routing_labels(snapshot, |serial| {
        routing_labels_directory(app).and_then(|root| routing_labels::load(&root, serial))
    })
}

fn snapshot_with_routing_labels(
    snapshot: &DaemonSnapshot,
    load: impl FnOnce(&str) -> Result<routing_labels::Library, String>,
) -> Result<serde_json::Value, String> {
    let mut result = serde_json::to_value(snapshot).map_err(|e| e.to_string())?;
    if snapshot.connected && snapshot.device_epoch != 0 {
        if let Some(device) = &snapshot.device {
            match load(&device.serial) {
                Ok(labels) if labels.device_serial == device.serial => {
                    result["routing_labels"] =
                        serde_json::json!({"channels":labels.channels,"groups":labels.groups})
                }
                Ok(_) => {
                    result["local_read_errors"] = serde_json::json!({"routing_labels":"Channel names belong to another interface"})
                }
                Err(error) => {
                    result["local_read_errors"] = serde_json::json!({"routing_labels":error})
                }
            }
        }
    }
    Ok(result)
}

#[tauri::command]
fn get_routing_labels(
    app: tauri::AppHandle,
    serial: String,
) -> Result<routing_labels::Library, String> {
    routing_labels::load(&routing_labels_directory(&app)?, &serial)
}

#[tauri::command]
fn edit_routing_labels(
    app: tauri::AppHandle,
    serial: String,
    changes: Vec<routing_labels::Change>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<routing_labels::Library, String> {
    // Serialize file edits with close authorization, without a device command.
    let mut guard = guard.lock();
    guard.local_change(&serial)?;
    routing_labels::edit(&routing_labels_directory(&app)?, &serial, &changes)
}

#[tauri::command]
async fn retry_daemon_connection(
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<(), String> {
    let runtime = state
        .lifecycle
        .clone()
        .ok_or("Connection supervisor is unavailable")?;
    let reservation = guard.lock().reserve_retry_connection()?;
    tauri::async_runtime::spawn_blocking(move || {
        let _reservation = reservation;
        runtime.retry_connection()
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn inspect_stock_control(
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<stock_control::Report, String> {
    if guard.lock().is_closing() {
        return Err("Cancel closing before reviewing the connection".into());
    }
    tauri::async_runtime::spawn_blocking(stock_control::inspect)
        .await
        .map_err(|error| error.to_string())
}

fn local_scene_directory(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    app.path()
        .app_data_dir()
        .map(|p| p.join("local-scenes"))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_local_scenes(app: tauri::AppHandle, serial: String) -> Result<local_scenes::Scenes, String> {
    local_scenes::load(&local_scene_directory(&app)?, &serial)
}

#[tauri::command]
fn edit_local_scenes(
    app: tauri::AppHandle,
    serial: String,
    changes: Vec<local_scenes::Change>,
) -> Result<local_scenes::Scenes, String> {
    local_scenes::edit(&local_scene_directory(&app)?, &serial, &changes)
}

#[tauri::command]
fn migrate_local_scenes(
    app: tauri::AppHandle,
    serial: String,
    legacy: serde_json::Value,
) -> Result<local_scenes::Scenes, String> {
    local_scenes::migrate(&local_scene_directory(&app)?, &serial, legacy)
}

fn session_library_directory(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    app.path()
        .app_data_dir()
        .map(|p| p.join("session-library"))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_session_library(
    app: tauri::AppHandle,
    serial: String,
) -> Result<session_library::Library, String> {
    session_library::load(&session_library_directory(&app)?, &serial)
}

#[tauri::command]
async fn save_last_session(
    app: tauri::AppHandle,
    serial: String,
    expected: Option<serde_json::Value>,
    value: serde_json::Value,
    close_request: Option<String>,
    activity: Option<session_close::Activity>,
    close_capture: Option<String>,
) -> Result<session_library::Library, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<AppState>();
        let guard = app.state::<Mutex<session_close::Guard>>();
        match (&close_request, &activity, &close_capture) {
            (None, None, None) => session_library::save_last(
                &session_library_directory(&app)?,
                &serial,
                expected,
                value,
            ),
            (Some(request), Some(activity), Some(capture_id)) => {
                let runtime = state
                    .lifecycle
                    .as_ref()
                    .ok_or("Service lifecycle unavailable")?;
                let result = (|| {
                    if activity.serial != serial {
                        return Err("Recovery device changed".into());
                    }
                    let scope = {
                        let guard = guard.lock();
                        guard.can_checkpoint_capture(request, activity, capture_id)?;
                        guard
                            .expected_close_scope(request, true)?
                            .ok_or("Prepared recovery scope unavailable")?
                    };
                    let saved = runtime.with_session_checkpoint_capture(
                        request,
                        &scope,
                        capture_id,
                        || {
                            guard
                                .lock()
                                .can_checkpoint_capture(request, activity, capture_id)?;
                            session_library::save_last(
                                &session_library_directory(&app)?,
                                &serial,
                                expected,
                                value,
                            )
                        },
                    )?;
                    guard
                        .lock()
                        .checkpointed_capture(request, activity, capture_id)?;
                    Ok(saved)
                })();
                if result.is_err() {
                    let _ = runtime.release_session_checkpoint_capture(request, capture_id);
                }
                result
            }
            _ => Err("Incomplete close recovery request".into()),
        }
    })
    .await
    .map_err(|e| format!("Recovery save worker failed: {e}"))?
}

#[tauri::command]
fn remember_session_file(
    app: tauri::AppHandle,
    serial: String,
    path: String,
) -> Result<session_library::Library, String> {
    session_library::remember(
        &session_library_directory(&app)?,
        &serial,
        std::path::Path::new(&path),
    )
}

#[tauri::command]
fn read_recent_session(
    app: tauri::AppHandle,
    serial: String,
    path: String,
) -> Result<session_library::RecentDocument, String> {
    session_library::read_recent(
        &session_library_directory(&app)?,
        &serial,
        std::path::Path::new(&path),
    )
}

#[tauri::command(async)]
fn set_session_activity(
    activity: session_close::Activity,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<session_close::Activity, String> {
    let mut guard = guard.lock();
    let fresh = state.daemon.session_observation()?;
    guard.publish_with_daemon_scope(
        activity,
        &ac_ipc::close_quiescence::Scope::from_observation(&fresh),
    )?;
    guard
        .activity()
        .ok_or("Session activity unavailable".into())
}

#[tauri::command]
async fn cancel_session_close(app: tauri::AppHandle, request_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<AppState>();
        let guard = app.state::<Mutex<session_close::Guard>>();
        guard.lock().can_cancel(&request_id)?;
        state
            .lifecycle
            .as_ref()
            .ok_or("Service lifecycle unavailable")?
            .cancel_session_close(&request_id)?;
        let result = {
            let mut guard = guard.lock();
            let result = guard.cancel(&request_id);
            if result.is_ok() {
                app.state::<session_close_events::Events>().retire();
            }
            result
        };
        result
    })
    .await
    .map_err(|e| format!("Close cancellation worker failed: {e}"))?
}

#[tauri::command(async)]
fn get_session_close_request(
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Option<session_close::Request> {
    guard.lock().pending_request()
}

#[tauri::command(async)]
fn session_close_request_active(
    request_id: String,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> bool {
    guard.lock().is_active(&request_id)
}

#[tauri::command]
async fn complete_session_close(
    app: tauri::AppHandle,
    request_id: String,
    discard: bool,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<AppState>();
        let guard = app.state::<Mutex<session_close::Guard>>();
        let expected = guard.lock().expected_close_scope(&request_id, discard)?;
        state
            .lifecycle
            .as_ref()
            .ok_or("Service lifecycle unavailable")?
            .complete_session_close(&request_id, expected.as_ref(), discard)?;
        {
            let mut guard = guard.lock();
            guard.complete(&request_id, discard)?;
            app.state::<session_close_events::Events>().retire();
        }
        // Runs inside the actual worker, so a cancelled invoke cannot skip the
        // authorized exit after the owned service has already been stopped.
        app.exit(0);
        Ok(())
    })
    .await
    .map_err(|e| format!("Close completion worker failed: {e}"))?
}

async fn choose_session_path(
    app: tauri::AppHandle,
    save: Option<(String, String)>,
) -> Result<Option<std::path::PathBuf>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let selected = match save {
            Some((name, suffix)) => session_picker::choose_save(&name, &suffix),
            None => session_picker::choose_open(),
        };
        let _ = tx.send(selected);
    })
    .map_err(|e| e.to_string())?;
    rx.await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn open_session_document(
    app: tauri::AppHandle,
) -> Result<Option<session_library::RecentDocument>, String> {
    let Some(path) = choose_session_path(app, None).await? else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || {
        let document = session_file::read_session(&path)?;
        Ok(Some(session_library::RecentDocument {
            name: path
                .file_name()
                .ok_or("Invalid session filename")?
                .to_string_lossy()
                .into_owned(),
            path: path.to_string_lossy().into_owned(),
            document,
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn save_session_document(
    app: tauri::AppHandle,
    document: String,
    name: String,
) -> Result<Option<String>, String> {
    let suffix = session_file::session_suffix(&document)?.to_string();
    let Some(path) = choose_session_path(app, Some((name, suffix))).await? else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || {
        session_file::save_to(&path, &document)?;
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn export_session_document(
    app: tauri::AppHandle,
    document: String,
    name: String,
) -> Result<String, String> {
    use tauri::Manager;
    let downloads = app.path().download_dir().map_err(|e| e.to_string())?;
    session_file::export(&downloads, &document, &name)
        .map(|path| path.to_string_lossy().into_owned())
}

/// Unified entry point for building the `get_state` JSON payload.
///
/// Handles both connected and disconnected cases through the same
/// `build_state_payload` builder so the top-level contract is always preserved.
/// When a lifecycle status is provided, it is injected as `daemon_lifecycle`;
/// when absent, the field is omitted entirely (backward-compatible with CDP mocks).
fn build_get_state_response(
    snapshot: Option<ac_ipc::DaemonSnapshot>,
    dev_state: &mut state::DeviceState,
    lifecycle: Option<&daemon_lifecycle::LifecycleStatus>,
) -> Result<serde_json::Value, String> {
    let snapshot_available = snapshot.is_some();
    let can_retry_device = snapshot.as_ref().is_some_and(|s| {
        !s.connected
            && s.device_epoch == 0
            && s.last_error.as_ref().is_some_and(|error| !error.is_empty())
            && lifecycle.is_some_and(|status| {
                status.phase == daemon_lifecycle::LifecyclePhase::Running
                    && status.ownership == Some(daemon_lifecycle::Ownership::Owned)
            })
    });
    // Disconnected path: use a FRESH local DeviceState so no stale values from
    // a prior connected session leak into the fallback payload.
    let payload = match snapshot {
        Some(snap) => build_state_payload(snap, dev_state)?,
        None => {
            let mut disconnected = state::DeviceState::default();
            build_state_payload(ac_ipc::DaemonSnapshot::default(), &mut disconnected)?
        }
    };
    let mut payload = payload;
    payload["device_snapshot_available"] = serde_json::json!(snapshot_available);
    payload["device_snapshot_error"] = serde_json::Value::Null;
    payload["device_retry_available"] = serde_json::json!(can_retry_device);

    if let Some(lc) = lifecycle {
        let obj = payload.as_object_mut().expect("payload must be an object");
        obj.insert(
            "daemon_lifecycle".to_string(),
            serde_json::json!({
                "phase": lc.phase,
                "ownership": lc.ownership,
                "error": lc.error,
            }),
        );
    }

    Ok(payload)
}

/// Build the full `get_state` JSON payload from a daemon snapshot and the mutable
/// device presentation state. Separated from the Tauri command so it can be
/// unit-tested without a Tauri runtime.
///
/// In fake-transport mode there is no live cyclic HID report, so a missing
/// `decoded_0x73` is tolerated (treated as an empty object): every live-domain
/// authority flag falls back to false, but `control_readbacks`, `device_epoch`,
/// and `transport_mode` are always present for the runtime store/orchestrator.
fn build_state_payload(
    snapshot: DaemonSnapshot,
    dev_state: &mut DeviceState,
) -> Result<serde_json::Value, String> {
    let empty_decoded = serde_json::json!({});
    let decoded_json = snapshot.decoded_0x73.as_ref().unwrap_or(&empty_decoded);
    let decoded = json_object_to_schema(decoded_json)?;
    dev_state.apply_decoded_status(&decoded);
    let s = dev_state;
    let main_authoritative = domain_is_authoritative(&snapshot, "main_status");
    let preamps_authoritative = main_authoritative
        && (decoded_has(decoded_json, "preamps")
            || decoded_has(decoded_json, "preamp_gains")
            || decoded_has(decoded_json, "peaks_preamp"));
    let digital_authoritative = main_authoritative
        && (decoded_has(decoded_json, "adat_gains")
            || decoded_has(decoded_json, "spdif_gains")
            || decoded_has(decoded_json, "peaks_adat")
            || decoded_has(decoded_json, "peaks_spdif"));
    let outputs_authoritative = main_authoritative && decoded_has(decoded_json, "volumes");
    let mut read_hydration = if snapshot.connected
        && snapshot.device_epoch != 0
        && snapshot.read_hydration.device_epoch == snapshot.device_epoch
    {
        snapshot.read_hydration.as_ref().clone()
    } else {
        ac_ipc::ReadHydration::default()
    };
    // Amp correlation is limited to the two verified positions and to IDs
    // present in this fresh rack. Never display stale or unused bank records.
    let loaded_amp_keys: std::collections::BTreeSet<_> = read_hydration
        .afx_strips
        .values()
        .flatten()
        .filter(|slot| slot.type_id == 3 && slot.inst <= 1)
        .map(|slot| format!("3#{}", slot.inst))
        .collect();
    read_hydration
        .afx_configs
        .retain(|key, _| !key.starts_with("3#") || loaded_amp_keys.contains(key));
    let mixers_authoritative = !read_hydration.mixers.is_empty();
    let routing_authoritative =
        (0..14).all(|bank| read_hydration.routing_banks.contains_key(&bank));
    let links_authoritative = ["preamps", "adats", "spdifs", "mixer", "afx"]
        .iter()
        .all(|group| read_hydration.stereo_links.contains_key(*group));
    let afx_authoritative = !read_hydration.afx_strips.is_empty();
    let scenes_authoritative = domain_is_authoritative(&snapshot, "scenes");
    let afx_meter_readings = if afx_meters_trusted(
        snapshot.connected,
        snapshot.device_epoch,
        read_hydration.device_epoch,
        read_hydration.fixture_origin.is_some(),
        &snapshot.transport_mode,
    ) {
        snapshot.afx_meters.as_deref().cloned()
    } else {
        None
    };
    let preamps_json = if preamps_authoritative {
        s.preamps
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id,
                    "name": format!("PRE {}", p.id + 1),
                    "gain_raw": p.gain_raw,
                    "phantom": p.phantom,
                    "phase_inv": p.phase_inv,
                    "hpf": p.hpf,
                    "pre_type": p.pre_type,
                    "meter": p.meter,
                    "peak": p.peak,
                    "emu": {
                        "target": p.emu.target,
                        "emu_model": p.emu.emu_model,
                        "ch_swap": p.emu.ch_swap,
                        "pattern": p.emu.pattern
                    }
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let digital_json = |items: &[state::DigitalStrip]| {
        if digital_authoritative {
            items
                .iter()
                .map(|d| {
                    serde_json::json!({
                        "id": d.id,
                        "name": d.name,
                        "gain_raw": d.gain_raw,
                        "meter": d.meter,
                        "peak": d.peak
                    })
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        }
    };
    let mixers_json = if mixers_authoritative {
        (0..4u8)
            .map(|id| {
                read_hydration
                    .mixers
                    .get(&id)
                    .map(|records| {
                        serde_json::json!({
                            "name": format!("Mixer {}", id + 1),
                            "mixer_id": id,
                            "indexed_records": true,
                            "mapping_source": "stock_panel_1.9.22",
                            // Master is record 0; the remaining records are routed
                            // destinations, not the physical input-strip order.
                            "sends": records.iter().enumerate().map(|(index, record)| {
                                let mut value = serde_json::json!(record);
                                value["record_index"] = index.into();
                                value["channel"] = serde_json::json!(channel_map::mixer_record(id, index));
                                value["stereo_link"] = serde_json::json!(link_reverb_map::mixer_link(id, index, &read_hydration));
                                value["source"] = serde_json::json!(channel_map::source(channel_map::mixer_record(id, index), &read_hydration));
                                value
                            }).collect::<Vec<_>>(),
                        })
                    })
                    .unwrap_or(serde_json::Value::Null)
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let volumes_json = if outputs_authoritative {
        s.volumes
            .iter()
            .take(6)
            .map(|v| {
                serde_json::json!({
                    "name": v.name,
                    "volume": v.volume,
                    "mute": v.mute,
                    "dim": v.dim,
                    "meter": v.meter,
                    "peak": v.peak
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let afx_channels_json = read_hydration
        .afx_strips
        .iter()
        .filter(|(id, _)| {
            !read_hydration.afx_bulk_unverified
                || read_hydration.fixture_origin.is_some()
                || read_hydration.afx_addressed.contains(id)
        })
        .map(|(id, slots)| {
            let mapping = channel_map::afx_strip(*id);
            let name = mapping
                .and_then(|entry| entry["label"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("AFX strip {id}"));
            serde_json::json!({
                "name": name, "ch_name": name,
                "strip_id": id, "slots": slots, "channel": mapping,
                "source": channel_map::source(mapping, &read_hydration),
                "stereo_link": link_reverb_map::afx_link(*id, &read_hydration),
            })
        })
        .collect::<Vec<_>>();
    let afx_slots_json: Vec<serde_json::Value> = Vec::new();
    let afx_available_json = read_hydration.afx_available.as_deref().unwrap_or(&[]);
    let routing_json = if routing_authoritative {
        serde_json::Value::Array(
            s.patch
                .iter()
                .map(|bank| {
                    serde_json::Value::Array(
                        bank.iter()
                            .map(|assignment| {
                                serde_json::json!({ "source_uid": assignment.source_uid })
                            })
                            .collect(),
                    )
                })
                .collect(),
        )
    } else {
        serde_json::Value::Array(Vec::new())
    };
    let routing_availability =
        channel_map::routing_availability(decoded_json, main_authoritative, snapshot.device_epoch);
    let mut payload = serde_json::json!({
        "device": {
            "current_preset": s.current_preset,
            "power_on": s.power_on,
            "oven": s.oven,
            "locked": s.locked,
            "sample_rate_idx": s.sample_rate_idx,
            "sync_source_idx": s.sync_source_idx,
            "brightness": s.brightness,
            "usb_mode": s.usb_mode,
            // Derived from the typed snapshot — never a hardcoded mode string.
            // live_write means the persistent HID owner is up with qualified
            // baselines hydrated; fake_transport is a test backend; anything
            // else is the read-only observer with writes locked.
            "control_mode": match (snapshot.transport_mode.as_str(), snapshot.writes_enabled) {
                ("device_control", true) => "user_authorized_device_control",
                ("live_write", true) => "live_write_qualified_controls",
                ("fake_transport", _) => "fake_transport_test_only",
                ("read_only", _) => "get_only_hydration_writes_disabled",
                _ => "daemon_observer_write_locked",
            },
            "writes_enabled": snapshot.writes_enabled,
            "afx2daw_ownership": snapshot.afx2daw_ownership,
            "afx2daw_host": snapshot.afx2daw_host,
            "control_commands": snapshot.control_commands,
            "write_capabilities": snapshot.write_capabilities,
            "state_source": snapshot.state_source,
            "connected": snapshot.connected,
            // This backend opens HID only. Do not infer a Thunderbolt audio
            // connection from a present driver, USB clock source or a demo.
            "control_connection": if snapshot.connected
                && snapshot.device_epoch != 0
                && snapshot.device.is_some()
                && snapshot.read_hydration.fixture_origin.is_none()
                && matches!(snapshot.transport_mode.as_str(), "read_only" | "device_control" | "live_write")
            { Some("usb_hid") } else { None },
            "hydrated": snapshot.hydrated,
            "hydration_state": snapshot.hydration_state,
            "hydrated_domains": snapshot.hydrated_domains,
            "serial": snapshot.device.as_ref().map(|device| device.serial.clone()),
            "decoded_frames": snapshot.decoded_frames,
            "afx_0x83_frames": snapshot.afx_0x83_frames,
            "afx_0x83_payload_bytes": snapshot.afx_0x83_payload_bytes,
            "afx_0x83_unmodeled_trailing_bytes": snapshot.afx_0x83_unmodeled_trailing_bytes,
            "rejected_frames": snapshot.rejected_frames,
            "unmodeled_trailing_bytes": snapshot.unmodeled_trailing_bytes,
        },
        // Transport lifecycle fields consumed by the runtime store / orchestrator.
        // These are stable across all modes: encode_only returns epoch 0 and
        // an empty readback map; fake_transport returns the active scheduler's
        // epoch and committed readbacks. ControlReadback is already serde-serializable.
        "read_hydration": &read_hydration,
        "routing_sources": channel_map::routing_sources(),
        "afx_editors": serde_json::from_str::<serde_json::Value>(include_str!("../../../devices/discrete4/live_control_metadata.json")).expect("AFX editor metadata"),
        "afx_limits": read_hydration.afx_limits,
        "transport_mode": &snapshot.transport_mode,
        "device_connection_error": &snapshot.last_error,
        "read_refresh": &snapshot.read_refresh,
        "device_epoch": snapshot.device_epoch.to_string(),
        "control_readbacks": &snapshot.control_readbacks,
        "state_authority": {
            "main_status": main_authoritative,
            "preamps": preamps_authoritative,
            "digital_gains": digital_authoritative,
            "outputs": outputs_authoritative,
            "mixers": mixers_authoritative,
            "routing": routing_authoritative,
            "links": links_authoritative,
            "reverb_config": read_hydration.reverb_config.is_some(),
            "reverb_returns": read_hydration.reverb_returns.is_some(),
            "reverb_sends": read_hydration.reverb_sends.is_some(),
            "mic_emulations": read_hydration.mic_emulations.is_some(),
            "trim_configs": read_hydration.trim_configs.is_some(),
            "panning_law_read": read_hydration.panning_law.is_some(),
            "daw_mode_read": read_hydration.daw_mode.is_some(),
            "feature_mask_read": read_hydration.feature_mask.is_some(),
            "channel_sources": !read_hydration.routing_banks.is_empty(),
            "afx": afx_authoritative,
            "afx_order": afx_authoritative,
            "afx_available": read_hydration.afx_available.is_some(),
            "afx_configs": !read_hydration.afx_configs.is_empty(),
            "scenes": scenes_authoritative,
            "writes": snapshot.writes_enabled
        },
        "preamps": preamps_json,
        "adat": digital_json(&s.adat),
        "spdif": digital_json(&s.spdif),
        "usb_play": digital_json(&s.usb_play),
        "focused_mixer": s.focused_mixer,
        "mixers": mixers_json,
        "volumes": volumes_json,
        "afx_channels": afx_channels_json,
        "afx_slots": afx_slots_json,
        "afx_available": afx_available_json,
        "cpu_load": if main_authoritative { s.cpu_load } else { 0 },
        "clock_status": if main_authoritative { Some(serde_json::json!({
            "computer_present": decoded_json["comp_present"],
            "locked": decoded_json["locked"],
            "frequency_low": decoded_json["sync_freq_low"],
            "frequency_mid": decoded_json["sync_freq_mid"],
            "frequency_high": decoded_json["sync_freq_hi"]
        })) } else { None },
        "oscillator": if main_authoritative { Some(serde_json::json!({
            "freq_left": decoded_json["freq_left"], "freq_right": decoded_json["freq_right"], "level": decoded_json["level"],
            "mute_left": decoded_json["mute_left"], "mute_right": decoded_json["mute_right"]
        })) } else { None },
        "source_groups": s.source_groups.iter().map(|g| serde_json::json!({ "id": g.group_id, "name": g.group_name })).collect::<Vec<_>>(),
        "dest_groups": s.dest_groups.iter().map(|g| serde_json::json!({ "id": g.group_id, "name": g.group_name })).collect::<Vec<_>>(),
        "routing": routing_json,
        "routing_banks": channel_map::routing_banks(&read_hydration),
        "stereo_link_readbacks": read_hydration.stereo_links,
        "stereo_link_mappings": link_reverb_map::links(&read_hydration),
        "reverb_readbacks": link_reverb_map::reverb(&read_hydration),
        "mic_emulation_readbacks": read_hydration.mic_emulations,
        "trim_readbacks": read_hydration.trim_configs,
        "metering": metering::payload(decoded_json, main_authoritative),
        "device_config_readbacks": {
            "panning_law": read_hydration.panning_law,
            "daw_mode": read_hydration.daw_mode,
            "feature_mask": read_hydration.feature_mask,
        },
        // Zero is a real trim setting, so an unread value is null, never 0.
        "monitor_trim": main_authoritative.then_some(s.monitor_trim),
        "line_out_trim": main_authoritative.then_some(s.line_out_trim),
        "adc_trim": main_authoritative.then_some(s.adc_trim),
        "afx_order": if afx_authoritative { serde_json::json!(s.afx_order) } else { serde_json::Value::Null },
        "preamp_links": read_hydration.stereo_links.get("preamps"),
        "mic_models": s.mic_models,
        "scene_labels_source": "local_catalog_only"
    });
    payload["routing_availability"] = routing_availability;
    payload["afx_meters"] = afx_meter_readings.unwrap_or(serde_json::Value::Null);
    Ok(payload)
}

#[tauri::command(async)]
fn simulate_cyclic_tick(_state: tauri::State<'_, AppState>) -> Result<(), String> {
    Err("simulation is disabled in Tauri; use the explicit static-browser demo".into())
}

#[tauri::command(async)]
fn apply_cyclic(_data: Vec<u8>, _state: tauri::State<'_, AppState>) -> Result<(), String> {
    Err("caller-supplied cyclic reports are disabled; anteloped owns live state".into())
}

#[tauri::command(async)]
fn set_scene(
    preset: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if preset > 7 {
        return Err("preset must be in 0..=7".into());
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::RecallPreset { preset },
    )
}

#[tauri::command(async)]
fn set_pre_gain(
    id: u8,
    gain: i8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().preamps.len() {
        return Err(format!("invalid preamp id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetPreGain {
            channel: id,
            gain_raw: gain,
        },
    )
}

#[tauri::command(async)]
fn set_volume(
    id: u8,
    vol: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().volumes.len() {
        return Err(format!("invalid output id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetVolume {
            output: id,
            volume: vol,
        },
    )
}

#[allow(clippy::too_many_arguments)]
#[tauri::command(async)]
fn set_mixer(
    mixer: u8,
    channel: u8,
    level: u8,
    pan: u8,
    muted: bool,
    soloed: bool,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if pan > 63 {
        return Err("mixer pan must be in 0..=63".into());
    }
    ac_proto::addressing::MixerAddress::new(mixer, channel)?;
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetMixer {
            mixer,
            channel,
            level,
            pan,
            muted,
            soloed,
        },
    )
}

#[tauri::command(async)]
fn set_samp_rate(
    idx: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if idx > 6 {
        return Err("sample-rate index must be in 0..=6".into());
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetSampleRate { index: idx },
    )
}

#[tauri::command(async)]
fn set_sync_source(
    src: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetSyncSource { index: src },
    )
}

#[tauri::command(async)]
fn set_brightness(
    val: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetBrightness { value: val },
    )
}

#[tauri::command]
fn get_recent_logs(_state: tauri::State<'_, AppState>) -> Result<Vec<LogEntry>, String> {
    // Surface the daemon's rotating diagnostics log (token-redacted, 0600).
    Ok(daemon_lifecycle::recent_daemon_log_lines(200)
        .into_iter()
        .map(|line| LogEntry {
            name: "anteloped".into(),
            summary: line,
            hex: String::new(),
            ok: true,
        })
        .collect())
}

#[tauri::command(async)]
fn set_afx_order(
    _ch_id: u8,
    _plugins: Vec<Option<String>>,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported(
        "AFX order",
        "the design uses four guessed per-channel slots, while the schema requires a proven 36-entry device table",
    )
}

#[tauri::command(async)]
fn set_afx_bypass(
    _periph_id: u8,
    _periph_type: u8,
    _enabled: bool,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported(
        "AFX bypass",
        "the periph_id/periph_type mapping has not been verified against a device capture",
    )
}

#[tauri::command(async)]
fn set_routing_bank(
    bank: u8,
    configs: Vec<(u8, u8)>,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    ac_proto::addressing::validate_routing_bank(bank, &configs)?;
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetRouting {
            bank_idx: bank,
            assignments: configs,
        },
    )
}

#[tauri::command(async)]
fn set_spdif_src(
    src: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    daemon_control(state.inner(), &guard, ControlIntent::SetSpdifSrc { src })
}

#[tauri::command(async)]
fn set_monitor_out(
    out: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    daemon_control(state.inner(), &guard, ControlIntent::SetMonitorOut { out })
}

#[tauri::command(async)]
fn set_panning_law(
    panning: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    // Governed selector range (matches the device-qualification allowlist).
    if panning > 3 {
        return Err("panning law must be in 0..=3".into());
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetPanningLaw { panning },
    )
}

#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn set_reverb_config(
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
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    {
        let current = state.dev_state.lock();
        if mixer_id as usize >= current.mixers.len() {
            return Err(format!("invalid mixer id {mixer_id}"));
        }
    }
    // Schema-documented range for density (see report_format.json Quad field).
    if !(8..=100).contains(&density) {
        return Err("reverb density must be in 8..=100".into());
    }
    daemon_control(
        state.inner(),
        &guard,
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
        },
    )
}

#[tauri::command(async)]
fn set_reverb_return(
    mixer_id: u8,
    level: u8,
    muted: bool,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    {
        let current = state.dev_state.lock();
        if mixer_id as usize >= current.mixers.len() {
            return Err(format!("invalid mixer id {mixer_id}"));
        }
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetReverbReturn {
            mixer_id,
            level,
            muted,
        },
    )
}

#[allow(clippy::too_many_arguments)]
#[tauri::command(async)]
fn set_reverb_send(
    mixer_id: u8,
    channel: u8,
    level: i8,
    pan: u8,
    muted: bool,
    soloed: bool,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    {
        let current = state.dev_state.lock();
        if mixer_id as usize >= current.mixers.len()
            || channel as usize >= current.mixers[mixer_id as usize].sends.len()
        {
            return Err(format!("invalid mixer/channel {mixer_id}/{channel}"));
        }
    }
    if pan > 63 {
        return Err("reverb send pan must be in 0..=63".into());
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetReverbSend {
            mixer_id,
            channel,
            level,
            pan,
            muted,
            soloed,
        },
    )
}

#[tauri::command(async)]
fn set_afx_conf(
    plugin: String,
    inst_id: u8,
    values: std::collections::BTreeMap<String, i64>,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if plugin.is_empty()
        || !plugin
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
    {
        return Err(format!("invalid plugin stem {plugin:?}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetAfxConf {
            plugin,
            inst_id,
            values,
        },
    )
}

/// User-authorized live-write activation. Restarts the app-OWNED daemon with
/// `--live-write` and the exact serial/usage; the risk token is validated in
/// the lifecycle layer. The token is never persisted: it is retained in
/// volatile app memory only while live-write mode is active (so an owned
/// daemon can be restarted after a crash) and passed to the daemon through
/// its child environment.
#[tauri::command]
async fn enable_live_write<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    serial: String,
    usage: u16,
    token: String,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<(), String> {
    // The permit belongs to the actual worker, not the invoke future. Dropping
    // an awaiting caller cannot admit edits, close or another transition early.
    let reservation = guard.lock().reserve_retry_connection()?;
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let _reservation = reservation;
        if serial.is_empty()
            || serial.len() > 80
            || !serial
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err("live-write activation requires the exact device serial".into());
        }
        if !(1..=2).contains(&usage) {
            return Err("usage must be 1 or 2 (the device's control endpoints)".into());
        }
        if !ac_device::live_token_valid(Some(std::ffi::OsStr::new(&token))) {
            return Err("authorization token rejected; live-write activation refused".into());
        }
        let state = app.state::<AppState>();
        match state.daemon.snapshot()?.transport_mode.as_str() {
            "read_only" => {
                return Err("hardware writes are disabled for the GET-only hydration owner".into());
            }
            "device_control" => {
                return Err("The configured device-control owner cannot be downgraded by legacy live-write activation".into());
            }
            _ => {}
        }
        let lifecycle = state
            .lifecycle
            .as_ref()
            .ok_or_else(|| "daemon lifecycle is not initialized".to_string())?;
        lifecycle.restart_with_live_write(&serial, usage, &token)
    })
    .await
    .map_err(|error| format!("Live-write activation worker failed: {error}"))?
}

#[tauri::command(async)]
fn set_mic_emulation(
    preamp: u8,
    target: u8,
    emu_model: u8,
    ch_swap: bool,
    pattern: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if preamp as usize >= state.dev_state.lock().preamps.len() {
        return Err(format!("invalid preamp id {preamp}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetMicEmulation {
            preamp,
            target,
            model: emu_model,
            channel_swap: ch_swap,
            pattern,
        },
    )
}

#[tauri::command(async)]
fn set_pre_link(
    _pair: u8,
    _linked: bool,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported(
        "preamp stereo link",
        "the schema does not document the preamp periph_id/channel_id mapping",
    )
}

#[tauri::command(async)]
fn set_trim(
    _trim_id: u8,
    _val: u8,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported(
        "trim",
        "set_trim_config requires a complete 32-entry configuration table, not a scalar value",
    )
}

#[tauri::command(async)]
fn set_pre_mute(
    _id: u8,
    _muted: bool,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported(
        "preamp mute",
        "input mute belongs to the selected mixer send and must use set_mixer",
    )
}

#[tauri::command(async)]
fn set_pre_dim(
    _id: u8,
    _dimmed: bool,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported(
        "preamp dim",
        "there is no per-input dim command in the schema",
    )
}

#[tauri::command(async)]
fn set_pre_phantom(
    id: u8,
    phantom: bool,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().preamps.len() {
        return Err(format!("invalid preamp id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetPrePhantom {
            channel: id,
            enabled: phantom,
        },
    )
}

#[tauri::command(async)]
fn set_pre_phase(
    id: u8,
    inverted: bool,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().preamps.len() {
        return Err(format!("invalid preamp id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetPrePhase {
            channel: id,
            inverted,
        },
    )
}

#[tauri::command(async)]
fn set_pre_hpf(
    _id: u8,
    _enabled: bool,
    _state: tauri::State<'_, AppState>,
) -> Result<ControlReceipt, String> {
    unsupported("preamp HPF", "report_format.json has no HPF setter")
}

#[tauri::command(async)]
fn set_pre_type(
    id: u8,
    typ: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().preamps.len() {
        return Err(format!("invalid preamp id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetPreType {
            channel: id,
            pre_type: typ,
        },
    )
}

#[tauri::command(async)]
fn set_usb_mode(_mode: u8, _state: tauri::State<'_, AppState>) -> Result<ControlReceipt, String> {
    unsupported("USB mode", "report_format.json has no USB-mode setter")
}

#[tauri::command(async)]
fn set_adat_gain(
    id: u8,
    gain_raw: i8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().adat.len() {
        return Err(format!("invalid ADAT id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetAdatGain {
            channel: id,
            gain_raw,
        },
    )
}

#[tauri::command(async)]
fn set_spdif_gain(
    id: u8,
    gain_raw: i8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().spdif.len() {
        return Err(format!("invalid S/PDIF id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetSpdifGain {
            channel: id,
            gain_raw,
        },
    )
}

#[tauri::command(async)]
fn set_output_mute(
    id: u8,
    muted: bool,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().volumes.len() {
        return Err(format!("invalid output id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetOutputMute { output: id, muted },
    )
}

#[tauri::command(async)]
fn set_output_dim(
    id: u8,
    dimmed: bool,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if id as usize >= state.dev_state.lock().volumes.len() {
        return Err(format!("invalid output id {id}"));
    }
    daemon_control(
        state.inner(),
        &guard,
        ControlIntent::SetOutputDim { output: id, dimmed },
    )
}

#[tauri::command(async)]
fn save_scene(
    preset: u8,
    state: tauri::State<'_, AppState>,
    guard: tauri::State<'_, Mutex<session_close::Guard>>,
) -> Result<ControlReceipt, String> {
    if preset > 7 {
        return Err("preset must be in 0..=7".into());
    }
    daemon_control(state.inner(), &guard, ControlIntent::SavePreset { preset })
}

fn defer_session_close(app: tauri::AppHandle) {
    use tauri::Manager;
    let Some(generation) = app.state::<session_close_events::Events>().queue() else {
        return;
    };
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Emitter;
        let state = app.state::<Mutex<session_close::Guard>>();
        let mut guard = state.lock();
        if app
            .state::<session_close_events::Events>()
            .current(generation)
            && !guard.exit_authorized()
        {
            if let (Some(request), Some(window)) = (guard.request(), app.get_webview_window("main"))
            {
                let _ = window.emit("ac-session-close-request", request);
            }
        }
        app.state::<session_close_events::Events>()
            .finish(generation);
    });
}

fn main() {
    // Single source of truth for daemon paths -- used by BOTH the DaemonClient
    // and the lifecycle supervisor so they always target the same socket.
    let daemon_config = daemon_lifecycle::resolve_daemon_paths();
    let dev_state = Mutex::new(DeviceState::default());
    let lifecycle = std::sync::Arc::new(daemon_lifecycle::LifecycleRuntime::new(
        daemon_config.clone(),
    ));
    let app_state = AppState {
        daemon: DaemonClient::new(lifecycle.socket_path()),
        dev_state,
        lifecycle: Some(lifecycle.clone()),
    };
    // Shared handles for the background startup thread and the app-exit hook.
    let lifecycle_for_setup = std::sync::Arc::clone(&lifecycle);
    let lifecycle_for_exit = std::sync::Arc::clone(&lifecycle);

    tauri::Builder::default()
        .manage(app_state)
        .manage(Mutex::new(session_close::Guard::default()))
        .manage(session_close_events::Events::default())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                use tauri::{Emitter, Manager};
                let state = window.state::<Mutex<session_close::Guard>>();
                let Some(mut guard) = state.try_lock() else { api.prevent_close(); defer_session_close(window.app_handle().clone()); return; };
                if !guard.exit_authorized() {
                    api.prevent_close();
                    if let Some(request) = guard.request() {
                        let _ = window.emit("ac-session-close-request", request);
                    }
                }
            }
        })
        .setup(move |_app| {
            // Non-blocking: spawn a background thread that connects to or spawns
            // the daemon. The UI opens immediately; status transitions are
            // observable via get_state → daemon_lifecycle.phase.
            let rt = lifecycle_for_setup;
            // Retain the JoinHandle so LifecycleRuntime::shutdown() can join this
            // thread AFTER publishing the terminal flag -- Rust does not join
            // background threads at process exit, so an unjoined thread that just
            // spawned a child could orphan the daemon past app termination.
            let worker = std::sync::Arc::clone(&rt);
            let handle = std::thread::Builder::new()
                .name("anteloped-lifecycle".into())
                .spawn(move || {
                    let config = worker.config();
                    match daemon_lifecycle::DaemonSupervisor::connect(&config) {
                        Ok(sup) => worker.install_supervisor(sup),
                        Err(e) => worker.set_status(
                            daemon_lifecycle::LifecyclePhase::Failed,
                            Some(e.to_string()),
                        ),
                    }
                })
                .expect("spawn daemon lifecycle worker");
            rt.set_setup_thread(handle);

            // Start the production crash monitor. It polls owned children via
            // Child::try_wait() and invokes bounded recovery through
            // handle_crash when one exits unexpectedly. Idempotent — safe to
            // call even before a supervisor is installed (poll_decision
            // returns Skip until ownership is present).
            rt.start_crash_monitor();

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            afx2daw_status,
            afx2daw_service_action,
            afx2daw_saved_sessions,
            afx2daw_channels,
            get_state,
            get_meters,
            refresh_reads,
            get_session_snapshot,
            get_session_activity_snapshot,
            prepare_session_close_snapshot,
            release_session_close_snapshot,
            get_session_close_request,
            get_routing_labels,
            edit_routing_labels,
            retry_daemon_connection,
            linux_setup::linux_setup_status,
            linux_setup::linux_setup_install_app,
            linux_setup::linux_setup_install_rule,
            cabinet_setup::cabinet_data_status,
            cabinet_setup::import_cabinet_data,
            cabinet_setup::download_cabinet_data,
            inspect_stock_control,
            get_local_scenes,
            edit_local_scenes,
            migrate_local_scenes,
            get_session_library,
            save_last_session,
            remember_session_file,
            read_recent_session,
            open_session_document,
            save_session_document,
            set_session_activity,
            cancel_session_close,
            session_close_request_active,
            complete_session_close,
            export_session_document,
            set_named,
            simulate_cyclic_tick,
            apply_cyclic,
            set_scene,
            set_pre_gain,
            set_volume,
            set_mixer,
            set_samp_rate,
            set_sync_source,
            set_brightness,
            get_recent_logs,
            set_afx_order,
            set_afx_bypass,
            set_routing_bank,
            set_mic_emulation,
            set_pre_link,
            set_trim,
            set_pre_mute,
            set_pre_dim,
            set_pre_phantom,
            set_pre_phase,
            set_pre_hpf,
            set_pre_type,
            set_usb_mode,
            set_adat_gain,
            set_spdif_gain,
            set_output_mute,
            set_output_dim,
            save_scene,
            set_spdif_src,
            set_monitor_out,
            set_panning_law,
            set_reverb_config,
            set_reverb_return,
            set_reverb_send,
            set_afx_conf,
            enable_live_write,
            apply_control,
            read_afx_parameters,
            read_afx_rack,
        ])
        .build(tauri::generate_context!())
        .expect("error while building AntelopeControl")
        .run(move |app_handle, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = &event {
                use tauri::{Emitter, Manager};
                let state=app_handle.state::<Mutex<session_close::Guard>>();
                if let Some(mut guard)=state.try_lock() {
                    if !guard.exit_authorized() {
                        api.prevent_exit();
                        if let (Some(request),Some(window))=(guard.request(),app_handle.get_webview_window("main")) {
                            let _=window.emit("ac-session-close-request",request);
                        }
                    }
                } else {
                    api.prevent_exit();
                    defer_session_close(app_handle.clone());
                };
            }
            if matches!(event, tauri::RunEvent::Exit) {
                // Explicit shutdown path: stops only an OWNED daemon (attached
                // daemons survive app exit). Idempotent -- safe if the setup
                // thread never installed a supervisor.
                use tauri::Manager;
                if app_handle.state::<Mutex<session_close::Guard>>().lock().exit_authorized() {
                    lifecycle_for_exit.shutdown();
                } else {
                    eprintln!("Unexpected app exit without session-close authorization; preserving service ownership instead of requesting shutdown");
                }
            }
        });
}

/// UI parity invariant (audit): every command the bridge invokes must have a
/// registered Tauri command handler. Drift in either direction fails the build.
#[cfg(test)]
mod device_connection_projection_tests {
    use super::*;

    fn running(ownership: daemon_lifecycle::Ownership) -> daemon_lifecycle::LifecycleStatus {
        daemon_lifecycle::LifecycleStatus {
            phase: daemon_lifecycle::LifecyclePhase::Running,
            ownership: Some(ownership),
            restart_attempt: 0,
            error: None,
        }
    }

    #[test]
    fn device_failure_is_visible_while_owned_daemon_remains_healthy() {
        let snapshot = DaemonSnapshot {
            last_error: Some("Device-control pending: interface is busy".into()),
            ..Default::default()
        };
        let payload = build_get_state_response(
            Some(snapshot),
            &mut DeviceState::default(),
            Some(&running(daemon_lifecycle::Ownership::Owned)),
        )
        .unwrap();
        assert_eq!(payload["daemon_lifecycle"]["phase"], "running");
        assert_eq!(payload["device_snapshot_available"], true);
        assert_eq!(payload["device_snapshot_error"], serde_json::Value::Null);
        assert_eq!(
            payload["device_connection_error"],
            "Device-control pending: interface is busy"
        );
        assert_eq!(payload["device_retry_available"], true);
        assert_eq!(payload["device"]["connected"], false);
        assert_eq!(payload["state_authority"]["writes"], false);
        assert_eq!(payload["state_authority"]["main_status"], false);
    }

    #[test]
    fn device_retry_never_promotes_an_attached_peer_or_a_started_connection() {
        for (ownership, connected, epoch) in [
            (daemon_lifecycle::Ownership::Attached, false, 0),
            (daemon_lifecycle::Ownership::Owned, true, 0),
            (
                daemon_lifecycle::Ownership::Owned,
                false,
                9_007_199_254_740_997,
            ),
            (
                daemon_lifecycle::Ownership::Owned,
                true,
                9_007_199_254_740_997,
            ),
        ] {
            let snapshot = DaemonSnapshot {
                connected,
                device_epoch: epoch,
                last_error: Some("Read is pending".into()),
                ..Default::default()
            };
            let payload = build_get_state_response(
                Some(snapshot),
                &mut DeviceState::default(),
                Some(&running(ownership)),
            )
            .unwrap();
            assert_eq!(payload["device_retry_available"], false);
            assert_eq!(payload["device_epoch"], epoch.to_string());
            assert_eq!(payload["device_connection_error"], "Read is pending");
            assert_eq!(payload["state_authority"]["writes"], false);
        }
    }

    #[test]
    fn missing_snapshot_is_unknown_device_state_not_proof_of_a_missing_interface() {
        let payload = build_get_state_response(
            None,
            &mut DeviceState::default(),
            Some(&running(daemon_lifecycle::Ownership::Owned)),
        )
        .unwrap();
        assert_eq!(payload["device_snapshot_available"], false);
        assert_eq!(payload["device_connection_error"], serde_json::Value::Null);
        assert_eq!(payload["device_retry_available"], false);
        assert_eq!(payload["volumes"], serde_json::json!([]));
        assert_eq!(payload["state_authority"]["main_status"], false);
    }

    #[test]
    fn normal_startup_without_an_error_waits_for_the_owned_worker() {
        let payload = build_get_state_response(
            Some(DaemonSnapshot::default()),
            &mut DeviceState::default(),
            Some(&running(daemon_lifecycle::Ownership::Owned)),
        )
        .unwrap();
        assert_eq!(payload["device_snapshot_available"], true);
        assert_eq!(payload["device_retry_available"], false);
    }
}

#[cfg(test)]
mod routing_label_snapshot_tests {
    use super::*;

    fn connected() -> DaemonSnapshot {
        DaemonSnapshot {
            connected: true,
            device_epoch: u64::MAX,
            device: Some(ac_ipc::DeviceIdentity {
                serial: "0000000000000".into(),
                product: "Discrete4".into(),
                usage_page: 0xffa0,
                usage: 1,
                interface_number: 3,
            }),
            decoded_0x73: Some(serde_json::json!({"preamp_gains":[1,2,3,4]})),
            ..Default::default()
        }
    }

    #[test]
    fn local_names_do_not_modify_any_cached_hardware_or_authority_field() {
        let snapshot = connected();
        let original = serde_json::to_value(&snapshot).unwrap();
        let mut result = snapshot_with_routing_labels(&snapshot, |serial| {
            Ok(routing_labels::Library {
                version: 1,
                device_serial: serial.into(),
                revision: "4".into(),
                channels: BTreeMap::from([("PREAMP0CH1".into(), "Vocal".into())]),
                groups: BTreeMap::new(),
            })
        })
        .unwrap();
        assert_eq!(result["routing_labels"]["channels"]["PREAMP0CH1"], "Vocal");
        assert!(result["routing_labels"].get("revision").is_none());
        result.as_object_mut().unwrap().remove("routing_labels");
        assert_eq!(result, original);
        assert_eq!(serde_json::to_value(snapshot).unwrap(), original);
    }

    #[test]
    fn unavailable_and_foreign_name_files_are_explicit_without_confirmed_defaults() {
        for wrong_serial in [false, true] {
            let snapshot = connected();
            let result = snapshot_with_routing_labels(&snapshot, |_| {
                if wrong_serial {
                    Ok(routing_labels::Library {
                        version: 1,
                        device_serial: "other".into(),
                        revision: "0".into(),
                        channels: BTreeMap::new(),
                        groups: BTreeMap::new(),
                    })
                } else {
                    Err("Corrupt name file".into())
                }
            })
            .unwrap();
            assert!(result.get("routing_labels").is_none());
            assert!(result["local_read_errors"]["routing_labels"].is_string());
            assert_eq!(result["device_epoch"], u64::MAX.to_string());
        }
    }

    #[test]
    fn disconnected_and_zero_epoch_snapshots_never_read_or_publish_name_files() {
        for absent_epoch in [false, true] {
            let mut snapshot = connected();
            if absent_epoch {
                snapshot.device_epoch = 0;
            } else {
                snapshot.connected = false;
            }
            let result = snapshot_with_routing_labels(&snapshot, |_| {
                panic!("Inactive snapshots must not load local files")
            })
            .unwrap();
            assert!(result.get("routing_labels").is_none());
            assert!(result.get("local_read_errors").is_none());
        }
    }
}

#[cfg(test)]
mod ui_parity_tests {
    #[test]
    fn full_page_fixtures_use_current_production_projection_without_transport_or_gui() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let capture_name = "devices/discrete4/captures/afx-meter-reconnect-20261026T172432Z/hardware/verification.json";
        let capture: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(capture_name)).unwrap()).unwrap();
        assert_eq!(capture["phase"], "complete");
        assert_eq!(capture["hardware_sets"], 0);
        let mut source = std::collections::BTreeMap::new();
        source.insert("before", capture["before"]["snapshot"].clone());
        source.insert("disconnected", capture["disconnected_snapshot"].clone());
        source.insert("startup", capture["after"]["startup_snapshot"].clone());
        source.insert("after", capture["after"]["snapshot"].clone());
        let mut readonly = source["after"].clone();
        readonly["transport_mode"] = "read_only".into();
        readonly["writes_enabled"] = false.into();
        source.insert("readonly", readonly);
        let mut mic = source["after"].clone();
        mic["decoded_0x73"]["preamps"][0]["type"] = 0.into();
        source.insert("mic", mic);
        let mut presentation = super::DeviceState::default();
        let mut payloads = std::collections::BTreeMap::new();
        for name in [
            "before",
            "disconnected",
            "startup",
            "after",
            "readonly",
            "mic",
        ] {
            let snapshot: ac_ipc::DaemonSnapshot =
                serde_json::from_value(source[name].clone()).unwrap();
            let epoch = snapshot.device_epoch.to_string();
            let payload =
                super::build_get_state_response(Some(snapshot), &mut presentation, None).unwrap();
            assert_eq!(payload["device_epoch"], epoch);
            assert_eq!(payload["device"]["connected"], name != "disconnected");
            if name == "disconnected" {
                assert!(payload["afx_meters"].is_null());
                assert!(payload["volumes"].as_array().unwrap().is_empty());
            } else {
                assert_eq!(
                    payload["read_hydration"]["mixers"]
                        .as_object()
                        .unwrap()
                        .len(),
                    4
                );
                assert_eq!(
                    payload["transport_mode"],
                    if name == "readonly" {
                        "read_only"
                    } else {
                        "device_control"
                    }
                );
            }
            if name != "disconnected" {
                assert_eq!(payload["volumes"].as_array().unwrap().len(), 6);
                assert_eq!(payload["volumes"][5]["name"], "Line Out");
            }
            payloads.insert(name, payload);
        }
        payloads.insert(
            "unavailable",
            super::build_get_state_response(None, &mut presentation, None).unwrap(),
        );
        assert_eq!(payloads["unavailable"]["device"]["connected"], false);
        let result = serde_json::json!({
            "version": 1, "hardware_io": false, "computer_use": false,
            "projection": "build_get_state_response", "source_capture": capture_name,
            "derived_cases": ["readonly", "unavailable", "mic"],
            "snapshots": source, "payloads": payloads,
        });
        if let Some(path) = std::env::var_os("AC_UI_PAGE_FIXTURE_OUTPUT") {
            let path = std::path::PathBuf::from(path);
            let parent = path.parent().unwrap().canonicalize().unwrap();
            assert!(parent.starts_with(root.join("target").canonicalize().unwrap()));
            assert!(!path.is_symlink());
            std::fs::write(path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
        }
    }

    /// Minimal scanner for command('<name>') literals in the bridge source —
    /// the device-SET path from the UI to the Tauri backend. Direct
    /// invoke('<name>') literals (lifecycle actions like enable_live_write)
    /// are scanned separately below.
    fn scan_call_literals(bridge: &str, prefix: &str) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        let mut rest = bridge;
        while let Some(pos) = rest.find(prefix) {
            let after = &rest[pos + prefix.len()..];
            match after.find('\'') {
                Some(close) => {
                    out.insert(after[..close].to_string());
                    rest = after;
                }
                None => break,
            }
        }
        out
    }

    fn bridge_invokes(bridge: &str) -> std::collections::BTreeSet<String> {
        let mut out = scan_call_literals(bridge, "command('");
        out.extend(scan_call_literals(bridge, "invoke('"));
        out
    }

    #[test]
    fn cached_native_ownership_preserves_exact_keys_and_unknown_state_in_the_ui() {
        let key = ac_ipc::afx2daw::ChannelKey {
            device_epoch: u64::MAX,
            lease_id: 9_007_199_254_740_993,
            master: 4,
            width: 2,
        };
        let owner = ac_ipc::afx2daw::ChannelStatus {
            device_epoch: u64::MAX,
            prepared: true,
            reserved_strips: vec![4, 5],
            leases: vec![ac_ipc::afx2daw::ChannelLease {
                key,
                phase: ac_ipc::afx2daw::ChannelPhase::Active,
                error: None,
                bindings: vec![],
                binding_revision: 1,
            }],
            ..Default::default()
        };
        let mut snapshot = ac_ipc::DaemonSnapshot {
            afx2daw_ownership: Some(Box::new(owner.clone())),
            afx2daw_host: Some(Box::new(
                serde_json::json!({"phase":"running","channels":[]}),
            )),
            ..Default::default()
        };
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(
            payload["device"]["afx2daw_ownership"],
            serde_json::to_value(owner).unwrap()
        );
        assert_eq!(
            payload["device"]["afx2daw_ownership"]["leases"][0]["key"]["lease_id"],
            "9007199254740993"
        );
        assert_eq!(payload["device"]["afx2daw_host"]["phase"], "running");
        snapshot.afx2daw_ownership = None;
        snapshot.afx2daw_host = None;
        let payload =
            super::build_state_payload(snapshot, &mut super::DeviceState::default()).unwrap();
        assert!(payload["device"]["afx2daw_ownership"].is_null());
        assert!(payload["device"]["afx2daw_host"].is_null());
    }

    #[test]
    fn bridge_invokes_match_registered_tauri_commands() {
        let bridge = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/assets/device-bridge.js"),
        )
        .expect("device-bridge.js must exist beside the crate");

        let src = include_str!("main.rs");
        let start = src
            .find("generate_handler![")
            .expect("handler list missing");
        let end = start + src[start..].find("])").expect("handler list unterminated");
        let list_body = &src[start + "generate_handler![".len()..end];
        let registered: std::collections::BTreeSet<String> = list_body
            .split([',', '\n', '\r', ' '])
            .map(str::trim)
            .filter(|t| !t.is_empty() && t.chars().next().is_some_and(|c| c.is_ascii_lowercase()))
            .map(String::from)
            .collect();

        let mut invoked = bridge_invokes(&bridge);
        // Device-control commands use the typed apply_control router. Direct
        // invoke literals still have to be registered Tauri entry points.
        let typed = include_str!("../ui/assets/control-intents.js");
        for name in scan_call_literals(&bridge, "command('") {
            if typed.contains(&format!("{name}:[")) {
                invoked.remove(&name);
            }
        }
        let missing: Vec<_> = invoked.difference(&registered).collect();
        assert!(
            missing.is_empty(),
            "bridge invokes without registered Tauri commands: {missing:?}"
        );
        let invoked = bridge_invokes(&bridge);
        // And the reverse direction for hardware setters: every registered
        // `set_*` command must be reachable from the bridge (or be an explicit
        // internal-only command). Internal commands are listed here with reasons.
        let internal_only = [
            "apply_cyclic",
            "simulate_cyclic_tick",
            "get_state",
            "get_recent_logs",
            "set_named",
            "set_trim",
            "set_usb_mode",
            "set_adat_gain",
            "set_afx_bypass",
            "set_afx_order",
            "set_pre_dim",
            "set_pre_link",
            "set_pre_mute",
        ];
        let orphan_setters: Vec<_> = registered
            .iter()
            .filter(|r| {
                r.starts_with("set_")
                    && !invoked.contains(r.as_str())
                    && !internal_only.contains(&r.as_str())
            })
            .collect();
        assert!(
            orphan_setters.is_empty(),
            "registered set_* commands unreachable from the bridge and not marked internal-only: {orphan_setters:?}"
        );
    }
}

#[cfg(test)]
mod daemon_state_tests {
    #[test]
    fn driver_settings_only_identify_a_connected_physical_hid_owner() {
        let base: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/amp_bank_rpc_snapshot_1.9.22.json"
        ))
        .unwrap();
        for mode in [
            "read_only",
            "device_control",
            "live_write",
            "fake_transport",
            "encode_only",
            "Thunderbolt",
        ] {
            for connected in [false, true] {
                for valid_epoch in [false, true] {
                    for identity in [false, true] {
                        let mut s = base.clone();
                        s.transport_mode = mode.into();
                        s.connected = connected;
                        if !valid_epoch {
                            s.device_epoch = 0;
                        }
                        if !identity {
                            s.device = None;
                        }
                        let expected = connected
                            && valid_epoch
                            && identity
                            && matches!(mode, "read_only" | "device_control" | "live_write");
                        let payload =
                            super::build_state_payload(s, &mut super::DeviceState::default())
                                .unwrap();
                        assert_eq!(
                            payload["device"]["control_connection"],
                            if expected {
                                serde_json::json!("usb_hid")
                            } else {
                                serde_json::Value::Null
                            }
                        );
                    }
                }
            }
        }
        let mut fixture = base;
        fixture.read_hydration.fixture_origin = Some("offline fixture".into());
        let payload =
            super::build_state_payload(fixture, &mut super::DeviceState::default()).unwrap();
        assert!(payload["device"]["control_connection"].is_null());
    }

    #[test]
    fn unverified_bulk_offsets_cannot_label_physical_afx_strips() {
        let mut snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/amp_bank_rpc_snapshot_1.9.22.json"
        ))
        .unwrap();
        snapshot.read_hydration.fixture_origin = None;
        snapshot.read_hydration.afx_bulk_unverified = true;
        // Startup confirms only the four input strips.
        snapshot.read_hydration.afx_addressed = (0..4).collect();
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        let shown = payload["afx_channels"].as_array().unwrap();
        assert_eq!(shown.len(), 4);
        for (i, channel) in shown.iter().enumerate() {
            assert_eq!(channel["strip_id"], i);
        }
        snapshot.read_hydration.afx_addressed = (0..36).collect();
        let payload =
            super::build_state_payload(snapshot, &mut super::DeviceState::default()).unwrap();
        assert_eq!(payload["afx_channels"].as_array().unwrap().len(), 36);
    }
    #[test]
    fn amp_bank_startup_rpc_builds_loaded_only_ui_state_and_clears_on_reconnect() {
        let mut snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/amp_bank_rpc_snapshot_1.9.22.json"
        ))
        .unwrap();
        snapshot.read_hydration.afx_configs.insert(
            "3#2".into(),
            std::collections::BTreeMap::from([("gain".into(), serde_json::json!(222))]),
        );
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(payload["read_hydration"]["afx_configs"]["3#0"]["gain"], 70);
        assert_eq!(payload["read_hydration"]["afx_configs"]["3#1"]["gain"], 33);
        assert!(payload["read_hydration"]["afx_configs"]
            .get("3#2")
            .is_none());
        assert_eq!(payload["device"]["writes_enabled"], false);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
        println!(
            "AC_AMP_BANK_UI_DTO_JSON:{}",
            serde_json::to_string(&payload).unwrap()
        );
        for disconnected in [false, true] {
            let mut stale = snapshot.clone();
            if disconnected {
                stale.connected = false;
            } else {
                stale.device_epoch += 1;
            }
            let cleared =
                super::build_state_payload(stale, &mut super::DeviceState::default()).unwrap();
            assert!(cleared["read_hydration"]["afx_configs"]
                .as_object()
                .unwrap()
                .is_empty());
        }
        let mut no_rack = snapshot;
        no_rack.read_hydration.afx_strips.clear();
        let pruned =
            super::build_state_payload(no_rack, &mut super::DeviceState::default()).unwrap();
        assert!(pruned["read_hydration"]["afx_configs"].get("3#0").is_none());
        let reconnected: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/amp_bank_reconnect_rpc_snapshot_1.9.22.json"
        ))
        .unwrap();
        let fresh =
            super::build_state_payload(reconnected, &mut super::DeviceState::default()).unwrap();
        assert!(fresh["read_hydration"]["afx_configs"].get("3#0").is_none());
        assert_eq!(fresh["read_hydration"]["afx_configs"]["3#1"]["gain"], 33);
    }

    #[test]
    fn archived_afx_configs_reach_read_only_ui_and_clear_on_disconnect_or_epoch_change() {
        let snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_config_rpc_snapshot_1.9.22.json"
        ))
        .unwrap();
        assert_eq!(snapshot.transport_mode, "fake_transport");
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(payload["afx_channels"].as_array().unwrap().len(), 36);
        assert_eq!(
            payload["read_hydration"]["afx_configs"]["44#0"]["out_vol"],
            81
        );
        assert_eq!(payload["read_hydration"]["afx_configs"]["45#0"]["gain"], 60);
        assert!(payload["read_hydration"]["fixture_origin"]
            .as_str()
            .unwrap()
            .contains("synthetic_daw_mode_and_afx_rack_placement"));
        assert_eq!(payload["device"]["writes_enabled"], false);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
        println!(
            "AC_AFX_CONFIG_UI_DTO_JSON:{}",
            serde_json::to_string(&payload).unwrap()
        );
        for (connected, epoch) in [
            (false, snapshot.device_epoch),
            (true, snapshot.device_epoch + 1),
        ] {
            let mut stale = snapshot.clone();
            stale.connected = connected;
            stale.device_epoch = epoch;
            let cleared =
                super::build_state_payload(stale, &mut super::DeviceState::default()).unwrap();
            assert!(cleared["afx_channels"].as_array().unwrap().is_empty());
            assert!(cleared["read_hydration"]["afx_configs"]
                .as_object()
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn real_device_config_startup_rpc_snapshot_builds_live_read_only_ui_state() {
        let snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/captures/device-config-startup-rpc-20261021T150720Z/ready-snapshot.json"
        )).unwrap();
        assert_eq!(snapshot.transport_mode, "read_only");
        assert_eq!(snapshot.read_hydration.progress.completed_gets, 33);
        assert_eq!(snapshot.read_hydration.progress.max_gets, 34);
        assert!(snapshot.read_hydration.errors.is_empty());
        assert!(snapshot.read_hydration.fixture_origin.is_none());
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(payload["device_config_readbacks"]["panning_law"], 3);
        assert_eq!(
            payload["device_config_readbacks"]["feature_mask"],
            serde_json::json!(snapshot.read_hydration.feature_mask)
        );
        assert_eq!(
            payload["device_config_readbacks"]["feature_mask"]
                .as_array()
                .unwrap()
                .len(),
            200
        );
        assert!(payload["device_config_readbacks"]["daw_mode"].is_null());
        assert_eq!(payload["state_authority"]["panning_law_read"], true);
        assert_eq!(payload["state_authority"]["feature_mask_read"], true);
        assert_eq!(payload["state_authority"]["daw_mode_read"], false);
        assert_eq!(payload["device"]["writes_enabled"], false);
        assert_eq!(payload["state_authority"]["writes"], false);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < ac_ipc::MAX_MESSAGE_BYTES);
        println!(
            "AC_DEVICE_CONFIG_UI_DTO_JSON:{}",
            serde_json::to_string(&payload).unwrap()
        );
        for (connected, epoch) in [
            (false, snapshot.device_epoch),
            (true, snapshot.device_epoch.wrapping_add(1)),
        ] {
            let mut stale = snapshot.clone();
            stale.connected = connected;
            stale.device_epoch = epoch;
            let cleared =
                super::build_state_payload(stale, &mut super::DeviceState::default()).unwrap();
            assert!(cleared["device_config_readbacks"]["panning_law"].is_null());
            assert!(cleared["device_config_readbacks"]["feature_mask"].is_null());
            assert_eq!(cleared["state_authority"]["panning_law_read"], false);
            assert_eq!(cleared["state_authority"]["feature_mask_read"], false);
        }
    }

    #[test]
    fn real_mic_trim_startup_rpc_snapshot_builds_live_read_only_ui_state() {
        let snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/captures/mic-trim-startup-rpc-20261021T135418Z/ready-snapshot.json"
        )).unwrap();
        assert_eq!(snapshot.transport_mode, "read_only");
        assert_eq!(snapshot.read_hydration.progress.completed_gets, 31);
        assert!(snapshot.read_hydration.errors.is_empty());
        assert!(snapshot.read_hydration.fixture_origin.is_none());
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(
            payload["mic_emulation_readbacks"],
            serde_json::json!(snapshot.read_hydration.mic_emulations)
        );
        assert_eq!(
            payload["mic_emulation_readbacks"].as_array().unwrap().len(),
            4
        );
        assert_eq!(
            payload["trim_readbacks"],
            serde_json::json!(snapshot.read_hydration.trim_configs)
        );
        assert_eq!(payload["trim_readbacks"][0]["trim_id"], 1);
        assert_eq!(
            payload["trim_readbacks"][0]["levels"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(payload["state_authority"]["mic_emulations"], true);
        assert_eq!(payload["state_authority"]["trim_configs"], true);
        assert_eq!(payload["device"]["writes_enabled"], false);
        assert_eq!(payload["state_authority"]["writes"], false);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
        // The daemon RPC size limit applies to the raw snapshot; the enriched
        // native DTO is delivered separately through Tauri.
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < ac_ipc::MAX_MESSAGE_BYTES);
        // CLI capture feeds the actual native renderer without launching an app/browser.
        println!(
            "AC_MIC_TRIM_UI_DTO_JSON:{}",
            serde_json::to_string(&payload).unwrap()
        );
        for (connected, epoch) in [
            (false, snapshot.device_epoch),
            (true, snapshot.device_epoch + 1),
        ] {
            let mut stale = snapshot.clone();
            stale.connected = connected;
            stale.device_epoch = epoch;
            let cleared =
                super::build_state_payload(stale, &mut super::DeviceState::default()).unwrap();
            assert!(cleared["mic_emulation_readbacks"].is_null());
            assert!(cleared["trim_readbacks"].is_null());
            assert_eq!(cleared["state_authority"]["mic_emulations"], false);
            assert_eq!(cleared["state_authority"]["trim_configs"], false);
        }
    }

    #[test]
    fn real_expanded_startup_snapshot_builds_read_only_live_ui_state() {
        let snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/captures/expanded-startup-rpc-20261021T045705Z/ready-snapshot.json"
        )).unwrap();
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < ac_ipc::MAX_MESSAGE_BYTES);
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(payload["transport_mode"], "read_only");
        assert_eq!(payload["device_epoch"], snapshot.device_epoch.to_string());
        assert_eq!(payload["read_hydration"]["progress"]["completed_gets"], 29);
        let banks = payload["routing_banks"].as_array().unwrap();
        assert_eq!(banks.len(), 14);
        assert!(banks.iter().all(|b| b["observed"] == true));
        for bank in banks {
            for entry in bank["entries"].as_array().unwrap() {
                assert_eq!(entry["source"]["status"], "observed_get");
                assert_eq!(
                    entry["source"]["device_epoch"],
                    snapshot.device_epoch.to_string()
                );
            }
        }
        assert_eq!(
            payload["stereo_link_readbacks"].as_object().unwrap().len(),
            5
        );
        assert_eq!(payload["reverb_readbacks"]["config"]["mixer_id"], 0);
        assert_eq!(
            payload["reverb_readbacks"]["returns"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(
            payload["reverb_readbacks"]["sends"]
                .as_array()
                .unwrap()
                .len(),
            33
        );
        for domain in [
            "routing",
            "links",
            "reverb_config",
            "reverb_returns",
            "reverb_sends",
        ] {
            assert_eq!(payload["state_authority"][domain], true);
        }
        assert_eq!(payload["state_authority"]["writes"], false);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
        assert_eq!(
            payload["mixers"][0]["sends"][0]["stereo_link"],
            serde_json::Value::Null
        );
        assert_eq!(
            payload["mixers"][1]["sends"][1]["stereo_link"]["record_index"],
            16
        );
        assert_eq!(
            payload["afx_channels"][4]["stereo_link"]["label"],
            "AFX2DAW 1 + AFX2DAW 2"
        );
        assert_eq!(
            payload["reverb_readbacks"]["sends"][1]["channel"]["routing_destination_uid"],
            "AFX_IN0CH1"
        );
        assert_eq!(
            payload["reverb_readbacks"]["sends"][16]["channel"]["routing_destination_uid"],
            "MIXER_IN0CH16"
        );
        assert!(payload["reverb_readbacks"]["sends"][17]["source"].is_null());
        assert_eq!(
            payload["reverb_readbacks"]["returns"][3]["channel"]["label"],
            "HEADPHONES 4"
        );
        // Explicit CLI test output can feed the real JS renderer without a browser.
        println!(
            "AC_UI_DTO_JSON:{}",
            serde_json::to_string(&payload).unwrap()
        );
    }

    #[test]
    fn expanded_read_dto_uses_actual_gets_and_clears_without_current_epoch() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/extended_hydration_stock_log_1.9.22.json"
        ))
        .unwrap();
        let mut reads = ac_ipc::ReadHydration {
            device_epoch: 7,
            ..Default::default()
        };
        for example in fixture["examples"].as_array().unwrap().iter().take(14) {
            reads.routing_banks.insert(
                example["ext3"].as_u64().unwrap() as u8,
                serde_json::from_value(example["value"]["bank_configs"].clone()).unwrap(),
            );
        }
        reads
            .stereo_links
            .insert("preamps".into(), vec![true, false]);
        reads.reverb_config = Some(
            [("mixer_id".into(), 0), ("predelay".into(), 9)]
                .into_iter()
                .collect(),
        );
        reads.reverb_returns = Some(vec![
            ac_ipc::ReverbReturn {
                level: 127,
                mute: true
            };
            4
        ]);
        reads.reverb_sends = Some(vec![
            ac_ipc::MixerRecord {
                level: 255,
                pan: 32,
                mute: false,
                solo: true
            };
            33
        ]);
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            hydrated: true,
            device_epoch: 7,
            read_hydration: Box::new(reads),
            ..Default::default()
        };
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(payload["preamp_links"], serde_json::json!([true, false]));
        assert_eq!(
            payload["stereo_link_readbacks"]["preamps"],
            payload["preamp_links"]
        );
        assert_eq!(payload["reverb_readbacks"]["config"]["predelay"], 9);
        assert_eq!(payload["reverb_readbacks"]["returns"][0]["mute"], true);
        assert_eq!(
            payload["reverb_readbacks"]["sends"]
                .as_array()
                .unwrap()
                .len(),
            33
        );
        let banks = payload["routing_banks"].as_array().unwrap();
        assert_eq!(banks.len(), 14);
        assert!(banks.iter().all(|b| b["observed"] == true));
        assert_eq!(
            banks[0]["entries"].as_array().unwrap().len(),
            4,
            "tail records are not physical destinations"
        );
        assert_eq!(banks[11]["entries"][0]["destination_uid"], "MIXER_IN1CH33");
        assert_eq!(banks[11]["entries"][0]["entry_index"], 0);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
        for (connected, epoch) in [(false, 7), (true, 8), (true, 0)] {
            snapshot.connected = connected;
            snapshot.device_epoch = epoch;
            let cleared =
                super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                    .unwrap();
            assert!(cleared["preamp_links"].is_null());
            assert_eq!(cleared["stereo_link_mappings"], serde_json::json!({}));
            assert!(cleared["reverb_readbacks"]["config"].is_null());
            assert!(cleared["reverb_readbacks"]["returns"].is_null());
            assert!(cleared["reverb_readbacks"]["sends"].is_null());
            assert!(cleared["routing_banks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|bank| bank["observed"] == false && bank["entries"] == serde_json::json!([])));
        }
    }

    #[test]
    fn captured_reconnect_gets_keep_every_value_with_logical_channel_identities() {
        let captured: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/captures/read-only-physical-reconnect-20261021T015323Z/after-snapshot.json"
        )).unwrap();
        let reads: ac_ipc::ReadHydration =
            serde_json::from_value(captured["read_hydration"].clone()).unwrap();
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: reads.device_epoch,
            transport_mode: "read_only".into(),
            read_hydration: Box::new(reads.clone()),
            ..Default::default()
        };
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        for bank in 0..4 {
            let records = payload["mixers"][bank]["sends"].as_array().unwrap();
            assert_eq!(records.len(), 33);
            for (index, record) in records.iter().enumerate() {
                let raw = &reads.mixers[&(bank as u8)][index];
                assert_eq!(record["record_index"], index);
                assert_eq!(record["level"], raw.level);
                assert_eq!(record["pan"], raw.pan);
                assert_eq!(record["mute"], raw.mute);
                assert_eq!(record["solo"], raw.solo);
                assert_eq!(record["channel"]["mixer_id"], bank);
            }
            assert_eq!(records[0]["channel"]["label"], "Master");
            assert_eq!(records[1]["channel"]["channel_index"], 0);
            assert_eq!(records[32]["channel"]["channel_index"], 31);
        }
        for (index, label) in [
            (0, "AFX 1"),
            (3, "AFX 4"),
            (4, "AFX2DAW 1"),
            (35, "AFX2DAW 32"),
        ] {
            assert_eq!(payload["afx_channels"][index]["strip_id"], index);
            assert_eq!(payload["afx_channels"][index]["ch_name"], label);
            assert_eq!(
                payload["afx_channels"][index]["slots"],
                serde_json::json!(reads.afx_strips[&(index as u8)])
            );
        }
        assert_eq!(payload["device"]["writes_enabled"], false);
        assert_eq!(payload["state_authority"]["writes"], false);
        snapshot.connected = false;
        let cleared =
            super::build_state_payload(snapshot, &mut super::DeviceState::default()).unwrap();
        assert!(cleared["mixers"].as_array().unwrap().is_empty());
        assert!(cleared["afx_channels"].as_array().unwrap().is_empty());
    }

    #[test]
    fn real_routing_startup_rpc_snapshot_renders_physical_source_labels() {
        // Actual GET-only startup snapshot, not reconstructed wire evidence.
        let snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!(
            "../../../devices/discrete4/captures/routing-startup-rpc-20261021T023944Z/ready-snapshot.json"
        )).unwrap();
        assert_eq!(snapshot.read_hydration.progress.completed_gets, 12);
        let payload =
            super::build_state_payload(snapshot, &mut super::DeviceState::default()).unwrap();
        for bank in 0..4 {
            for record in 1..=32 {
                assert!(payload["mixers"][bank]["sends"][record]["source"]["label"].is_string());
            }
            assert_eq!(
                payload["mixers"][bank]["sends"][1]["source"]["label"],
                "AFX OUT 1 ← PREAMP 1"
            );
        }
        for strip in 0..4 {
            assert_eq!(
                payload["afx_channels"][strip]["source"]["label"],
                format!("PREAMP {}", strip + 1)
            );
        }
        assert_eq!(payload["device"]["writes_enabled"], false);
        assert_eq!(payload["state_authority"]["writes"], false);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
    }

    #[test]
    fn routing_gets_label_sources_without_authorizing_the_patchbay_or_stale_epochs() {
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: 17,
            ..Default::default()
        };
        snapshot.read_hydration.device_epoch = 17;
        let captures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../devices/discrete4/captures/routing-get-verification-20261021T023139Z");
        for bank in 9..=13 {
            let value: serde_json::Value = serde_json::from_slice(
                &std::fs::read(captures.join(format!("{bank}-decoded.json"))).unwrap(),
            )
            .unwrap();
            snapshot.read_hydration.routing_banks.insert(
                bank,
                serde_json::from_value(value["bank_configs"].clone()).unwrap(),
            );
        }
        for bank in 0..4 {
            snapshot.read_hydration.mixers.insert(
                bank,
                vec![
                    ac_ipc::MixerRecord {
                        level: 42,
                        pan: 32,
                        mute: false,
                        solo: false
                    };
                    33
                ],
            );
        }
        for strip in [0, 3, 4, 35] {
            snapshot.read_hydration.afx_strips.insert(
                strip,
                vec![
                    ac_ipc::AfxSlotIdentity {
                        type_id: 0,
                        inst: 0
                    };
                    4
                ],
            );
        }
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        for bank in 0..4 {
            let sends = &payload["mixers"][bank]["sends"];
            assert!(sends[0]["source"].is_null());
            assert_eq!(sends[1]["source"]["label"], "AFX OUT 1 ← PREAMP 1");
            assert_eq!(sends[5]["source"]["label"], "COMPUTER PLAY 1");
            assert_eq!(sends[7]["source"]["label"], "SPDIF IN 1");
            assert_eq!(sends[9]["source"]["label"], "ADAT IN 1");
            assert_eq!(sends[32]["source"]["label"], "Mute");
            assert_eq!(sends[32]["level"], 42);
        }
        assert_eq!(payload["afx_channels"][0]["source"]["label"], "PREAMP 1");
        assert_eq!(payload["afx_channels"][1]["source"]["label"], "PREAMP 4");
        assert!(payload["afx_channels"][2]["source"].is_null());
        assert!(payload["afx_channels"][3]["source"].is_null());
        assert_eq!(payload["state_authority"]["channel_sources"], true);
        assert_eq!(payload["state_authority"]["routing"], false);
        assert!(payload["routing"].as_array().unwrap().is_empty());
        assert_eq!(payload["device"]["writes_enabled"], false);
        snapshot.read_hydration.routing_banks.remove(&11);
        let partial =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert!(partial["mixers"][1]["sends"][1]["source"].is_null());
        assert_eq!(
            partial["mixers"][0]["sends"][1]["source"]["source_uid"],
            "AFX_OUT0CH1"
        );
        for (connected, epoch) in [(false, 17), (true, 18)] {
            snapshot.connected = connected;
            snapshot.device_epoch = epoch;
            let stale =
                super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                    .unwrap();
            assert!(stale["mixers"].as_array().unwrap().is_empty());
            assert!(stale["afx_channels"].as_array().unwrap().is_empty());
            assert_eq!(stale["state_authority"]["channel_sources"], false);
        }
    }

    #[test]
    fn get_hydration_is_address_scoped_and_does_not_invent_afx_bypass_or_meters() {
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: 8,
            ..Default::default()
        };
        snapshot.read_hydration.device_epoch = 8;
        snapshot.read_hydration.mixers.insert(
            2,
            vec![
                ac_ipc::MixerRecord {
                    level: 17,
                    pan: 32,
                    mute: true,
                    solo: false,
                };
                33
            ],
        );
        snapshot.read_hydration.afx_strips.insert(
            35,
            vec![
                ac_ipc::AfxSlotIdentity {
                    type_id: 46,
                    inst: 2,
                };
                4
            ],
        );
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert!(payload["mixers"][0].is_null());
        assert_eq!(payload["mixers"][2]["sends"].as_array().unwrap().len(), 33);
        assert_eq!(payload["mixers"][2]["sends"][32]["level"], 17);
        assert_eq!(
            payload["mixers"][2]["sends"][0]["channel"]["role"],
            "master"
        );
        assert_eq!(
            payload["mixers"][2]["sends"][1]["channel"]["routing_destination_uid"],
            "MIXER_IN2CH33"
        );
        assert_eq!(payload["mixers"][2]["sends"][32]["record_index"], 32);
        assert_eq!(payload["afx_channels"][0]["strip_id"], 35);
        assert_eq!(payload["afx_channels"][0]["ch_name"], "AFX2DAW 32");
        assert_eq!(payload["afx_channels"][0]["channel"]["role"], "afx2daw");
        assert!(payload["afx_channels"][0]["slots"][0]
            .get("bypass")
            .is_none());
        assert!(payload["afx_channels"][0]["slots"][0]
            .get("meter_in")
            .is_none());
        assert_eq!(payload["state_authority"]["afx_available"], false);
        assert_eq!(payload["state_authority"]["writes"], false);
        // Same DTO must drop all old GET values on disconnect or epoch change.
        for (connected, epoch) in [(false, 8), (true, 9)] {
            snapshot.connected = connected;
            snapshot.device_epoch = epoch;
            let payload =
                super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                    .unwrap();
            assert!(payload["mixers"].as_array().unwrap().is_empty());
            assert!(payload["afx_channels"].as_array().unwrap().is_empty());
            assert_eq!(payload["state_authority"]["mixers"], false);
        }
    }

    #[test]
    fn availability_alone_never_authorizes_default_afx_slots() {
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: 8,
            ..Default::default()
        };
        snapshot.read_hydration.device_epoch = 8;
        snapshot.read_hydration.afx_available = Some(vec![ac_ipc::AfxInstanceCount {
            type_id: 46,
            count: 16,
        }]);
        let payload =
            super::build_state_payload(snapshot, &mut super::DeviceState::default()).unwrap();
        assert_eq!(payload["state_authority"]["afx_available"], true);
        assert_eq!(payload["state_authority"]["afx_order"], false);
        assert!(payload["afx_channels"].as_array().unwrap().is_empty());
        assert_eq!(payload["afx_available"][0]["count"], 16);
    }
    use super::*;

    #[test]
    fn partial_snapshot_does_not_authorize_unhydrated_domains() {
        let snapshot = ac_ipc::DaemonSnapshot::default();
        assert!(!domain_is_authoritative(&snapshot, "mixers"));
        assert!(!domain_is_authoritative(&snapshot, "routing"));
        assert!(!domain_is_authoritative(&snapshot, "afx_configs"));
    }

    #[test]
    fn cyclic_snapshot_authorizes_only_its_declared_domain() {
        let snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            hydrated: true,
            hydrated_domains: vec!["main_status_0x73".into()],
            ..Default::default()
        };
        assert!(domain_is_authoritative(&snapshot, "main_status"));
        assert!(!domain_is_authoritative(&snapshot, "mixers"));
    }

    #[test]
    fn daemon_json_conversion_preserves_nested_signed_schema_values() {
        let json = serde_json::json!({
            "preamp_gains": [-12, 0, 18, 24],
            "preamps": [{"phantom": 1, "type": 2}]
        });

        let converted = json_object_to_schema(&json).unwrap();

        assert_eq!(
            converted["preamp_gains"],
            ac_schema::Value::Array(vec![
                ac_schema::Value::Int(-12),
                ac_schema::Value::UInt(0),
                ac_schema::Value::UInt(18),
                ac_schema::Value::UInt(24),
            ])
        );
        let ac_schema::Value::Array(preamps) = &converted["preamps"] else {
            panic!("preamps should remain an array");
        };
        let ac_schema::Value::Object(preamp) = &preamps[0] else {
            panic!("preamp should remain an object");
        };
        assert_eq!(preamp["type"], ac_schema::Value::UInt(2));
    }

    #[test]
    fn native_ui_hides_and_guards_meter_simulation() {
        let bridge = include_str!("../ui/assets/device-bridge.js");
        let design = include_str!("../ui/console.html");

        assert!(bridge.contains("isNative: Boolean(invoke)"));
        assert!(bridge.contains("[data-od-id=\"btn-cyclic\"]"));
        assert!(design.contains("if(window.acDevice?.isNative)"));
    }

    #[test]
    fn native_ui_blocks_mock_surface_until_daemon_hydrates() {
        let bridge = include_str!("../ui/assets/device-bridge.js");

        assert!(bridge.contains("deviceBridgeGuard"));
        assert!(bridge.contains("device.hydration_state === 'qualified_write_baselines_hydrated'"));
        assert!(bridge.contains("device.writes_enabled"));
        assert!(bridge.contains("setNativeAvailability(false)"));
    }

    #[test]
    fn native_ui_rejects_unqualified_local_only_controls_before_mutation() {
        let design = include_str!("../ui/console.html");
        let afx = include_str!("../ui/assets/afx-native-renderer.js");

        assert!(design.contains("function failClosedNative"));
        assert!(design.contains("if(failClosedNative('Routing write'"));
        assert!(design.contains("if(failClosedNative('AFX load'"));
        assert!(design.contains("preampLinkForChannel(ch.id)"));
        assert!(design.contains("preampMicOwnsLink"));
        assert!(afx.contains("function rejectNativeAfxMutation"));
    }

    #[test]
    fn native_control_logs_do_not_claim_hardware_success() {
        let design = include_str!("../ui/console.html");

        assert!(design.contains("function controlLog"));
        assert!(design.contains("Control requested:"));
        assert!(!design.contains("EMU saved"));
    }

    #[test]
    fn native_controls_submit_proposals_without_mutating_observed_state_first() {
        let design = include_str!("../ui/console.html");

        assert!(design.contains("if(!window.acDevice?.isNative){ ch.phantom=phantom;"));
        assert!(design.contains("acDevice.setPrePhantom({...ch,phantom})"));
        assert!(design.contains("if(!window.acDevice?.isNative){ output.mute=mute;"));
        assert!(design.contains("acDevice.setOutputMute(i,{...output,mute})"));
        assert!(design.contains("if(!window.acDevice?.isNative) Object.assign(send,proposal)"));
    }

    #[test]
    fn native_snapshot_keeps_raw_gain_and_unobserved_surfaces_explicit() {
        let rust = include_str!("main.rs");
        let state = include_str!("state.rs");
        let bridge = include_str!("../ui/assets/device-bridge.js");
        let design = include_str!("../ui/console.html");

        assert!(rust.contains("\"gain_raw\": p.gain_raw"));
        assert!(!state.contains("gain_byte_to_db"));
        assert!(bridge.contains("window.state.routing = []"));
        assert!(bridge.contains("channel.gainRaw = Number(source.gain_raw"));
        assert!(design.contains("Waiting for current mic emulation state"));
        assert!(design.contains("preampControlReady(ch,'emu')"));
        assert!(design.contains("Observed 3-bit cyclic summary"));
    }

    #[test]
    fn mixer_bus_and_afx_assets_use_the_active_authoritative_paths() {
        let design = include_str!("../ui/console.html");
        let bridge = include_str!("../ui/assets/device-bridge.js");
        let afx = include_str!("../ui/assets/afx-native-renderer.js");

        assert!(design.contains("mixerId:state.focused_mixer"));
        assert!(bridge.contains("channel.mixerId ?? window.state?.focused_mixer"));
        assert!(!afx.contains("antelope-afx"));
        assert!(afx.contains("AfxFaceplates"));
    }

    #[test]
    fn afx_ui_uses_bytecode_derived_type_ids_and_complete_protocol_fields() {
        let design = include_str!("../ui/console.html");
        let renderer = include_str!("../ui/assets/afx-native-renderer.js");
        let protocol = include_str!("../ui/assets/afx-protocol-map.js");

        assert!(design.contains("assets/afx-protocol-map.js"));
        assert!(design.contains("sparse[effect.type_id]"));
        assert!(renderer.contains("control.parameterKey || control.id"));
        assert!(renderer.contains("protocolEffect(plugin)?.description"));
        assert!(protocol.contains("\"class_name\":\"Tape\""));
        assert!(protocol.contains("\"type_id\":46"));
        for field in [
            "input",
            "speed",
            "eq",
            "bias",
            "tape_type",
            "modulation",
            "hiss",
            "output",
            "meter_select",
            "linked",
        ] {
            assert!(protocol.contains(&format!("\"name\":\"{field}\"")));
        }
    }

    #[test]
    fn custom_console_controls_publish_slider_semantics_and_keyboard_support() {
        let design = include_str!("../ui/console.html");

        assert!(design.contains("setAttribute('role','slider')"));
        assert!(design.contains("e.key==='ArrowUp'"));
        assert!(design.contains("e.key==='Home'"));
        assert!(design.contains("e.key==='End'"));
    }

    #[test]
    fn active_console_exposes_every_required_work_surface() {
        let design = include_str!("../ui/console.html");

        for surface in ["inputs", "outputs", "mixers", "afx", "patchbay", "scenes"] {
            assert!(
                design.contains(&format!("data-tab=\"{surface}\"")),
                "missing navigation for {surface}"
            );
            assert!(
                design.contains(&format!("id=\"{surface}\"")),
                "missing surface for {surface}"
            );
        }
        assert!(design.contains("DEVICE NOT FOUND"));
        assert!(design.contains("ch.type==='adat'?`ADAT_IN0CH"));
        assert!(design.contains("ch.type==='spdif'?`SPDIF_IN0CH"));
    }

    #[test]
    fn scenes_surface_exposes_all_eight_device_presets_and_save_actions() {
        let design = include_str!("../ui/console.html");

        assert!(design.contains("Array.from({length:8}"));
        assert!(design.contains("saveScene"));
    }

    #[test]
    fn generic_schema_command_is_registered_and_exposed_to_the_active_bridge() {
        let rust = include_str!("main.rs");
        let bridge = include_str!("../ui/assets/device-bridge.js");
        let design = include_str!("../ui/console.html");

        assert!(rust.contains("fn set_named"));
        assert!(rust.contains("SetNamed is offline-only"));
        assert!(bridge.contains("SetNamed is offline-only; use a typed qualified intent"));
        assert!(bridge.contains("nativeReadReady"));
        assert!(bridge.contains("nativeWriteReady"));
        assert!(bridge.contains("state_authority"));
        assert!(design.contains("No authoritative mixer domain"));
    }

    #[test]
    fn fake_transport_state_payload_preserves_lifecycle_without_live_0x73() {
        use std::collections::BTreeMap;

        let mut fields = BTreeMap::new();
        fields.insert("id".into(), serde_json::json!(0));
        fields.insert("gain".into(), serde_json::json!(15));

        let readback = ac_ipc::ControlReadback {
            command: "set_adat_gain".into(),
            fields,
            device_epoch: 1,
            readback_revision: Some(1),
        };

        let mut cr_map = BTreeMap::new();
        cr_map.insert("set_adat_gain".into(), readback);

        let snapshot = DaemonSnapshot {
            connected: true,
            transport_mode: "fake_transport".into(),
            decoded_0x73: None, // no live cyclic report
            device_epoch: 1,
            control_readbacks: cr_map,
            ..Default::default()
        };

        let payload = build_state_payload(snapshot, &mut DeviceState::default()).unwrap();

        // Top-level lifecycle fields are preserved.
        assert_eq!(payload["transport_mode"], "fake_transport");
        assert_eq!(payload["device_epoch"], "1");

        // Readback entry survives serialization with its fields intact.
        let rb = &payload["control_readbacks"]["set_adat_gain"];
        assert_eq!(rb["fields"]["id"], 0);
        assert_eq!(rb["fields"]["gain"], 15);
        assert_eq!(rb["device_epoch"], "1");
        assert_eq!(rb["readback_revision"], 1);

        // Live-domain authority is NOT fabricated without a decoded_0x73 source.
        assert!(!payload["state_authority"]["main_status"].as_bool().unwrap());
        assert!(!payload["state_authority"]["preamps"].as_bool().unwrap());
    }

    // ── Integration: get_state with daemon_lifecycle decoration ────────────────

    /// When the daemon is connected and lifecycle reports "ready", the payload
    /// must include a `daemon_lifecycle` object alongside all existing fields.
    #[test]
    fn success_payload_includes_daemon_lifecycle() {
        let snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            hydrated: true,
            transport_mode: "fake_transport".into(),
            device_epoch: 1,
            control_readbacks: std::collections::BTreeMap::new(),
            ..Default::default()
        };
        let mut dev_state = state::DeviceState::default();
        let lifecycle = daemon_lifecycle::LifecycleStatus {
            phase: daemon_lifecycle::LifecyclePhase::Attached,
            ownership: Some(daemon_lifecycle::Ownership::Attached),
            restart_attempt: 0,
            error: None,
        };

        let payload = build_get_state_response(Some(snapshot), &mut dev_state, Some(&lifecycle))
            .expect("success path should return Ok");

        // Existing top-level contract preserved.
        assert!(payload["transport_mode"].is_string());
        assert!(payload["device_epoch"].is_string());
        assert!(payload["control_readbacks"].is_object());
        assert_eq!(payload["device"]["connected"], true);
        assert_eq!(payload["device"]["hydrated"], true);

        // New: daemon_lifecycle field present and typed.
        assert!(
            payload["daemon_lifecycle"].is_object(),
            "must have daemon_lifecycle"
        );
        assert_eq!(payload["daemon_lifecycle"]["phase"], "attached");
        assert_eq!(payload["daemon_lifecycle"]["ownership"], "attached");
    }

    /// When the daemon snapshot is unavailable (daemon not yet started or failed),
    /// `get_state` must still return a valid disconnected payload — NOT an error.
    /// The top-level contract fields must be present with correct zero-values.
    #[test]
    fn disconnected_payload_preserves_top_level_contract() {
        let mut dev_state = state::DeviceState::default();
        let lifecycle = daemon_lifecycle::LifecycleStatus {
            phase: daemon_lifecycle::LifecyclePhase::Failed,
            ownership: Some(daemon_lifecycle::Ownership::Owned),
            restart_attempt: 0,
            error: Some("spawn timed out".into()),
        };

        let payload = build_get_state_response(
            None::<ac_ipc::DaemonSnapshot>,
            &mut dev_state,
            Some(&lifecycle),
        )
        .expect("disconnected path should still return Ok(payload)");

        // All established top-level contract fields present.
        assert!(
            payload["transport_mode"].is_string(),
            "transport_mode must be present"
        );
        assert!(
            payload["device_epoch"].is_string(),
            "device_epoch must be present"
        );
        assert!(
            payload["control_readbacks"].is_object(),
            "control_readbacks must be present"
        );

        // Nested device.* reflects disconnected state.
        assert_eq!(payload["device"]["connected"], false);
        assert_eq!(payload["device"]["hydrated"], false);
        assert_eq!(payload["device"]["writes_enabled"], false);

        // daemon_lifecycle reports the failure.
        assert_eq!(payload["daemon_lifecycle"]["phase"], "failed");
        assert_eq!(payload["daemon_lifecycle"]["ownership"], "owned");
        assert_eq!(payload["daemon_lifecycle"]["error"], "spawn timed out");
    }

    /// When no lifecycle status is available (e.g. called before setup completes),
    /// the payload must be valid without a `daemon_lifecycle` field — backward-compatible.
    #[test]
    fn payload_without_lifecycle_is_backward_compatible() {
        let snapshot = ac_ipc::DaemonSnapshot::default();
        let mut dev_state = state::DeviceState::default();

        let payload =
            build_get_state_response(Some(snapshot), &mut dev_state, None).expect("should succeed");

        // All contract fields still present.
        assert!(payload["transport_mode"].is_string());
        assert!(payload["device_epoch"].is_string());
        assert!(payload["control_readbacks"].is_object());
        assert_eq!(payload["device"]["connected"], false);

        // No daemon_lifecycle key -- existing CDP mocks don't expect it.
        assert!(
            payload.get("daemon_lifecycle").is_none(),
            "without lifecycle status, daemon_lifecycle must be absent for backward compat"
        );
    }

    /// A stale DeviceState from a prior connected session must NOT leak into
    /// the disconnected fallback payload. The failure path uses a fresh
    /// local DeviceState::default() so no old values survive.
    #[test]
    fn stale_device_state_does_not_leak_into_disconnected_payload() {
        // Seed with non-default values that would be visible if they leaked.
        let mut dev_state = state::DeviceState {
            current_preset: 5,
            power_on: false, // default is true; seeding false proves no leak
            brightness: 87,  // default is 180
            usb_mode: 3,     // default is 0
            ..Default::default()
        };
        if !dev_state.preamps.is_empty() {
            dev_state.preamps[0].gain_raw = -20;
            dev_state.preamps[0].phantom = true;
        }

        let lifecycle = daemon_lifecycle::LifecycleStatus {
            phase: daemon_lifecycle::LifecyclePhase::Failed,
            ownership: Some(daemon_lifecycle::Ownership::Owned),
            restart_attempt: 1,
            error: Some("daemon exited".into()),
        };

        let payload = build_get_state_response(
            None::<ac_ipc::DaemonSnapshot>,
            &mut dev_state,
            Some(&lifecycle),
        )
        .expect("disconnected path should still return Ok(payload)");

        // Top-level contract preserved.
        assert!(payload["transport_mode"].is_string());
        assert!(payload["device_epoch"].is_string());
        assert!(payload["control_readbacks"].is_object());

        // Device block reflects disconnected defaults, NOT stale values.
        assert_eq!(payload["device"]["connected"], false);
        assert_eq!(payload["device"]["hydrated"], false);
        assert_eq!(payload["device"]["writes_enabled"], false);

        // Stale scalar fields must be reset to their fresh defaults.
        // (Grounded from state.rs DeviceState::default(): power_on=true, locked=true,
        //  sample_rate_idx=2, brightness=180, usb_mode=0, current_preset=0.)
        assert_eq!(
            payload["device"]["current_preset"], 0,
            "stale current_preset=5 must not leak"
        );
        assert_eq!(
            payload["device"]["power_on"], true,
            "must match DeviceState::default() (true), not stale false"
        );
        assert_eq!(
            payload["device"]["brightness"], 180,
            "stale brightness=87 must not leak; default is 180"
        );
        assert_eq!(
            payload["device"]["usb_mode"], 0,
            "stale usb_mode=3 must not leak"
        );

        // No authority domain may be true.
        for key in [
            "main_status",
            "preamps",
            "digital_gains",
            "outputs",
            "mixers",
            "routing",
            "afx",
            "scenes",
            "writes",
        ] {
            assert_eq!(
                payload["state_authority"][key], false,
                "authority[{key}] must be false when disconnected"
            );
        }

        // Family arrays must be empty (no stale gains/meters readable).
        assert_eq!(
            payload["preamps"].as_array().map(|a| a.len()).unwrap_or(0),
            0
        );
        assert_eq!(payload["adat"].as_array().map(|a| a.len()).unwrap_or(0), 0);
        assert_eq!(
            payload["volumes"].as_array().map(|a| a.len()).unwrap_or(0),
            0
        );
    }
}

// ─── Sidecar bundle configuration contract ──────────────────────────────────
#[cfg(test)]
mod sidecar_bundle_tests {
    use serde_json::Value;

    fn tauri_conf() -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json");
        let raw = std::fs::read_to_string(&path).expect("tauri.conf.json readable");
        serde_json::from_str(&raw).expect("valid JSON")
    }

    #[test]
    fn external_bins_include_owner_and_both_headless_renderers() {
        let conf = tauri_conf();
        let bins = conf["bundle"]["externalBin"]
            .as_array()
            .expect("bundle.externalBin must be an array");
        let bins_str: Vec<&str> = bins.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(
            bins_str,
            vec![
                "../../target/tauri-sidecars/anteloped-sidecar",
                "../../target/tauri-sidecars/ac-cabinet-renderer",
                "../../target/tauri-sidecars/ac-afx2daw-renderer"
            ],
            "the app must bundle the HID owner and both headless renderers"
        );
    }

    #[test]
    fn resources_map_includes_schema_at_expected_destination() {
        let conf = tauri_conf();
        let res = &conf["bundle"]["resources"];
        let obj = res
            .as_object()
            .expect("bundle.resources must be an object map");
        assert_eq!(
            obj.get("../../devices/discrete4/report_format.json")
                .and_then(|v| v.as_str()),
            Some("devices/discrete4/report_format.json"),
            "schema resource must map exact source to exact destination"
        );
        assert_eq!(
            obj.get("../../phase1-decomp/discrete4/resources/stock/lib/CabLibMac.dylib")
                .and_then(|v| v.as_str()),
            Some("cabinet/CabLibMac.dylib"),
            "the headless helper must receive the pinned stock DSP library"
        );
    }

    #[test]
    fn before_build_command_runs_prepare_script() {
        let conf = tauri_conf();
        let cmd = conf["build"]["beforeBuildCommand"]
            .as_str()
            .or_else(|| {
                conf["build"]["beforeBuildCommand"]
                    .as_object()
                    .and_then(|o| o.get("script"))
                    .and_then(|s| s.as_str())
            })
            .expect("build.beforeBuildCommand must be set");
        assert_eq!(
            cmd, "python3 ../tools/prepare_tauri_sidecar.py",
            "beforeBuildCommand must invoke the exact prepare script"
        );
    }

    #[test]
    fn mic_trim_get_dto_preserves_raw_values_and_clears_stale_epochs() {
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: 7,
            ..Default::default()
        };
        snapshot.read_hydration.device_epoch = 7;
        snapshot.read_hydration.mic_emulations = Some(vec![
            ac_ipc::MicEmulationRecord {
                target: 255,
                emu_model: 254,
                ch_swap: 253,
                pattern: 252
            };
            4
        ]);
        snapshot.read_hydration.trim_configs = Some(vec![ac_ipc::TrimConfig {
            trim_id: 1,
            control: 1,
            levels: vec![
                ac_ipc::TrimLevel {
                    whole: 6,
                    fract: 25
                };
                4
            ],
        }]);
        let payload =
            super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                .unwrap();
        assert_eq!(payload["mic_emulation_readbacks"][0]["ch_swap"], 253);
        assert_eq!(payload["trim_readbacks"][0]["trim_id"], 1);
        assert_eq!(payload["trim_readbacks"][0]["levels"][3]["fract"], 25);
        assert_eq!(payload["state_authority"]["mic_emulations"], true);
        assert_eq!(payload["state_authority"]["trim_configs"], true);
        assert_eq!(payload["state_authority"]["preamps"], false);
        assert_eq!(payload["state_authority"]["writes"], false);
        assert!(payload["control_readbacks"].as_object().unwrap().is_empty());
        for (connected, epoch) in [(false, 7), (true, 6)] {
            snapshot.connected = connected;
            snapshot.device_epoch = epoch;
            let cleared =
                super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                    .unwrap();
            assert!(cleared["mic_emulation_readbacks"].is_null());
            assert!(cleared["trim_readbacks"].is_null());
            assert_eq!(cleared["state_authority"]["mic_emulations"], false);
            assert_eq!(cleared["state_authority"]["trim_configs"], false);
        }
    }

    #[test]
    fn device_config_get_ui_dto_preserves_raw_words_without_promoting_controls_and_clears_stale_data(
    ) {
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: 7,
            ..Default::default()
        };
        snapshot.read_hydration.device_epoch = 7;
        snapshot.read_hydration.panning_law = Some(255);
        snapshot.read_hydration.daw_mode = Some(ac_ipc::DawModeReadback {
            enabled: u32::MAX,
            split_point: u32::MAX,
        });
        snapshot.read_hydration.feature_mask = Some(vec![255; 200]);
        let dto = super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
            .unwrap();
        assert_eq!(dto["device_config_readbacks"]["panning_law"], 255);
        assert_eq!(
            dto["device_config_readbacks"]["daw_mode"]["enabled"],
            u32::MAX
        );
        assert_eq!(
            dto["device_config_readbacks"]["feature_mask"]
                .as_array()
                .unwrap()
                .len(),
            200
        );
        for domain in ["panning_law_read", "daw_mode_read", "feature_mask_read"] {
            assert_eq!(dto["state_authority"][domain], true);
        }
        assert_eq!(dto["state_authority"]["writes"], false);
        assert!(dto["control_readbacks"].as_object().unwrap().is_empty());
        for (connected, epoch) in [(false, 7), (true, 8)] {
            snapshot.connected = connected;
            snapshot.device_epoch = epoch;
            let dto =
                super::build_state_payload(snapshot.clone(), &mut super::DeviceState::default())
                    .unwrap();
            for key in ["panning_law", "daw_mode", "feature_mask"] {
                assert!(dto["device_config_readbacks"][key].is_null());
            }
            for domain in ["panning_law_read", "daw_mode_read", "feature_mask_read"] {
                assert_eq!(dto["state_authority"][domain], false);
            }
        }
    }
}

#[cfg(test)]
mod stock_settings_dto_tests {
    #[test]
    fn live_oscillators_and_six_outputs_clear_when_authority_is_lost() {
        let osc = serde_json::json!({"freq_left":1,"freq_right":0,"level":2,"mute_left":1,"mute_right":0});
        let mut decoded = osc.clone();
        decoded["power_on"] = 0.into();
        decoded["monitor_trim"] = 6.into();
        decoded["volumes"] = serde_json::json!(vec![
            serde_json::json!({"volume":96,"mute":1,"dim_on":0});
            6
        ]);
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            hydrated: true,
            device_epoch: 7,
            hydrated_domains: vec!["main_status_0x73".into()],
            decoded_0x73: Some(decoded),
            ..Default::default()
        };
        let mut presentation = super::DeviceState::default();
        let dto = super::build_state_payload(snapshot.clone(), &mut presentation).unwrap();
        assert_eq!(dto["oscillator"], osc);
        assert_eq!(dto["device"]["power_on"], false);
        assert_eq!(dto["monitor_trim"], 6);
        assert_eq!(dto["volumes"].as_array().unwrap().len(), 6);
        assert_eq!(dto["volumes"][5]["name"], "Line Out");
        for connected in [true, false] {
            snapshot.connected = connected;
            snapshot.hydrated = false;
            let cleared = super::build_state_payload(snapshot.clone(), &mut presentation).unwrap();
            assert!(cleared["oscillator"].is_null());
            assert!(cleared["volumes"].as_array().unwrap().is_empty());
        }
    }
    #[test]
    fn clock_status_is_authoritative_and_clears_on_disconnect() {
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            hydrated: true,
            hydrated_domains: vec!["main_status_0x73".into()],
            decoded_0x73: Some(
                serde_json::json!({"base_index":1,"sync_source":5,"comp_present":1,"locked":0,"sync_freq_low":128,"sync_freq_mid":187,"sync_freq_hi":0}),
            ),
            ..Default::default()
        };
        let mut presentation = super::DeviceState::default();
        let dto = super::build_state_payload(snapshot.clone(), &mut presentation).unwrap();
        assert_eq!(dto["device"]["sample_rate_idx"], 1);
        assert_eq!(dto["clock_status"]["computer_present"], 1);
        assert_eq!(dto["clock_status"]["frequency_mid"], 187);
        snapshot.connected = false;
        let cleared = super::build_state_payload(snapshot, &mut presentation).unwrap();
        assert!(cleared["clock_status"].is_null());
    }

    #[test]
    fn afx_meter_payload_is_primary_owner_and_exact_epoch_only() {
        let epoch = 9_007_199_254_740_993;
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: epoch,
            transport_mode: "device_control".into(),
            afx_meters: Some(Box::new(
                serde_json::json!({"epoch":epoch.to_string(),"readings":[]}),
            )),
            ..Default::default()
        };
        snapshot.read_hydration.device_epoch = epoch;
        let mut presentation = super::DeviceState::default();
        let dto = super::build_state_payload(snapshot.clone(), &mut presentation).unwrap();
        assert_eq!(dto["afx_meters"]["epoch"], epoch.to_string());
        for fault in 0..4 {
            let mut invalid = snapshot.clone();
            match fault {
                0 => invalid.connected = false,
                1 => invalid.read_hydration.device_epoch = epoch - 1,
                2 => invalid.transport_mode = "live_write".into(),
                3 => invalid.read_hydration.fixture_origin = Some("offline".into()),
                _ => unreachable!(),
            }
            assert!(
                super::build_state_payload(invalid, &mut presentation).unwrap()["afx_meters"]
                    .is_null()
            );
        }
    }

    #[test]
    fn the_meter_poll_is_held_to_the_same_gates_as_a_full_state_read() {
        let epoch = 9_007_199_254_740_993;
        let snapshot = ac_ipc::MeterSnapshot {
            connected: true,
            hydrated: true,
            transport_mode: "device_control".into(),
            hydrated_domains: vec!["main_status_0x73".into()],
            decoded_0x73: Some(serde_json::json!({
                "pm_bank_src": [14],
                "peaks_preamp": [0, 30, 60, 60],
                "peaks_meters": vec![12; 16],
            })),
            afx_meters: Some(Box::new(
                serde_json::json!({"epoch":epoch.to_string(),"readings":[]}),
            )),
            device_epoch: epoch,
            read_hydration_epoch: epoch,
            fixture_origin: false,
        };
        let live = super::meter_payload(&snapshot);
        assert_eq!(live["device_epoch"], epoch.to_string());
        assert_eq!(live["main_status"], true);
        assert_eq!(live["metering"]["source"], 14);
        assert_eq!(live["preamp_meters"].as_array().unwrap().len(), 4);
        assert_eq!(live["afx_meters"]["epoch"], epoch.to_string());
        for fault in 0..4 {
            let mut invalid = snapshot.clone();
            match fault {
                0 => invalid.connected = false,
                1 => invalid.read_hydration_epoch = epoch - 1,
                2 => invalid.transport_mode = "live_write".into(),
                3 => invalid.fixture_origin = true,
                _ => unreachable!(),
            }
            assert!(super::meter_payload(&invalid)["afx_meters"].is_null());
        }
        let mut unhydrated = snapshot;
        unhydrated.hydrated_domains.clear();
        let dark = super::meter_payload(&unhydrated);
        assert_eq!(dark["main_status"], false);
        assert!(dark["metering"].is_null() && dark["preamp_meters"].is_null());
    }
}
