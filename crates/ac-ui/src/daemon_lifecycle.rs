//! App-managed daemon lifecycle supervisor.
//!
//! Separates Tauri path resolution from process ownership. The app either:
//! - **Attaches** to an already-running compatible daemon (never kills it), or
//! - **Spawns** its own daemon and owns its full lifecycle (spawn -> ready -> shutdown).
//!
//! This is the missing piece that makes the packaged app a true stock-panel
//! replacement: no manual `anteloped` startup required.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ac_ipc::close_quiescence::{
    Operation as CloseOperation, Phase as ClosePhase, Reply as CloseReply, Scope as CloseScope,
    Token as CloseToken,
};
use ac_ipc::retry_quiescence::{
    Operation as RetryOperation, Phase as RetryPhase, Reply as RetryReply, Token as RetryToken,
};
use ac_ipc::session_activity::Observation as SessionObservation;
use ac_ipc::{RpcMethod, RpcRequest, RpcResult};
use serde::Serialize;
use std::collections::VecDeque;
mod session_projection;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCloseOwnership {
    Owned,
    Attached,
    Absent,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionCloseCapture {
    pub ownership: SessionCloseOwnership,
    pub observation: Option<SessionObservation>,
    pub capture_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseStage {
    Local,
    UnknownBegin,
    Prepared,
    UnknownCommit,
    Committed,
    Completed,
}

#[derive(Clone)]
struct SessionCloseAttempt {
    local_request_id: String,
    ownership: SessionCloseOwnership,
    socket: PathBuf,
    identity: Option<SocketIdentity>,
    pid: Option<u32>,
    request_id: String,
    token: Option<CloseToken>,
    observation: Option<SessionObservation>,
    checkpoint_scope: Option<CloseScope>,
    projection: Option<serde_json::Value>,
    checkpoint_projection: Option<serde_json::Value>,
    capture_id: Option<String>,
    stage: CloseStage,
    invalidated: bool,
}

#[derive(Default)]
struct SessionCloseState {
    active: Option<SessionCloseAttempt>,
    cancelled: VecDeque<String>,
    // A late startup result must never replace/drop a child behind a close
    // proof. Retain it for explicit review instead of implicitly killing it.
    deferred_installs: Vec<DaemonSupervisor>,
}

#[cfg(test)]
struct RecoveryInProgress<'a>(&'a std::sync::atomic::AtomicBool);
#[cfg(test)]
impl Drop for RecoveryInProgress<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Typed probe result distinguishing "no daemon here" from "daemon present but broken".
#[derive(Debug)]
enum ProbeOutcome {
    /// A valid snapshot was returned -- the endpoint is ready and compatible.
    Ready,
    /// Connection refused / no listener / stale socket file -- safe to spawn.
    AbsentOrStale,
    /// A peer accepted the connection but responded with malformed/incompatible data.
    /// Spawning a new daemon here risks contending with the live external process.
    LiveButInvalid(String),
}

/// A startup failure must keep a live child installed. A timeout
/// or malformed endpoint is never authority to kill a partially started owner.
enum ConnectionStart {
    Ready(DaemonSupervisor),
    Failed(LifecycleError),
    Preserved(DaemonSupervisor, LifecycleError),
}

/// Typed, actionable error for UI display.
#[derive(Debug, Clone, PartialEq)]
pub enum LifecycleError {
    /// Socket never became reachable within the bounded wait.
    ReadinessTimeout { socket: PathBuf, waited_ms: u64 },
    /// Spawned daemon exited before becoming ready.
    PrematureExit { code: Option<i32> },
    /// Failed to spawn the daemon binary.
    SpawnFailed { reason: String },
    /// A live daemon responded but its response was incompatible or malformed.
    /// Fail-closed: we do NOT spawn a competing daemon over it.
    LiveButInvalid { socket: PathBuf, detail: String },
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadinessTimeout { socket, waited_ms } => write!(
                f,
                "daemon did not become ready at {} within {} ms",
                socket.display(),
                waited_ms
            ),
            Self::PrematureExit { code } => {
                write!(f, "daemon exited prematurely (code: {:?})", code)
            }
            Self::SpawnFailed { reason } => write!(f, "failed to spawn daemon: {}", reason),
            Self::LiveButInvalid { socket, detail } => write!(
                f,
                "daemon at {} is live but returned an incompatible response: {}",
                socket.display(),
                detail
            ),
        }
    }
}

impl std::error::Error for LifecycleError {}

/// Whether we own the daemon process or merely attached to an external one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    /// External daemon responded; we never started it and must never kill it.
    Attached,
    /// We spawned this daemon; we are responsible for its full lifecycle.
    Owned,
}

/// Configuration for connecting to / spawning the daemon.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub daemon_bin: PathBuf,
    pub schema_path: PathBuf,
    /// Extra arguments (e.g. `--fake-transport` for tests).
    pub extra_args: Vec<String>,
    /// Extra environment variables for a SPAWNED daemon only. Never applied
    /// when attaching to an external daemon. Carries the live-write
    /// authorization token: never persisted, retained in volatile app memory
    /// only while live-write mode is active (so an owned daemon can be
    /// restarted after a crash), and passed to the daemon through this child
    /// environment at exec.
    pub child_env: Vec<(String, String)>,
    /// Directory for the daemon's rotating diagnostics log (0600,
    /// size-bounded). `None` resolves to the default application-support
    /// path (or `AC_DAEMON_LOG_DIR` when set). Tests pin this per-config so
    /// parallel test daemons never write into the real user log.
    pub log_dir: Option<PathBuf>,
    /// How long to wait for a spawned daemon to become ready.
    pub readiness_timeout: Duration,
    /// How long to wait for a single probe IPC response.
    pub probe_timeout: Duration,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from(ac_ipc::DEFAULT_SOCKET_PATH),
            daemon_bin: PathBuf::from("anteloped"),
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: Vec::new(),
            child_env: Vec::new(),
            log_dir: None,
            readiness_timeout: Duration::from_secs(10),
            probe_timeout: Duration::from_millis(500),
        }
    }
}

// ─── Daemon diagnostics: bounded rotating log file ──────────────────────────
//
// spawn_owned previously discarded daemon output. Production routes the
// daemon's tracing (startup mode, serial, epoch, hydration failures,
// revocation reasons) into a private rotating file under the user's
// application-support directory so post-mortem debugging survives crashes.

/// Maximum log file size before rotation (1 MiB).
const DAEMON_LOG_MAX_BYTES: u64 = 1024 * 1024;

/// Resolve the daemon log directory: `AC_DAEMON_LOG_DIR` overrides (used by
/// tests); production uses the user's application-support directory. Test
/// builds never fall back to it, even when a fixture leaves `log_dir` unset.
fn daemon_log_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("AC_DAEMON_LOG_DIR") {
        return PathBuf::from(dir);
    }
    if cfg!(test) {
        return std::env::temp_dir().join(format!("ac-daemon-log-fallback-{}", std::process::id()));
    }
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("com.antelopecontrol.discrete4")
        .join("logs")
}

/// Open (creating with 0600) the daemon log inside `dir`, rotating the
/// existing file to `.1` first when it exceeds the size bound (one rotation
/// kept — bounded disk usage).
fn open_daemon_log_in(dir: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("anteloped.log");

    if let Ok(metadata) = std::fs::metadata(&path) {
        if metadata.len() > DAEMON_LOG_MAX_BYTES {
            let rotated = dir.join("anteloped.log.1");
            let _ = std::fs::remove_file(&rotated);
            let _ = std::fs::rename(&path, &rotated);
        }
    }

    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    // 0600: the log carries device serials and lifecycle detail — the log
    // is readable by its owning user only.
    let mut perms = file.metadata()?.permissions();
    perms.set_mode(0o600);
    file.set_permissions(perms)?;
    Ok(file)
}

/// Append one lifecycle diagnostics line (token-redacted; raw HID payloads
/// are never logged). Called app-side for activation and crash-recovery
/// events; the daemon's own output reaches the same file via stdio
/// redirection in `spawn_owned`.
fn append_log_line_in(dir: &Path, line: &str) {
    let redacted = line.replace(ac_device::LIVE_HID_TOKEN, "<REDACTED>");
    if let Ok(mut file) = open_daemon_log_in(dir) {
        let _ = writeln!(file, "{redacted}");
    }
}

/// The most recent `max_lines` non-empty log lines, oldest first (for
/// `get_recent_logs`).
fn recent_lines_in(dir: &Path, max_lines: usize) -> Vec<String> {
    let path = dir.join("anteloped.log");
    let Ok(content) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].iter().map(|line| line.to_string()).collect()
}

pub fn recent_daemon_log_lines(max_lines: usize) -> Vec<String> {
    recent_lines_in(&daemon_log_dir(), max_lines)
}

// ─────────────────────────────────────────────────────────────────────────────
// Typed shared lifecycle state (exposed via get_state)
// ─────────────────────────────────────────────────────────────────────────────

/// The current phase of the app-managed daemon lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecyclePhase {
    /// Background thread is connecting / spawning. UI should show "Starting".
    Starting,
    /// Attached to an externally-running compatible daemon.
    Attached,
    /// Spawned and ready -- fully operational.
    Running,
    /// Owned daemon died; bounded restart in progress.
    Recovering,
    /// Daemon failed to start or all restart attempts exhausted.
    Failed,
    /// Cleanly shut down (app exit path).
    Stopped,
}

impl std::fmt::Display for LifecyclePhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Starting => "starting",
            Self::Attached => "attached",
            Self::Running => "running",
            Self::Recovering => "recovering",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        };
        write!(f, "{s}")
    }
}

/// The outcome of a single bounded-recovery decision step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Budget remains and shutdown has not been requested: spawn another attempt.
    Retry,
    /// Retry budget exhausted: transition to `Failed`.
    GiveUp,
    /// Shutdown was requested during recovery: stop retrying, do not respawn.
    Cancelled,
}

/// Pure, time-free bounded-recovery policy. Decides what to do given how many
/// retries have already been consumed and whether shutdown has begun. Keeping
/// this free of threads/sleeps makes the retry state machine deterministically
/// unit-testable; the supervisor supplies the actual backoff when it acts on it.
#[derive(Debug, Clone, Copy)]
pub struct RecoveryPolicy {
    /// Maximum number of restart attempts after a crash before failing closed.
    pub max_attempts: u8,
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        // Bounded by design: a few quick retries, then surface `Failed` rather
        // than looping forever against a daemon that keeps dying.
        Self { max_attempts: 3 }
    }
}

/// The decision produced by [`RecoveryPolicy::decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryDecision {
    /// Lifecycle phase to publish for this step (`Recovering`, `Failed`, or
    /// `Stopped` when cancelled).
    pub phase: LifecyclePhase,
    /// What the supervisor should do next.
    pub action: RecoveryAction,
    /// 1-based attempt number this decision corresponds to (the upcoming retry,
    /// or the final exhausted count when giving up).
    pub attempt: u8,
}

impl RecoveryPolicy {
    /// Decide the next recovery step. `attempts_used` is how many restarts have
    /// already been spent; `shutdown` is whether app-exit has begun.
    pub fn decide(&self, attempts_used: u8, shutdown: bool) -> RecoveryDecision {
        if shutdown {
            return RecoveryDecision {
                phase: LifecyclePhase::Stopped,
                action: RecoveryAction::Cancelled,
                attempt: attempts_used,
            };
        }
        if attempts_used < self.max_attempts {
            RecoveryDecision {
                phase: LifecyclePhase::Recovering,
                action: RecoveryAction::Retry,
                attempt: attempts_used + 1,
            }
        } else {
            RecoveryDecision {
                phase: LifecyclePhase::Failed,
                action: RecoveryAction::GiveUp,
                attempt: self.max_attempts,
            }
        }
    }
}

/// Why a single restart attempt did not produce a healthy owned daemon.
#[derive(Debug)]
pub enum RecoveryRestartError {
    /// A compatible external daemon was discovered during recovery; ownership
    /// must become `Attached` (we no longer own the process we're talking to).
    Attached,
    /// A spawned child remains live but readiness is unconfirmed. Retain it
    /// and stop this recovery incident rather than spending another spawn.
    Preserved(String),
    /// Generic failure (spawn failed, readiness timeout, live-but-invalid IPC).
    Failed(String),
}

impl From<&str> for RecoveryRestartError {
    fn from(s: &str) -> Self {
        Self::Failed(s.to_string())
    }
}

impl From<String> for RecoveryRestartError {
    fn from(s: String) -> Self {
        Self::Failed(s)
    }
}

/// Pure outcome of a single crash-monitor poll tick (time-free, no I/O).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorPollDecision {
    /// No action this tick: child still alive, or an attached supervisor we never restart.
    Skip,
    /// An owned daemon exited unexpectedly — invoke recovery exactly once.
    Recover,
    /// Shutdown was requested — stop monitoring; do not recover.
    Stop,
}

/// Snapshot of lifecycle state for `get_state` exposure.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct LifecycleStatus {
    pub phase: LifecyclePhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ownership: Option<Ownership>,
    pub restart_attempt: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for LifecycleStatus {
    fn default() -> Self {
        Self {
            phase: LifecyclePhase::Starting,
            ownership: None,
            restart_attempt: 0,
            error: None,
        }
    }
}

/// Shared mutable runtime held in Tauri-managed `AppState`.
/// The supervisor (if any) is kept behind a Mutex so the background thread
/// can install it after the window has opened.
pub struct LifecycleRuntime {
    /// Swappable spawn configuration. The app starts encode-only; the guarded
    /// live-write activation swaps this so BOTH the initial restart and every
    /// later bounded crash recovery respawn the daemon with the same
    /// `--live-write` args and authorization env. The token is never
    /// persisted — it lives in volatile process memory only while
    /// live-write mode is active.
    config: Mutex<DaemonConfig>,
    supervisor: Mutex<Option<DaemonSupervisor>>,
    status: Mutex<LifecycleStatus>,
    /// Terminal shutdown flag. Set once by `shutdown()` (app exit) BEFORE the
    /// supervisor mutex is taken; observed under the status mutex by
    /// `set_status()` and under the supervisor mutex by `install_supervisor()`.
    /// This closes the startup-vs-exit race where the background setup thread
    /// finishes `connect()`/`set_status()` after `RunEvent::Exit` has run.
    shutdown_requested: std::sync::atomic::AtomicBool,
    /// Join handle for the background daemon-startup thread, retained so
    /// `shutdown()` can join it AFTER publishing the terminal flag. Without
    /// this, a process exiting while that thread still owns a newly spawned
    /// child could orphan the daemon (Rust does not join threads at exit).
    /// The connect/readiness path is bounded, so the join stays bounded.
    setup_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Bounded-retry policy applied when an owned daemon crashes. Held as a value
    /// (Copy) so it is cheap to read under the status lock; injectable so tests can
    /// exercise budget exhaustion without real sleeps or processes.
    recovery_policy: RecoveryPolicy,
    /// Join handle for the background crash-monitor thread. Retained so
    /// `shutdown()` can join it deterministically (no detached threads).
    monitor_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Prevents concurrent recovery invocations from multiple monitor ticks or
    /// a race between the monitor and a manual trigger. Acquired under its own
    /// mutex (never held across the supervisor/status locks).
    recovery_gate: Mutex<()>,
    /// Volatile proof correlation retained when an acknowledgement is lost.
    /// A later explicit retry may query only this exact child/endpoint attempt.
    pending_retry: Mutex<Option<PendingRetry>>,
    session_close: Mutex<SessionCloseState>,
    recovery_in_progress: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for LifecycleRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LifecycleRuntime").finish_non_exhaustive()
    }
}

impl LifecycleRuntime {
    pub fn new(config: DaemonConfig) -> Self {
        Self {
            config: Mutex::new(config),
            supervisor: Mutex::new(None),
            status: Mutex::new(LifecycleStatus::default()),
            shutdown_requested: std::sync::atomic::AtomicBool::new(false),
            setup_thread: Mutex::new(None),
            recovery_policy: RecoveryPolicy::default(),
            monitor_thread: Mutex::new(None),
            recovery_gate: Mutex::new(()),
            pending_retry: Mutex::new(None),
            session_close: Mutex::new(SessionCloseState::default()),
            recovery_in_progress: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Test-only constructor with an explicit retry budget. Production uses
    /// [`Self::new`] (which applies [`RecoveryPolicy::default()`]) so the bound
    /// is a documented constant rather than an accidental zero.
    #[cfg(test)]
    fn new_with_recovery_policy(config: DaemonConfig, policy: RecoveryPolicy) -> Self {
        let mut rt = Self::new(config);
        rt.recovery_policy = policy;
        rt
    }

    /// Current lifecycle status snapshot (for `get_state`).
    pub fn status(&self) -> LifecycleStatus {
        self.status.lock().expect("lifecycle status mutex").clone()
    }

    /// Set the phase and optional error without touching the supervisor.
    /// After terminal shutdown, every non-`Stopped` transition is refused so a
    /// late background-thread write cannot resurrect the lifecycle. The flag
    /// check happens UNDER the status mutex for a clean linearization point.
    pub fn set_status(&self, phase: LifecyclePhase, error: Option<String>) {
        let mut s = self.status.lock().expect("lifecycle status mutex");
        if phase != LifecyclePhase::Stopped
            && self
                .shutdown_requested
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        s.phase = phase;
        s.error = error;
    }

    /// Install a ready or retained unconfirmed startup. A late live owned
    /// child is retained for review; readiness is never authority to stop it.
    pub fn install_supervisor(&self, mut sup: DaemonSupervisor) {
        let ownership = sup.ownership();
        let startup_error = sup.startup_error.clone();
        let mut close = self.session_close.lock().expect("session close mutex");
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            if sup.live_owned_child() {
                sup.startup_error.get_or_insert_with(|| "Startup completed during shutdown; explicit same-child readiness verification is required".into());
                if let Some(active) = close.active.as_mut() {
                    active.invalidated = true;
                }
                let mut slot = self.supervisor.lock().expect("supervisor mutex");
                if slot
                    .as_ref()
                    .is_none_or(|current| current.shut_down && current.child.is_none())
                {
                    *slot = Some(sup);
                } else {
                    close.deferred_installs.push(sup);
                }
                let mut status = self.status.lock().expect("lifecycle status mutex");
                status.phase = LifecyclePhase::Failed;
                status.error = Some("A live startup arrived during shutdown; child retained; idle stop authority is required".into());
            } else {
                drop(close);
                sup.shutdown(); // known-dead cleanup; attached peer untouched
            }
            return;
        }
        if let Some(active) = close.active.as_mut() {
            active.invalidated = true;
            close.deferred_installs.push(sup);
            return;
        }
        let mut slot = self.supervisor.lock().expect("daemon supervisor mutex");
        if slot.as_mut().is_some_and(|current| {
            current.live_owned_child()
                && current.child.as_ref().map(Child::id) != sup.child.as_ref().map(Child::id)
        }) {
            close.deferred_installs.push(sup);
            drop(slot);
            drop(close);
            self.set_status(LifecyclePhase::Failed, Some("Another live owned startup is already installed; both supervisors retained; no process was stopped".into()));
            return;
        }
        *slot = Some(sup);
        drop(slot);
        drop(close);
        if let Some(error) = startup_error {
            self.set_status(LifecyclePhase::Failed, Some(format!("Daemon startup is unconfirmed: {error}; live child retained; retry verifies readiness without restarting")));
        } else {
            self.connected_status(ownership);
        }
    }

    fn connected_status(&self, ownership: Ownership) {
        let mut status = self.status.lock().expect("lifecycle status mutex");
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        status.phase = match ownership {
            Ownership::Attached => LifecyclePhase::Attached,
            Ownership::Owned => LifecyclePhase::Running,
        };
        status.ownership = Some(ownership);
        status.restart_attempt = 0;
        status.error = None;
    }

    fn transition(&self) -> Result<MutexGuard<'_, ()>, String> {
        let gate = self.recovery_gate.try_lock().map_err(|_| {
            "A daemon connection change is already in progress; wait before retrying".to_string()
        })?;
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("Application is shutting down; connection retry refused".into());
        }
        let close = self.session_close.lock().expect("session close mutex");
        if close.active.is_some()
            || !close.deferred_installs.is_empty()
            || self
                .recovery_in_progress
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(
                "A session close is pending; cancel it before changing the daemon connection"
                    .into(),
            );
        }
        Ok(gate)
    }

    fn close_transition(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.recovery_gate.try_lock().map_err(|_| "A daemon connection or session save is still in progress; keep the app open and retry".into())
    }

    fn close_attempt(&self, id: &str) -> Result<SessionCloseAttempt, String> {
        let state = self.session_close.lock().expect("session close mutex");
        let active = state
            .active
            .as_ref()
            .filter(|a| a.local_request_id == id)
            .ok_or("This session close is no longer active")?;
        if active.invalidated || !state.deferred_installs.is_empty() {
            return Err(
                "Daemon installation changed during closing; all processes are preserved".into(),
            );
        }
        Ok(active.clone())
    }

    fn store_close_attempt(&self, attempt: SessionCloseAttempt) -> Result<(), String> {
        let mut state = self.session_close.lock().expect("session close mutex");
        let current = state
            .active
            .as_ref()
            .filter(|a| a.local_request_id == attempt.local_request_id)
            .ok_or("This session close is no longer active")?;
        if current.invalidated || !state.deferred_installs.is_empty() {
            return Err(
                "Daemon installation changed during closing; all processes are preserved".into(),
            );
        }
        state.active = Some(attempt);
        Ok(())
    }

    fn validate_local_close_id(id: &str) -> Result<(), String> {
        if id.is_empty() || id.len() > 200 || id.contains('\0') {
            return Err("Invalid local session close identity".into());
        }
        Ok(())
    }

    fn new_close_session(&self, id: &str) -> Result<(), String> {
        Self::validate_local_close_id(id)?;
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("Application close is already complete".into());
        }
        if matches!(
            self.status().phase,
            LifecyclePhase::Starting | LifecyclePhase::Recovering
        ) || self
            .recovery_in_progress
            .load(std::sync::atomic::Ordering::Acquire)
            || self
                .setup_thread
                .lock()
                .expect("setup thread mutex")
                .as_ref()
                .is_some_and(|worker| !worker.is_finished())
        {
            return Err(
                "The daemon is still starting or recovering; keep the app open until it settles"
                    .into(),
            );
        }
        let socket = self.socket_path();
        let mut state = self.session_close.lock().expect("session close mutex");
        if state.cancelled.iter().any(|cancelled| cancelled == id) {
            return Err("This session close was cancelled".into());
        }
        if let Some(active) = &state.active {
            return if active.local_request_id == id {
                Ok(())
            } else {
                Err("Another session close is already active".into())
            };
        }
        if !state.deferred_installs.is_empty() {
            return Err(
                "An unreviewed daemon installation is retained; closing is unavailable".into(),
            );
        }
        let mut supervisors = self.supervisor.lock().expect("daemon supervisor mutex");
        let (ownership, identity, pid) = match supervisors.as_mut() {
            Some(sup) if sup.ownership == Ownership::Attached => {
                (SessionCloseOwnership::Attached, None, None)
            }
            Some(sup) => {
                let exited = match sup.child.as_mut() {
                    Some(child) => child
                        .try_wait()
                        .map_err(|e| format!("Owned daemon exit state is unknown: {e}"))?
                        .is_some(),
                    None if sup.shut_down || socket_identity(&socket)?.is_none() => true,
                    None => return Err("Owned daemon Child identity is unavailable while its endpoint exists; process preserved".into()),
                };
                if exited {
                    (
                        SessionCloseOwnership::Absent,
                        sup.owned_socket,
                        sup.child.as_ref().map(Child::id),
                    )
                } else {
                    if sup.socket_path != socket
                        || sup.owned_socket.is_none()
                        || socket_identity(&socket)? != sup.owned_socket
                    {
                        return Err("Owned daemon endpoint identity is unknown or replaced; child and endpoint preserved".into());
                    }
                    (
                        SessionCloseOwnership::Owned,
                        sup.owned_socket,
                        sup.child.as_ref().map(Child::id),
                    )
                }
            }
            None => {
                if socket_identity(&socket)?.is_some() {
                    return Err("Daemon endpoint is present without confirmed lifecycle ownership; existing peer preserved".into());
                }
                (SessionCloseOwnership::Absent, None, None)
            }
        };
        state.active = Some(SessionCloseAttempt {
            local_request_id: id.into(),
            ownership,
            socket,
            identity,
            pid,
            request_id: String::new(),
            token: None,
            observation: None,
            checkpoint_scope: None,
            projection: None,
            checkpoint_projection: None,
            capture_id: None,
            stage: CloseStage::Local,
            invalidated: false,
        });
        Ok(())
    }

    fn same_close_peer(&self, attempt: &SessionCloseAttempt) -> Result<(), String> {
        self.close_attempt(&attempt.local_request_id)?;
        if attempt.ownership != SessionCloseOwnership::Owned
            || !self.same_retry_peer(
                &attempt.socket,
                attempt.identity.ok_or("Close endpoint identity missing")?,
                attempt.pid.ok_or("Close child identity missing")?,
            )
        {
            return Err(
                "Owned daemon identity changed during closing; child and endpoint preserved".into(),
            );
        }
        Ok(())
    }

    fn close_status(&self, id: &str, deadline: Instant) -> Result<CloseReply, String> {
        let attempt = self.close_attempt(id)?;
        self.same_close_peer(&attempt)?;
        let reply = close_quiescence_call(
            &attempt.socket,
            CloseOperation::Status {
                request_id: attempt.request_id.clone(),
            },
            deadline,
        )
        .map_err(|e| format!("Session close outcome remains unconfirmed: {e}; child preserved"))?;
        self.same_close_peer(&attempt)?;
        validate_close_reply(&reply, None, &attempt)?;
        Ok(reply)
    }

    fn resolve_close_attempt(
        &self,
        id: &str,
        deadline: Instant,
    ) -> Result<SessionCloseAttempt, String> {
        let mut attempt = self.close_attempt(id)?;
        if matches!(
            attempt.stage,
            CloseStage::UnknownBegin
                | CloseStage::UnknownCommit
                | CloseStage::Prepared
                | CloseStage::Committed
        ) {
            let reply = self.close_status(id, deadline)?;
            match reply.phase {
                ClosePhase::Prepared => {
                    attempt.token = reply.token;
                    attempt.observation = reply.observation;
                    attempt.stage = CloseStage::Prepared;
                    attempt.capture_id = attempt
                        .token
                        .as_ref()
                        .map(|token| token.reservation_id.clone());
                    if attempt.projection.is_none() {
                        attempt.projection = attempt.observation.as_ref().and_then(|observation| {
                            session_projection::persisted(observation).ok()
                        });
                    }
                }
                ClosePhase::Committed => {
                    if attempt.token.is_none() || attempt.stage == CloseStage::UnknownBegin {
                        return Err("Unexpected committed close state without the original token; child preserved".into());
                    }
                    attempt.stage = CloseStage::Committed;
                }
                ClosePhase::Expired | ClosePhase::Aborted => {
                    attempt.token = None;
                    attempt.request_id.clear();
                    attempt.stage = CloseStage::Local;
                }
                ClosePhase::Absent => return Err(
                    "The previous close outcome is unknown; correlated attempt and child preserved"
                        .into(),
                ),
            }
            self.store_close_attempt(attempt.clone())?;
        }
        Ok(attempt)
    }

    fn prepare_close_locked(
        &self,
        id: &str,
        expected: Option<&CloseScope>,
        deadline: Instant,
    ) -> Result<SessionCloseCapture, String> {
        self.new_close_session(id)?;
        let mut attempt = self.resolve_close_attempt(id, deadline)?;
        if attempt.stage == CloseStage::Completed || attempt.stage == CloseStage::Committed {
            return Err("This daemon close is committed and cannot create a new checkpoint".into());
        }
        if attempt.ownership == SessionCloseOwnership::Absent {
            return Ok(SessionCloseCapture {
                ownership: attempt.ownership,
                observation: None,
                capture_id: None,
            });
        }
        if attempt.ownership == SessionCloseOwnership::Attached {
            attempt.observation = cached_session_observation(&attempt.socket, deadline).ok();
            attempt.capture_id = if attempt.observation.is_some() {
                Some(new_retry_request_id()?)
            } else {
                None
            };
            if attempt.projection.is_none() {
                attempt.projection = attempt
                    .observation
                    .as_ref()
                    .and_then(|observation| session_projection::persisted(observation).ok());
            }
            let capture = SessionCloseCapture {
                ownership: attempt.ownership,
                observation: attempt.observation.clone(),
                capture_id: attempt.capture_id.clone(),
            };
            self.store_close_attempt(attempt)?;
            return Ok(capture);
        }
        self.same_close_peer(&attempt)?;
        if attempt.stage == CloseStage::Prepared {
            let observation = attempt
                .observation
                .as_ref()
                .ok_or("Prepared close omitted its observation")?;
            if expected.is_some_and(|expected| !expected.matches(observation)) {
                return Err("Device state changed since the saved recovery; create a new checkpoint or explicitly discard".into());
            }
            return Ok(SessionCloseCapture {
                ownership: attempt.ownership,
                observation: Some(observation.clone()),
                capture_id: attempt.capture_id.clone(),
            });
        }
        let observation = cached_session_observation(&attempt.socket, deadline)?;
        let scope = CloseScope::from_observation(&observation);
        scope.validate()?;
        if expected.is_some_and(|expected| expected != &scope) {
            return Err("Device state changed since the saved recovery; create a new checkpoint or explicitly discard".into());
        }
        self.same_close_peer(&attempt)?;
        attempt.request_id = new_retry_request_id()?;
        attempt.token = None;
        attempt.stage = CloseStage::UnknownBegin;
        attempt.observation = Some(observation);
        self.store_close_attempt(attempt.clone())?;
        let begin = close_quiescence_call(
            &attempt.socket,
            CloseOperation::Begin {
                request_id: attempt.request_id.clone(),
                expected: scope,
            },
            deadline,
        );
        let reply = match begin {
            Err(RetryCallError::Transport(_)) => self.close_status(id, deadline)?,
            Err(RetryCallError::Refused(error)) => {
                attempt.request_id.clear();
                attempt.stage = CloseStage::Local;
                self.store_close_attempt(attempt)?;
                return Err(format!(
                    "Daemon close preparation refused: {error}; child preserved"
                ));
            }
            Err(error) => {
                return Err(format!(
                    "Daemon close preparation is unconfirmed: {error}; child preserved"
                ))
            }
            Ok(reply) => reply,
        };
        self.same_close_peer(&attempt)?;
        validate_close_reply(&reply, Some(ClosePhase::Prepared), &attempt)?;
        attempt.token = reply.token;
        attempt.observation = reply.observation;
        attempt.stage = CloseStage::Prepared;
        attempt.capture_id = attempt
            .token
            .as_ref()
            .map(|token| token.reservation_id.clone());
        if attempt.projection.is_none() {
            attempt.projection = attempt
                .observation
                .as_ref()
                .and_then(|observation| session_projection::persisted(observation).ok());
        }
        let capture = SessionCloseCapture {
            ownership: attempt.ownership,
            observation: attempt.observation.clone(),
            capture_id: attempt.capture_id.clone(),
        };
        self.store_close_attempt(attempt)?;
        Ok(capture)
    }

    /// A short remote reservation surrounds observation and durable save only.
    /// The local request marker survives release while the user reviews choices.
    pub fn prepare_session_checkpoint(&self, id: &str) -> Result<SessionCloseCapture, String> {
        let _transition = self.close_transition()?;
        let capture =
            self.prepare_close_locked(id, None, Instant::now() + Duration::from_secs(3))?;
        // An explicit new UI capture becomes the clean-path reference. An
        // internal final Begin must retain that reference to detect changes.
        let mut attempt = self.close_attempt(id)?;
        attempt.projection = capture
            .observation
            .as_ref()
            .and_then(|observation| session_projection::persisted(observation).ok());
        self.store_close_attempt(attempt)?;
        Ok(capture)
    }

    fn abort_close_locked(
        &self,
        id: &str,
        expected: Option<&CloseToken>,
        deadline: Instant,
    ) -> Result<(), String> {
        if matches!(
            self.close_attempt(id)?.stage,
            CloseStage::Committed | CloseStage::UnknownCommit | CloseStage::Completed
        ) {
            return Err(
                "Committed or unconfirmed commit state cannot be reopened; child preserved".into(),
            );
        }
        let mut attempt = self.resolve_close_attempt(id, deadline)?;
        if attempt.stage == CloseStage::Local {
            return Ok(());
        }
        if attempt.stage != CloseStage::Prepared {
            return Err("A committed or unknown close cannot be cancelled; child preserved".into());
        }
        let token = attempt
            .token
            .as_ref()
            .ok_or("Prepared close token missing")?;
        if expected.is_some_and(|expected| expected != token) {
            return Err("Checkpoint reservation changed while saving; child preserved".into());
        }
        self.same_close_peer(&attempt)?;
        let reply = close_quiescence_call(
            &attempt.socket,
            CloseOperation::Abort {
                token: token.clone(),
            },
            deadline,
        )
        .map_err(|e| {
            format!("Close release is unconfirmed: {e}; correlated reservation retained")
        })?;
        self.same_close_peer(&attempt)?;
        validate_close_reply(&reply, None, &attempt)?;
        if !matches!(reply.phase, ClosePhase::Aborted | ClosePhase::Expired) {
            return Err("Daemon did not confirm release of the close reservation".into());
        }
        attempt.token = None;
        attempt.request_id.clear();
        attempt.stage = CloseStage::Local;
        self.store_close_attempt(attempt)
    }

    #[allow(dead_code)] // Compatibility helper; production must echo the captured identity.
    pub fn with_session_checkpoint<T>(
        &self,
        id: &str,
        expected: &CloseScope,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let capture = self
            .close_attempt(id)?
            .capture_id
            .ok_or("Prepared checkpoint identity missing")?;
        self.with_session_checkpoint_capture(id, expected, &capture, action)
    }

    pub fn with_session_checkpoint_capture<T>(
        &self,
        id: &str,
        expected: &CloseScope,
        capture_id: &str,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let _transition = self.close_transition()?;
        expected.validate()?;
        let attempt = self.resolve_close_attempt(id, Instant::now() + Duration::from_secs(3))?;
        let observation = attempt
            .observation
            .as_ref()
            .ok_or("No current session observation is available for recovery")?;
        if attempt.capture_id.as_deref() != Some(capture_id)
            || !expected.matches(observation)
            || (attempt.ownership == SessionCloseOwnership::Owned
                && attempt.stage != CloseStage::Prepared)
        {
            return Err("The exact checkpoint reservation is no longer prepared".into());
        }
        let token = attempt.token.clone();
        if expected.activity.unsettled_mutations != 0
            || expected.activity.uncertain_since_revision.is_some()
        {
            if attempt.ownership == SessionCloseOwnership::Owned {
                let _ = self.abort_close_locked(
                    id,
                    token.as_ref(),
                    Instant::now() + Duration::from_secs(3),
                );
            }
            return Err("Unsettled or unconfirmed device changes cannot create a trusted recovery checkpoint".into());
        }
        let projection = match session_projection::persisted(observation) {
            Ok(projection) => projection,
            Err(error) => {
                if attempt.ownership == SessionCloseOwnership::Owned {
                    let _ = self.abort_close_locked(
                        id,
                        token.as_ref(),
                        Instant::now() + Duration::from_secs(3),
                    );
                }
                return Err(error);
            }
        };
        let value = match action() {
            Ok(value) => value,
            Err(error) => {
                if attempt.ownership == SessionCloseOwnership::Owned {
                    let _ = self.abort_close_locked(
                        id,
                        token.as_ref(),
                        Instant::now() + Duration::from_secs(3),
                    );
                }
                return Err(error);
            }
        };
        let current = self.close_attempt(id)?;
        if current.token != token || current.capture_id.as_deref() != Some(capture_id) {
            return Err("Checkpoint reservation changed during durable save".into());
        }
        if attempt.ownership == SessionCloseOwnership::Owned {
            let deadline = Instant::now() + Duration::from_secs(3);
            let status = self.close_status(id, deadline)?;
            validate_close_reply(&status, Some(ClosePhase::Prepared), &attempt)?;
            self.abort_close_locked(id, token.as_ref(), deadline)?;
        } else if attempt.ownership == SessionCloseOwnership::Attached {
            let fresh = cached_session_observation(
                &attempt.socket,
                Instant::now() + Duration::from_secs(1),
            )?;
            if !expected.matches(&fresh) || session_projection::persisted(&fresh)? != projection {
                return Err("External daemon state changed during recovery save".into());
            }
        }
        let mut finished = self.close_attempt(id)?;
        finished.checkpoint_scope = Some(expected.clone());
        finished.checkpoint_projection = Some(projection);
        self.store_close_attempt(finished)?;
        Ok(value)
    }

    #[allow(dead_code)] // Compatibility finalizer; production saves through with_session_checkpoint.
    pub fn finish_session_checkpoint(&self, id: &str, expected: &CloseScope) -> Result<(), String> {
        self.with_session_checkpoint(id, expected, || Ok(()))
    }

    /// Release only the short remote preparation, retaining the local close
    /// session and all unknown/committed correlation for later explicit action.
    pub fn release_session_checkpoint(&self, id: &str) -> Result<(), String> {
        let _transition = self.close_transition()?;
        if self.close_attempt(id)?.ownership == SessionCloseOwnership::Owned {
            self.abort_close_locked(id, None, Instant::now() + Duration::from_secs(3))?;
        }
        Ok(())
    }

    pub fn release_session_checkpoint_capture(
        &self,
        id: &str,
        capture_id: &str,
    ) -> Result<(), String> {
        let _transition = self.close_transition()?;
        let attempt = self.close_attempt(id)?;
        if matches!(
            attempt.stage,
            CloseStage::UnknownCommit | CloseStage::Committed | CloseStage::Completed
        ) {
            return Err("Committed or unknown commit state cannot be reopened".into());
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let attempt = self.resolve_close_attempt(id, deadline)?;
        if attempt.capture_id.as_deref() != Some(capture_id) {
            return Err(
                "This checkpoint capture was replaced; current reservation preserved".into(),
            );
        }
        if attempt.ownership == SessionCloseOwnership::Owned {
            self.abort_close_locked(id, attempt.token.as_ref(), deadline)?;
        }
        Ok(())
    }

    pub fn cancel_session_close(&self, id: &str) -> Result<(), String> {
        Self::validate_local_close_id(id)?;
        let _transition = self.close_transition()?;
        let active = self
            .session_close
            .lock()
            .expect("session close mutex")
            .active
            .clone();
        if let Some(active) = active.filter(|active| active.local_request_id == id) {
            if active.stage == CloseStage::Completed {
                return Err("Application close already completed".into());
            }
            if active.ownership == SessionCloseOwnership::Owned {
                self.abort_close_locked(id, None, Instant::now() + Duration::from_secs(3))?;
            }
        }
        let mut state = self.session_close.lock().expect("session close mutex");
        if state
            .active
            .as_ref()
            .is_some_and(|active| active.local_request_id == id)
        {
            state.active = None;
        }
        if !state.cancelled.iter().any(|cancelled| cancelled == id) {
            if state.cancelled.len() == 128 {
                state.cancelled.pop_front();
            }
            state.cancelled.push_back(id.into());
        }
        Ok(())
    }

    /// This is the only live-owned close path: a same-child terminal proof
    /// precedes bounded stop/reap, and app.exit is the caller's final step.
    pub fn complete_session_close(
        &self,
        id: &str,
        expected: Option<&CloseScope>,
        discard: bool,
    ) -> Result<(), String> {
        let _transition = self.close_transition()?;
        let before = self.close_attempt(id)?;
        if before.stage == CloseStage::Completed {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        if before.ownership == SessionCloseOwnership::Owned {
            // An owned Child already reaped needs no live-daemon proof.
            let dead = self
                .supervisor
                .lock()
                .expect("supervisor mutex")
                .as_mut()
                .is_some_and(|sup| {
                    sup.child
                        .as_mut()
                        .is_none_or(|child| matches!(child.try_wait(), Ok(Some(_))))
                });
            if !dead {
                let target = if discard { None } else { expected };
                if matches!(
                    before.stage,
                    CloseStage::UnknownCommit | CloseStage::Committed
                ) {
                    let resolved = self.resolve_close_attempt(id, deadline)?;
                    if resolved.stage != CloseStage::Committed
                        && resolved.stage != CloseStage::Prepared
                    {
                        return Err(
                            "Previous close commit remains unresolved; child preserved".into()
                        );
                    }
                } else {
                    if let Err(error) = self.prepare_close_locked(id, target, deadline) {
                        if let Ok(attempt) = self.close_attempt(id) {
                            if attempt.stage == CloseStage::Prepared {
                                let _ =
                                    self.abort_close_locked(id, attempt.token.as_ref(), deadline);
                            }
                        }
                        return Err(error);
                    }
                }
                let mut attempt = self.close_attempt(id)?;
                if !discard {
                    let verified = (|| -> Result<(), String> {
                        let observation = attempt
                            .observation
                            .as_ref()
                            .ok_or("Prepared close observation missing")?;
                        let frozen_projection = session_projection::persisted(observation)?;
                        let fresh = if attempt.stage == CloseStage::Committed {
                            observation.clone()
                        } else {
                            cached_session_observation(&attempt.socket, deadline)?
                        };
                        let projection = session_projection::persisted(&fresh)?;
                        let baseline = attempt
                            .checkpoint_projection
                            .as_ref()
                            .or(before.projection.as_ref());
                        if baseline != Some(&projection)
                            || frozen_projection != projection
                            || !CloseScope::from_observation(observation).matches(&fresh)
                        {
                            return Err("Observed settings changed since recovery; create a new checkpoint or explicitly discard".into());
                        }
                        if attempt.checkpoint_scope.is_some()
                            && attempt.checkpoint_scope.as_ref() != expected
                        {
                            return Err(
                                "The saved checkpoint belongs to another close scope".into()
                            );
                        }
                        if observation.activity.uncertain_since_revision.is_some() {
                            return Err(
                                "Unconfirmed changes require explicit discard before closing"
                                    .into(),
                            );
                        }
                        Ok(())
                    })();
                    if let Err(error) = verified {
                        if attempt.stage == CloseStage::Prepared {
                            let _ = self.abort_close_locked(id, attempt.token.as_ref(), deadline);
                        }
                        return Err(error);
                    }
                }
                if attempt.stage != CloseStage::Committed {
                    let token = attempt
                        .token
                        .clone()
                        .ok_or("Close reservation token missing")?;
                    if attempt.stage != CloseStage::Prepared {
                        return Err("Close reservation is no longer prepared".into());
                    }
                    attempt.stage = CloseStage::UnknownCommit;
                    self.store_close_attempt(attempt.clone())?;
                    self.same_close_peer(&attempt)?;
                    let commit = close_quiescence_call(
                        &attempt.socket,
                        CloseOperation::Commit { token },
                        deadline,
                    );
                    let reply = match commit {
                        Err(RetryCallError::Transport(_)) => self.close_status(id, deadline)?,
                        Err(error) => {
                            return Err(format!(
                                "Close commit is unconfirmed: {error}; child preserved"
                            ))
                        }
                        Ok(reply) => reply,
                    };
                    self.same_close_peer(&attempt)?;
                    validate_close_reply(&reply, Some(ClosePhase::Committed), &attempt)?;
                    attempt.stage = CloseStage::Committed;
                    self.store_close_attempt(attempt.clone())?;
                }
                self.same_close_peer(&attempt)?;
            }
            let mut supervisor = self.supervisor.lock().expect("supervisor mutex");
            let sup = supervisor
                .as_mut()
                .ok_or("Owned daemon supervisor disappeared")?;
            if sup.ownership != Ownership::Owned || sup.child.as_ref().map(Child::id) != before.pid
            {
                return Err("Owned child changed before safe close".into());
            }
            sup.stop_for_retry()?;
        } else if before.ownership == SessionCloseOwnership::Absent {
            let mut supervisor = self.supervisor.lock().expect("supervisor mutex");
            if let Some(sup) = supervisor.as_mut() {
                if sup.ownership != Ownership::Owned
                    || sup
                        .child
                        .as_mut()
                        .is_some_and(|child| !matches!(child.try_wait(), Ok(Some(_))))
                {
                    return Err("A live daemon appeared while closing; process preserved".into());
                }
                sup.stop_for_retry()?;
            }
        } else if !discard {
            let fresh = cached_session_observation(
                &before.socket,
                Instant::now() + Duration::from_secs(1),
            )?;
            let baseline = before
                .checkpoint_projection
                .as_ref()
                .or(before.projection.as_ref());
            if expected.is_some_and(|expected| !expected.matches(&fresh))
                || baseline != Some(&session_projection::persisted(&fresh)?)
            {
                return Err("External daemon state changed since recovery".into());
            }
        }
        let mut completed = self.close_attempt(id)?;
        completed.stage = CloseStage::Completed;
        self.store_close_attempt(completed)?;
        self.shutdown_requested
            .store(true, std::sync::atomic::Ordering::Release);
        self.set_status(LifecyclePhase::Stopped, None);
        Ok(())
    }

    /// Explicit bounded connection retry. The caller must use a blocking worker:
    /// this performs at most one readiness attempt using the existing config.
    /// Connected peers are preserved. Our exact owned child may also be restarted
    /// after fresh cached state and a committed daemon admission freeze prove
    /// disconnected epoch zero. An
    /// attached peer is never stopped, even when its interface is disconnected.
    pub fn retry_connection(&self) -> Result<(), String> {
        let _transition = self.transition()?;
        if matches!(
            self.status().phase,
            LifecyclePhase::Starting | LifecyclePhase::Recovering
        ) {
            return Err("The daemon connection is still starting; wait before retrying".into());
        }
        let config = self.config();
        // An earlier startup error retained the actual Child. A fresh exact
        // peer check may finish readiness, but it never authorizes a restart.
        {
            let mut slot = self.supervisor.lock().expect("daemon supervisor mutex");
            if let Some(sup) = slot.as_mut().filter(|sup| sup.startup_error.is_some()) {
                if sup.unconfirmed_live_child() {
                    let pid = sup
                        .child
                        .as_ref()
                        .ok_or("Unconfirmed child handle missing")?
                        .id();
                    let identity = probe_owned_startup(
                        &config.socket_path,
                        pid,
                        config.probe_timeout,
                    )
                    .map_err(|_| {
                        "Daemon startup is still unconfirmed; existing child and endpoint preserved"
                            .to_string()
                    })?;
                    if self
                        .shutdown_requested
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        return Err(
                            "Application is shutting down; retained startup preserved".into()
                        );
                    }
                    sup.owned_socket = Some(identity);
                    sup.startup_error = None;
                    drop(slot);
                    self.connected_status(Ownership::Owned);
                    return Ok(());
                }
            }
        }
        let (ownership, child_exited, owned_socket, owned_child) = {
            let mut slot = self.supervisor.lock().expect("daemon supervisor mutex");
            match slot.as_mut() {
                Some(supervisor) => (
                    Some(supervisor.ownership()),
                    supervisor.child_exited(),
                    supervisor.owned_socket,
                    supervisor.child.as_ref().map(Child::id),
                ),
                None => (None, false, None, None),
            }
        };
        let current_socket = socket_identity(&config.socket_path).inspect_err(|error| {
            self.set_status(LifecyclePhase::Failed, Some(error.clone()));
        })?;
        {
            let mut pending = self.pending_retry.lock().expect("pending retry mutex");
            if pending.as_ref().is_some_and(|attempt| {
                ownership != Some(Ownership::Owned)
                    || child_exited
                    || owned_child != Some(attempt.pid)
                    || owned_socket != Some(attempt.identity)
                    || current_socket != Some(attempt.identity)
            }) {
                pending.take();
            }
        }
        let replaced =
            owned_socket.is_some() && current_socket.is_some() && owned_socket != current_socket;
        let snapshot = probe_cached_snapshot(&config.socket_path, config.probe_timeout);
        let mut restart_disconnected = ownership == Some(Ownership::Owned)
            && owned_child.is_some()
            && !child_exited
            && owned_socket.is_some()
            && current_socket == owned_socket
            && snapshot
                .as_ref()
                .is_ok_and(|snapshot| !snapshot.connected && snapshot.device_epoch == 0);
        let outcome = match snapshot {
            Ok(_) => ProbeOutcome::Ready,
            Err(outcome) => outcome,
        };
        if replaced && ownership == Some(Ownership::Owned) && !child_exited {
            let error = "The owned daemon socket path was replaced; existing path preserved; review it before retrying".to_string();
            self.set_status(LifecyclePhase::Failed, Some(error.clone()));
            return Err(error);
        }
        if restart_disconnected {
            // Recheck immediately before acting: a device may reconnect while
            // the user invokes Retry. A connected/partial snapshot must never
            // become authority for restarting a healthy owner.
            let latest = probe_cached_snapshot(&config.socket_path, config.probe_timeout)
                .map_err(|outcome| {
                    let detail = match outcome {
                        ProbeOutcome::AbsentOrStale => "cached IPC endpoint disappeared".into(),
                        ProbeOutcome::LiveButInvalid(detail) => detail,
                        ProbeOutcome::Ready => unreachable!(),
                    };
                    let error = format!("Disconnected connection retry could not be confirmed: {detail}; existing child preserved");
                    self.set_status(LifecyclePhase::Failed, Some(error.clone()));
                    error
                })?;
            restart_disconnected = !latest.connected && latest.device_epoch == 0;
            if socket_identity(&config.socket_path).ok().flatten() != owned_socket {
                let error = "The owned daemon socket changed during disconnected retry; existing endpoint and child preserved".to_string();
                self.set_status(LifecyclePhase::Failed, Some(error.clone()));
                return Err(error);
            }
        }
        let ready_peer = matches!(outcome, ProbeOutcome::Ready) && !restart_disconnected;
        match outcome {
            ProbeOutcome::Ready => {
                if let Some(ownership) = ownership.filter(|ownership| {
                    !restart_disconnected
                        && (*ownership != Ownership::Owned || (!child_exited && !replaced))
                }) {
                    self.connected_status(ownership);
                    return Ok(());
                }
            }
            _ if replaced => {
                let error = "The owned daemon socket path was replaced; existing path preserved; review it before retrying".to_string();
                self.set_status(LifecyclePhase::Failed, Some(error.clone()));
                return Err(error);
            }
            ProbeOutcome::LiveButInvalid(detail) if ownership != Some(Ownership::Owned) => {
                let error = LifecycleError::LiveButInvalid {
                    socket: config.socket_path,
                    detail,
                }
                .to_string();
                self.set_status(LifecyclePhase::Failed, Some(error.clone()));
                return Err(error);
            }
            ProbeOutcome::AbsentOrStale | ProbeOutcome::LiveButInvalid(_) => {}
        }
        if ownership == Some(Ownership::Owned) && !child_exited && owned_child.is_some() {
            let proof = owned_socket
                .zip(owned_child)
                .ok_or_else(|| {
                    "Live owned daemon has no verified endpoint identity; existing child preserved"
                        .to_string()
                })
                .and_then(|(identity, pid)| {
                    self.prepare_owned_replacement(&config.socket_path, identity, pid)
                });
            if let Err(error) = proof {
                self.set_status(LifecyclePhase::Failed, Some(error.clone()));
                self.append_lifecycle_log(&format!("explicit daemon retry refused: {error}"));
                return Err(error);
            }
        }
        self.set_status(LifecyclePhase::Recovering, None);
        let stopped = (|| {
            let mut slot = self.supervisor.lock().expect("daemon supervisor mutex");
            if self
                .shutdown_requested
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err("Application is shutting down; connection retry cancelled".to_string());
            }
            if let Some(supervisor) = slot.as_mut() {
                if ownership == Some(Ownership::Owned)
                    && !child_exited
                    && owned_child.is_some()
                    && (supervisor.ownership() != Ownership::Owned
                        || supervisor.child.as_ref().map(Child::id) != owned_child
                        || supervisor.owned_socket != owned_socket
                        || socket_identity(&config.socket_path).ok().flatten() != owned_socket)
                {
                    return Err("Owned daemon identity changed before retry stop; existing child and endpoint preserved".into());
                }
                supervisor.stop_for_retry()?;
            }
            Ok(slot.take())
        })();
        match stopped {
            Ok(previous) => {
                drop(previous);
                self.pending_retry
                    .lock()
                    .expect("pending retry mutex")
                    .take();
            }
            Err(error) => {
                self.set_status(LifecyclePhase::Failed, Some(error.clone()));
                return Err(error);
            }
        }
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("Application is shutting down; connection retry cancelled".into());
        }
        let result = (|| {
            if ready_peer {
                // The compatible endpoint may be an external replacement. Adopt
                // exactly that peer classification; never fall through to a spawn
                // if it disappears between the successful probe and installation.
                return Ok(DaemonSupervisor::attached(&config.socket_path));
            }
            let current_socket = socket_identity(&config.socket_path).map_err(|detail| {
                LifecycleError::LiveButInvalid {
                    socket: config.socket_path.clone(),
                    detail,
                }
            })?;
            if owned_socket.is_some()
                && current_socket.is_some_and(|identity| Some(identity) != owned_socket)
            {
                return Err(LifecycleError::LiveButInvalid {
                    socket: config.socket_path.clone(),
                    detail:
                        "owned daemon socket was replaced during retry; existing path preserved"
                            .into(),
                });
            }
            DaemonSupervisor::connect(&config)
        })();
        match result {
            Ok(supervisor) => {
                let startup_error = supervisor.startup_error.clone();
                self.install_supervisor(supervisor);
                if let Some(error) = startup_error {
                    return Err(format!(
                        "Retried daemon startup is unconfirmed: {error}; live child preserved"
                    ));
                }
                if self
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return Err("Application is shutting down; connection retry cancelled".into());
                }
                self.append_lifecycle_log("explicit daemon connection retry succeeded");
                Ok(())
            }
            Err(error) => {
                let reason = error.to_string();
                self.set_status(LifecyclePhase::Failed, Some(reason.clone()));
                self.append_lifecycle_log(&format!(
                    "explicit daemon connection retry failed: {reason}"
                ));
                Err(reason)
            }
        }
    }

    /// A cached status is not a barrier against plugin work or a new device
    /// generation. Only the same owned daemon's terminal admission commit can
    /// authorize replacement of a live child.
    fn prepare_owned_replacement(
        &self,
        socket: &Path,
        identity: SocketIdentity,
        pid: u32,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(3);
        self.require_same_retry_peer(socket, identity, pid)?;
        let cached = self
            .pending_retry
            .lock()
            .expect("pending retry mutex")
            .clone();
        let cached = cached.filter(|attempt| {
            attempt.socket == socket && attempt.identity == identity && attempt.pid == pid
        });
        if cached.is_none() {
            self.pending_retry
                .lock()
                .expect("pending retry mutex")
                .take();
        }
        let mut prepared = None;
        if let Some(attempt) = cached {
            let status = retry_quiescence_call(socket, RetryOperation::Status { request_id: attempt.request_id.clone() }, deadline)
                .map_err(|error| format!("Previous daemon quiescence remains unconfirmed: {error}; existing child preserved"))?;
            match status.phase {
                RetryPhase::Committed => {
                    let expected = attempt.token.as_ref().ok_or("Unexpected committed state for an unprepared retry; existing child preserved")?;
                    validate_retry_reply(
                        &status,
                        RetryPhase::Committed,
                        &attempt.request_id,
                        pid,
                        Some(expected),
                    )?;
                    return self.require_same_retry_peer(socket, identity, pid);
                }
                RetryPhase::Prepared => {
                    let token = validate_retry_reply(
                        &status,
                        RetryPhase::Prepared,
                        &attempt.request_id,
                        pid,
                        attempt.token.as_ref(),
                    )?;
                    prepared = Some((attempt.request_id, token));
                }
                RetryPhase::Expired | RetryPhase::Aborted => {
                    validate_retry_reply(
                        &status,
                        status.phase,
                        &attempt.request_id,
                        pid,
                        attempt.token.as_ref(),
                    )?;
                    self.pending_retry
                        .lock()
                        .expect("pending retry mutex")
                        .take();
                }
                RetryPhase::Absent if attempt.token.is_none() => {
                    if status.process_id != pid {
                        return Err("Previous retry status belongs to another process; existing child preserved".into());
                    }
                    self.pending_retry
                        .lock()
                        .expect("pending retry mutex")
                        .take();
                }
                RetryPhase::Absent => {
                    return Err(
                        "Previous daemon quiescence state is unknown; existing child preserved"
                            .into(),
                    )
                }
            }
        }
        let (request_id, token) = if let Some(prepared) = prepared {
            prepared
        } else {
            let request_id = new_retry_request_id()?;
            *self.pending_retry.lock().expect("pending retry mutex") = Some(PendingRetry {
                socket: socket.to_path_buf(),
                identity,
                pid,
                request_id: request_id.clone(),
                token: None,
            });
            let begin = retry_quiescence_call(
                socket,
                RetryOperation::Begin {
                    request_id: request_id.clone(),
                    expected_device_epoch: 0,
                },
                deadline,
            );
            let prepared = match begin {
                Err(RetryCallError::Transport(_)) => {
                    self.require_same_retry_peer(socket, identity, pid)?;
                    retry_quiescence_call(
                        socket,
                        RetryOperation::Status {
                            request_id: request_id.clone(),
                        },
                        deadline,
                    )
                }
                other => other,
            }
            .map_err(|error| {
                format!(
                    "Daemon quiescence could not be prepared: {error}; existing child preserved"
                )
            })?;
            let token = validate_retry_reply(
                &prepared,
                RetryPhase::Prepared,
                &request_id,
                pid,
                None,
            )
            .map_err(|error| {
                format!("Invalid daemon quiescence preparation: {error}; existing child preserved")
            })?;
            (request_id, token)
        };
        *self.pending_retry.lock().expect("pending retry mutex") = Some(PendingRetry {
            socket: socket.to_path_buf(),
            identity,
            pid,
            request_id: request_id.clone(),
            token: Some(token.clone()),
        });
        if let Err(error) = self.require_same_retry_peer(socket, identity, pid) {
            self.abort_owned_preparation(socket, identity, pid, &token, deadline);
            return Err(error);
        }
        let commit = retry_quiescence_call(
            socket,
            RetryOperation::Commit {
                token: token.clone(),
            },
            deadline,
        );
        let committed = match commit {
            Err(RetryCallError::Transport(_)) => {
                if let Err(error) = self.require_same_retry_peer(socket, identity, pid) {
                    return Err(format!("{error}; daemon admission state is unknown"));
                }
                retry_quiescence_call(
                    socket,
                    RetryOperation::Status {
                        request_id: request_id.clone(),
                    },
                    deadline,
                )
            }
            other => other,
        };
        let committed = match committed {
            Ok(reply) => reply,
            Err(error) => {
                self.abort_owned_preparation(socket, identity, pid, &token, deadline);
                return Err(format!("Daemon quiescence commit was not proven: {error}; existing child preserved; admission state may require review"));
            }
        };
        if let Err(error) = validate_retry_reply(
            &committed,
            RetryPhase::Committed,
            &request_id,
            pid,
            Some(&token),
        ) {
            self.abort_owned_preparation(socket, identity, pid, &token, deadline);
            return Err(format!("Invalid daemon quiescence commit: {error}; existing child preserved; admission state may require review"));
        }
        self.require_same_retry_peer(socket, identity, pid)?;
        Ok(())
    }

    fn same_retry_peer(&self, socket: &Path, identity: SocketIdentity, pid: u32) -> bool {
        if socket_identity(socket).ok().flatten() != Some(identity) {
            return false;
        }
        self.supervisor
            .lock()
            .expect("daemon supervisor mutex")
            .as_mut()
            .is_some_and(|supervisor| {
                supervisor.ownership() == Ownership::Owned
                    && supervisor.child.as_ref().map(Child::id) == Some(pid)
                    && supervisor.owned_socket == Some(identity)
                    && !supervisor.child_exited()
            })
    }

    fn require_same_retry_peer(
        &self,
        socket: &Path,
        identity: SocketIdentity,
        pid: u32,
    ) -> Result<(), String> {
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("Application is shutting down; connection retry cancelled".into());
        }
        if !self.same_retry_peer(socket, identity, pid) {
            return Err(
                "Owned daemon identity changed during retry; existing endpoint and child preserved"
                    .into(),
            );
        }
        Ok(())
    }

    fn abort_owned_preparation(
        &self,
        socket: &Path,
        identity: SocketIdentity,
        pid: u32,
        token: &RetryToken,
        deadline: Instant,
    ) {
        // Never submit a token to a replacement endpoint. Abort cannot reopen a
        // committed daemon; a lost reply therefore never restores kill authority.
        if self.same_retry_peer(socket, identity, pid) && Instant::now() < deadline {
            if let Ok(reply) = retry_quiescence_call(
                socket,
                RetryOperation::Abort {
                    token: token.clone(),
                },
                deadline,
            ) {
                if matches!(reply.phase, RetryPhase::Aborted | RetryPhase::Expired)
                    && validate_retry_reply(
                        &reply,
                        reply.phase,
                        &token.request_id,
                        pid,
                        Some(token),
                    )
                    .is_ok()
                {
                    self.pending_retry
                        .lock()
                        .expect("pending retry mutex")
                        .take();
                }
            }
        }
    }

    /// Probe cached IPC only. No HID owner, GET, SET or process is created here.
    /// Three failed probes mark an attached or live-owned process unavailable;
    /// only an explicit retry may stop an owned process that has not exited.
    fn check_health(&self, failures: &mut u8) {
        let config = self.config();
        let ownership = self
            .supervisor
            .lock()
            .expect("daemon supervisor mutex")
            .as_ref()
            .map(|sup| (sup.ownership(), sup.startup_error.is_some()));
        if ownership.is_some_and(|(_, unconfirmed)| unconfirmed) {
            // A generic compatible Snapshot cannot resolve an unconfirmed
            // startup's process identity. Explicit Retry does the exact check.
            *failures = 0;
            return;
        }
        let ownership = ownership.map(|(ownership, _)| ownership);
        let Some(ownership) = ownership else {
            *failures = 0;
            return;
        };
        match probe(
            &config.socket_path,
            config.probe_timeout.min(Duration::from_millis(500)),
        ) {
            ProbeOutcome::Ready => {
                *failures = 0;
                self.connected_status(ownership);
            }
            outcome => {
                *failures = failures.saturating_add(1);
                if *failures >= 3 {
                    let detail = match outcome {
                        ProbeOutcome::AbsentOrStale => {
                            "cached IPC endpoint is unavailable".to_string()
                        }
                        ProbeOutcome::LiveButInvalid(detail) => detail,
                        ProbeOutcome::Ready => unreachable!(),
                    };
                    self.set_status(
                        LifecyclePhase::Failed,
                        Some(format!(
                            "{} daemon connection is unavailable: {detail}; retry the connection",
                            if ownership == Ownership::Owned {
                                "App-owned"
                            } else {
                                "External"
                            }
                        )),
                    );
                }
            }
        }
    }

    /// The socket path this runtime targets (owned: the spawn config is
    /// swappable behind a mutex, so a borrow could dangle across swaps).
    pub fn socket_path(&self) -> PathBuf {
        self.config
            .lock()
            .expect("config mutex")
            .socket_path
            .clone()
    }

    /// Final cleanup after complete_session_close or a proven child exit.
    /// Called on authorized app exit; a live owner is never stopped here.
    /// The terminal flag is published BEFORE the supervisor mutex is taken, so
    /// any concurrent `install_supervisor()` observes it and rejects. After the
    /// retained setup thread is joined --
    /// Rust does not join background threads at process termination, so without
    /// this a thread that just spawned a child could orphan the daemon past exit.
    /// No supervisor/status mutex is held during the join; the connect/readiness
    /// path is bounded, so shutdown stays bounded.
    pub fn shutdown(&self) {
        // Deterministic shutdown order (prevents intentional-shutdown-as-crash):
        // 1. Publish terminal flag (monitor + setup thread observe on next tick).
        self.shutdown_requested
            .store(true, std::sync::atomic::Ordering::Release);

        // 2. Join the startup/setup thread (it may have just installed a
        //    supervisor or set status; late calls are rejected by the flag).
        if let Some(handle) = self.setup_thread.lock().expect("setup thread mutex").take() {
            let _ = handle.join();
        }

        // 3. Join the crash-monitor thread (poll_decision sees shutdown=true → Stop).
        if let Some(handle) = self
            .monitor_thread
            .lock()
            .expect("monitor thread mutex")
            .take()
        {
            let _ = handle.join();
        }

        // Explicit retries/activation also hold this gate. Wait for their
        // bounded connect operation before process exit can abandon a child.
        let _transition = self.recovery_gate.lock().expect("recovery gate");

        let mut close = self.session_close.lock().expect("session close mutex");
        let mut guard = self.supervisor.lock().expect("supervisor mutex");
        if guard
            .as_mut()
            .is_some_and(DaemonSupervisor::live_owned_child)
            || close
                .deferred_installs
                .iter_mut()
                .any(DaemonSupervisor::live_owned_child)
        {
            // This is not a successful ordinary close. Preserve the actual
            // child/config and permit a later explicit readiness inspection.
            drop(guard);
            drop(close);
            self.shutdown_requested
                .store(false, std::sync::atomic::Ordering::Release);
            self.set_status(LifecyclePhase::Failed, Some("Shutdown requires a confirmed idle owner stop; live child preserved; complete safe close before exiting".into()));
            return;
        }
        drop(close);
        // 4. Cleanup already-stopped/reaped owned children and exact stale
        // sockets. A live owner would have caused the refusal above.
        if let Some(mut sup) = guard.take() {
            sup.shutdown();
        }
        drop(guard);
        self.set_status(LifecyclePhase::Stopped, None);
    }

    /// Retain the background startup thread's join handle (see `shutdown`).
    pub fn set_setup_thread(&self, handle: std::thread::JoinHandle<()>) {
        *self.setup_thread.lock().expect("setup thread mutex") = Some(handle);
    }

    /// Production crash-recovery executor. Derives ownership from the installed
    /// supervisor (never trusts a caller), then drives a bounded retry loop that
    /// invokes `restart` for each attempt within budget.
    ///
    /// - Attached daemon  → typed `Failed`, zero restart calls, no cleanup.
    /// - Owned + success  → `Running` with the new attempt count.
    /// - Owned + exhaust  → `Failed` with the final attempt count and a reason.
    /// - Shutdown         → checked before every attempt; once set, no more calls.
    ///
    /// `restart` performs the actual re-spawn / re-probe and returns
    /// [`RecoveryRestartError::Attached`] when it discovers an external daemon we
    /// should now treat as attached. All locks are released while `restart` runs,
    /// so process startup and IPC probing never hold the supervisor or status lock.
    #[cfg(test)]
    pub fn handle_crash<F>(&self, restart: F)
    where
        F: Fn() -> Result<(), RecoveryRestartError>,
    {
        let Ok(transition) = self.transition() else {
            return;
        };
        self.recovery_in_progress
            .store(true, std::sync::atomic::Ordering::Release);
        let _recovering = RecoveryInProgress(&self.recovery_in_progress);
        drop(transition);
        self.handle_crash_locked(restart);
    }

    fn handle_crash_locked<F>(&self, restart: F)
    where
        F: Fn() -> Result<(), RecoveryRestartError>,
    {
        // Step 1: derive ownership from the installed supervisor.
        let ownership = match self
            .supervisor
            .lock()
            .expect("daemon supervisor mutex")
            .as_ref()
        {
            Some(sup) => sup.ownership(),
            None => return, // nothing connected to recover
        };

        // Step 2: attached daemon — typed Failed, never respawned or cleaned up.
        if ownership != Ownership::Owned {
            self.append_lifecycle_log("attached daemon exited; not restarting");
            self.set_status(
                LifecyclePhase::Failed,
                Some("attached daemon exited".into()),
            );
            return;
        }

        // Step 3: bounded retry loop (budget is per app session).
        let policy = self.recovery_policy;
        let mut attempts_used = self.status.lock().expect("status mutex").restart_attempt;
        let mut last_reason: Option<String> = None;

        loop {
            // Check terminal shutdown BEFORE every attempt.
            if self
                .shutdown_requested
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return;
            }

            let decision = policy.decide(attempts_used, false);
            if decision.action == RecoveryAction::GiveUp {
                self.append_lifecycle_log(&format!(
                    "daemon crash recovery exhausted after {} attempts (last: {})",
                    policy.max_attempts,
                    last_reason.as_deref().unwrap_or("unknown")
                ));
                let mut s = self.status.lock().expect("status mutex");
                if self
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return;
                }
                s.phase = LifecyclePhase::Failed;
                s.restart_attempt = decision.attempt;
                s.error = Some(format!(
                    "daemon crashed {} times; retry budget exhausted{}",
                    policy.max_attempts,
                    last_reason
                        .map(|r| format!(" (last error: {r})"))
                        .unwrap_or_default()
                ));
                return;
            }

            // Publish the exact decision computed above, so the UI observes a
            // distinct "recovering" phase during the blocking reconnect rather
            // than a stale Running. No second source of truth.
            {
                let mut s = self.status.lock().expect("status mutex");
                if self
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return;
                }
                s.phase = decision.phase;
                s.restart_attempt = decision.attempt;
                s.error = None;
            }

            self.append_lifecycle_log(&format!(
                "daemon crash recovery attempt {}/{} started",
                decision.attempt, policy.max_attempts
            ));
            match restart() {
                Ok(()) => {
                    self.append_lifecycle_log(&format!(
                        "daemon crash recovery succeeded on attempt {}",
                        decision.attempt
                    ));
                    // Reset budget: a successful recovery closes this crash
                    // incident. The NEXT distinct crash starts fresh.
                    self.connected_status(Ownership::Owned);
                    return;
                }
                Err(RecoveryRestartError::Attached) => {
                    self.append_lifecycle_log(
                        "external daemon appeared during recovery; switching to attached",
                    );
                    {
                        let mut slot = self.supervisor.lock().expect("daemon supervisor mutex");
                        if let Some(sup) = slot.as_mut() {
                            sup.set_ownership(Ownership::Attached);
                        }
                    }
                    let mut s = self.status.lock().expect("status mutex");
                    if self
                        .shutdown_requested
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        return;
                    }
                    s.phase = LifecyclePhase::Attached;
                    s.ownership = Some(Ownership::Attached);
                    s.restart_attempt = decision.attempt;
                    s.error = None;
                    return;
                }
                Err(RecoveryRestartError::Preserved(reason)) => {
                    self.append_lifecycle_log(&format!(
                        "daemon recovery paused with live unconfirmed child: {reason}"
                    ));
                    self.set_status(LifecyclePhase::Failed, Some(format!("Daemon recovery startup is unconfirmed: {reason}; live child preserved; no further restart attempted")));
                    return;
                }
                Err(RecoveryRestartError::Failed(reason)) => {
                    // Consume this attempt's budget and loop (re-checks shutdown).
                    self.append_lifecycle_log(&format!(
                        "daemon crash recovery attempt {}/{} failed: {reason}",
                        decision.attempt, policy.max_attempts
                    ));
                    attempts_used = decision.attempt;
                    last_reason = Some(reason);
                    continue;
                }
            }
        }
    }

    /// Whether a supervisor is currently installed (for testing / crash-recovery).
    #[cfg(test)]
    pub fn has_supervisor(&self) -> bool {
        self.supervisor.lock().expect("supervisor mutex").is_some()
    }

    /// Access the config (for crash-recovery restart).
    pub fn config(&self) -> DaemonConfig {
        self.config.lock().expect("config mutex").clone()
    }

    /// Append a lifecycle diagnostics line to the daemon's log: activation
    /// requests/outcomes and crash-recovery events. Token-redacted, 0600,
    /// size-bounded. Raw HID payloads are never logged.
    pub fn append_lifecycle_log(&self, line: &str) {
        let dir = self.config().log_dir.clone().unwrap_or_else(daemon_log_dir);
        append_log_line_in(&dir, line);
    }

    /// Swap the spawn configuration (guarded live-write activation). The new
    /// config governs BOTH the immediate restart and every later bounded
    /// crash recovery, so an activated daemon always returns in live-write
    /// mode with the exact serial. The token is never persisted: it is
    /// retained in volatile app memory only while live-write mode is active
    /// (so an owned daemon can be restarted after a crash) and passed to the
    /// daemon through its child environment at exec.
    fn swap_config(&self, config: DaemonConfig) {
        *self.config.lock().expect("config mutex") = config;
    }

    /// Legacy activation may replace only an exact owned, disconnected idle
    /// child after its retry barrier commits, or a child already proven exited.
    /// Modern device-control owners and unknown peers are always preserved.
    pub fn restart_with_live_write(
        &self,
        serial: &str,
        usage: u16,
        token: &str,
    ) -> Result<(), String> {
        if !ac_device::live_token_valid(Some(std::ffi::OsStr::new(token))) {
            return Err("authorization token rejected; live-write activation refused".into());
        }
        if serial.is_empty()
            || serial.len() > 80
            || !serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !matches!(usage, 1 | 2)
        {
            return Err("Live-write activation requires an exact serial and usage 1 or 2".into());
        }
        let _transition = self.transition()?;
        let previous = self.config();
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("app is shutting down; live-write activation refused".into());
        }
        if previous
            .extra_args
            .iter()
            .any(|arg| arg == "--device-control")
        {
            return Err("The configured device-control owner cannot be downgraded by legacy live-write activation".into());
        }
        if previous.extra_args.iter().any(|arg| arg == "--live-write") {
            return Err("daemon is already in live-write mode".into());
        }
        if matches!(
            self.status().phase,
            LifecyclePhase::Starting | LifecyclePhase::Recovering
        ) || self
            .setup_thread
            .lock()
            .expect("setup thread mutex")
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            return Err(
                "The daemon is still starting or recovering; live-write activation refused".into(),
            );
        }
        let (pid, identity, exited) = {
            let mut slot = self.supervisor.lock().expect("supervisor mutex");
            let sup = slot
                .as_mut()
                .ok_or("daemon is still starting; retry once the daemon is ready")?;
            if sup.ownership() != Ownership::Owned {
                return Err("an external daemon is attached; live-write activation refused".into());
            }
            if sup.socket_path != previous.socket_path || sup.shut_down {
                return Err(
                    "Owned daemon lifecycle identity is unavailable; existing peer preserved"
                        .into(),
                );
            }
            let child = sup
                .child
                .as_mut()
                .ok_or("Owned daemon child handle is unavailable; existing peer preserved")?;
            let exited = child
                .try_wait()
                .map_err(|e| format!("Owned daemon exit status is unknown: {e}; child preserved"))?
                .is_some();
            (child.id(), sup.owned_socket, exited)
        };
        let current = socket_identity(&previous.socket_path)?;
        if current.is_some() && current != identity {
            return Err(
                "Owned daemon endpoint was replaced; existing child and endpoint preserved".into(),
            );
        }
        if exited {
            if !matches!(
                probe(&previous.socket_path, previous.probe_timeout),
                ProbeOutcome::AbsentOrStale
            ) {
                return Err("A live or unknown endpoint remains after the owned child exited; activation refused".into());
            }
        } else {
            let identity = identity
                .filter(|identity| current == Some(*identity))
                .ok_or(
                    "Live owned daemon endpoint identity is unavailable; existing child preserved",
                )?;
            let snapshot = probe_cached_snapshot(&previous.socket_path, previous.probe_timeout)
                .map_err(|_| "Live-write activation cannot confirm the cached owner state; existing child preserved".to_string())?;
            if snapshot.connected
                || snapshot.device_epoch != 0
                || !matches!(
                    snapshot.transport_mode.as_str(),
                    "encode_only" | "read_only"
                )
            {
                return Err("Live-write activation requires a disconnected supported idle owner; existing child preserved".into());
            }
            self.prepare_owned_replacement(&previous.socket_path, identity, pid)?;
        }
        // Keep the supervisor and its correlated token installed on every proof
        // failure. Only this exact child's successful stop permits replacement.
        {
            let mut slot = self.supervisor.lock().expect("supervisor mutex");
            let sup = slot
                .as_mut()
                .ok_or("Owned supervisor changed before activation; child preserved")?;
            if self
                .shutdown_requested
                .load(std::sync::atomic::Ordering::Acquire)
                || sup.ownership() != Ownership::Owned
                || sup.child.as_ref().map(Child::id) != Some(pid)
                || sup.owned_socket != identity
                || socket_identity(&previous.socket_path)? != current
            {
                return Err(
                    "Owned daemon identity changed before activation stop; child preserved".into(),
                );
            }
            sup.stop_for_retry()?;
        }
        self.pending_retry
            .lock()
            .expect("pending retry mutex")
            .take();
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("app is shutting down; live-write activation cancelled".into());
        }
        self.append_lifecycle_log(&format!(
            "live-write activation requested serial={serial} usage={usage}"
        ));
        let mut live = previous.clone();
        live.extra_args = vec![
            "--live-write".into(),
            "--serial".into(),
            serial.into(),
            "--usage".into(),
            usage.to_string(),
        ];
        live.child_env = vec![(ac_device::LIVE_HID_ENV.into(), token.into())];
        self.swap_config(live.clone());
        self.set_status(LifecyclePhase::Recovering, None);
        match DaemonSupervisor::connect_startup(&live, &self.shutdown_requested) {
            ConnectionStart::Ready(sup) if sup.ownership() == Ownership::Owned => {
                self.retain_activation_supervisor(sup);
                self.connected_status(Ownership::Owned);
                if self
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return Err("Activation completed during shutdown; owned child retained for safe review".into());
                }
                self.append_lifecycle_log(
                    "live-write activation succeeded; owned daemon running in live-write mode",
                );
                Ok(())
            }
            ConnectionStart::Ready(sup) => {
                self.swap_config(previous);
                self.retain_activation_supervisor(sup);
                self.connected_status(Ownership::Attached);
                Err("an external daemon answered the live-write restart; activation refused and peer preserved".into())
            }
            ConnectionStart::Preserved(sup, error) => {
                self.retain_activation_supervisor(sup);
                let reason = format!("Live-write startup is unconfirmed: {error}; live child and activation config retained; no rollback was attempted");
                self.set_status(LifecyclePhase::Failed, Some(reason.clone()));
                self.append_lifecycle_log(&reason);
                Err(reason)
            }
            ConnectionStart::Failed(error) => {
                // No live spawned child remains. Restore the previous config,
                // but a replacement/unknown endpoint is never removed or killed.
                self.swap_config(previous.clone());
                if self
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return Err(format!(
                        "Live-write startup failed: {error}; shutdown prevents rollback"
                    ));
                }
                match DaemonSupervisor::connect_startup(&previous, &self.shutdown_requested) {
                    ConnectionStart::Ready(sup) => {
                        let ownership = sup.ownership();
                        self.retain_activation_supervisor(sup);
                        self.connected_status(ownership);
                        let reason = if ownership == Ownership::Owned {
                            format!("live-write daemon failed to start: {error}; daemon restored in read-only mode")
                        } else {
                            format!("live-write daemon failed to start: {error}; external peer preserved")
                        };
                        self.append_lifecycle_log(&reason);
                        Err(reason)
                    }
                    ConnectionStart::Preserved(sup, restore_error) => {
                        self.retain_activation_supervisor(sup);
                        let reason = format!("live-write failed: {error}; read-only restoration is unconfirmed: {restore_error}; live child preserved");
                        self.set_status(LifecyclePhase::Failed, Some(reason.clone()));
                        self.append_lifecycle_log(&reason);
                        Err(reason)
                    }
                    ConnectionStart::Failed(restore_error) => {
                        let reason = format!(
                            "live-write failed: {error}; read-only restore failed: {restore_error}"
                        );
                        self.set_status(LifecyclePhase::Failed, Some(reason.clone()));
                        self.append_lifecycle_log(&reason);
                        Err(reason)
                    }
                }
            }
        }
    }

    fn retain_activation_supervisor(&self, supervisor: DaemonSupervisor) {
        // Unlike install_supervisor, a late shutdown flag is not permission to
        // kill a live, partly started owner whose outcome is still unknown.
        let mut close = self.session_close.lock().expect("session close mutex");
        let mut slot = self.supervisor.lock().expect("supervisor mutex");
        if slot
            .as_ref()
            .is_none_or(|sup| sup.shut_down && sup.child.is_none())
        {
            *slot = Some(supervisor);
        } else {
            close.deferred_installs.push(supervisor);
        }
    }

    /// OS pid of our owned child, if any. Test seam: lets process-level
    /// integration tests deliver an external SIGKILL to exactly the child we
    /// spawned (precise ownership, never a broad name/pattern match).
    #[cfg(test)]
    pub fn child_pid(&self) -> Option<u32> {
        self.supervisor
            .lock()
            .expect("supervisor mutex")
            .as_ref()?
            .child_pid()
    }

    // ── Production crash-monitor ────────────────────────────────────────────

    /// Pure decision for one poll tick. No I/O, no locks — testable in isolation.
    pub fn poll_decision(
        ownership: Ownership,
        child_exited: bool,
        shutdown_requested: bool,
    ) -> MonitorPollDecision {
        if shutdown_requested {
            return MonitorPollDecision::Stop;
        }
        if ownership == Ownership::Owned && child_exited {
            return MonitorPollDecision::Recover;
        }
        MonitorPollDecision::Skip
    }

    /// Start the background crash-monitor thread. Idempotent: a second call
    /// returns `false` without spawning a duplicate watcher. The thread holds a
    /// `Weak<Self>` so it cannot extend the runtime's lifetime past the last
    /// strong reference (prevents leaks on early exit).
    ///
    /// Returns `true` if the monitor was started by this call, `false` if it
    /// was already running.
    pub fn start_crash_monitor(self: &std::sync::Arc<Self>) -> bool {
        let mut slot = self.monitor_thread.lock().expect("monitor thread mutex");
        if slot.is_some() {
            return false; // already running
        }

        let weak = std::sync::Weak::clone(&std::sync::Arc::downgrade(self));
        let handle = std::thread::Builder::new()
            .name("anteloped-crash-monitor".into())
            .spawn(move || {
                // Poll interval: 100 ms is responsive enough for UX while
                // keeping CPU negligible (< 1 % in steady state).
                const POLL_INTERVAL: Duration = Duration::from_millis(100);
                const HEALTH_INTERVAL: Duration = Duration::from_secs(1);
                let mut last_health = None;
                let mut health_failures = 0;

                loop {
                    // Promote the weak reference; if all strong refs are gone
                    // the runtime has been dropped and we can stop cleanly.
                    let rt = match weak.upgrade() {
                        Some(r) => r,
                        None => break,
                    };

                    // 1. Shutdown check before touching supervisor.
                    if rt
                        .shutdown_requested
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        break;
                    }

                    let _transition = match rt.transition() {
                        Ok(gate) => gate,
                        Err(_) => {
                            std::thread::sleep(POLL_INTERVAL);
                            continue;
                        }
                    };

                    // 2. Peek at supervisor ownership + child status.
                    let (ownership, exited) = {
                        let mut guard = rt.supervisor.lock().expect("supervisor mutex");
                        match guard.as_mut() {
                            Some(sup) => {
                                let own = sup.ownership();
                                let exit = sup.child_exited();
                                drop(guard);
                                (own, exit)
                            }
                            None => {
                                drop(guard);
                                (Ownership::Attached, false) // no daemon → skip
                            }
                        }
                    };

                    // 3. Pure decision (no locks held).
                    let shutdown_now = rt
                        .shutdown_requested
                        .load(std::sync::atomic::Ordering::Acquire);
                    let decision = Self::poll_decision(ownership, exited, shutdown_now);

                    match decision {
                        MonitorPollDecision::Stop => break,
                        MonitorPollDecision::Skip => {
                            let now = Instant::now();
                            if last_health
                                .is_none_or(|last| now.duration_since(last) >= HEALTH_INTERVAL)
                            {
                                rt.check_health(&mut health_failures);
                                last_health = Some(Instant::now());
                            }
                        }
                        MonitorPollDecision::Recover => {
                            // Release the supervisor lock before calling into
                            // handle_crash (which will re-lock it internally).
                            drop(rt.supervisor.lock().expect("supervisor mutex"));

                            // Separate clones: the method receiver owns one Arc;
                            // the restart closure captures a different one, so the
                            // closure body references no occurrence of `rt`.
                            let config = rt.config();
                            let crash_rt = std::sync::Arc::clone(&rt);
                            let restart_rt = std::sync::Arc::clone(&rt);
                            crash_rt.handle_crash_locked(move || {
                                // Step 1: take the dead supervisor from the slot.
                                let dead_sup = {
                                    let mut slot =
                                        restart_rt.supervisor.lock().expect("supervisor mutex");
                                    slot.take()
                                };
                                if let Some(mut sup) = dead_sup {
                                    sup.shutdown(); // actual dead-child cleanup only
                                }

                                // Step 2: reconnect outside all locks.
                                match DaemonSupervisor::connect(&config) {
                                    Ok(new_sup) => {
                                        let owned = new_sup.ownership() == Ownership::Owned;
                                        let startup_error = new_sup.startup_error.clone();
                                        restart_rt.install_supervisor(new_sup);
                                        if let Some(error) = startup_error {
                                            Err(RecoveryRestartError::Preserved(error))
                                        } else if owned {
                                            Ok(())
                                        } else {
                                            // A compatible external daemon was discovered;
                                            // handle_crash publishes typed Attached state and
                                            // never kills a process we don't own.
                                            Err(RecoveryRestartError::Attached)
                                        }
                                    }
                                    Err(e) => Err(RecoveryRestartError::Failed(e.to_string())),
                                }
                            });

                            health_failures = 0;
                            last_health = None;
                        }
                    }

                    drop(_transition);
                    std::thread::sleep(POLL_INTERVAL);
                }
            })
            .expect("spawn crash monitor thread");

        *slot = Some(handle);
        true
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Path resolution (pure, unit-testable, no CWD dependency)
// ─────────────────────────────────────────────────────────────────────────────

/// Pure path resolver: takes all inputs as parameters so tests can exercise
/// every branch without mutating process-global env vars.
fn resolve_daemon_paths_from(
    binary_override: Option<PathBuf>,
    schema_override: Option<PathBuf>,
    socket_override: Option<PathBuf>,
    current_exe: Option<&Path>,
    manifest_dir: &Path,
) -> DaemonConfig {
    let workspace = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or(manifest_dir);

    // Socket
    let socket_path = socket_override.unwrap_or_else(|| PathBuf::from(ac_ipc::DEFAULT_SOCKET_PATH));

    // Binary: override → sibling-of-exe (Tauri sidecar) → dev fallback
    let daemon_bin = binary_override
        .or_else(|| {
            // Tauri places externalBin as a sibling of the app executable. The
            // packaged name is anteloped-sidecar (NOT plain "anteloped"): a
            // distinct name makes it impossible for tauri_build to overwrite
            // Cargo's debug/anteloped integration-test binary.
            let dir = current_exe.and_then(|exe| exe.parent().map(Path::to_path_buf));
            match dir {
                Some(dir) => {
                    let renamed = dir.join("anteloped-sidecar");
                    if renamed.exists() {
                        return Some(renamed);
                    }
                    // Legacy fallback for bundles produced before the rename.
                    let legacy = dir.join("anteloped");
                    if legacy.exists() {
                        return Some(legacy);
                    }
                    None
                }
                None => None,
            }
        })
        .unwrap_or_else(|| workspace.join("target").join("debug").join("anteloped"));

    // Schema
    let schema_path = schema_override
        .or_else(|| {
            // Bundled copy: Contents/Resources on macOS, usr/lib/<product> in
            // the Linux bundle. Both sit beside the directory holding the exe.
            current_exe.and_then(|exe| {
                let root = exe.parent().and_then(Path::parent)?;
                ["Resources", "lib/AntelopeControl"]
                    .iter()
                    .map(|dir| root.join(dir).join("devices/discrete4/report_format.json"))
                    .find(|p| p.exists())
            })
        })
        .unwrap_or_else(|| workspace.join("devices/discrete4/report_format.json"));

    DaemonConfig {
        socket_path,
        daemon_bin,
        schema_path,
        ..DaemonConfig::default()
    }
}

/// Production wrapper: reads environment variables and `current_exe()`, then
/// delegates to the pure helper.
pub fn resolve_daemon_paths() -> DaemonConfig {
    let binary_override = std::env::var_os("AC_DAEMON_BINARY").map(PathBuf::from);
    let schema_override = std::env::var_os("AC_DAEMON_SCHEMA").map(PathBuf::from);
    let socket_override = std::env::var_os("AC_DAEMON_SOCKET").map(PathBuf::from);
    let current_exe = std::env::current_exe().ok();
    #[cfg(debug_assertions)]
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // A shipped application must never fall back to the builder's filesystem.
    #[cfg(not(debug_assertions))]
    let manifest_dir = current_exe
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let mut config = resolve_daemon_paths_from(
        binary_override,
        schema_override,
        socket_override,
        current_exe.as_deref(),
        &manifest_dir,
    );
    // Explicit authorization recorded for this installation by its owner.
    // Standalone CLI defaults remain GET-only. No SET is sent on startup.
    let policy: serde_json::Value =
        serde_json::from_str(include_str!("../../../devices/discrete4/app_runtime.json"))
            .expect("embedded application policy");
    // No serial is passed: the daemon detects the attached Discrete 4.
    if policy["writes_enabled"] == true {
        config.extra_args = vec!["--device-control".into(), "--usage".into(), "1".into()];
        config.child_env = vec![("AC_LIVE_HID".into(), "I_ACCEPT_DEVICE_RISK".into())];
    }
    config
}

/// Identity recorded only from the ready owned daemon's same-user socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
    owner: u32,
}

#[derive(Clone)]
struct PendingRetry {
    socket: PathBuf,
    identity: SocketIdentity,
    pid: u32,
    request_id: String,
    token: Option<RetryToken>,
}

fn socket_identity(path: &Path) -> Result<Option<SocketIdentity>, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("daemon socket metadata unavailable: {error}")),
    };
    if !metadata.file_type().is_socket()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
    {
        return Err("daemon endpoint is not a single-link socket owned by this user; existing path preserved".into());
    }
    Ok(Some(SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        owner: metadata.uid(),
    }))
}

/// Manages daemon process ownership and readiness.
#[derive(Debug)]
pub struct DaemonSupervisor {
    ownership: Ownership,
    child: Option<Child>,
    socket_path: PathBuf,
    owned_socket: Option<SocketIdentity>,
    shut_down: bool,
    startup_error: Option<String>,
}

impl DaemonSupervisor {
    fn live_owned_child(&mut self) -> bool {
        self.ownership == Ownership::Owned
            && self
                .child
                .as_mut()
                .is_some_and(|child| !matches!(child.try_wait(), Ok(Some(_))))
    }

    fn unconfirmed_live_child(&mut self) -> bool {
        self.startup_error.is_some() && self.live_owned_child()
    }

    fn connect_startup(
        config: &DaemonConfig,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> ConnectionStart {
        let invalid = |detail| LifecycleError::LiveButInvalid {
            socket: config.socket_path.clone(),
            detail,
        };
        let initial = match socket_identity(&config.socket_path) {
            Ok(identity) => identity,
            Err(error) => return ConnectionStart::Failed(invalid(error)),
        };
        match probe(&config.socket_path, config.probe_timeout) {
            ProbeOutcome::Ready => {
                return ConnectionStart::Ready(Self::attached(&config.socket_path));
            }
            ProbeOutcome::LiveButInvalid(error) => {
                return ConnectionStart::Failed(invalid(error));
            }
            ProbeOutcome::AbsentOrStale => {}
        }
        if socket_identity(&config.socket_path).ok() != Some(initial) {
            return ConnectionStart::Failed(invalid(
                "Endpoint changed before startup; existing peer preserved".into(),
            ));
        }
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return ConnectionStart::Failed(LifecycleError::SpawnFailed {
                reason: "Application shutdown cancelled daemon startup".into(),
            });
        }
        let mut child = match Self::spawn_owned(config) {
            Ok(child) => child,
            Err(error) => return ConnectionStart::Failed(error),
        };
        let preserve = |child, error: LifecycleError| {
            let startup_error = Some(error.to_string());
            ConnectionStart::Preserved(
                Self {
                    ownership: Ownership::Owned,
                    child: Some(child),
                    socket_path: config.socket_path.clone(),
                    // No compatible readiness proof was observed. A later
                    // cached status must not fabricate endpoint ownership.
                    owned_socket: None,
                    shut_down: false,
                    startup_error,
                },
                error,
            )
        };
        let deadline = Instant::now() + config.readiness_timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return ConnectionStart::Failed(LifecycleError::PrematureExit {
                        code: status.code(),
                    });
                }
                Err(error) => {
                    return preserve(
                        child,
                        invalid(format!("Child exit status is unknown: {error}")),
                    );
                }
                Ok(None) => {}
            }
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return preserve(child, invalid("Startup was cancelled after spawn".into()));
            }
            match probe_owned_startup(&config.socket_path, child.id(), config.probe_timeout) {
                Ok(identity) => {
                    return ConnectionStart::Ready(Self {
                        ownership: Ownership::Owned,
                        child: Some(child),
                        socket_path: config.socket_path.clone(),
                        owned_socket: Some(identity),
                        shut_down: false,
                        startup_error: None,
                    });
                }
                Err(ProbeOutcome::LiveButInvalid(error)) => return preserve(child, invalid(error)),
                Err(ProbeOutcome::AbsentOrStale) => {}
                Err(ProbeOutcome::Ready) => unreachable!(),
            }
            if Instant::now() >= deadline {
                return preserve(
                    child,
                    LifecycleError::ReadinessTimeout {
                        socket: config.socket_path.clone(),
                        waited_ms: config.readiness_timeout.as_millis() as u64,
                    },
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Retry keeps its committed proof and Child handle if exit cannot be
    /// confirmed. Never discard an un-reaped live process after a failed stop.
    fn stop_for_retry(&mut self) -> Result<(), String> {
        if self.ownership != Ownership::Owned || self.shut_down {
            return Ok(());
        }
        if self.unconfirmed_live_child() {
            return Err(
                "Startup child is live and unconfirmed; stop refused; child preserved".into(),
            );
        }
        if let Some(child) = self.child.as_mut() {
            let exited = child
                .try_wait()
                .map_err(|error| {
                    format!("Owned daemon exit status is unavailable: {error}; child preserved")
                })?
                .is_some();
            if !exited {
                if let Err(error) = child.kill() {
                    if child
                        .try_wait()
                        .map_err(|error| error.to_string())?
                        .is_none()
                    {
                        return Err(format!(
                            "Owned daemon stop failed: {error}; committed child preserved"
                        ));
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    if child.try_wait().map_err(|error| format!("Owned daemon exit could not be confirmed: {error}; child preserved"))?.is_some() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err("Owned daemon did not exit after stop; committed child preserved for explicit review".into());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
        self.child.take();
        self.shut_down = true;
        if let Some(identity) = self.owned_socket {
            if socket_identity(&self.socket_path).ok().flatten() == Some(identity)
                && matches!(
                    probe(&self.socket_path, Duration::from_millis(200)),
                    ProbeOutcome::AbsentOrStale
                )
                && socket_identity(&self.socket_path).ok().flatten() == Some(identity)
            {
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }
        Ok(())
    }

    fn attached(socket_path: &Path) -> Self {
        Self {
            ownership: Ownership::Attached,
            child: None,
            socket_path: socket_path.into(),
            owned_socket: None,
            shut_down: false,
            startup_error: None,
        }
    }
    /// Return an attached/ready supervisor, or retain a live unconfirmed
    /// startup for installation with Failed status. An error never hides a
    /// live spawned Child. Callers must inspect startup_error before claiming
    /// success; install_supervisor enforces that distinction centrally.
    pub fn connect(config: &DaemonConfig) -> Result<Self, LifecycleError> {
        match Self::connect_startup(config, &std::sync::atomic::AtomicBool::new(false)) {
            ConnectionStart::Ready(supervisor) => Ok(supervisor),
            ConnectionStart::Preserved(supervisor, _) => Ok(supervisor),
            ConnectionStart::Failed(error) => Err(error),
        }
    }

    fn spawn_owned(config: &DaemonConfig) -> Result<Child, LifecycleError> {
        let mut cmd = Command::new(&config.daemon_bin);
        cmd.arg("--socket")
            .arg(&config.socket_path)
            .arg("--schema")
            .arg(&config.schema_path);
        for arg in &config.extra_args {
            cmd.arg(arg);
        }
        // Production diagnostics: the daemon's tracing output (startup mode,
        // serial, epoch, hydration failures, revocation reasons, restart
        // attempts) lands in a private rotating 0600 log so post-mortem
        // debugging survives app crashes. The authorization token is
        // env-only and is additionally redacted on every app-side append.
        let log_dir = config.log_dir.clone().unwrap_or_else(daemon_log_dir);
        let log = open_daemon_log_in(&log_dir).map_err(|error| LifecycleError::SpawnFailed {
            reason: format!("opening daemon log failed: {error}"),
        })?;
        let log_err = log
            .try_clone()
            .map_err(|error| LifecycleError::SpawnFailed {
                reason: format!("duplicating daemon log handle failed: {error}"),
            })?;
        cmd.stdout(Stdio::from(log)).stderr(Stdio::from(log_err));
        // One-shot child env: scoped to the spawned daemon process only.
        for (key, value) in &config.child_env {
            cmd.env(key, value);
        }

        match cmd.spawn() {
            Ok(c) => Ok(c),
            Err(e) => Err(LifecycleError::SpawnFailed {
                reason: format!("{} (bin: {})", e, config.daemon_bin.display()),
            }),
        }
    }

    /// The socket path this supervisor is bound to.
    // Recovery-only accessor: the pending bounded-crash-recovery task (daemon-crash-recovery)
    // must rebind a restarted daemon to the exact socket of the one that died. Allowed locally.
    #[allow(dead_code)]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Whether we own the daemon (and should clean it up on shutdown).
    pub fn ownership(&self) -> Ownership {
        self.ownership
    }

    /// Non-blocking check whether our owned child has exited. Returns `false`
    /// for attached supervisors (no child) so the monitor never polls a process
    /// it doesn't own. Uses `Child::try_wait()` which reaps the process if it
    /// has already terminated — safe to call repeatedly.
    pub fn child_exited(&mut self) -> bool {
        if let Some(ref mut child) = self.child {
            matches!(child.try_wait(), Ok(Some(_)))
        } else {
            false
        }
    }

    /// Update the ownership classification. Production recovery uses this when
    /// a restart attempt discovers an external daemon mid-recovery (connect()
    /// returned Attached instead of Owned). Tests also use it to set up initial
    /// state without going through the full connect path.
    pub fn set_ownership(&mut self, o: Ownership) {
        self.ownership = o;
        if o == Ownership::Attached {
            self.owned_socket = None;
        }
    }

    /// OS pid of our owned child, if any. Test seam only (process-level
    /// integration tests SIGKILL the exact child we own).
    #[cfg(test)]
    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    /// Cleanup after an explicit proof-authorized stop or actual child exit.
    /// A live Child is preserved: Rust ownership/readiness grants no stop right.
    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        if self.live_owned_child() {
            return;
        }
        self.shut_down = true;

        if self.ownership == Ownership::Owned {
            self.child.take(); // try_wait above already confirmed/reaped exit
        }
        // A refused connection does not prove path ownership: a replacement
        // file, symlink or different stale socket can also refuse connections.
        // Only our recorded same-user socket inode is eligible for cleanup.
        if self.ownership == Ownership::Owned {
            if let Some(identity) = self.owned_socket {
                if socket_identity(&self.socket_path).ok().flatten() == Some(identity)
                    && matches!(
                        probe(&self.socket_path, Duration::from_millis(200)),
                        ProbeOutcome::AbsentOrStale
                    )
                    && socket_identity(&self.socket_path).ok().flatten() == Some(identity)
                {
                    let _ = std::fs::remove_file(&self.socket_path);
                }
            }
        }
        // Attached daemons are never killed by us.
    }
}

impl Drop for DaemonSupervisor {
    fn drop(&mut self) {
        // Do not stop or unlink on scope exit, including successful readiness
        // followed by setup failure. Reaping an already dead child is harmless.
        if self.ownership == Ownership::Owned {
            if let Some(child) = self.child.as_mut() {
                let _ = child.try_wait();
            }
        }
    }
}

/// Attempt a bounded GetSnapshot IPC call against the given socket using the
/// existing `ac_ipc::call` (newline-delimited JSON RPC). Classifies the outcome
/// into Ready / AbsentOrStale / LiveButInvalid.
fn probe(socket_path: &Path, timeout: Duration) -> ProbeOutcome {
    match probe_cached_snapshot(socket_path, timeout) {
        Ok(_) => ProbeOutcome::Ready,
        Err(outcome) => outcome,
    }
}

/// Cached software state only, with the same total deadline and response cap as
/// health checks. Reading connection state never sends a device GET or SET.
fn probe_cached_snapshot(
    socket_path: &Path,
    timeout: Duration,
) -> Result<ac_ipc::DaemonSnapshot, ProbeOutcome> {
    let deadline = Instant::now() + timeout;
    let stream = match connect_probe_socket(socket_path, deadline) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(ProbeOutcome::AbsentOrStale)
        }
        Err(error) => {
            return Err(ProbeOutcome::LiveButInvalid(format!(
                "connecting daemon health socket: {error}"
            )))
        }
    };
    cached_snapshot_from_stream(stream, deadline)
}

fn probe_owned_startup(
    socket: &Path,
    pid: u32,
    timeout: Duration,
) -> Result<SocketIdentity, ProbeOutcome> {
    let deadline = Instant::now() + timeout;
    let before = socket_identity(socket)
        .map_err(ProbeOutcome::LiveButInvalid)?
        .ok_or(ProbeOutcome::AbsentOrStale)?;
    let stream = match connect_probe_socket(socket, deadline) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(ProbeOutcome::AbsentOrStale)
        }
        Err(error) => return Err(ProbeOutcome::LiveButInvalid(error.to_string())),
    };
    let actual = socket_peer_pid(&stream).map_err(|error| {
        ProbeOutcome::LiveButInvalid(format!("Startup endpoint process is unknown: {error}"))
    })?;
    if actual != pid {
        return Err(ProbeOutcome::LiveButInvalid(
            "Startup endpoint belongs to another process; both processes preserved".into(),
        ));
    }
    cached_snapshot_from_stream(stream, deadline)?;
    let after = socket_identity(socket).map_err(ProbeOutcome::LiveButInvalid)?;
    if Some(before) != after {
        return Err(ProbeOutcome::LiveButInvalid(
            "Startup endpoint changed while checking readiness".into(),
        ));
    }
    Ok(before)
}

fn socket_peer_pid(stream: &std::os::unix::net::UnixStream) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut length = std::mem::size_of_val(&pid) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut length,
            )
        };
        if result == 0 && length as usize == std::mem::size_of_val(&pid) && pid > 0 {
            return Ok(pid as u32);
        }
        Err(std::io::Error::last_os_error())
    }
    #[cfg(target_os = "linux")]
    {
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of_val(&credentials) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut length,
            )
        };
        if result == 0
            && length as usize == std::mem::size_of_val(&credentials)
            && credentials.pid > 0
        {
            return Ok(credentials.pid as u32);
        }
        Err(std::io::Error::last_os_error())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stream.as_raw_fd();
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Kernel peer process identity is unavailable",
        ))
    }
}

fn cached_snapshot_from_stream(
    stream: std::os::unix::net::UnixStream,
    deadline: Instant,
) -> Result<ac_ipc::DaemonSnapshot, ProbeOutcome> {
    let request = RpcRequest {
        id: 0,
        method: RpcMethod::GetSnapshot,
    };
    match probe_snapshot(stream, &request, deadline) {
        Ok(response) if response.error.is_none() => match response.result {
            Some(RpcResult::Snapshot(snapshot)) => Ok(snapshot),
            Some(other) => Err(ProbeOutcome::LiveButInvalid(format!(
                "expected Snapshot result, got {:?}",
                std::mem::discriminant(&other)
            ))),
            None => Err(ProbeOutcome::LiveButInvalid(
                "response had no result".into(),
            )),
        },
        Ok(response) => Err(ProbeOutcome::LiveButInvalid(format!(
            "daemon returned error: {}",
            response.error.unwrap_or_default()
        ))),
        Err(e) => {
            // Only a failed connection proves absence. An accepted peer that
            // closes, stalls or emits invalid data is live-but-invalid; never
            // spawn a competing process over that endpoint.
            Err(ProbeOutcome::LiveButInvalid(e.to_string()))
        }
    }
}

#[derive(Debug)]
enum RetryCallError {
    Transport(String),
    Refused(String),
    Invalid(String),
}

impl std::fmt::Display for RetryCallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) | Self::Refused(message) | Self::Invalid(message) => {
                formatter.write_str(message)
            }
        }
    }
}

fn new_retry_request_id() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut entropy| entropy.read_exact(&mut bytes))
        .map_err(|error| format!("Connection retry identity unavailable: {error}"))?;
    Ok(hex::encode(bytes))
}

fn cached_session_observation(
    socket: &Path,
    whole_deadline: Instant,
) -> Result<SessionObservation, String> {
    let deadline = whole_deadline.min(Instant::now() + Duration::from_secs(1));
    let stream = connect_probe_socket(socket, deadline)
        .map_err(|e| format!("Cached session observation unavailable: {e}"))?;
    let response = probe_snapshot(
        stream,
        &RpcRequest {
            id: 2,
            method: RpcMethod::SessionObservation,
        },
        deadline,
    )
    .map_err(|e| format!("Cached session observation unavailable: {e}"))?;
    if let Some(error) = response.error {
        return Err(error);
    }
    let Some(RpcResult::SessionObservation(observation)) = response.result else {
        return Err("Daemon did not return a cached session observation".into());
    };
    observation.validate()?;
    Ok(observation)
}

fn close_quiescence_call(
    socket: &Path,
    operation: CloseOperation,
    whole_deadline: Instant,
) -> Result<CloseReply, RetryCallError> {
    operation.validate().map_err(RetryCallError::Invalid)?;
    let deadline = whole_deadline.min(Instant::now() + Duration::from_secs(1));
    let stream = connect_probe_socket(socket, deadline)
        .map_err(|e| RetryCallError::Transport(e.to_string()))?;
    let response = probe_snapshot(
        stream,
        &RpcRequest {
            id: 3,
            method: RpcMethod::CloseQuiescence { operation },
        },
        deadline,
    )
    .map_err(|error| match error {
        ac_ipc::IpcError::Io(_) | ac_ipc::IpcError::EmptyResponse => {
            RetryCallError::Transport(error.to_string())
        }
        _ => RetryCallError::Invalid(error.to_string()),
    })?;
    if let Some(error) = response.error {
        return Err(RetryCallError::Refused(error));
    }
    let Some(RpcResult::CloseQuiescence(reply)) = response.result else {
        return Err(RetryCallError::Invalid(
            "Daemon did not return a close reservation proof".into(),
        ));
    };
    reply.validate().map_err(RetryCallError::Invalid)?;
    Ok(reply)
}

fn validate_close_reply(
    reply: &CloseReply,
    phase: Option<ClosePhase>,
    attempt: &SessionCloseAttempt,
) -> Result<(), String> {
    reply.validate()?;
    if reply.process_id != attempt.pid.ok_or("Close child PID missing")?
        || phase.is_some_and(|phase| reply.phase != phase)
    {
        return Err("Close proof belongs to another process or phase; child preserved".into());
    }
    match &reply.token {
        Some(token) => {
            if token.request_id != attempt.request_id
                || attempt
                    .token
                    .as_ref()
                    .is_some_and(|expected| expected != token)
                || attempt
                    .observation
                    .as_ref()
                    .is_some_and(|expected| !token.scope.matches(expected))
            {
                return Err("Close proof changed boot, request, reservation, owner revision or device scope; child preserved".into());
            }
        }
        None if reply.phase == ClosePhase::Absent && attempt.token.is_none() => {}
        None => return Err("Close proof omitted the original reservation token".into()),
    }
    Ok(())
}

fn retry_quiescence_call(
    socket: &Path,
    operation: RetryOperation,
    whole_deadline: Instant,
) -> Result<RetryReply, RetryCallError> {
    operation.validate().map_err(RetryCallError::Invalid)?;
    let deadline = whole_deadline.min(Instant::now() + Duration::from_secs(1));
    remaining_probe_time(deadline).map_err(|error| RetryCallError::Transport(error.to_string()))?;
    let stream = connect_probe_socket(socket, deadline)
        .map_err(|error| RetryCallError::Transport(error.to_string()))?;
    let request = RpcRequest {
        id: 1,
        method: RpcMethod::RetryQuiescence { operation },
    };
    let response = probe_snapshot(stream, &request, deadline).map_err(|error| match error {
        ac_ipc::IpcError::Io(_) | ac_ipc::IpcError::EmptyResponse => {
            RetryCallError::Transport(error.to_string())
        }
        _ => RetryCallError::Invalid(error.to_string()),
    })?;
    if let Some(error) = response.error {
        return Err(RetryCallError::Refused(error));
    }
    let Some(RpcResult::RetryQuiescence(reply)) = response.result else {
        return Err(RetryCallError::Invalid(
            "daemon did not return retry-quiescence proof".into(),
        ));
    };
    reply.validate().map_err(RetryCallError::Invalid)?;
    Ok(reply)
}

fn validate_retry_reply(
    reply: &RetryReply,
    phase: RetryPhase,
    request_id: &str,
    pid: u32,
    expected: Option<&RetryToken>,
) -> Result<RetryToken, String> {
    reply.validate()?;
    let token = reply
        .token
        .as_ref()
        .ok_or("daemon omitted the retry reservation token")?;
    if reply.phase != phase
        || reply.process_id != pid
        || reply.connected
        || reply.device_epoch != 0
        || token.request_id != request_id
        || expected.is_some_and(|expected| expected != token)
    {
        return Err(
            "retry proof belongs to another process, boot, request, reservation, scope or phase"
                .into(),
        );
    }
    Ok(token.clone())
}

fn remaining_probe_time(deadline: Instant) -> std::io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "daemon health probe deadline exceeded",
            )
        })
}

/// A local Unix connect can itself block when a listener's backlog is full.
/// Nonblocking connect plus poll keeps that step within the same probe bound.
fn connect_probe_socket(
    path: &Path,
    deadline: Instant,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    };
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid daemon socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dest, source) in address.sun_path.iter_mut().zip(bytes) {
        *dest = *source as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    remaining_probe_time(deadline)?;
    let result = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&address as *const libc::sockaddr_un).cast(),
            length,
        )
    };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if ![libc::EINPROGRESS, libc::EWOULDBLOCK, libc::EAGAIN]
            .contains(&error.raw_os_error().unwrap_or_default())
        {
            return Err(error);
        }
        loop {
            let timeout = remaining_probe_time(deadline)?
                .as_millis()
                .max(1)
                .min(i32::MAX as u128) as i32;
            let mut descriptor = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            match unsafe { libc::poll(&mut descriptor, 1, timeout) } {
                0 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "daemon socket connect timed out",
                    ))
                }
                value if value < 0 => {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                _ => {
                    let mut error: libc::c_int = 0;
                    let mut size = std::mem::size_of_val(&error) as libc::socklen_t;
                    if unsafe {
                        libc::getsockopt(
                            fd.as_raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_ERROR,
                            (&mut error as *mut libc::c_int).cast(),
                            &mut size,
                        )
                    } < 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    if error != 0 {
                        return Err(std::io::Error::from_raw_os_error(error));
                    }
                    break;
                }
            }
        }
    }
    let stream = std::os::unix::net::UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Every I/O iteration consumes the same wall-clock budget. A slow partial
/// frame cannot extend the timeout by repeatedly resetting a per-read timer.
fn wait_probe_socket(
    stream: &std::os::unix::net::UnixStream,
    events: libc::c_short,
    deadline: Instant,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        let timeout = remaining_probe_time(deadline)?
            .as_millis()
            .max(1)
            .min(i32::MAX as u128) as i32;
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events,
            revents: 0,
        };
        match unsafe { libc::poll(&mut descriptor, 1, timeout) } {
            0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "daemon probe deadline exceeded",
                ))
            }
            result if result < 0 => {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            _ => return Ok(()),
        }
    }
}

fn probe_snapshot(
    mut stream: std::os::unix::net::UnixStream,
    request: &RpcRequest,
    deadline: Instant,
) -> Result<ac_ipc::RpcResponse, ac_ipc::IpcError> {
    use std::io::{Read, Write};
    // macOS can reject SO_RCVTIMEO updates after a peer closes even while
    // buffered reply bytes remain. Poll one nonblocking socket instead of
    // resetting timeout options between chunks of a large cached snapshot.
    stream.set_nonblocking(true)?;
    let mut request_bytes = serde_json::to_vec(request)?;
    request_bytes.push(b'\n');
    if request_bytes.len() > ac_ipc::MAX_MESSAGE_BYTES {
        return Err(ac_ipc::IpcError::MessageTooLarge);
    }
    let mut sent = 0;
    while sent < request_bytes.len() {
        wait_probe_socket(&stream, libc::POLLOUT, deadline)?;
        match stream.write(&request_bytes[sent..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "daemon closed during health request",
                )
                .into())
            }
            Ok(n) => sent += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let mut response_bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        wait_probe_socket(&stream, libc::POLLIN, deadline)?;
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) => {
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("reading daemon probe response: {error}"),
                )
                .into())
            }
        };
        if n == 0 {
            return Err(ac_ipc::IpcError::EmptyResponse);
        }
        let newline = chunk[..n].iter().position(|byte| *byte == b'\n');
        response_bytes.extend_from_slice(&chunk[..newline.map_or(n, |index| index + 1)]);
        if response_bytes.len() > ac_ipc::response_limit(&request.method) {
            return Err(ac_ipc::IpcError::MessageTooLarge);
        }
        if newline.is_some() {
            let response: ac_ipc::RpcResponse = serde_json::from_slice(&response_bytes)?;
            if response.id != request.id {
                return Err(ac_ipc::IpcError::MismatchedId {
                    expected: request.id,
                    actual: response.id,
                });
            }
            return Ok(response);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "daemon_lifecycle_close_tests.rs"]
mod session_close_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    include!("daemon_lifecycle_activation_tests.rs");
    include!("daemon_lifecycle_startup_tests.rs");

    // ── Bounded crash-recovery decision (pure, time-free) ──────────────────
    #[test]
    fn first_recovery_step_publishes_recovering_and_retries() {
        let policy = RecoveryPolicy::default();
        let d = policy.decide(0, false);
        assert_eq!(
            d.phase,
            LifecyclePhase::Recovering,
            "first retry must be typed Recovering"
        );
        assert_eq!(d.action, RecoveryAction::Retry);
        assert_eq!(
            d.attempt, 1,
            "attempt is a 1-based count of the upcoming retry"
        );
    }

    #[test]
    fn repeated_crashes_exhaust_the_retry_budget_then_fail() {
        let policy = RecoveryPolicy { max_attempts: 3 };
        for used in 0..3u8 {
            let d = policy.decide(used, false);
            assert_eq!(
                d.phase,
                LifecyclePhase::Recovering,
                "within budget should recover (used={used})"
            );
            assert_eq!(d.action, RecoveryAction::Retry);
        }
        let d = policy.decide(3, false);
        assert_eq!(
            d.phase,
            LifecyclePhase::Failed,
            "exhausted budget must be Failed"
        );
        assert_eq!(d.action, RecoveryAction::GiveUp);
    }

    #[test]
    fn shutdown_during_recovery_cancels_before_another_retry() {
        let policy = RecoveryPolicy::default();
        let d = policy.decide(0, true);
        assert_eq!(
            d.action,
            RecoveryAction::Cancelled,
            "shutdown must cancel recovery"
        );
        assert_ne!(
            d.phase,
            LifecyclePhase::Recovering,
            "cancellation must not resurrect Recovering"
        );
    }

    // ── Slice B: Runtime-level crash-recovery transitions ───────────────────

    /// Helper: build a minimal LifecycleRuntime with explicit retry budget.
    fn test_runtime_with_policy(max_attempts: u8) -> LifecycleRuntime {
        LifecycleRuntime::new_with_recovery_policy(
            DaemonConfig::default(),
            RecoveryPolicy { max_attempts },
        )
    }

    #[test]
    fn owned_crash_publishes_recovering_and_increments_attempt() {
        let rt = test_runtime_with_policy(3);
        // Simulate initial healthy state.
        rt.install_supervisor(DaemonSupervisor {
            ownership: Ownership::Owned,
            child: None,
            socket_path: PathBuf::from("/tmp/ac-test-sock"),
            shut_down: false,
            startup_error: None,
            owned_socket: None,
        });
        assert_eq!(rt.status().phase, LifecyclePhase::Running);

        // Crash notification via the production executor: first attempt fails
        // (simulated), so status must be typed Recovering with attempt 1.
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = attempts.clone();
        rt.handle_crash(move || {
            if a.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("first attempt fails".into())
            } else {
                Ok(())
            }
        });

        // Attempt 1 failed → Recovering published; attempt 2 succeeded →
        // Running with budget reset for the next distinct incident.
        assert_eq!(
            rt.status().phase,
            LifecyclePhase::Running,
            "successful second attempt must reach Running"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "two restart calls");
    }

    #[test]
    fn recovering_phase_is_visible_between_attempts() {
        let rt = test_runtime_with_policy(3);
        install_owned(&rt);

        // Every restart fails; after the FIRST failure the executor must have
        // already published Recovering + attempt 1 before trying again.
        let rt = std::sync::Arc::new(rt);
        let observed: Arc<Mutex<Vec<(LifecyclePhase, u8)>>> = Arc::new(Mutex::new(Vec::new()));
        let obs = observed.clone();
        let inner = std::sync::Arc::clone(&rt);
        rt.handle_crash(move || {
            let s = inner.status();
            obs.lock().unwrap().push((s.phase, s.restart_attempt));
            Err("always fails".into())
        });

        // First observation is taken inside the closure BEFORE its own restart:
        // it should show Recovering/attempt 1 (published by iteration 1).
        let first = &observed.lock().unwrap()[0];
        assert_eq!(
            first.0,
            LifecyclePhase::Recovering,
            "Recovering must be visible during recovery, not stale Running"
        );
        assert_eq!(first.1, 1, "attempt 1 published before first restart");
    }

    #[test]
    fn repeated_owned_crashes_exhaust_budget_then_failed() {
        let rt = test_runtime_with_policy(2);
        install_owned(&rt);

        // All attempts fail → budget of 2 exhausted → Failed.
        rt.handle_crash(|| Err("spawn keeps failing".into()));

        assert_eq!(
            rt.status().phase,
            LifecyclePhase::Failed,
            "exhausted must be Failed"
        );
        assert_ne!(rt.status().phase, LifecyclePhase::Recovering);
    }

    #[test]
    fn attached_daemon_failure_does_not_trigger_recovery() {
        let rt = test_runtime_with_policy(3);
        rt.install_supervisor(DaemonSupervisor {
            ownership: Ownership::Attached,
            child: None,
            socket_path: PathBuf::from("/tmp/ac-test-sock"),
            shut_down: false,
            startup_error: None,
            owned_socket: None,
        });
        assert_eq!(rt.status().phase, LifecyclePhase::Attached);

        // Crash notification for an Attached daemon surfaces typed Failed
        // status but never invokes restart or cleanup.
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let s = rt.status();
        assert_eq!(
            s.phase,
            LifecyclePhase::Failed,
            "attached daemon crash must surface typed Failed"
        );
        assert_eq!(s.restart_attempt, 0, "attempt must stay 0 for attached");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "attached daemon must never be restarted"
        );
        assert!(
            s.error.as_deref().is_some_and(|e| e.contains("attached")),
            "error should indicate attached daemon failure"
        );
    }

    #[test]
    fn shutdown_during_recovery_prevents_further_restart() {
        let rt = test_runtime_with_policy(5);
        install_owned(&rt);

        // Shutdown begins (publishes Stopped) BEFORE any crash handling.
        activation_cleanup(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);

        // Late crash after shutdown must NOT resurrect Recovering or spawn:
        // the executor's per-attempt shutdown check returns immediately.
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Err("must not be called".into())
        });

        assert_ne!(
            rt.status().phase,
            LifecyclePhase::Recovering,
            "post-shutdown crash must not re-enter Recovering"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no restart attempts may run after shutdown"
        );
    }

    #[test]
    fn recovery_cannot_overwrite_stopped_after_shutdown() {
        let rt = test_runtime_with_policy(3);
        install_owned(&rt);

        // Enter recovering state (first attempt fails), then succeed so we
        // return to Running before shutting down cleanly.
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = attempts.clone();
        rt.handle_crash(move || {
            if a.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("first attempt fails".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(rt.status().phase, LifecyclePhase::Running);

        // Shutdown.
        activation_cleanup(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);

        // Verify the phase stays Stopped — no late write can override it.
        let s = rt.status();
        assert_eq!(s.phase, LifecyclePhase::Stopped);
        assert!(s.error.is_none(), "no error expected on clean shutdown");
    }

    /// Pre-serialize a valid production snapshot response using Rust types.
    /// Returns the exact bytes that `ac_ipc::call()` will deserialize successfully.
    fn valid_snapshot_response_bytes() -> Vec<u8> {
        let response = ac_ipc::RpcResponse::success(
            0,
            RpcResult::Snapshot(ac_ipc::DaemonSnapshot {
                connected: true,
                ..Default::default()
            }),
        );
        let json = serde_json::to_string(&response).unwrap();
        format!("{}\n", json).into_bytes()
    }

    // ── Slice C: Restart executor (injected restart fn, no real sleeping) ──

    /// Helper: install an owned supervisor for executor tests.
    fn install_owned(rt: &LifecycleRuntime) {
        rt.install_supervisor(DaemonSupervisor {
            ownership: Ownership::Owned,
            child: None,
            socket_path: PathBuf::from("/tmp/ac-exec-test"),
            shut_down: false,
            startup_error: None,
            owned_socket: None,
        });
    }

    #[test]
    fn executor_success_resets_budget_for_next_incident() {
        let rt = test_runtime_with_policy(3);
        install_owned(&rt);

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let s = rt.status();
        assert_eq!(s.phase, LifecyclePhase::Running, "success → Running");
        // Budget reset: the NEXT distinct crash incident starts fresh.
        assert_eq!(
            s.restart_attempt, 0,
            "budget resets after successful recovery"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one restart call");
    }

    #[test]
    fn executor_failure_is_bounded_to_max_attempts() {
        let rt = test_runtime_with_policy(2);
        install_owned(&rt);

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Err("spawn failed".into())
        });

        // Budget of 2: exactly 2 attempts before giving up.
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "must not exceed max_attempts"
        );
        assert_eq!(
            rt.status().phase,
            LifecyclePhase::Failed,
            "exhausted → Failed"
        );
        assert_eq!(rt.status().restart_attempt, 2, "final attempt == budget");
    }

    #[test]
    fn executor_exhaustion_publishes_failed_with_final_count() {
        let rt = test_runtime_with_policy(3);
        install_owned(&rt);

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Err("boom".into())
        });

        let s = rt.status();
        assert_eq!(s.phase, LifecyclePhase::Failed);
        assert_eq!(s.restart_attempt, 3, "final count must be the budget");
        assert!(
            s.error.as_deref().is_some_and(|e| e.contains("3")),
            "error should reference the exhausted count"
        );
    }

    #[test]
    fn shutdown_between_attempts_prevents_further_calls() {
        let rt = test_runtime_with_policy(5);
        install_owned(&rt);

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Shutdown.
        activation_cleanup(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);

        // Late crash after shutdown: no further executor calls.
        let c2 = calls.clone();
        rt.handle_crash(move || {
            c2.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no additional call after shutdown"
        );
    }

    #[test]
    fn attached_daemon_failure_makes_zero_restart_calls() {
        let rt = test_runtime_with_policy(3);
        rt.install_supervisor(DaemonSupervisor {
            ownership: Ownership::Attached,
            child: None,
            socket_path: PathBuf::from("/tmp/ac-exec-test"),
            shut_down: false,
            startup_error: None,
            owned_socket: None,
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        assert_eq!(calls.load(Ordering::SeqCst), 0, "attached → zero restarts");
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        assert_eq!(rt.status().restart_attempt, 0);
    }

    /// A recovery attempt that discovers a compatible external daemon should
    /// transition to Attached (not Running/owned). The injected fn signals this
    /// via the `AttachExternal` return variant.
    #[test]
    fn executor_discovers_external_daemon_transitions_to_attached() {
        let rt = test_runtime_with_policy(3);
        install_owned(&rt);

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        rt.handle_crash(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Err(RecoveryRestartError::Attached)
        });

        assert_eq!(
            rt.status().phase,
            LifecyclePhase::Attached,
            "external daemon discovered → Attached"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one probe");
        assert_eq!(rt.status().ownership, Some(Ownership::Attached));
    }

    // ── Production crash-monitor poll-decision (pure, time-free) ────────────
    #[test]
    fn monitor_poll_owned_alive_no_recovery() {
        let d = LifecycleRuntime::poll_decision(
            Ownership::Owned,
            false, // child still alive
            false, // not shutting down
        );
        assert_eq!(d, MonitorPollDecision::Skip);
    }

    #[test]
    fn monitor_poll_owned_exited_invokes_recovery() {
        let d = LifecycleRuntime::poll_decision(
            Ownership::Owned,
            true, // child exited
            false,
        );
        assert_eq!(d, MonitorPollDecision::Recover);
    }

    #[test]
    fn monitor_poll_attached_never_recovers() {
        let d = LifecycleRuntime::poll_decision(
            Ownership::Attached,
            true, // attached daemon exited
            false,
        );
        assert_eq!(d, MonitorPollDecision::Skip);
    }

    #[test]
    fn monitor_poll_shutdown_before_exit_no_recovery() {
        let d = LifecycleRuntime::poll_decision(
            Ownership::Owned,
            false,
            true, // shutdown already requested
        );
        assert_eq!(d, MonitorPollDecision::Stop);
    }

    #[test]
    fn monitor_poll_shutdown_after_exit_but_before_restart_no_recovery() {
        // Shutdown observed between try_wait and recovery invocation.
        let d = LifecycleRuntime::poll_decision(
            Ownership::Owned,
            true, // exit was seen
            true, // but shutdown is now set
        );
        assert_eq!(d, MonitorPollDecision::Stop);
    }

    #[test]
    fn starting_crash_monitor_twice_is_idempotent() {
        use std::sync::Arc;
        let rt = Arc::new(LifecycleRuntime::new(DaemonConfig::default()));
        assert!(rt.start_crash_monitor(), "first start must succeed");
        assert!(
            !rt.start_crash_monitor(),
            "second start must be rejected (idempotent)"
        );
    }

    /// RAII mock daemon: listens on `socket`, responds to every GetSnapshot with
    /// a valid serialized snapshot. Clean shutdown via stop flag + thread join.
    struct MockDaemon {
        socket: PathBuf,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockDaemon {
        fn start(socket: &Path) -> Self {
            let _ = std::fs::remove_file(socket);
            let listener = UnixListener::bind(socket).expect("bind socket");
            listener.set_nonblocking(true).expect("set nonblocking");
            let worker_listener = listener.try_clone().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = Arc::clone(&stop);
            let response_bytes = valid_snapshot_response_bytes();
            let resp_clone = response_bytes.clone();

            let handle = thread::spawn(move || loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match worker_listener.accept() {
                    Ok((mut stream, _)) => {
                        // Consume the FULL request line (until '\n') before
                        // responding, mirroring the real daemon's read-then-reply
                        // order. A single best-effort read can return 0 bytes on
                        // WouldBlock; replying and closing at that point races the
                        // client's own write of the JSON + newline and surfaces as
                        // "Broken pipe" -> misclassified LiveButInvalid.
                        let mut buf = [0u8; 4096];
                        let deadline = Instant::now() + Duration::from_millis(500);
                        while Instant::now() < deadline {
                            match stream.read(&mut buf) {
                                Ok(0) => break,                              // peer closed first
                                Ok(n) if buf[..n].contains(&b'\n') => break, // full line in
                                Ok(_) => {} // partial -- keep reading
                                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(1));
                                }
                                Err(_) => break,
                            }
                        }
                        // Send the pre-serialized valid response.
                        let _ = stream.write_all(&resp_clone);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            });

            Self {
                socket: socket.to_path_buf(),
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Wake the accept loop with a dummy connection.
            let _ = std::os::unix::net::UnixStream::connect(&self.socket);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    /// RAII mock daemon that responds with INVALID bytes (simulates a live but
    /// incompatible or malformed external daemon).
    struct InvalidMockDaemon {
        socket: PathBuf,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl InvalidMockDaemon {
        fn start(socket: &Path) -> Self {
            let _ = std::fs::remove_file(socket);
            let listener = UnixListener::bind(socket).expect("bind socket");
            listener.set_nonblocking(true).expect("set nonblocking");
            let worker_listener = listener.try_clone().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = Arc::clone(&stop);

            let handle = thread::spawn(move || loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match worker_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.write_all(b"NOT-VALID-JSON\n");
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            });

            Self {
                socket: socket.to_path_buf(),
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for InvalidMockDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = std::os::unix::net::UnixStream::connect(&self.socket);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    /// Helper: write an executable script to a temp path.
    fn write_executable(path: &Path, content: &str) {
        std::fs::write(path, content).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn attach_to_existing_daemon_does_not_spawn_child() {
        let socket =
            std::env::temp_dir().join(format!("ac-lifecycle-attach-{}.sock", std::process::id()));
        let _mock = MockDaemon::start(&socket);

        let config = DaemonConfig {
            socket_path: socket.clone(),
            daemon_bin: PathBuf::from("/nonexistent/anteloped"), // should NOT be spawned
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_secs(2),
            probe_timeout: Duration::from_millis(300),
        };

        let supervisor =
            DaemonSupervisor::connect(&config).expect("should attach to existing daemon");
        assert_eq!(supervisor.ownership(), Ownership::Attached);
        assert_eq!(supervisor.socket_path(), &socket);
        drop(supervisor);
    }

    #[test]
    fn spawn_daemon_and_wait_for_valid_snapshot() {
        let socket =
            std::env::temp_dir().join(format!("ac-lifecycle-spawn-{}.sock", std::process::id()));
        let bin = std::env::temp_dir().join(format!("mock_anteloped_{}", std::process::id()));
        let resp_file = std::env::temp_dir().join(format!("mock_resp_{}.json", std::process::id()));

        // Pre-serialize a valid response using production Rust types.
        let resp_bytes = valid_snapshot_response_bytes();
        std::fs::write(&resp_file, &resp_bytes).unwrap();

        // Shell fixture: exec python3 so SIGTERM kills the right process.
        let script = format!(
            r#"#!/bin/bash
SOCKET=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --socket) SOCKET="$2"; shift 2;;
    *) shift;;
  esac
done
exec python3 -c "
import socket, os, sys
sock_path = '{socket}'
if os.path.exists(sock_path):
    os.unlink(sock_path)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sock_path)
s.listen(5)
with open('{resp_file}', 'rb') as f:
    resp = f.read()
# Accept connections indefinitely until killed by SIGTERM/SIGKILL.
while True:
    try:
        conn, _ = s.accept()
    except Exception:
        break
    data = b''
    while b'\n' not in data:
        chunk = conn.recv(4096)
        if not chunk: break
        data += chunk
    conn.sendall(resp)
    conn.close()
"
"#,
            socket = socket.display(),
            resp_file = resp_file.display(),
        );
        write_executable(&bin, &script);

        // Ensure no stale socket from a prior run.
        let _ = std::fs::remove_file(&socket);

        let config = DaemonConfig {
            socket_path: socket.clone(),
            daemon_bin: bin.clone(),
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_secs(8),
            probe_timeout: Duration::from_millis(300),
        };

        let mut supervisor =
            DaemonSupervisor::connect(&config).expect("should spawn and become ready");
        assert_eq!(supervisor.ownership(), Ownership::Owned);
        assert_eq!(supervisor.socket_path(), &socket);

        // Explicit inert test teardown reaps only the fake child created here.
        cleanup_test_supervisor(&mut supervisor);
        cleanup_test_supervisor(&mut supervisor); // idempotent

        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&resp_file);
    }

    #[test]
    fn premature_exit_returns_typed_error() {
        let socket = std::env::temp_dir().join(format!(
            "ac-lifecycle-premature-{}.sock",
            std::process::id()
        ));
        let bin = std::env::temp_dir().join(format!("mock_premature_{}", std::process::id()));
        write_executable(&bin, "#!/bin/bash\nexit 1\n");

        let config = DaemonConfig {
            socket_path: socket.clone(),
            daemon_bin: bin.clone(),
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_secs(3),
            probe_timeout: Duration::from_millis(200),
        };

        let result = DaemonSupervisor::connect(&config);
        assert!(
            result.is_err(),
            "should fail when daemon exits before readiness"
        );
        match result.unwrap_err() {
            LifecycleError::PrematureExit { code } => assert_eq!(code, Some(1)),
            e => panic!("expected PrematureExit, got {:?}", e),
        }
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_file(&bin);
    }

    #[test]
    fn readiness_timeout_preserves_live_unconfirmed_child() {
        let socket =
            std::env::temp_dir().join(format!("ac-lifecycle-timeout-{}.sock", std::process::id()));
        let bin = std::env::temp_dir().join(format!("mock_slow_{}", std::process::id()));
        write_executable(&bin, "#!/bin/bash\nexec sleep 30\n");

        let config = DaemonConfig {
            socket_path: socket.clone(),
            daemon_bin: bin.clone(),
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_millis(800),
            probe_timeout: Duration::from_millis(100),
        };

        let mut retained = DaemonSupervisor::connect(&config)
            .expect("a live unconfirmed child must remain represented");
        assert!(retained
            .startup_error
            .as_deref()
            .is_some_and(|error| error.contains("800 ms")));
        assert!(retained.owned_socket.is_none());
        retained.shutdown();
        assert!(!retained.child_exited(), "timeout is not stop authority");
        let child = retained.child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        retained.shutdown();
        assert!(!socket.exists(), "never-bound child created no socket");
        let _ = std::fs::remove_file(&bin);
    }

    #[test]
    fn shutdown_is_idempotent() {
        let socket =
            std::env::temp_dir().join(format!("ac-lifecycle-idem-{}.sock", std::process::id()));
        let _mock = MockDaemon::start(&socket);

        let config = DaemonConfig {
            socket_path: socket.clone(),
            daemon_bin: PathBuf::from("/nonexistent/anteloped"),
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_secs(2),
            probe_timeout: Duration::from_millis(300),
        };

        let mut supervisor = DaemonSupervisor::connect(&config).unwrap();
        assert_eq!(supervisor.ownership(), Ownership::Attached);
        supervisor.shutdown();
        supervisor.shutdown(); // second call must not panic or double-kill
        drop(supervisor);
    }

    #[test]
    fn attached_supervisor_drop_does_not_kill_external_daemon() {
        let socket = std::env::temp_dir().join(format!(
            "ac-lifecycle-drop-attach-{}.sock",
            std::process::id()
        ));
        let _mock = MockDaemon::start(&socket);

        let config = DaemonConfig {
            socket_path: socket.clone(),
            daemon_bin: PathBuf::from("/nonexistent/anteloped"),
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_secs(2),
            probe_timeout: Duration::from_millis(300),
        };

        {
            let supervisor = DaemonSupervisor::connect(&config).unwrap();
            assert_eq!(supervisor.ownership(), Ownership::Attached);
            // Drop here -- should NOT kill anything (no child).
        }
        // The mock daemon listener should still be alive (we can probe it again).
        let outcome = probe(&socket, Duration::from_millis(500));
        assert!(
            matches!(outcome, ProbeOutcome::Ready),
            "external daemon should still respond after supervisor drop"
        );
    }

    #[test]
    fn production_config_never_enables_fake_transport() {
        let config = DaemonConfig::default();
        assert!(
            !config.extra_args.iter().any(|a| a == "--fake-transport"),
            "production default must not include --fake-transport"
        );
    }

    /// Stale socket file (exists on disk, no listener) must be classified as
    /// safe-to-spawn, not as live-but-invalid. This is a common macOS condition
    /// after a daemon crashes without unlinking its socket.
    #[test]
    fn stale_socket_file_is_classified_safe_to_spawn() {
        let socket =
            std::env::temp_dir().join(format!("ac-lifecycle-stale-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);

        // Create a real socket file, then drop the listener so it's stale.
        {
            let listener = UnixListener::bind(&socket).expect("bind for stale test");
            drop(listener); // socket file remains on disk, but nothing listens
        }
        assert!(
            socket.exists(),
            "precondition: stale socket file must exist on disk"
        );

        let outcome = probe(&socket, Duration::from_millis(200));
        match outcome {
            ProbeOutcome::AbsentOrStale => {} // expected
            other => panic!("stale socket should be AbsentOrStale, got {:?}", other),
        }

        let _ = std::fs::remove_file(&socket);
    }

    /// A nonexistent socket path (never created) must also be safe-to-spawn.
    #[test]
    fn nonexistent_socket_path_is_safe_to_spawn() {
        // Keep the path short: macOS unix sockets are bounded by sun_path (~104 bytes)
        // and the per-user temp dir is already deep, so avoid long suffixes here.
        let socket = std::env::temp_dir().join(format!(
            "ac-lifecycle-nonexistent-{}.sock",
            std::process::id()
        ));
        assert!(!socket.exists(), "precondition: socket must not exist");

        let outcome = probe(&socket, Duration::from_millis(200));
        match outcome {
            ProbeOutcome::AbsentOrStale => {} // expected
            other => panic!(
                "nonexistent socket should be AbsentOrStale, got {:?}",
                other
            ),
        }
    }

    /// Fail-closed: a live but invalid endpoint must NOT cause the configured
    /// binary to be spawned. This protects against contending with an external
    /// daemon (e.g. stock panel or a physical Discrete4's daemon).
    #[test]
    fn invalid_live_endpoint_does_not_spawn_configured_binary() {
        let socket = std::env::temp_dir().join(format!(
            "ac-lifecycle-invalid-live-{}.sock",
            std::process::id()
        ));
        // Clean up any stale artifacts from a prior interrupted run.
        let bin =
            std::env::temp_dir().join(format!("mock_should_not_launch_{}", std::process::id()));
        let marker = std::env::temp_dir().join(format!("launched_marker_{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);

        let _mock = InvalidMockDaemon::start(&socket);

        // Use a script that would create a marker file if launched.
        write_executable(
            &bin,
            &format!("#!/bin/bash\ntouch '{}'\nsleep 30\n", marker.display()),
        );

        let config = DaemonConfig {
            socket_path: socket.clone(),
            daemon_bin: bin.clone(),
            schema_path: PathBuf::from("devices/discrete4/report_format.json"),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_secs(2),
            probe_timeout: Duration::from_millis(200),
        };

        let result = DaemonSupervisor::connect(&config);
        assert!(result.is_err(), "should fail against invalid live endpoint");
        match result.unwrap_err() {
            LifecycleError::LiveButInvalid { detail, .. } => {
                assert!(
                    !detail.is_empty(),
                    "LiveButInvalid should carry diagnostic detail"
                );
            }
            e => panic!(
                "expected LiveButInvalid (fail-closed), got {:?} — binary may have been spawned",
                e
            ),
        }
        // The marker file must NOT exist -- the configured binary was never launched.
        assert!(
            !marker.exists(),
            "configured binary should NOT be launched when a live-but-invalid endpoint exists"
        );

        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&marker);
    }

    // ── Path resolver tests (pure helper -- no env mutation, no concurrency race) ──

    /// Binary and schema overrides must win over packaged/dev fallbacks.
    #[test]
    fn binary_and_schema_overrides_win() {
        let fake_bin = PathBuf::from("/custom/my-daemon");
        let fake_schema = PathBuf::from("/custom/report_format.json");
        let manifest = PathBuf::from("/workspace/crates/ac-ui");

        let config = resolve_daemon_paths_from(
            Some(fake_bin.clone()),
            Some(fake_schema.clone()),
            None,
            None,
            &manifest,
        );
        assert_eq!(config.daemon_bin, fake_bin);
        assert_eq!(config.schema_path, fake_schema);
    }

    /// Socket override must be honored.
    #[test]
    fn socket_override_is_honored() {
        let custom = PathBuf::from("/tmp/custom-socket.sock");
        let manifest = PathBuf::from("/workspace/crates/ac-ui");

        let config = resolve_daemon_paths_from(None, None, Some(custom.clone()), None, &manifest);
        assert_eq!(config.socket_path, custom);
    }

    /// Without any overrides and no current_exe, dev fallbacks must be absolute
    /// paths derived from the workspace root (not CWD-relative).
    #[test]
    fn dev_fallbacks_are_absolute() {
        let manifest = PathBuf::from("/home/antelopecontrol/Documents/AntelopeControl/crates/ac-ui");

        let config = resolve_daemon_paths_from(None, None, None, None, &manifest);
        assert!(
            config.schema_path.is_absolute(),
            "schema path must be absolute: {}",
            config.schema_path.display()
        );
        assert!(
            config.daemon_bin.is_absolute(),
            "daemon binary must be absolute: {}",
            config.daemon_bin.display()
        );
        assert!(
            config.socket_path.is_absolute(),
            "socket path must be absolute: {}",
            config.socket_path.display()
        );
        // Dev fallback schema should point into the workspace devices/ tree.
        assert!(
            config
                .schema_path
                .ends_with("devices/discrete4/report_format.json"),
            "dev schema should be workspace devices/discrete4/report_format.json, got {}",
            config.schema_path.display()
        );
    }

    /// When a packaged Resources layout exists on disk and no override is set,
    /// the resolver must prefer it over the dev fallback.
    #[test]
    fn packaged_resources_preferred_over_dev_fallback() {
        let dir =
            std::env::temp_dir().join(format!("ac-lifecycle-packaged-{}", std::process::id()));
        // Simulate: MyApp.app/Contents/Resources/devices/discrete4/report_format.json
        let resources = dir.join("MyApp.app").join("Contents").join("Resources");
        let schema_dest = resources
            .join("devices")
            .join("discrete4")
            .join("report_format.json");
        std::fs::create_dir_all(schema_dest.parent().unwrap()).unwrap();
        std::fs::write(&schema_dest, b"{}\n").unwrap();

        // current_exe would be MyApp.app/Contents/MacOS/MyApp
        let exe = dir
            .join("MyApp.app")
            .join("Contents")
            .join("MacOS")
            .join("MyApp");

        let manifest = PathBuf::from("/workspace/crates/ac-ui");
        let config = resolve_daemon_paths_from(None, None, None, Some(exe.as_path()), &manifest);
        assert_eq!(
            config.schema_path, schema_dest,
            "packaged Resources schema must win over dev fallback"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tauri places externalBin as a sibling of the app executable under
    /// Contents/MacOS/. The resolver must detect and select it over dev fallback.
    #[test]
    fn packaged_binary_sibling_is_selected() {
        let dir = std::env::temp_dir().join(format!("ac-lifecycle-sibling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Create: MyApp.app/Contents/MacOS/AntelopeControl (UI binary)
        //         MyApp.app/Contents/MacOS/anteloped     (daemon sidecar)
        let macos_dir = dir.join("MyApp.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos_dir).unwrap();
        let ui_exe = macos_dir.join("AntelopeControl");
        let daemon_sidecar = macos_dir.join("anteloped");
        std::fs::write(&ui_exe, b"#!/bin/sh\n").unwrap();
        std::fs::write(&daemon_sidecar, b"#!/bin/sh\n").unwrap();

        let manifest = PathBuf::from("/workspace/crates/ac-ui");
        let config = resolve_daemon_paths_from(None, None, None, Some(ui_exe.as_path()), &manifest);
        assert_eq!(
            config.daemon_bin, daemon_sidecar,
            "sibling anteloped must be selected over dev fallback"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Race condition: the background setup thread can finish `DaemonSupervisor::connect()`
    /// AFTER `RunEvent::Exit` has already called `LifecycleRuntime::shutdown()`.
    /// A late `install_supervisor()` must NOT move phase off `Stopped`, must leave
    /// the supervisor slot empty, and must NOT kill an attached external daemon.
    #[test]
    fn late_install_after_shutdown_stays_stopped() {
        let socket = std::env::temp_dir().join(format!(
            "ac-lifecycle-exit-race-{}.sock",
            std::process::id()
        ));
        let mock = MockDaemon::start(&socket);

        let config = DaemonConfig {
            daemon_bin: std::path::PathBuf::from("/usr/bin/true"),
            schema_path: std::path::PathBuf::from("/dev/null"),
            socket_path: socket.clone(),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_millis(500),
            probe_timeout: Duration::from_millis(500),
        };

        let runtime = LifecycleRuntime::new(config.clone());

        // Simulate app exit: shutdown() transitions to Stopped.
        runtime.shutdown();
        assert_eq!(runtime.status().phase, LifecyclePhase::Stopped);

        // Now the background thread finishes and tries to install a supervisor.
        let sup = DaemonSupervisor::connect(&config).expect("should attach to running mock");
        runtime.install_supervisor(sup);

        // Phase must remain Stopped — a late arrival cannot resurrect the lifecycle.
        assert_eq!(
            runtime.status().phase,
            LifecyclePhase::Stopped,
            "late install after shutdown must keep phase Stopped"
        );

        // Supervisor slot must be empty (rejected, not retained).
        assert!(
            !runtime.has_supervisor(),
            "supervisor slot must be None after rejection"
        );

        // The attached external daemon must still be alive (not killed by the
        // rejected install -- it was never owned by us).
        let probe = DaemonSupervisor::connect(&config)
            .expect("attached mock must still be reachable after rejection");
        drop(probe);

        drop(mock);
    }

    /// A late `set_status(Failed)` from the background thread after shutdown must
    /// NOT overwrite the `Stopped` phase.
    #[test]
    fn late_failed_after_shutdown_stays_stopped() {
        let socket = std::env::temp_dir().join(format!(
            "ac-lifecycle-exit-fail-{}.sock",
            std::process::id()
        ));
        let config = DaemonConfig {
            daemon_bin: std::path::PathBuf::from("/usr/bin/true"),
            schema_path: std::path::PathBuf::from("/dev/null"),
            socket_path: socket.clone(),
            extra_args: vec![],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_millis(500),
            probe_timeout: Duration::from_millis(500),
        };

        let runtime = LifecycleRuntime::new(config);

        // Simulate app exit.
        runtime.shutdown();
        assert_eq!(runtime.status().phase, LifecyclePhase::Stopped);

        // Background thread's connect() fails and tries to record Failed.
        runtime.set_status(LifecyclePhase::Failed, Some("late startup failure".into()));

        // Phase must remain Stopped — a late error cannot resurrect it.
        assert_eq!(
            runtime.status().phase,
            LifecyclePhase::Stopped,
            "late set_status(Failed) after shutdown must keep phase Stopped"
        );
    }

    // ── Process-level lifecycle integration (real anteloped binary) ─────────

    /// Locate the real `anteloped` binary built by the workspace. Skips the
    /// test (with a clear message) when the workspace has not been built.
    fn real_daemon_bin() -> Option<std::path::PathBuf> {
        let exe = std::env::current_exe().ok()?;
        // target/debug/deps/<test-hash> → target/debug/anteloped
        let debug_dir = exe.parent()?.parent()?;
        let bin = debug_dir.join("anteloped");
        if bin.exists() {
            Some(bin)
        } else {
            None
        }
    }

    /// Build a DaemonConfig pointed at a unique per-test socket, fake transport.
    fn process_test_config(socket: &Path) -> DaemonConfig {
        DaemonConfig {
            daemon_bin: real_daemon_bin()
                .expect("anteloped binary must exist (cargo build -p anteloped)"),
            schema_path: PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../devices/discrete4/report_format.json"
            )),
            socket_path: socket.to_path_buf(),
            extra_args: vec!["--fake-transport".into()],
            child_env: vec![],
            log_dir: Some(unique_test_log_dir()),
            readiness_timeout: Duration::from_secs(10),
            probe_timeout: Duration::from_millis(500),
        }
    }

    /// Write a mock daemon that records its argv (minus --socket) and
    /// AC_LIVE_HID to files, then serves the pre-serialized snapshot —
    /// unless `die_on_live_write`, in which case it exits 7 the moment it
    /// sees --live-write (before binding), simulating a live owner that
    /// cannot start.
    fn write_mock_daemon(
        bin: &Path,
        socket: &Path,
        resp_file: &Path,
        args_file: &Path,
        env_file: &Path,
        die_on_live_write: bool,
    ) {
        let die_clause = if die_on_live_write {
            "for a in \"${ALL_ARGS[@]}\"; do if [[ \"$a\" == \"--live-write\" ]]; then exit 7; fi; done"
        } else {
            ""
        };
        let script = format!(
            r#"#!/bin/bash
SOCKET=""
ALL_ARGS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --socket) SOCKET="$2"; shift 2;;
    *) ALL_ARGS+=("$1"); shift;;
  esac
done
printf '=== SPAWN ===\n' >> '{args_file}'
printf '%s\n' "${{ALL_ARGS[@]}}" >> '{args_file}'
printf '=== SPAWN ===\n' >> '{env_file}'
printf 'AC_LIVE_HID=%s\n' "${{AC_LIVE_HID:-}}" >> '{env_file}'
{die_clause}
exec python3 -c "
import socket, os
sock_path = '{socket}'
if os.path.exists(sock_path):
    os.unlink(sock_path)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sock_path)
s.listen(5)
with open('{resp_file}', 'rb') as f:
    resp = f.read()
while True:
    try:
        conn, _ = s.accept()
    except Exception:
        break
    data = b''
    while b'\n' not in data:
        chunk = conn.recv(4096)
        if not chunk: break
        data += chunk
    conn.sendall(resp)
    conn.close()
"
"#,
            args_file = args_file.display(),
            env_file = env_file.display(),
            socket = socket.display(),
            resp_file = resp_file.display(),
        );
        write_executable(bin, &script);
    }

    /// Parse a mock-daemon capture file into per-spawn sections. Each spawn
    /// appends one `=== SPAWN ===` separator followed by its lines, so args
    /// and env sections align by index and a later spawn (e.g. the read-only
    /// restoration) can never clobber an earlier spawn's evidence.
    fn spawn_sections(path: &Path) -> Vec<Vec<String>> {
        let mut sections: Vec<Vec<String>> = Vec::new();
        for line in std::fs::read_to_string(path).unwrap().lines() {
            if line == "=== SPAWN ===" {
                sections.push(Vec::new());
            } else if let Some(last) = sections.last_mut() {
                last.push(line.to_string());
            }
        }
        sections
    }

    #[test]
    fn activation_with_wrong_token_leaves_daemon_untouched() {
        let rt = test_runtime_with_policy(3);
        install_owned(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Running);

        let err = rt
            .restart_with_live_write("0000000000000", 1, "WRONG_TOKEN")
            .expect_err("wrong token must be refused");
        assert!(err.contains("authorization token rejected"));
        assert!(
            rt.has_supervisor(),
            "refusal must not remove the supervisor"
        );
        assert_eq!(rt.status().phase, LifecyclePhase::Running);
    }

    #[test]
    fn activation_never_kills_attached_daemon() {
        let rt = test_runtime_with_policy(3);
        let sleeper = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = sleeper.id();
        rt.install_supervisor(DaemonSupervisor {
            ownership: Ownership::Attached,
            child: Some(sleeper),
            socket_path: PathBuf::from("/tmp/ac-attached-gone.sock"),
            shut_down: false,
            startup_error: None,
            owned_socket: None,
        });
        assert_eq!(rt.status().phase, LifecyclePhase::Attached);

        let err = rt
            .restart_with_live_write("0000000000000", 1, "I_ACCEPT_DEVICE_RISK")
            .expect_err("attached daemon must never be restarted by the app");
        assert!(err.contains("external daemon"));
        assert!(rt.has_supervisor(), "attached supervisor stays installed");
        assert_eq!(rt.status().phase, LifecyclePhase::Attached);
        let alive = Command::new("/bin/kill")
            .arg("-0")
            .arg(pid.to_string())
            .status()
            .unwrap()
            .success();
        assert!(alive, "the attached daemon child must survive the refusal");
        Command::new("/bin/kill")
            .arg(pid.to_string())
            .status()
            .unwrap();
    }

    #[test]
    fn activation_spawns_owned_live_daemon_with_exact_args_and_env() {
        let mut fixture = RetryFixture::new();
        fixture.config.extra_args.clear();
        fixture.config.child_env.clear();
        fixture.snapshot(false, 0);
        let socket = fixture.config.socket_path.clone();
        let bin = fixture.config.daemon_bin.clone();
        let resp_file = fixture.base.join("response.json");
        let args_file = fixture.args.clone();
        let env_file = fixture.environment.clone();
        let rt = fixture.runtime();
        let sup = DaemonSupervisor::connect(&rt.config())
            .expect("initial read-only daemon must become ready");
        rt.install_supervisor(sup);

        rt.restart_with_live_write("0000000000000", 1, "I_ACCEPT_DEVICE_RISK")
            .expect("activation must succeed against the serving mock");
        assert_eq!(rt.status().phase, LifecyclePhase::Running);

        // Exact spawn args and child env, per spawn section: the initial
        // read-only spawn precedes the live one; both are preserved.
        let args_sections = spawn_sections(&args_file);
        let env_sections = spawn_sections(&env_file);
        let live_idx = args_sections
            .iter()
            .position(|s| s.iter().any(|a| a == "--live-write"))
            .expect("live-write spawn recorded in the args capture");
        // The live spawn's argv carries the schema args too; the live-write
        // argument subsequence must appear exactly and contiguously.
        let live_args = &args_sections[live_idx];
        let idx = live_args
            .iter()
            .position(|a| a == "--live-write")
            .expect("live-write flag first in its argument group");
        assert_eq!(
            &live_args[idx..(idx + 5).min(live_args.len())],
            &[
                "--live-write".to_string(),
                "--serial".to_string(),
                "0000000000000".to_string(),
                "--usage".to_string(),
                "1".to_string(),
            ],
            "live-write spawn args must be exact"
        );
        // Exact child env: the token goes only to the spawned process.
        assert_eq!(
            env_sections[live_idx],
            vec!["AC_LIVE_HID=I_ACCEPT_DEVICE_RISK".to_string()],
            "the risk token must be delivered via the child environment only"
        );
        // The initial spawn before activation was read-only and tokenless.
        assert!(
            !args_sections[0].iter().any(|a| a == "--live-write"),
            "the initial spawn must be read-only"
        );
        assert_eq!(
            env_sections[0],
            vec!["AC_LIVE_HID=".to_string()],
            "the initial read-only spawn must carry no token"
        );

        // Double activation is refused while the live daemon is healthy.
        let err = rt
            .restart_with_live_write("0000000000000", 1, "I_ACCEPT_DEVICE_RISK")
            .expect_err("double activation must be refused");
        assert!(err.contains("already in live-write mode"));
        let live_cfg = rt.config();
        assert!(live_cfg.extra_args.iter().any(|a| a == "--live-write"));
        assert!(live_cfg
            .child_env
            .iter()
            .any(|(k, v)| k == "AC_LIVE_HID" && v == "I_ACCEPT_DEVICE_RISK"));

        activation_cleanup(&rt);
        for path in [&socket, &bin, &resp_file, &args_file, &env_file] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn failed_live_activation_restores_read_only_daemon() {
        let mut fixture = RetryFixture::new();
        fixture.config.extra_args.clear();
        fixture.config.child_env.clear();
        fixture.snapshot(false, 0);
        let socket = fixture.config.socket_path.clone();
        let bin = fixture.config.daemon_bin.clone();
        let resp_file = fixture.base.join("response.json");
        let args_file = fixture.args.clone();
        let env_file = fixture.environment.clone();
        let script = std::fs::read_to_string(&bin).unwrap().replace(
            "exec python3 -c",
            "for arg in \"${ALL_ARGS[@]}\"; do if [[ \"$arg\" == \"--live-write\" ]]; then exit 7; fi; done\nexec python3 -c",
        );
        write_executable(&bin, &script);
        let rt = fixture.runtime();
        let sup = DaemonSupervisor::connect(&rt.config())
            .expect("initial read-only daemon must become ready");
        rt.install_supervisor(sup);

        let err = rt
            .restart_with_live_write("0000000000000", 1, "I_ACCEPT_DEVICE_RISK")
            .expect_err("live spawn dying must fail the activation");
        assert!(
            err.contains("restored in read-only mode"),
            "failure must surface the read-only restoration: {err}"
        );
        assert_eq!(rt.status().phase, LifecyclePhase::Running);
        let restored_cfg = rt.config();
        assert!(
            !restored_cfg.extra_args.iter().any(|a| a == "--live-write"),
            "crash recovery must respawn read-only after failed activation"
        );
        // Per-spawn evidence (append-capture): the FAILED live attempt still
        // proves the token reached its child env, and the restoration respawn
        // ran read-only and tokenless — neither spawn clobbers the other.
        let args_sections = spawn_sections(&args_file);
        let env_sections = spawn_sections(&env_file);
        let live_idx = args_sections
            .iter()
            .position(|s| s.iter().any(|a| a == "--live-write"))
            .expect("the failed live spawn must still be recorded");
        assert_eq!(
            env_sections[live_idx],
            vec!["AC_LIVE_HID=I_ACCEPT_DEVICE_RISK".to_string()],
            "the live attempt must receive the token via its child environment"
        );
        let last_args = args_sections
            .last()
            .expect("the restoration spawn must be recorded");
        let last_env = env_sections
            .last()
            .expect("the restoration env must be recorded");
        assert!(
            !last_args.iter().any(|a| a == "--live-write"),
            "the restoration respawn must be read-only"
        );
        assert_eq!(
            last_env,
            &vec!["AC_LIVE_HID=".to_string()],
            "the restored read-only daemon must carry no token"
        );

        activation_cleanup(&rt);
        for path in [&socket, &bin, &resp_file, &args_file, &env_file] {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Unique per-call log directory for test daemons: guarantees parallel
    /// tests never write into the real user application-support log.
    fn unique_test_log_dir() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("ac-daemon-log-{}-{n}", std::process::id()))
    }

    #[test]
    fn daemon_log_redacts_authorization_token() {
        let dir = unique_test_log_dir();
        let line = format!(
            "activation attempt token={} serial=0000000000000",
            ac_device::LIVE_HID_TOKEN
        );
        append_log_line_in(&dir, &line);

        let tail = recent_lines_in(&dir, 10);
        assert_eq!(tail.len(), 1);
        assert!(
            !tail[0].contains(ac_device::LIVE_HID_TOKEN),
            "the token must never appear in the log: {}",
            tail[0]
        );
        assert!(tail[0].contains("<REDACTED>"), "{}", tail[0]);
        assert!(tail[0].contains("serial=0000000000000"));
    }

    #[test]
    fn daemon_log_is_private_and_tail_bounded() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_test_log_dir();
        for i in 0..5 {
            append_log_line_in(&dir, &format!("event-{i}"));
        }

        // 0600: private to the owning user.
        let metadata = std::fs::metadata(dir.join("anteloped.log")).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

        // Tail returns the MOST RECENT lines, oldest first.
        let tail = recent_lines_in(&dir, 3);
        assert_eq!(tail, vec!["event-2", "event-3", "event-4"]);

        // Missing log reads as empty, never errors.
        assert!(recent_lines_in(&unique_test_log_dir(), 5).is_empty());
    }

    #[test]
    fn daemon_log_rotates_when_oversized() {
        let dir = unique_test_log_dir();
        // Write past the rotation bound (1 MiB) in one go.
        let big_line = "x".repeat(1024);
        let file = open_daemon_log_in(&dir).unwrap();
        use std::io::Write;
        let mut file = file;
        for _ in 0..(DAEMON_LOG_MAX_BYTES / 1024 + 4) {
            writeln!(file, "{big_line}").unwrap();
        }
        drop(file);

        // Next open rotates: old content -> .1, fresh log starts empty.
        append_log_line_in(&dir, "after-rotation");
        assert!(
            dir.join("anteloped.log.1").exists(),
            "rotation must keep .1"
        );
        let tail = recent_lines_in(&dir, 10);
        assert_eq!(tail, vec!["after-rotation"]);

        // A second oversized cycle drops the previous .1 — bounded at one.
        let file = open_daemon_log_in(&dir).unwrap();
        let mut file = file;
        for _ in 0..(DAEMON_LOG_MAX_BYTES / 1024 + 4) {
            writeln!(file, "{big_line}").unwrap();
        }
        drop(file);
        append_log_line_in(&dir, "after-second-rotation");
        assert!(dir.join("anteloped.log.1").exists());
        assert!(
            !dir.join("anteloped.log.2").exists(),
            "rotations must stay bounded at one"
        );
    }

    #[test]
    fn spawned_daemon_output_lands_in_configured_log() {
        // End-to-end: an OWNED daemon's tracing output must reach the
        // configured log file (not /dev/null). Fake transport keeps this
        // hermetic — no real device needed.
        let socket =
            std::env::temp_dir().join(format!("ac-log-capture-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let log_dir = unique_test_log_dir();
        let mut config = process_test_config(&socket);
        config.log_dir = Some(log_dir.clone());

        let rt = Arc::new(LifecycleRuntime::new(config));
        let sup = DaemonSupervisor::connect(&rt.config())
            .expect("owned daemon must spawn and become ready");
        rt.install_supervisor(sup);
        assert_eq!(rt.status().phase, LifecyclePhase::Running);
        activation_cleanup(&rt);

        // The daemon prints its startup line ("anteloped ready" with the
        // transport mode) on stdout, which spawn_owned redirects into the log.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let content =
                std::fs::read_to_string(log_dir.join("anteloped.log")).unwrap_or_default();
            if content.contains("anteloped ready") && content.contains("fake_transport") {
                assert!(
                    !content.contains(ac_device::LIVE_HID_TOKEN),
                    "token must never appear in daemon output logs"
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "daemon output never reached the log file; content so far: {content}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn process_owned_launch_ready_ipc_shutdown() {
        let socket =
            std::env::temp_dir().join(format!("ac-proc-lifecycle-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);

        let config = process_test_config(&socket);
        let rt = Arc::new(LifecycleRuntime::new(config));

        // Connect in-process (same path the setup thread uses).
        let sup = DaemonSupervisor::connect(&rt.config())
            .expect("owned daemon must spawn and become ready");
        rt.install_supervisor(sup);

        assert_eq!(rt.status().phase, LifecyclePhase::Running);

        // Real IPC round-trip through the live socket.
        let request = RpcRequest {
            id: 1,
            method: RpcMethod::GetSnapshot,
        };
        let response = ac_ipc::call(rt.socket_path(), &request, Duration::from_secs(2))
            .expect("IPC call against live owned daemon");
        assert!(response.error.is_none(), "live snapshot must succeed");

        // Clean shutdown must reap our own child and remove the socket file.
        activation_cleanup(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);
        assert!(
            !socket.exists(),
            "owned-daemon shutdown must clean up its socket file"
        );
    }

    #[test]
    fn process_kill_owned_daemon_triggers_recovery_restart() {
        let socket =
            std::env::temp_dir().join(format!("ac-proc-recover-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);

        let config = process_test_config(&socket);
        let rt = Arc::new(LifecycleRuntime::new(config));

        let sup = DaemonSupervisor::connect(&rt.config()).expect("initial spawn must be ready");
        rt.install_supervisor(sup);
        assert_eq!(rt.status().phase, LifecyclePhase::Running);

        // External SIGKILL to exactly OUR child (precise PID, never a name
        // pattern). The supervisor slot still holds the dead supervisor —
        // production's monitor would observe Owned + exited on its next tick.
        let pid = rt.child_pid().expect("owned child must have a pid");
        Command::new("/bin/kill")
            .arg("-9")
            .arg(pid.to_string())
            .output()
            .expect("kill must run");
        // Bounded wait for the OS to report the exit via try_wait.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let exited = {
                let mut slot = rt.supervisor.lock().unwrap();
                slot.as_mut().expect("supervisor installed").child_exited()
            };
            if exited {
                break;
            }
            assert!(Instant::now() < deadline, "child never reported exit");
            std::thread::sleep(Duration::from_millis(20));
        }

        // Drive recovery through the production closure shape (same closure
        // the monitor installs), deterministically instead of racing the
        // 100 ms poll loop.
        let config2 = rt.config();
        let rt2 = Arc::clone(&rt);
        let socket_in = socket.clone();
        rt.handle_crash(move || {
            let cfg = config2.clone();
            match DaemonSupervisor::connect(&cfg) {
                Ok(new_sup) => {
                    let owned = new_sup.ownership() == Ownership::Owned;
                    rt2.install_supervisor(new_sup);
                    if owned {
                        Ok(())
                    } else {
                        Err(RecoveryRestartError::Attached)
                    }
                }
                Err(e) => Err(RecoveryRestartError::Failed(e.to_string())),
            }
        });
        drop(socket_in);

        let s = rt.status();
        assert_eq!(
            s.phase,
            LifecyclePhase::Running,
            "recovery must respawn a ready owned daemon"
        );
        assert_eq!(
            s.restart_attempt, 0,
            "successful recovery resets the budget"
        );

        // The restarted daemon answers IPC on the SAME socket path. Wait
        // (bounded) for the new listener's socket file to appear first.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket.exists() {
            assert!(
                Instant::now() < deadline,
                "restarted daemon socket never appeared"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let request = RpcRequest {
            id: 2,
            method: RpcMethod::GetSnapshot,
        };
        let response = ac_ipc::call(rt.socket_path(), &request, Duration::from_secs(2))
            .expect("restarted daemon must serve IPC");
        assert!(response.error.is_none());

        activation_cleanup(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);
        assert!(!socket.exists(), "restart cleanup still removes socket");
    }

    #[test]
    fn process_attach_never_kills_external_daemon() {
        let socket =
            std::env::temp_dir().join(format!("ac-proc-attach-{}.sock", std::process::id()));

        // A REAL external daemon (the actual anteloped binary), started
        // independently of our lifecycle runtime.
        let external_bin = real_daemon_bin().expect("anteloped binary must exist");
        let schema = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../devices/discrete4/report_format.json"
        ));
        let mut external = Command::new(&external_bin)
            .arg("--socket")
            .arg(&socket)
            .arg("--schema")
            .arg(&schema)
            .arg("--fake-transport")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("external daemon must launch");

        // Wait for its readiness (bounded).
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if matches!(
                probe(&socket, Duration::from_millis(500)),
                ProbeOutcome::Ready
            ) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "external daemon never became ready"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // Our supervisor must ATTACH, not spawn or kill.
        let config = process_test_config(&socket);
        let sup = DaemonSupervisor::connect(&config).expect("attach to healthy external daemon");
        assert_eq!(sup.ownership(), Ownership::Attached);

        // Shutdown of OUR supervisor must leave the external daemon alive.
        let mut sup = sup;
        sup.shutdown();

        // Give the OS a moment; then verify the external process still runs
        // by connecting once more as Attached.
        std::thread::sleep(Duration::from_millis(200));
        let re_probe = DaemonSupervisor::connect(&config);
        assert!(
            matches!(&re_probe, Ok(s2) if s2.ownership() == Ownership::Attached),
            "external daemon must survive our attach+shutdown cycle"
        );

        // Cleanup: reap the external daemon ourselves (test owns it).
        let _ = external.kill();
        let _ = external.wait();
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn process_exhausted_budget_fails_closed_and_stays_failed() {
        let socket =
            std::env::temp_dir().join(format!("ac-proc-exhaust-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);

        // Point the config at a nonexistent daemon binary: every restart fails.
        let config = DaemonConfig {
            daemon_bin: PathBuf::from("/nonexistent/ac-anteloped-missing"),
            ..process_test_config(&socket)
        };
        let rt = Arc::new(LifecycleRuntime::new(config));

        // Install an owned supervisor without a real child (simulates a daemon
        // we believed we owned whose process is gone AND whose binary is gone).
        rt.install_supervisor(DaemonSupervisor {
            ownership: Ownership::Owned,
            child: None,
            socket_path: socket.clone(),
            shut_down: false,
            startup_error: None,
            owned_socket: None,
        });

        // Drive recovery through the production closure shape: connect() will
        // fail on every attempt because the binary does not exist.
        let config2 = rt.config();
        let rt2 = Arc::clone(&rt);
        rt.handle_crash(move || {
            DaemonSupervisor::connect(&config2)
                .map(|s| {
                    let owned = s.ownership() == Ownership::Owned;
                    rt2.install_supervisor(s);
                    if owned {
                        Ok(())
                    } else {
                        Err(RecoveryRestartError::Attached)
                    }
                })
                .unwrap_or_else(|e| Err(RecoveryRestartError::Failed(e.to_string())))
        });

        let s = rt.status();
        assert_eq!(
            s.phase,
            LifecyclePhase::Failed,
            "exhausted budget must fail closed"
        );
        assert_eq!(s.restart_attempt, 3, "final count equals max_attempts");
        assert!(
            s.error.as_deref().is_some_and(|e| e.contains("exhausted")),
            "error should explain budget exhaustion"
        );

        activation_cleanup(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);
    }

    // Explicit retry and cached-IPC health fixtures. These shell/Python peers
    // never load the HID library, open a device or launch the graphical app.
    struct RetryFixture {
        base: PathBuf,
        config: DaemonConfig,
        args: PathBuf,
        environment: PathBuf,
        hang: PathBuf,
    }
    impl RetryFixture {
        fn new() -> Self {
            let base = unique_test_log_dir();
            std::fs::create_dir_all(&base).unwrap();
            let socket = base.join("peer.sock");
            let bin = base.join("peer");
            let response = base.join("response.json");
            let args = base.join("args");
            let environment = base.join("environment");
            let hang = base.join("hang");
            std::fs::write(&response, valid_snapshot_response_bytes()).unwrap();
            write_mock_daemon(&bin, &socket, &response, &args, &environment, false);
            let script = std::fs::read_to_string(&bin).unwrap()
                .replace("import socket, os", "import socket, os, time, json")
                .replace("while True:\n    try:", "phase = 'absent'\ntoken = None\nwhile True:\n    try:")
                .replace("    conn.sendall(resp)", &format!(
                    r#"    request = json.loads(data)
    method = request['method']
    if method['method'] == 'retry_quiescence':
        operation = method['params']['operation']
        kind = operation['operation']
        with open('{calls}', 'a') as log: log.write(json.dumps(operation)+'\n')
        behavior = json.load(open('{behavior}')) if os.path.exists('{behavior}') else {{}}
        error = None
        if kind == 'begin':
            if behavior.get('begin') == 'busy': error = behavior.get('busy_error', 'Retry quiescence busy: active plugin')
            else:
                token = {{'daemon_instance_id':'a'*32,'request_id':operation['request_id'],'reservation_id':'b'*32,'owner_connection_revision':'18446744073709551615'}}
                phase = 'prepared'
        elif kind == 'commit':
            if behavior.get('commit') == 'busy': error = 'Retry quiescence scope changed'
            elif operation['token'] != token: error = 'stale token'
            else: phase = 'committed'
        elif kind == 'abort':
            if phase == 'committed': error = 'committed admission cannot reopen'
            elif operation['token'] != token: error = 'stale token'
            else: phase = 'aborted'
        result = {{'phase':phase,'token':token,'process_id':os.getpid(),'device_epoch':'0','connected':False}}
        mutation = behavior.get(kind)
        if mutation in ['expired','aborted','absent']:
            phase = mutation
            result['phase'] = mutation
            if mutation == 'absent': result['token'] = None
        if mutation == 'wrong_pid': result['process_id'] += 1
        if mutation == 'connected': result['connected'] = True
        if mutation == 'epoch': result['device_epoch'] = '1'
        if mutation in ['boot','request','reservation','revision'] and token is not None:
            result['token'] = dict(token)
            key = {{'boot':'daemon_instance_id','request':'request_id','reservation':'reservation_id','revision':'owner_connection_revision'}}[mutation]
            result['token'][key] = 'c'*32 if mutation != 'revision' else '2'
        if mutation == 'replace':
            os.unlink(sock_path)
            replacement = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            replacement.bind(sock_path)
            replacement.close()
        if mutation == 'wait':
            with open('{waiting}', 'w') as marker: marker.write(kind)
            while not os.path.exists('{release}'): time.sleep(.002)
        if mutation == 'drop_once':
            behavior[kind] = 'ready'
            with open('{behavior}', 'w') as out: json.dump(behavior,out)
            conn.close()
            continue
        if mutation == 'drop':
            conn.close()
            continue
        if mutation == 'hang':
            while True: time.sleep(.01)
        if mutation == 'malformed': conn.sendall(b'invalid reply\n')
        elif error: conn.sendall((json.dumps({{'id':request['id'],'result':None,'error':error}})+'\n').encode())
        else: conn.sendall((json.dumps({{'id':request['id'],'result':{{'type':'retry_quiescence','value':result}},'error':None}})+'\n').encode())
        conn.close()
        continue
    if os.path.exists('{hang}'):
        os.unlink('{hang}')
        while True: time.sleep(0.01)
    conn.sendall(resp)"#,
                    calls = base.join("quiescence-calls").display(),
                    behavior = base.join("quiescence-behavior.json").display(),
                    waiting = base.join("quiescence-waiting").display(),
                    release = base.join("quiescence-release").display(),
                    hang = hang.display()));
            write_executable(&bin, &script);
            let config = DaemonConfig {
                socket_path: socket,
                daemon_bin: bin,
                schema_path: base.join("unused-schema"),
                extra_args: vec!["--fake-transport".into()],
                child_env: vec![("AC_LIVE_HID".into(), "offline-test-only".into())],
                log_dir: Some(base.join("logs")),
                readiness_timeout: Duration::from_secs(3),
                probe_timeout: Duration::from_millis(40),
            };
            Self {
                base,
                config,
                args,
                environment,
                hang,
            }
        }
        fn runtime(&self) -> Arc<LifecycleRuntime> {
            Arc::new(LifecycleRuntime::new(self.config.clone()))
        }
        fn snapshot(&self, connected: bool, epoch: u64) {
            let mut bytes = serde_json::to_vec(&ac_ipc::RpcResponse::success(
                0,
                RpcResult::Snapshot(ac_ipc::DaemonSnapshot {
                    connected,
                    device_epoch: epoch,
                    ..Default::default()
                }),
            ))
            .unwrap();
            bytes.push(b'\n');
            std::fs::write(self.base.join("response.json"), bytes).unwrap();
        }
        fn quiescence_behavior(&self, behavior: serde_json::Value) {
            std::fs::write(
                self.base.join("quiescence-behavior.json"),
                serde_json::to_vec(&behavior).unwrap(),
            )
            .unwrap();
        }
        fn quiescence_calls(&self) -> Vec<serde_json::Value> {
            std::fs::read_to_string(self.base.join("quiescence-calls"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
        fn cached_responses(&self, before_reply: &str) {
            let script = std::fs::read_to_string(&self.config.daemon_bin)
                .unwrap()
                .replace("while True:\n    try:", "calls = 0\nwhile True:\n    try:")
                .replace(
                    "    conn.sendall(resp)",
                    &format!(
                        "    calls += 1\n{before_reply}\n    with open('{}', 'rb') as f: current = f.read()\n    conn.sendall(current)",
                        self.base.join("response.json").display()
                    ),
                );
            write_executable(&self.config.daemon_bin, &script);
        }
    }
    impl Drop for RetryFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn explicit_retry_recovers_failed_startup_once_and_preserves_exact_spawn_config() {
        let fixture = RetryFixture::new();
        let rt = fixture.runtime();
        rt.set_status(
            LifecyclePhase::Failed,
            Some("initial startup failed".into()),
        );
        rt.retry_connection().unwrap();
        assert_eq!(rt.status().phase, LifecyclePhase::Running);
        assert_eq!(rt.status().ownership, Some(Ownership::Owned));
        let pid = rt.child_pid().unwrap();
        let args = spawn_sections(&fixture.args);
        assert_eq!(args.len(), 1);
        assert_eq!(
            args[0],
            vec![
                "--schema",
                fixture.config.schema_path.to_str().unwrap(),
                "--fake-transport"
            ]
        );
        assert_eq!(
            spawn_sections(&fixture.environment),
            vec![vec!["AC_LIVE_HID=offline-test-only"]]
        );
        rt.set_status(LifecyclePhase::Failed, Some("temporary IPC failure".into()));
        rt.retry_connection().unwrap();
        assert_eq!(
            rt.child_pid(),
            Some(pid),
            "healthy owned child must be preserved"
        );
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }

    #[test]
    fn explicit_retry_restarts_one_exact_owned_disconnected_child_with_the_same_authorization() {
        let mut fixture = RetryFixture::new();
        fixture.config.extra_args = vec![
            "--device-control".into(),
            "--serial".into(),
            "offline-fixture-serial".into(),
            "--usage".into(),
            "65535".into(),
        ];
        fixture.snapshot(false, 0);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        rt.retry_connection().unwrap();
        assert_ne!(rt.child_pid(), Some(pid));
        assert_eq!(rt.status().phase, LifecyclePhase::Running);
        assert_eq!(rt.status().ownership, Some(Ownership::Owned));
        let args = spawn_sections(&fixture.args);
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], args[1]);
        let environment = spawn_sections(&fixture.environment);
        assert_eq!(environment.len(), 2);
        assert_eq!(environment[0], environment[1]);
        assert_eq!(environment[1], vec!["AC_LIVE_HID=offline-test-only"]);
        let calls = fixture.quiescence_calls();
        assert_eq!(
            calls
                .iter()
                .map(|call| call["operation"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["begin", "commit"]
        );
        assert_eq!(calls[0]["request_id"], calls[1]["token"]["request_id"]);
        // A fresh peer can still report no interface. Health monitoring must
        // not convert this one explicit attempt into an automatic respawn loop.
        let mut failures = 0;
        for _ in 0..3 {
            rt.check_health(&mut failures);
        }
        assert_eq!(failures, 0);
        assert_eq!(spawn_sections(&fixture.args).len(), 2);
        activation_cleanup(&rt);
    }

    #[test]
    fn quiescence_busy_refusal_preserves_the_child_and_a_later_explicit_retry_can_succeed() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        fixture.quiescence_behavior(serde_json::json!({"begin":"busy"}));
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        let error = rt.retry_connection().unwrap_err();
        assert!(error.contains("active plugin") && error.contains("preserved"));
        assert_eq!(rt.child_pid(), Some(pid));
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        assert_eq!(fixture.quiescence_calls().len(), 1);
        fixture.quiescence_behavior(serde_json::json!({}));
        rt.retry_connection().unwrap();
        assert_ne!(rt.child_pid(), Some(pid));
        assert_eq!(spawn_sections(&fixture.args).len(), 2);
        activation_cleanup(&rt);
    }

    #[test]
    fn invalid_prepared_proofs_never_authorize_commit_or_child_replacement() {
        for fault in ["wrong_pid", "connected", "epoch", "request", "malformed"] {
            let fixture = RetryFixture::new();
            fixture.snapshot(false, 0);
            fixture.quiescence_behavior(serde_json::json!({"begin":fault}));
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let pid = rt.child_pid().unwrap();
            assert!(
                rt.retry_connection().unwrap_err().contains("preserved"),
                "{fault}"
            );
            assert_eq!(rt.child_pid(), Some(pid), "{fault}");
            assert_eq!(spawn_sections(&fixture.args).len(), 1);
            assert!(fixture
                .quiescence_calls()
                .iter()
                .all(|call| call["operation"] != "commit"));
            activation_cleanup(&rt);
        }
    }

    #[test]
    fn invalid_committed_proofs_preserve_the_exact_child_and_never_thaw_a_commit() {
        for fault in [
            "wrong_pid",
            "connected",
            "epoch",
            "boot",
            "request",
            "reservation",
            "revision",
            "malformed",
        ] {
            let fixture = RetryFixture::new();
            fixture.snapshot(false, 0);
            fixture.quiescence_behavior(serde_json::json!({"commit":fault}));
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let pid = rt.child_pid().unwrap();
            assert!(
                rt.retry_connection().unwrap_err().contains("preserved"),
                "{fault}"
            );
            assert_eq!(rt.child_pid(), Some(pid), "{fault}");
            assert_eq!(spawn_sections(&fixture.args).len(), 1);
            assert!(rt
                .pending_retry
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .token
                .is_some());
            fixture.quiescence_behavior(serde_json::json!({}));
            rt.retry_connection().unwrap();
            assert_ne!(rt.child_pid(), Some(pid));
            let calls = fixture.quiescence_calls();
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["operation"] == "begin")
                    .count(),
                1
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["operation"] == "commit")
                    .count(),
                1
            );
            assert_eq!(calls.last().unwrap()["operation"], "status");
            activation_cleanup(&rt);
        }
    }

    #[test]
    fn one_lost_begin_or_commit_ack_is_resolved_only_by_the_same_attempt_status() {
        for lost in ["begin", "commit"] {
            let fixture = RetryFixture::new();
            fixture.snapshot(false, 0);
            let mut behavior = serde_json::Map::new();
            behavior.insert(lost.into(), "drop_once".into());
            fixture.quiescence_behavior(behavior.into());
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let pid = rt.child_pid().unwrap();
            rt.retry_connection().unwrap();
            assert_ne!(rt.child_pid(), Some(pid));
            let calls = fixture.quiescence_calls();
            assert_eq!(calls.len(), 3);
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["operation"] == "begin")
                    .count(),
                1
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["operation"] == "commit")
                    .count(),
                1
            );
            let request = &calls[0]["request_id"];
            assert!(calls
                .iter()
                .filter(|call| call["operation"] == "status")
                .all(|call| &call["request_id"] == request));
            activation_cleanup(&rt);
        }
    }

    #[test]
    fn lost_commit_and_status_keep_the_attempt_for_a_later_explicit_retry() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        fixture.quiescence_behavior(serde_json::json!({"commit":"drop", "status":"drop"}));
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        assert!(rt.retry_connection().unwrap_err().contains("preserved"));
        let request = rt
            .pending_retry
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .request_id
            .clone();
        assert_eq!(rt.child_pid(), Some(pid));
        fixture.quiescence_behavior(serde_json::json!({}));
        rt.retry_connection().unwrap();
        assert_ne!(rt.child_pid(), Some(pid));
        assert!(rt.pending_retry.lock().unwrap().is_none());
        let calls = fixture.quiescence_calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call["operation"] == "begin")
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call["operation"] == "commit")
                .count(),
            1
        );
        assert_eq!(calls.last().unwrap()["request_id"], request);
        assert_eq!(spawn_sections(&fixture.args).len(), 2);
        activation_cleanup(&rt);
    }

    #[test]
    fn a_lost_uncommitted_begin_can_resume_its_original_preparation_without_a_second_begin() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        fixture.quiescence_behavior(serde_json::json!({"begin":"drop", "status":"drop"}));
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        assert!(rt.retry_connection().unwrap_err().contains("preserved"));
        assert!(rt
            .pending_retry
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .token
            .is_none());
        fixture.quiescence_behavior(serde_json::json!({}));
        rt.retry_connection().unwrap();
        assert_ne!(rt.child_pid(), Some(pid));
        let calls = fixture.quiescence_calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call["operation"] == "begin")
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call["operation"] == "commit")
                .count(),
            1
        );
        activation_cleanup(&rt);
    }

    #[test]
    fn known_expired_or_aborted_attempts_allow_one_new_preparation_but_unknown_commits_do_not() {
        for phase in ["expired", "aborted", "absent"] {
            let fixture = RetryFixture::new();
            fixture.snapshot(false, 0);
            fixture.quiescence_behavior(serde_json::json!({"commit":"busy", "abort":"drop"}));
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let pid = rt.child_pid().unwrap();
            assert!(rt.retry_connection().is_err());
            let original = rt
                .pending_retry
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .request_id
                .clone();
            fixture.quiescence_behavior(serde_json::json!({"status":phase}));
            if phase == "absent" {
                assert!(rt.retry_connection().unwrap_err().contains("unknown"));
                assert_eq!(rt.child_pid(), Some(pid));
                assert_eq!(spawn_sections(&fixture.args).len(), 1);
            } else {
                rt.retry_connection().unwrap();
                assert_ne!(rt.child_pid(), Some(pid));
                let calls = fixture.quiescence_calls();
                let requests = calls
                    .iter()
                    .filter(|call| call["operation"] == "begin")
                    .map(|call| call["request_id"].as_str().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(requests.len(), 2);
                assert_eq!(requests[0], original);
                assert_ne!(requests[0], requests[1]);
            }
            activation_cleanup(&rt);
        }
    }

    #[test]
    fn an_endpoint_replaced_after_prepare_or_commit_is_never_stopped_or_removed_by_retry() {
        for phase in ["begin", "commit"] {
            let fixture = RetryFixture::new();
            fixture.snapshot(false, 0);
            let mut behavior = serde_json::Map::new();
            behavior.insert(phase.into(), "replace".into());
            fixture.quiescence_behavior(behavior.into());
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let pid = rt.child_pid().unwrap();
            let original = socket_identity(&fixture.config.socket_path).unwrap();
            assert!(rt.retry_connection().unwrap_err().contains("preserved"));
            let replacement = socket_identity(&fixture.config.socket_path).unwrap();
            assert_ne!(replacement, original);
            assert_eq!(rt.child_pid(), Some(pid));
            assert_eq!(spawn_sections(&fixture.args).len(), 1);
            let calls = fixture.quiescence_calls();
            assert!(calls.iter().all(|call| call["operation"] != "abort"));
            if phase == "begin" {
                assert!(calls.iter().all(|call| call["operation"] != "commit"));
            }
            activation_cleanup(&rt);
            assert_eq!(
                socket_identity(&fixture.config.socket_path).unwrap(),
                replacement
            );
        }
    }

    #[test]
    fn quiescence_rpc_retains_the_small_response_cap_without_changing_snapshot_limits() {
        let fixture = RetryFixture::new();
        let listener = UnixListener::bind(&fixture.config.socket_path).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            std::io::BufRead::read_line(
                &mut std::io::BufReader::new(stream.try_clone().unwrap()),
                &mut request,
            )
            .unwrap();
            let request: RpcRequest = serde_json::from_str(&request).unwrap();
            assert!(matches!(request.method, RpcMethod::RetryQuiescence { .. }));
            let _ = stream.write_all(&vec![b' '; ac_ipc::MAX_MESSAGE_BYTES + 1]);
        });
        let error = retry_quiescence_call(
            &fixture.config.socket_path,
            RetryOperation::Begin {
                request_id: "c".repeat(32),
                expected_device_epoch: 0,
            },
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(matches!(error, RetryCallError::Invalid(_)));
        assert!(error.to_string().contains("limit"));
        worker.join().unwrap();
        assert_eq!(ac_ipc::response_limit(&RpcMethod::GetSnapshot), 1024 * 1024);
    }

    #[test]
    fn shutdown_before_commit_or_stop_never_spawns_a_replacement_and_aborts_only_prepared_state() {
        for phase in ["begin", "commit"] {
            let fixture = RetryFixture::new();
            fixture.snapshot(false, 0);
            let mut behavior = serde_json::Map::new();
            behavior.insert(phase.into(), "wait".into());
            fixture.quiescence_behavior(behavior.into());
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let retry_rt = Arc::clone(&rt);
            let retry = thread::spawn(move || retry_rt.retry_connection());
            let deadline = Instant::now() + Duration::from_secs(2);
            while !fixture.base.join("quiescence-waiting").exists() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            let shutdown_rt = Arc::clone(&rt);
            let shutdown = thread::spawn(move || shutdown_rt.shutdown());
            while !rt.shutdown_requested.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            std::fs::write(fixture.base.join("quiescence-release"), b"continue").unwrap();
            assert!(retry.join().unwrap().unwrap_err().contains("shutting down"));
            shutdown.join().unwrap();
            assert_eq!(rt.status().phase, LifecyclePhase::Failed);
            assert!(
                rt.child_pid().is_some(),
                "An incomplete stop proof preserves the live child"
            );
            assert_eq!(spawn_sections(&fixture.args).len(), 1);
            let calls = fixture.quiescence_calls();
            if phase == "begin" {
                assert_eq!(
                    calls
                        .iter()
                        .map(|call| call["operation"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    ["begin", "abort"]
                );
            } else {
                assert_eq!(
                    calls
                        .iter()
                        .map(|call| call["operation"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    ["begin", "commit"]
                );
            }
            activation_cleanup(&rt);
        }
    }

    #[test]
    fn quiescence_rpc_uses_one_deadline_even_when_a_peer_trickles_bytes() {
        let fixture = RetryFixture::new();
        let listener = UnixListener::bind(&fixture.config.socket_path).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            std::io::BufRead::read_line(
                &mut std::io::BufReader::new(stream.try_clone().unwrap()),
                &mut request,
            )
            .unwrap();
            for _ in 0..100 {
                if stream.write_all(b" ").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        let began = Instant::now();
        assert!(matches!(
            retry_quiescence_call(
                &fixture.config.socket_path,
                RetryOperation::Begin {
                    request_id: "d".repeat(32),
                    expected_device_epoch: 0
                },
                began + Duration::from_millis(40),
            ),
            Err(RetryCallError::Transport(_))
        ));
        assert!(began.elapsed() < Duration::from_millis(300));
        worker.join().unwrap();
    }

    #[test]
    fn explicit_retry_preserves_a_healthy_attached_peer_with_a_disconnected_interface() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        let mut external = DaemonSupervisor::connect(&fixture.config).unwrap();
        let external_pid = external.child_pid().unwrap();
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        assert_eq!(rt.status().ownership, Some(Ownership::Attached));
        rt.retry_connection().unwrap();
        assert_eq!(rt.status().phase, LifecyclePhase::Attached);
        assert_eq!(rt.child_pid(), None);
        assert_eq!(external.child_pid(), Some(external_pid));
        assert!(!external.child_exited());
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
        assert!(!external.child_exited());
        assert!(
            probe_cached_snapshot(&fixture.config.socket_path, fixture.config.probe_timeout)
                .is_ok_and(|snapshot| !snapshot.connected)
        );
        external.shutdown();
    }

    #[test]
    fn explicit_retry_preserves_connected_and_nonzero_epoch_partial_owned_snapshots() {
        for (connected, epoch) in [(true, 0), (true, 7), (false, 7)] {
            let fixture = RetryFixture::new();
            fixture.snapshot(connected, epoch);
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let pid = rt.child_pid().unwrap();
            rt.retry_connection().unwrap();
            assert_eq!(rt.child_pid(), Some(pid));
            assert_eq!(spawn_sections(&fixture.args).len(), 1);
            assert_eq!(rt.status().phase, LifecyclePhase::Running);
            activation_cleanup(&rt);
        }
    }

    #[test]
    fn a_device_reconnecting_before_the_final_cached_preflight_preserves_its_owned_child() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        let connected = valid_snapshot_response_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        fixture.cached_responses(&format!(
            "    if calls == 3:\n        with open('{}', 'wb') as f: f.write(bytes.fromhex('{connected}'))",
            fixture.base.join("response.json").display()
        ));
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        rt.retry_connection().unwrap();
        assert_eq!(rt.child_pid(), Some(pid));
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        assert!(
            probe_cached_snapshot(&fixture.config.socket_path, fixture.config.probe_timeout)
                .unwrap()
                .connected
        );
        activation_cleanup(&rt);
    }

    #[test]
    fn a_failed_final_disconnected_preflight_preserves_the_exact_child_without_respawning() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        fixture.cached_responses(&format!(
            "    if calls == 3:\n        with open('{}', 'w') as f: f.write('invalid response\\n')",
            fixture.base.join("response.json").display()
        ));
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        assert!(rt
            .retry_connection()
            .unwrap_err()
            .contains("could not be confirmed"));
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        assert_eq!(rt.child_pid(), Some(pid));
        assert!(!rt
            .supervisor
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .child_exited());
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }

    #[test]
    fn an_endpoint_replaced_during_disconnected_preflight_preserves_the_child_and_new_inode() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        fixture.cached_responses(
            "    if calls == 3:\n        os.unlink(sock_path)\n        replacement = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n        replacement.bind(sock_path)\n        replacement.close()",
        );
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        let original = socket_identity(&fixture.config.socket_path).unwrap();
        assert!(rt.retry_connection().unwrap_err().contains("preserved"));
        let replacement = socket_identity(&fixture.config.socket_path).unwrap();
        assert_ne!(replacement, original);
        assert_eq!(rt.child_pid(), Some(pid));
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
        assert_eq!(
            socket_identity(&fixture.config.socket_path).unwrap(),
            replacement
        );
    }

    #[test]
    fn disconnected_retry_never_stops_an_owned_child_for_a_live_external_replacement() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        let _external = MockDaemon::start(&fixture.config.socket_path);
        assert!(rt.retry_connection().unwrap_err().contains("preserved"));
        assert_eq!(rt.child_pid(), Some(pid));
        assert!(!rt
            .supervisor
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .child_exited());
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
        assert!(matches!(
            probe(&fixture.config.socket_path, fixture.config.probe_timeout),
            ProbeOutcome::Ready
        ));
    }

    #[test]
    fn a_failed_disconnected_restart_gets_one_attempt_and_leaves_an_actionable_failure() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let script = std::fs::read_to_string(&fixture.config.daemon_bin)
            .unwrap()
            .replace("exec python3 -c", "exit 7\nexec python3 -c");
        write_executable(&fixture.config.daemon_bin, &script);
        assert!(rt.retry_connection().unwrap_err().contains("prematurely"));
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        assert!(rt.status().error.unwrap().contains("prematurely"));
        assert!(!rt.has_supervisor());
        assert_eq!(spawn_sections(&fixture.args).len(), 2);
        activation_cleanup(&rt);
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);
    }

    #[test]
    fn disconnected_retry_without_recorded_endpoint_ownership_cannot_restart_the_child() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        rt.supervisor.lock().unwrap().as_mut().unwrap().owned_socket = None;
        rt.retry_connection().unwrap();
        assert_eq!(rt.child_pid(), Some(pid));
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }

    #[test]
    fn shutdown_and_transition_gate_cancel_disconnected_preflight_without_an_extra_child() {
        let fixture = RetryFixture::new();
        fixture.snapshot(false, 0);
        let marker = fixture.base.join("preflight-waiting");
        fixture.cached_responses(&format!(
            "    if calls == 3:\n        with open('{}', 'w') as f: f.write('waiting')\n        while True: time.sleep(0.01)",
            marker.display()
        ));
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let retry_rt = Arc::clone(&rt);
        let retry = thread::spawn(move || retry_rt.retry_connection());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "final preflight never started");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(rt
            .retry_connection()
            .unwrap_err()
            .contains("already in progress"));
        activation_cleanup(&rt);
        assert!(retry.join().unwrap().is_err());
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);
        assert!(!rt.has_supervisor());
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        assert!(!fixture.config.socket_path.exists());
    }

    #[test]
    fn explicit_retry_gets_one_fresh_attempt_after_exhausted_automatic_budget() {
        let fixture = RetryFixture::new();
        let rt = fixture.runtime();
        install_owned(&rt);
        rt.handle_crash(|| Err("simulated repeated spawn failure".into()));
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        assert_eq!(rt.status().restart_attempt, 3);
        rt.retry_connection().unwrap();
        assert_eq!(rt.status().phase, LifecyclePhase::Running);
        assert_eq!(rt.status().restart_attempt, 0);
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }

    #[test]
    fn production_health_monitor_detects_dead_attached_peer_without_spawning() {
        let fixture = RetryFixture::new();
        let external = MockDaemon::start(&fixture.config.socket_path);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        assert_eq!(rt.status().ownership, Some(Ownership::Attached));
        drop(external);
        rt.start_crash_monitor();
        let deadline = Instant::now() + Duration::from_secs(5);
        while rt.status().phase != LifecyclePhase::Failed {
            assert!(
                Instant::now() < deadline,
                "dead attached peer was never detected"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(rt.status().ownership, Some(Ownership::Attached));
        assert!(
            !fixture.args.exists(),
            "health probes must never spawn over an external peer"
        );
        let _external = MockDaemon::start(&fixture.config.socket_path);
        rt.retry_connection().unwrap();
        assert_eq!(rt.status().phase, LifecyclePhase::Attached);
        assert!(!fixture.args.exists());
        activation_cleanup(&rt);
        assert!(matches!(
            probe(&fixture.config.socket_path, fixture.config.probe_timeout),
            ProbeOutcome::Ready
        ));
    }

    #[test]
    fn explicit_retry_after_attached_peer_disappears_can_start_one_owned_peer() {
        let fixture = RetryFixture::new();
        let external = MockDaemon::start(&fixture.config.socket_path);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        drop(external);
        let mut failures = 0;
        for _ in 0..3 {
            rt.check_health(&mut failures);
        }
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        rt.retry_connection().unwrap();
        assert_eq!(rt.status().ownership, Some(Ownership::Owned));
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }

    #[test]
    fn hung_owned_peer_is_preserved_when_retry_cannot_prove_quiescence() {
        let fixture = RetryFixture::new();
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        std::fs::write(&fixture.hang, b"hang once").unwrap();
        let mut failures = 0;
        for _ in 0..3 {
            rt.check_health(&mut failures);
        }
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        assert_eq!(rt.child_pid(), Some(pid));
        assert!(!rt
            .supervisor
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .child_exited());
        assert_eq!(
            spawn_sections(&fixture.args).len(),
            1,
            "health detection must not restart a live process"
        );
        let error = rt.retry_connection().unwrap_err();
        assert!(error.contains("quiescence"));
        assert!(error.contains("preserved"));
        assert_eq!(rt.child_pid(), Some(pid));
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }

    #[test]
    fn invalid_live_attached_peer_is_not_replaced_by_retry() {
        let fixture = RetryFixture::new();
        let external = MockDaemon::start(&fixture.config.socket_path);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        drop(external);
        let _invalid = InvalidMockDaemon::start(&fixture.config.socket_path);
        rt.set_status(
            LifecyclePhase::Failed,
            Some("external response is broken".into()),
        );
        assert!(rt
            .retry_connection()
            .unwrap_err()
            .contains("live but returned an incompatible response"));
        assert!(!fixture.args.exists());
        assert_eq!(rt.status().ownership, Some(Ownership::Attached));
        activation_cleanup(&rt);
        assert!(matches!(
            probe(&fixture.config.socket_path, fixture.config.probe_timeout),
            ProbeOutcome::LiveButInvalid(_)
        ));
    }

    #[test]
    fn accepted_empty_reply_never_proves_absence_or_authorizes_spawn() {
        let fixture = RetryFixture::new();
        let listener = UnixListener::bind(&fixture.config.socket_path).unwrap();
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut request = String::new();
            std::io::BufRead::read_line(&mut reader, &mut request).unwrap();
        });
        assert!(matches!(
            DaemonSupervisor::connect(&fixture.config),
            Err(LifecycleError::LiveButInvalid { .. })
        ));
        worker.join().unwrap();
        assert!(!fixture.args.exists());
    }

    #[test]
    fn cached_probe_deadline_cannot_be_extended_by_trickled_response_bytes() {
        let fixture = RetryFixture::new();
        let listener = UnixListener::bind(&fixture.config.socket_path).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            std::io::BufRead::read_line(
                &mut std::io::BufReader::new(stream.try_clone().unwrap()),
                &mut request,
            )
            .unwrap();
            for _ in 0..100 {
                if stream.write_all(b" ").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        let began = Instant::now();
        assert!(matches!(
            probe(&fixture.config.socket_path, Duration::from_millis(40)),
            ProbeOutcome::LiveButInvalid(_)
        ));
        assert!(
            began.elapsed() < Duration::from_millis(300),
            "a per-read timer permitted an unbounded partial reply"
        );
        worker.join().unwrap();
        assert!(!fixture.args.exists());
    }

    #[test]
    fn retry_adopts_external_replacement_after_owned_child_dies_without_killing_peer() {
        let fixture = RetryFixture::new();
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        {
            let mut slot = rt.supervisor.lock().unwrap();
            let child = slot.as_mut().unwrap().child.as_mut().unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let _external = MockDaemon::start(&fixture.config.socket_path);
        rt.set_status(LifecyclePhase::Failed, Some("owned peer exited".into()));
        rt.retry_connection().unwrap();
        assert_eq!(rt.status().ownership, Some(Ownership::Attached));
        assert_eq!(rt.status().phase, LifecyclePhase::Attached);
        assert_eq!(rt.child_pid(), None);
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
        assert!(matches!(
            probe(&fixture.config.socket_path, fixture.config.probe_timeout),
            ProbeOutcome::Ready
        ));
    }

    #[test]
    fn explicit_retry_serializes_with_other_transitions_and_preserves_late_ready_child() {
        let fixture = RetryFixture::new();
        let script = std::fs::read_to_string(&fixture.config.daemon_bin)
            .unwrap()
            .replace("exec python3 -c", "sleep 0.2\nexec python3 -c");
        write_executable(&fixture.config.daemon_bin, &script);
        let rt = fixture.runtime();
        rt.set_status(LifecyclePhase::Failed, Some("startup failed".into()));
        let worker = Arc::clone(&rt);
        let retry = thread::spawn(move || worker.retry_connection());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !fixture.args.exists() {
            assert!(
                Instant::now() < deadline,
                "retry never spawned its bounded peer"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(rt
            .retry_connection()
            .unwrap_err()
            .contains("already in progress"));
        rt.shutdown();
        assert!(retry.join().unwrap().unwrap_err().contains("shutting down"));
        assert_eq!(rt.status().phase, LifecyclePhase::Failed);
        assert!(rt.has_supervisor());
        assert!(fixture.config.socket_path.exists());
        assert!(rt
            .session_close
            .lock()
            .unwrap()
            .deferred_installs
            .is_empty());
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        let retained = rt.child_pid();
        rt.retry_connection().unwrap();
        assert_eq!(rt.child_pid(), retained);
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }

    #[test]
    fn late_crash_recovery_success_cannot_publish_running_after_shutdown() {
        let rt = test_runtime_with_policy(3);
        install_owned(&rt);
        rt.handle_crash(|| {
            rt.shutdown();
            Ok(())
        });
        assert_eq!(rt.status().phase, LifecyclePhase::Stopped);
    }

    #[test]
    fn owned_shutdown_preserves_replaced_socket_path_objects() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let mut lost = Vec::new();
        for replacement in ["regular file", "symlink", "different stale socket"] {
            let fixture = RetryFixture::new();
            let mut supervisor = DaemonSupervisor::connect(&fixture.config).unwrap();
            let original = std::fs::symlink_metadata(&fixture.config.socket_path).unwrap();
            std::fs::remove_file(&fixture.config.socket_path).unwrap();
            match replacement {
                "regular file" => std::fs::write(
                    &fixture.config.socket_path,
                    b"replacement belongs to another owner",
                )
                .unwrap(),
                "symlink" => {
                    let target = fixture.base.join("preserved-target");
                    std::fs::write(&target, b"unowned symlink target").unwrap();
                    symlink(target, &fixture.config.socket_path).unwrap();
                }
                _ => {
                    drop(UnixListener::bind(&fixture.config.socket_path).unwrap());
                }
            }
            let replaced = std::fs::symlink_metadata(&fixture.config.socket_path).unwrap();
            assert_ne!(
                (original.dev(), original.ino()),
                (replaced.dev(), replaced.ino())
            );
            supervisor.shutdown();
            let current = std::fs::symlink_metadata(&fixture.config.socket_path);
            if !current.is_ok_and(|m| (m.dev(), m.ino()) == (replaced.dev(), replaced.ino())) {
                lost.push(replacement);
            }
            assert!(
                !supervisor.child_exited(),
                "Shutdown without an idle proof must preserve the child"
            );
            cleanup_test_supervisor(&mut supervisor);
        }
        assert!(
            lost.is_empty(),
            "owned shutdown removed unowned replacements: {lost:?}"
        );
    }

    #[test]
    fn owned_retry_preserves_replaced_endpoints_without_stopping_child_or_spawning() {
        use std::os::unix::fs::{symlink, MetadataExt};
        for replacement in ["regular", "symlink", "stale socket"] {
            let fixture = RetryFixture::new();
            let rt = fixture.runtime();
            rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
            let pid = rt.child_pid().unwrap();
            std::fs::remove_file(&fixture.config.socket_path).unwrap();
            match replacement {
                "regular" => {
                    std::fs::write(&fixture.config.socket_path, b"unowned replacement").unwrap()
                }
                "symlink" => {
                    let target = fixture.base.join("preserved-target");
                    std::fs::write(&target, b"not an endpoint").unwrap();
                    symlink(target, &fixture.config.socket_path).unwrap();
                }
                _ => {
                    drop(UnixListener::bind(&fixture.config.socket_path).unwrap());
                }
            }
            let replaced = std::fs::symlink_metadata(&fixture.config.socket_path).unwrap();
            rt.set_status(LifecyclePhase::Failed, Some("endpoint was replaced".into()));
            assert!(rt.retry_connection().unwrap_err().contains("preserved"));
            assert_eq!(rt.status().phase, LifecyclePhase::Failed);
            assert_eq!(rt.child_pid(), Some(pid));
            assert!(!rt
                .supervisor
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .child_exited());
            assert_eq!(spawn_sections(&fixture.args).len(), 1);
            activation_cleanup(&rt);
            let current = std::fs::symlink_metadata(&fixture.config.socket_path).unwrap();
            assert_eq!(
                (current.dev(), current.ino()),
                (replaced.dev(), replaced.ino())
            );
        }
    }

    #[test]
    fn startup_refuses_non_socket_paths_before_the_child_can_replace_them() {
        use std::os::unix::fs::{symlink, MetadataExt};
        for replacement in ["regular", "symlink", "fifo"] {
            let fixture = RetryFixture::new();
            match replacement {
                "regular" => {
                    std::fs::write(&fixture.config.socket_path, b"preserved file").unwrap()
                }
                "symlink" => {
                    let target = fixture.base.join("preserved-target");
                    std::fs::write(&target, b"preserved target").unwrap();
                    symlink(target, &fixture.config.socket_path).unwrap();
                }
                _ => {
                    use std::os::unix::ffi::OsStrExt;
                    let path =
                        std::ffi::CString::new(fixture.config.socket_path.as_os_str().as_bytes())
                            .unwrap();
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                }
            }
            let before = std::fs::symlink_metadata(&fixture.config.socket_path).unwrap();
            assert!(matches!(
                DaemonSupervisor::connect(&fixture.config),
                Err(LifecycleError::LiveButInvalid { .. })
            ));
            let after = std::fs::symlink_metadata(&fixture.config.socket_path).unwrap();
            assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
            assert!(
                !fixture.args.exists(),
                "unsafe endpoint must be rejected before spawn"
            );
        }
    }

    #[test]
    fn captured_long_session_snapshot_stays_healthy_without_restarting_the_owned_child() {
        let record: serde_json::Value = serde_json::from_str(include_str!("../../../devices/discrete4/captures/stereo-workflows-completion-20261024T031547Z/hardware/verification.json")).unwrap();
        assert_eq!(
            serde_json::to_vec(&record["final_snapshot"]).unwrap().len(),
            76_486
        );
        let snapshot: ac_ipc::DaemonSnapshot =
            serde_json::from_value(record["final_snapshot"].clone()).unwrap();
        assert_eq!(snapshot.control_readbacks.len(), 150);
        let mut response = serde_json::to_vec(&ac_ipc::RpcResponse::success(
            0,
            RpcResult::Snapshot(snapshot),
        ))
        .unwrap();
        response.push(b'\n');
        assert!(response.len() > ac_ipc::MAX_MESSAGE_BYTES);
        assert!(response.len() < ac_ipc::response_limit(&RpcMethod::GetSnapshot));
        let mut fixture = RetryFixture::new();
        fixture.config.probe_timeout = DaemonConfig::default().probe_timeout;
        let response_file = fixture.base.join("response.json");
        let script = std::fs::read_to_string(&fixture.config.daemon_bin)
            .unwrap()
            .replace(
                "    conn.sendall(resp)",
                &format!(
                    "    with open('{}', 'rb') as f: current = f.read()\n    conn.sendall(current)",
                    response_file.display()
                ),
            );
        write_executable(&fixture.config.daemon_bin, &script);
        let rt = fixture.runtime();
        rt.install_supervisor(DaemonSupervisor::connect(&fixture.config).unwrap());
        let pid = rt.child_pid().unwrap();
        // The same running owner accumulates readbacks during a long session;
        // its healthy cached response grows beyond the ordinary message cap.
        std::fs::write(response_file, response).unwrap();
        let mut failures = 0;
        for _ in 0..3 {
            rt.check_health(&mut failures);
        }
        assert_eq!(
            failures,
            0,
            "large-snapshot health failure: {:?}",
            rt.status()
        );
        assert_eq!(rt.status().phase, LifecyclePhase::Running);
        assert_eq!(rt.child_pid(), Some(pid));
        assert_eq!(spawn_sections(&fixture.args).len(), 1);
        activation_cleanup(&rt);
    }
}
