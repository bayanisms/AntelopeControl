//! Explicit read-only inspection of the vendor control service.
//!
//! No service or device operation is exposed. Only fixed launchctl `print`,
//! fixed plist-to-JSON conversion and an optional process census are executed.
//! A running service/process is never reported as proof of a HID handle owner.

use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CONTROL_LABEL: &str = "com.antelopeaudio.daemon";
const DRIVER_LABEL: &str = "com.antelopeaudio.antelopedriverdaemon";
const CONTROL_PLIST: &str = "/Library/LaunchDaemons/com.antelopeaudio.daemon.plist";
const DRIVER_PLIST: &str = "/Library/LaunchDaemons/com.antelopeaudio.driverdaemon.plist";
const TOTAL_TIMEOUT: Duration = Duration::from_millis(1800);
const COMMAND_TIMEOUT: Duration = Duration::from_millis(450);
const STDOUT_LIMIT: usize = 64 * 1024;
const STDERR_LIMIT: usize = 8 * 1024;
const PLIST_LIMIT: u64 = 64 * 1024;
const PROCESS_EVIDENCE_LIMIT: usize = 16 * 1024;
// Leave space below the UI's 64 KiB validation limit. Raw child output is never
// returned, and unusually large evidence is explicitly unknown rather than
// being silently truncated or rejected only after it reaches the UI.
const REPORT_LIMIT: usize = 60 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    Running,
    Loaded,
    Absent,
    PermissionDenied,
    Timeout,
    Unavailable,
    Malformed,
    Oversized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    Verified,
    Missing,
    Unreadable,
    Unsafe,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileIdentity {
    pub device: String,
    pub inode: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub links: u64,
    pub bytes: u64,
    pub modified_ns: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEvidence {
    pub path: String,
    pub state: FileState,
    pub identity: Option<FileIdentity>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceInspection {
    pub label: String,
    pub target: String,
    pub role: String,
    pub state: ServiceState,
    pub identity_verified: bool,
    pub pid: Option<u32>,
    pub program: Option<String>,
    pub detail: String,
    pub configuration: FileEvidence,
    pub executable: Option<FileEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Ready,
    PermissionDenied,
    Timeout,
    Unavailable,
    Malformed,
    Oversized,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecognizedProcess {
    pub pid: u32,
    pub uid: u32,
    pub role: String,
    pub program: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessInventory {
    pub state: ProcessState,
    pub recognized: Vec<RecognizedProcess>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Guidance {
    pub code: String,
    pub message: String,
    /// Fixed review text only. These strings are never submitted to a process.
    pub commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub version: u8,
    pub read_only: bool,
    pub checked_at_ms: String,
    pub duration_ms: u64,
    pub ownership_claim: String,
    pub control: ServiceInspection,
    pub driver: ServiceInspection,
    pub processes: ProcessInventory,
    pub guidance: Vec<Guidance>,
    pub limits: Vec<String>,
}

#[derive(Clone)]
struct Config {
    launchctl: PathBuf,
    plutil: PathBuf,
    ps: PathBuf,
    control_plist: PathBuf,
    driver_plist: PathBuf,
    trusted_root: PathBuf,
    trusted_uid: u32,
    timeout: Duration,
    command_timeout: Duration,
}

impl Config {
    fn production() -> Self {
        Self {
            launchctl: "/bin/launchctl".into(),
            plutil: "/usr/bin/plutil".into(),
            ps: "/bin/ps".into(),
            control_plist: CONTROL_PLIST.into(),
            driver_plist: DRIVER_PLIST.into(),
            trusted_root: "/".into(),
            trusted_uid: 0,
            timeout: TOTAL_TIMEOUT,
            command_timeout: COMMAND_TIMEOUT,
        }
    }
}

/// User-initiated inspection only. Call on a blocking worker, never a GUI thread.
pub fn inspect() -> Report {
    inspect_with(&Config::production())
}

fn inspect_with(config: &Config) -> Report {
    let started = Instant::now();
    let deadline = started + config.timeout;
    let checked_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string();
    let control = service(
        config,
        CONTROL_LABEL,
        &config.control_plist,
        false,
        deadline,
    );
    let driver = service(config, DRIVER_LABEL, &config.driver_plist, true, deadline);
    let processes = processes(config, deadline);
    let guidance = guidance(&control, &processes);
    let mut report = Report {
        version: 1,
        read_only: true,
        checked_at_ms,
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        ownership_claim: "not_determined".into(),
        control,
        driver,
        processes,
        guidance,
        limits: vec![
            "Service and process presence do not prove ownership of the interface or the cause of a timeout.".into(),
            "This inspection changes no service, driver, process, device setting or write authorization.".into(),
            "Administrator handoff requires a separate explicit review; never stop the Antelope audio driver.".into(),
        ],
    };
    bound_report(&mut report);
    report
}

fn report_fits(report: &Report) -> bool {
    serde_json::to_vec(report).is_ok_and(|bytes| bytes.len() <= REPORT_LIMIT)
}

fn bound_report(report: &mut Report) {
    if report_fits(report) {
        return;
    }
    report.processes = ProcessInventory {
        state: ProcessState::Oversized,
        recognized: vec![],
        detail:
            "Process evidence exceeded the complete report budget; no process absence is inferred."
                .into(),
    };
    report.guidance = guidance(&report.control, &report.processes);
    if report_fits(report) {
        return;
    }
    for service in [&mut report.control, &mut report.driver] {
        service.state = ServiceState::Oversized;
        service.identity_verified = false;
        service.pid = None;
        service.program = None;
        service.executable = None;
        service.detail =
            "Service evidence exceeded the complete report budget; state and executable identity are unknown."
                .into();
    }
    report.guidance = guidance(&report.control, &report.processes);
}

#[derive(Debug)]
enum RunError {
    Permission,
    Timeout,
    Oversized,
    Unavailable,
}

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn nonblocking(file: &impl AsRawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn drain(
    input: &mut impl Read,
    buffer: &mut Vec<u8>,
    limit: usize,
    deadline: Instant,
) -> Result<(), RunError> {
    let mut block = [0u8; 4096];
    loop {
        if Instant::now() >= deadline {
            return Err(RunError::Timeout);
        }
        match input.read(&mut block) {
            Ok(0) => return Ok(()),
            Ok(length) => {
                if buffer.len().saturating_add(length) > limit {
                    return Err(RunError::Oversized);
                }
                buffer.extend_from_slice(&block[..length]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(RunError::Unavailable),
        }
    }
}

/// Only the exact inspector child this function created is cleaned up. There
/// is no PID/name signal API and no vendor service process is targeted.
fn cleanup(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn run(
    config: &Config,
    program: &Path,
    args: &[&str],
    deadline: Instant,
) -> Result<Output, RunError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(RunError::Timeout);
    }
    let command_deadline = deadline.min(now + config.command_timeout);
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                RunError::Permission
            } else {
                RunError::Unavailable
            }
        })?;
    let mut stdout = child.stdout.take().expect("piped inspector stdout");
    let mut stderr = child.stderr.take().expect("piped inspector stderr");
    if nonblocking(&stdout)
        .and_then(|_| nonblocking(&stderr))
        .is_err()
    {
        cleanup(&mut child);
        return Err(RunError::Unavailable);
    }
    let mut output = Vec::new();
    let mut errors = Vec::new();
    loop {
        if Instant::now() >= command_deadline {
            cleanup(&mut child);
            return Err(RunError::Timeout);
        }
        if let Err(error) = drain(&mut stdout, &mut output, STDOUT_LIMIT, command_deadline)
            .and_then(|_| drain(&mut stderr, &mut errors, STDERR_LIMIT, command_deadline))
        {
            cleanup(&mut child);
            return Err(error);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // Drain queued bytes once more after the child closes its end.
                drain(&mut stdout, &mut output, STDOUT_LIMIT, command_deadline)?;
                drain(&mut stderr, &mut errors, STDERR_LIMIT, command_deadline)?;
                return Ok(Output {
                    status,
                    stdout: output,
                    stderr: errors,
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => {
                cleanup(&mut child);
                return Err(RunError::Unavailable);
            }
        }
    }
}

fn denied(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    [
        "permission denied",
        "operation not permitted",
        "not privileged",
        "could not access domain",
    ]
    .iter()
    .any(|token| text.contains(token))
}

fn path_string(value: &str) -> bool {
    value.len() <= 2048
        && value.starts_with('/')
        && !value.chars().any(char::is_control)
        && !Path::new(value)
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
}

fn identity(metadata: &std::fs::Metadata) -> FileIdentity {
    FileIdentity {
        device: metadata.dev().to_string(),
        inode: metadata.ino().to_string(),
        uid: metadata.uid(),
        gid: metadata.gid(),
        mode: metadata.mode() & 0o7777,
        links: metadata.nlink(),
        bytes: metadata.len(),
        modified_ns: (i128::from(metadata.mtime()) * 1_000_000_000
            + i128::from(metadata.mtime_nsec()))
        .to_string(),
    }
}

fn file(config: &Config, path: &Path, readable: bool, max_bytes: Option<u64>) -> FileEvidence {
    let mut result = FileEvidence {
        path: path.to_string_lossy().into_owned(),
        state: FileState::Unavailable,
        identity: None,
        detail: "File metadata is unavailable.".into(),
    };
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(value) => value,
        Err(error) => {
            result.state = if error.kind() == std::io::ErrorKind::NotFound {
                FileState::Missing
            } else if error.kind() == std::io::ErrorKind::PermissionDenied {
                FileState::Unreadable
            } else {
                FileState::Unavailable
            };
            result.detail =
                "File is missing or could not be inspected; no identity is assumed.".into();
            return result;
        }
    };
    result.identity = Some(identity(&metadata));
    if !metadata.file_type().is_file()
        || metadata.uid() != config.trusted_uid
        || metadata.mode() & 0o022 != 0
        || metadata.nlink() != 1
        || max_bytes.is_some_and(|limit| metadata.len() > limit)
        || !path.starts_with(&config.trusted_root)
    {
        result.state = FileState::Unsafe;
        result.detail =
            "Expected a protected regular single-link file owned by the trusted account.".into();
        return result;
    }
    let mut parent = path.parent();
    while let Some(directory) = parent {
        let safe = std::fs::symlink_metadata(directory).is_ok_and(|entry| {
            entry.file_type().is_dir()
                && entry.uid() == config.trusted_uid
                && entry.mode() & 0o022 == 0
        });
        if !safe {
            result.state = FileState::Unsafe;
            result.detail =
                "A parent directory is replaced, writable or not owned by the trusted account."
                    .into();
            return result;
        }
        if directory == config.trusted_root {
            break;
        }
        parent = directory.parent();
    }
    if readable {
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(opened)
                if opened
                    .metadata()
                    .is_ok_and(|value| identity(&value) == identity(&metadata)) => {}
            Ok(_) => {
                result.state = FileState::Unsafe;
                result.detail = "File changed while it was inspected.".into();
                return result;
            }
            Err(_) => {
                result.state = FileState::Unreadable;
                result.detail = "Protected configuration contents are unreadable; administrator review is needed.".into();
                return result;
            }
        }
    }
    result.state = FileState::Verified;
    result.detail = "Protected file identity inspected without executing its contents.".into();
    result
}

struct Job {
    state: ServiceState,
    pid: Option<u32>,
    program: Option<String>,
    detail: &'static str,
}

fn job(output: Result<Output, RunError>, label: &str, plist: &Path) -> Job {
    let failed = |state, detail| Job {
        state,
        pid: None,
        program: None,
        detail,
    };
    let output = match output {
        Ok(value) => value,
        Err(RunError::Permission) => {
            return failed(
                ServiceState::PermissionDenied,
                "Service inspection was denied; it is not assumed absent.",
            )
        }
        Err(RunError::Timeout) => {
            return failed(
                ServiceState::Timeout,
                "Service inspection reached its deadline; state is unknown.",
            )
        }
        Err(RunError::Oversized) => {
            return failed(
                ServiceState::Oversized,
                "Service inspection exceeded its output limit; state is unknown.",
            )
        }
        Err(RunError::Unavailable) => {
            return failed(
                ServiceState::Unavailable,
                "Service inspection is unavailable; state is unknown.",
            )
        }
    };
    if !output.status.success() {
        if denied(&output.stderr) {
            return failed(
                ServiceState::PermissionDenied,
                "Service inspection was denied; it is not assumed absent.",
            );
        }
        let expected = format!("Could not find service \"{label}\" in domain for system");
        if output.status.code() == Some(113)
            && output.stdout.is_empty()
            && String::from_utf8_lossy(&output.stderr)
                .lines()
                .any(|line| line.trim() == expected)
        {
            return failed(ServiceState::Absent, "This exact launchd service is not loaded; this says nothing about standalone processes.");
        }
        return failed(
            ServiceState::Unavailable,
            "Service inspection failed; it is not assumed absent.",
        );
    }
    let malformed = || {
        failed(
            ServiceState::Malformed,
            "Service output did not match the exact requested label and bounded fields.",
        )
    };
    let text = match std::str::from_utf8(&output.stdout) {
        Ok(text) => text,
        Err(_) => return malformed(),
    };
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    if lines.next().map(str::trim) != Some(format!("system/{label} = {{").as_str()) {
        return malformed();
    }
    let mut depth = 1u16;
    let mut fields = std::collections::BTreeMap::new();
    for raw in lines {
        let line = raw.trim();
        if depth == 0 {
            return malformed();
        }
        if line == "}" {
            depth -= 1;
            continue;
        }
        if line.ends_with('{') {
            depth += 1;
            if depth > 16 {
                return malformed();
            }
            continue;
        }
        if depth == 1 {
            if let Some((key, value)) = line.split_once(" = ") {
                if ["path", "program", "state", "pid"].contains(&key)
                    && fields.insert(key, value).is_some()
                {
                    return malformed();
                }
            }
        }
    }
    if depth != 0 || fields.get("path").copied() != plist.to_str() {
        return malformed();
    }
    let program = match fields.get("program") {
        Some(value) if path_string(value) => (*value).to_owned(),
        _ => return malformed(),
    };
    let pid = match fields.get("pid") {
        Some(value) => match value.parse::<u32>() {
            Ok(value) if value > 0 => Some(value),
            _ => return malformed(),
        },
        None => None,
    };
    let state = match fields.get("state").copied() {
        Some("running") if pid.is_some() => ServiceState::Running,
        Some("not running" | "waiting" | "spawn scheduled" | "exited") => ServiceState::Loaded,
        _ => return malformed(),
    };
    Job {
        state,
        pid,
        program: Some(program),
        detail: "Exact launchd service status inspected; no HID ownership is established.",
    }
}

fn service(
    config: &Config,
    label: &str,
    plist: &Path,
    driver: bool,
    deadline: Instant,
) -> ServiceInspection {
    let target = format!("system/{label}");
    let observed = job(
        run(config, &config.launchctl, &["print", &target], deadline),
        label,
        plist,
    );
    let mut result = ServiceInspection {
        label: label.into(),
        target,
        role: if driver {
            "audio_driver"
        } else {
            "stock_control"
        }
        .into(),
        state: observed.state,
        identity_verified: false,
        pid: observed.pid,
        program: observed.program,
        detail: observed.detail.into(),
        configuration: file(config, plist, true, Some(PLIST_LIMIT)),
        executable: None,
    };
    if result.configuration.state != FileState::Verified {
        return result;
    }
    let before = result.configuration.identity.clone();
    let path = match plist.to_str() {
        Some(value) => value,
        None => return result,
    };
    let converted = match run(
        config,
        &config.plutil,
        &["-convert", "json", "-o", "-", "--", path],
        deadline,
    ) {
        Ok(value) if value.status.success() => value,
        failure => {
            result.state = match failure {
                Err(RunError::Timeout) => ServiceState::Timeout,
                Err(RunError::Oversized) => ServiceState::Oversized,
                Err(RunError::Permission) => ServiceState::PermissionDenied,
                Ok(value) if denied(&value.stderr) => ServiceState::PermissionDenied,
                _ => ServiceState::Unavailable,
            };
            result.configuration.state = FileState::Unreadable;
            result.configuration.detail =
                "Configuration could not be decoded within the bounded read-only inspection."
                    .into();
            return result;
        }
    };
    let value: serde_json::Value = match serde_json::from_slice(&converted.stdout) {
        Ok(value) => value,
        Err(_) => {
            result.configuration.state = FileState::Unsafe;
            result.configuration.detail = "Configuration decoder returned malformed JSON.".into();
            return result;
        }
    };
    let args_program = value
        .get("ProgramArguments")
        .and_then(|value| value.as_array())
        .and_then(|value| value.first())
        .and_then(|value| value.as_str());
    let program = value
        .get("Program")
        .and_then(|value| value.as_str())
        .or(args_program);
    let expected_name = if driver {
        "AntelopeDriverDaemon"
    } else {
        "ManagerServer"
    };
    let matches = value.get("Label").and_then(|value| value.as_str()) == Some(label)
        && value
            .get("UserName")
            .is_none_or(|value| value.as_str() == Some("root"))
        && program.is_some_and(|program| {
            path_string(program)
                && Path::new(program)
                    .file_name()
                    .and_then(|value| value.to_str())
                    == Some(expected_name)
        })
        && !(value.get("Program").is_some() && args_program.is_some() && program != args_program);
    if !matches {
        result.configuration.state = FileState::Unsafe;
        result.configuration.detail =
            "Configuration label or executable does not match the fixed vendor service identity."
                .into();
        return result;
    }
    let program = program.expect("validated configuration program");
    let mut executable = file(config, Path::new(program), false, None);
    if executable
        .identity
        .as_ref()
        .is_some_and(|identity| identity.mode & 0o111 == 0)
    {
        executable.state = FileState::Unsafe;
        executable.detail = "Configured program is not executable.".into();
    }
    result.executable = Some(executable);
    let after = file(config, plist, true, Some(PLIST_LIMIT));
    if after.state != FileState::Verified || after.identity != before {
        result.configuration.state = FileState::Unsafe;
        result.configuration.detail =
            "Configuration identity changed during inspection; review is invalid.".into();
        return result;
    }
    result.identity_verified = matches!(result.state, ServiceState::Running | ServiceState::Loaded)
        && result.program.as_deref() == Some(program)
        && result
            .executable
            .as_ref()
            .is_some_and(|value| value.state == FileState::Verified);
    if result.identity_verified && !driver {
        let fresh = job(
            run(
                config,
                &config.launchctl,
                &["print", &result.target],
                deadline,
            ),
            label,
            plist,
        );
        let executable = file(config, Path::new(program), false, None);
        let configuration = file(config, plist, true, Some(PLIST_LIMIT));
        let unchanged = fresh.state == result.state
            && fresh.pid == result.pid
            && fresh.program == result.program
            && executable.state == FileState::Verified
            && executable.identity
                == result
                    .executable
                    .as_ref()
                    .and_then(|value| value.identity.clone())
            && configuration.state == FileState::Verified
            && configuration.identity == before;
        if !unchanged {
            result.identity_verified = false;
            result.state = fresh.state;
            result.pid = fresh.pid;
            result.program = fresh.program;
            result.detail = "Stock control job or file identity changed during inspection; no handoff commands are offered.".into();
        }
    }
    if !result.identity_verified {
        result.detail.push_str(" Executable/job identity is incomplete or unavailable; administrator review is needed before any handoff.");
    }
    result
}

fn processes(config: &Config, deadline: Instant) -> ProcessInventory {
    let failed = |state, detail: &str| ProcessInventory {
        state,
        recognized: vec![],
        detail: detail.into(),
    };
    let output = match run(config, &config.ps, &["-axo", "pid=,uid=,comm="], deadline) {
        Ok(value) => value,
        Err(RunError::Permission) => {
            return failed(
                ProcessState::PermissionDenied,
                "Process inventory was denied; no process absence is inferred.",
            )
        }
        Err(RunError::Timeout) => {
            return failed(
                ProcessState::Timeout,
                "Process inventory reached the total inspection deadline.",
            )
        }
        Err(RunError::Oversized) => {
            return failed(
                ProcessState::Oversized,
                "Process inventory exceeded its output limit.",
            )
        }
        Err(RunError::Unavailable) => {
            return failed(
                ProcessState::Unavailable,
                "Process inventory is unavailable.",
            )
        }
    };
    if !output.status.success() {
        return failed(
            if denied(&output.stderr) {
                ProcessState::PermissionDenied
            } else {
                ProcessState::Unavailable
            },
            "Process inventory failed; an empty process list is not assumed.",
        );
    }
    let text = match std::str::from_utf8(&output.stdout) {
        Ok(value) => value,
        Err(_) => return failed(ProcessState::Malformed, "Process inventory is malformed."),
    };
    let mut recognized = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut first = line.trim_start().splitn(2, char::is_whitespace);
        let pid = first.next().and_then(|value| value.parse::<u32>().ok());
        let mut rest = first
            .next()
            .unwrap_or("")
            .trim_start()
            .splitn(2, char::is_whitespace);
        let uid = rest.next().and_then(|value| value.parse::<u32>().ok());
        let program = rest.next().map(str::trim);
        let (Some(pid), Some(uid), Some(program)) = (pid, uid, program) else {
            return failed(
                ProcessState::Malformed,
                "Process inventory fields are malformed.",
            );
        };
        if pid == 0 {
            continue;
        }
        let role = match Path::new(program)
            .file_name()
            .and_then(|value| value.to_str())
        {
            Some("ManagerServer" | "AntelopeAudioServer") => "stock_control",
            Some("Discrete4" | "discrete4") => "stock_panel",
            Some("AntelopeDriverDaemon") => "audio_driver",
            _ => continue,
        };
        if !path_string(program) {
            return failed(
                ProcessState::Malformed,
                "Recognized process identities are incomplete.",
            );
        }
        if recognized.len() >= 16 {
            return failed(
                ProcessState::Oversized,
                "Recognized process evidence exceeded its record limit; no process absence is inferred.",
            );
        }
        recognized.push(RecognizedProcess {
            pid,
            uid,
            role: role.into(),
            program: program.into(),
        });
        if !serde_json::to_vec(&recognized).is_ok_and(|bytes| bytes.len() <= PROCESS_EVIDENCE_LIMIT)
        {
            return failed(
                ProcessState::Oversized,
                "Recognized process evidence exceeded its display budget; no process absence is inferred.",
            );
        }
    }
    ProcessInventory {
        state: ProcessState::Ready,
        recognized,
        detail:
            "Recognized executable names only; process presence does not prove a HID handle owner."
                .into(),
    }
}

fn guidance(control: &ServiceInspection, processes: &ProcessInventory) -> Vec<Guidance> {
    let mut result = Vec::new();
    if matches!(control.state, ServiceState::Running | ServiceState::Loaded)
        && control.identity_verified
    {
        result.push(Guidance { code: "review_verified_stock_control".into(),
            message: "The verified stock control service is loaded and may compete for the interface. Close the stock panel first. If you choose a handoff, review these Terminal commands and authorize each administrator action yourself. Close AntelopeControl before restoring stock control; leave the audio driver running.".into(),
            commands: vec!["sudo /bin/launchctl bootout system/com.antelopeaudio.daemon".into(),
                           "sudo /bin/launchctl bootstrap system /Library/LaunchDaemons/com.antelopeaudio.daemon.plist".into()] });
    } else if control.state == ServiceState::Absent {
        result.push(Guidance { code: "stock_control_not_loaded".into(), message: "The stock control service is not loaded. No service handoff is needed from this observation; a standalone stock panel may still be running.".into(), commands: vec![] });
    } else {
        result.push(Guidance { code: "administrator_review_needed".into(), message: "Stock control identity or status could not be fully verified. No stop or restore command is authorized by this inspection; review the service configuration with an administrator.".into(), commands: vec![] });
    }
    if processes
        .recognized
        .iter()
        .any(|process| process.role == "stock_control" || process.role == "stock_panel")
    {
        result.push(Guidance { code: "possible_stock_process".into(), message: "A recognized stock controller or panel process is present. Close it before retrying the connection; its presence alone does not prove interface ownership.".into(), commands: vec![] });
    }
    result.push(Guidance { code: "preserve_audio_driver".into(), message: "Preserve com.antelopeaudio.antelopedriverdaemon and its Antelope audio driver. This inspector never stops, restarts or reconfigures it.".into(), commands: vec![] });
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    // The app admits one inspection at a time. Keep these short-lived Python
    // inspector fixtures under that same limit without relaxing any deadline.
    static FIXTURE_GATE: Mutex<()> = Mutex::new(());

    struct Fixture {
        root: PathBuf,
        config: Config,
        state: PathBuf,
        calls: PathBuf,
        _single_inspection: MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn new() -> Self {
            let single_inspection = FIXTURE_GATE
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "ac-stock-inspect-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            let state = root.join("state.json");
            let calls = root.join("calls.jsonl");
            let control = root.join("control.plist");
            let driver = root.join("driver.plist");
            for (path, label, name) in [
                (&control, CONTROL_LABEL, "ManagerServer"),
                (&driver, DRIVER_LABEL, "AntelopeDriverDaemon"),
            ] {
                let program = root.join(name);
                std::fs::write(&program, b"offline data only").unwrap();
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
                std::fs::write(
                    path,
                    serde_json::to_vec(
                        &json!({"Label":label,"ProgramArguments":[program],"UserName":"root"}),
                    )
                    .unwrap(),
                )
                .unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            std::fs::write(&state, b"{}").unwrap();
            let script = format!(
                r#"#!/usr/bin/python3
import json,os,sys,time
state=json.load(open({state}))
with open({calls},'a') as out: out.write(json.dumps([os.path.basename(sys.argv[0]),sys.argv[1:]])+'\n')
kind=os.path.basename(sys.argv[0])
mode=state.get(kind,'ready')
if kind=='launchctl':
    if sys.argv[1:] not in [['print','system/{control_label}'],['print','system/{driver_label}']]: sys.exit(91)
    label=sys.argv[2].split('/',1)[1]
    mode=state.get('control' if label=={control_label_json} else 'driver','ready')
if mode=='timeout':
    while True: time.sleep(.1)
if mode=='oversized':
    sys.stdout.write('x'*70000);sys.stdout.flush()
    while True: time.sleep(.1)
if mode=='stderr_oversized':
    sys.stderr.write('x'*10000);sys.stderr.flush()
    while True: time.sleep(.1)
if mode=='permission': sys.stderr.write('Operation not permitted');sys.exit(77)
if mode=='error': sys.stderr.write('unknown service error');sys.exit(1)
if kind=='launchctl':
    if mode=='absent': sys.stderr.write('Bad request.\nCould not find service "'+label+'" in domain for system\n');sys.exit(113)
    path={control_path} if label=={control_label_json} else {driver_path}
    program=json.load(open(path))['ProgramArguments'][0]
    if mode=='malicious_program': program='/tmp/untrusted/ManagerServer'
    if mode=='wrong_label': label='com.other.daemon'
    if mode=='extra_output': sys.stdout.write('not launchctl\n')
    if mode=='reuse_pid':
        counter={counter}
        n=int(open(counter).read()) if os.path.exists(counter) else 0
        open(counter,'w').write(str(n+1))
        pid=123 if n==0 else 124
    else: pid=123
    print('system/'+label+' = {{\n path = '+path+'\n state = running\n program = '+program+'\n pid = '+str(pid)+'\n}}')
elif kind=='plutil':
    if sys.argv[1:6]!=['-convert','json','-o','-','--'] or len(sys.argv)!=7: sys.exit(92)
    if mode=='bad_json': print('not JSON')
    elif mode=='change_file':
        path=sys.argv[6];replacement=path+'.replace';open(replacement,'w').write(open(path).read());os.chmod(replacement,0o600);os.replace(replacement,path);print(open(path).read())
    else: print(open(sys.argv[6]).read())
elif kind=='ps':
    if sys.argv[1:]!=['-axo','pid=,uid=,comm=']: sys.exit(93)
    if mode=='bad_rows': print('bad uid /program')
    elif mode=='long_rows':
        for n in range(16): print(str(100+n)+' 0 /'+('"\\'*900)+'/ManagerServer')
    elif mode=='many_rows':
        for n in range(17): print(str(100+n)+' 0 /Applications/ManagerServer')
    else: print('  123     0   '+{program}+'\n  456     0   '+{driver_program}+'\n  789   501   /Applications/Discrete4.app/Contents/MacOS/Discrete4')
else: sys.exit(94)
"#,
                state = serde_json::to_string(&state).unwrap(),
                calls = serde_json::to_string(&calls).unwrap(),
                control_label = CONTROL_LABEL,
                driver_label = DRIVER_LABEL,
                control_label_json = serde_json::to_string(CONTROL_LABEL).unwrap(),
                control_path = serde_json::to_string(&control).unwrap(),
                driver_path = serde_json::to_string(&driver).unwrap(),
                program = serde_json::to_string(&root.join("ManagerServer")).unwrap(),
                driver_program = serde_json::to_string(&root.join("AntelopeDriverDaemon")).unwrap(),
                counter = serde_json::to_string(&root.join("counter")).unwrap()
            );
            for name in ["launchctl", "plutil", "ps"] {
                let path = root.join(name);
                std::fs::write(&path, &script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let config = Config {
                launchctl: root.join("launchctl"),
                plutil: root.join("plutil"),
                ps: root.join("ps"),
                control_plist: control,
                driver_plist: driver,
                trusted_root: root.clone(),
                trusted_uid: unsafe { libc::geteuid() },
                // Generous: fixture commands are Python scripts and the gate runs them under load.
                timeout: Duration::from_secs(10),
                command_timeout: Duration::from_secs(3),
            };
            Self {
                root,
                config,
                state,
                calls,
                _single_inspection: single_inspection,
            }
        }
        fn set(&self, state: Value) {
            std::fs::write(&self.state, serde_json::to_vec(&state).unwrap()).unwrap();
        }
        fn inspect(&self) -> Report {
            let report = inspect_with(&self.config);
            assert!(report_fits(&report));
            report
        }
        fn calls(&self) -> Vec<Value> {
            std::fs::read_to_string(&self.calls)
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn exact_verified_control_has_fixed_review_text_and_preserves_the_real_driver_label() {
        let fixture = Fixture::new();
        let report = fixture.inspect();
        assert!(report.read_only);
        assert_eq!(report.ownership_claim, "not_determined");
        assert_eq!(report.control.state, ServiceState::Running);
        assert!(report.control.identity_verified);
        assert_eq!(report.driver.label, DRIVER_LABEL);
        assert_eq!(report.driver.role, "audio_driver");
        assert!(report.driver.identity_verified);
        assert_eq!(report.processes.state, ProcessState::Ready);
        assert_eq!(report.processes.recognized.len(), 3);
        assert_eq!(report.guidance[0].commands,vec!["sudo /bin/launchctl bootout system/com.antelopeaudio.daemon","sudo /bin/launchctl bootstrap system /Library/LaunchDaemons/com.antelopeaudio.daemon.plist"]);
        for call in fixture.calls() {
            let name = call[0].as_str().unwrap();
            let args = call[1].as_array().unwrap();
            assert!(["launchctl", "plutil", "ps"].contains(&name));
            if name == "launchctl" {
                assert_eq!(args[0], "print");
                assert!([
                    format!("system/{CONTROL_LABEL}"),
                    format!("system/{DRIVER_LABEL}")
                ]
                .contains(&args[1].as_str().unwrap().to_owned()));
            }
        }
        let serialized = serde_json::to_value(report).unwrap();
        assert_eq!(serialized["version"], 1);
        assert!(serialized["checked_at_ms"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .is_ok());
    }

    #[test]
    fn absent_job_is_distinct_from_permission_and_other_failures_without_any_command_guidance() {
        for (mode, expected) in [
            ("absent", ServiceState::Absent),
            ("permission", ServiceState::PermissionDenied),
            ("error", ServiceState::Unavailable),
        ] {
            let fixture = Fixture::new();
            fixture.set(json!({"control":mode}));
            let report = fixture.inspect();
            assert_eq!(report.control.state, expected);
            assert!(!report.control.identity_verified);
            assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
        }
    }

    #[test]
    fn malformed_labels_and_mismatched_programs_never_authorize_review_commands() {
        for mode in ["wrong_label", "extra_output", "malicious_program"] {
            let fixture = Fixture::new();
            fixture.set(json!({"control":mode}));
            let report = fixture.inspect();
            assert!(!report.control.identity_verified);
            assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
            if mode != "malicious_program" {
                assert_eq!(report.control.state, ServiceState::Malformed);
            }
        }
    }

    #[test]
    fn protected_configuration_and_executable_metadata_are_required_without_following_links() {
        for kind in [
            "plist_symlink",
            "plist_writable",
            "program_symlink",
            "program_writable",
            "program_not_executable",
            "parent_writable",
        ] {
            let fixture = Fixture::new();
            let plist = &fixture.config.control_plist;
            let program = fixture.root.join("ManagerServer");
            match kind {
                "plist_symlink" => {
                    let original = fixture.root.join("original");
                    std::fs::rename(plist, &original).unwrap();
                    symlink(original, plist).unwrap();
                }
                "plist_writable" => {
                    std::fs::set_permissions(plist, std::fs::Permissions::from_mode(0o622)).unwrap()
                }
                "program_symlink" => {
                    let original = fixture.root.join("original");
                    std::fs::rename(&program, &original).unwrap();
                    symlink(original, &program).unwrap();
                }
                "program_writable" => {
                    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o722))
                        .unwrap()
                }
                "program_not_executable" => {
                    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o600))
                        .unwrap()
                }
                "parent_writable" => {
                    std::fs::set_permissions(&fixture.root, std::fs::Permissions::from_mode(0o722))
                        .unwrap()
                }
                _ => unreachable!(),
            }
            let report = fixture.inspect();
            assert!(!report.control.identity_verified, "{kind}");
            assert!(
                report.guidance.iter().all(|row| row.commands.is_empty()),
                "{kind}"
            );
        }
    }

    #[test]
    fn wrong_owner_or_label_and_relative_program_remain_unverified() {
        let fixture = Fixture::new();
        let mut value: Value =
            serde_json::from_slice(&std::fs::read(&fixture.config.control_plist).unwrap()).unwrap();
        for (key, replacement) in [
            ("Label", json!(DRIVER_LABEL)),
            ("ProgramArguments", json!(["ManagerServer"])),
            ("UserName", json!("nobody")),
        ] {
            let previous = value[key].clone();
            value[key] = replacement;
            std::fs::write(
                &fixture.config.control_plist,
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
            let report = fixture.inspect();
            assert!(!report.control.identity_verified);
            assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
            value[key] = previous;
        }
        let mut config = fixture.config.clone();
        config.trusted_uid = unsafe { libc::geteuid() }.saturating_add(1);
        assert_eq!(
            inspect_with(&config).control.configuration.state,
            FileState::Unsafe
        );
    }

    #[test]
    fn replaced_configuration_and_changed_job_pid_invalidate_the_review() {
        for state in [
            json!({"plutil":"change_file"}),
            json!({"control":"reuse_pid"}),
        ] {
            let fixture = Fixture::new();
            fixture.set(state);
            let report = fixture.inspect();
            assert!(!report.control.identity_verified);
            assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
        }
    }

    #[test]
    fn stdout_and_stderr_overflow_terminate_only_the_spawned_inspector() {
        for mode in ["oversized", "stderr_oversized"] {
            let fixture = Fixture::new();
            fixture.set(json!({"control":mode}));
            let began = Instant::now();
            let report = fixture.inspect();
            assert_eq!(report.control.state, ServiceState::Oversized);
            assert!(began.elapsed() < Duration::from_secs(2));
            assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
        }
    }

    #[test]
    fn hanging_inspectors_share_one_total_deadline_and_do_not_launch_followup_work_after_expiry() {
        let mut fixture = Fixture::new();
        fixture.config.timeout = Duration::from_millis(180);
        fixture.config.command_timeout = Duration::from_millis(120);
        fixture.set(json!({"control":"timeout","driver":"timeout","ps":"timeout"}));
        let began = Instant::now();
        let report = fixture.inspect();
        assert_eq!(report.control.state, ServiceState::Timeout);
        assert_eq!(report.driver.state, ServiceState::Timeout);
        assert_eq!(report.processes.state, ProcessState::Timeout);
        assert!(began.elapsed() < Duration::from_millis(600));
        assert!(fixture.calls().len() <= 3);
        assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
    }

    #[test]
    fn repeated_interrupted_reads_still_obey_the_absolute_command_deadline() {
        struct Interrupted;
        impl Read for Interrupted {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_millis(1));
                Err(std::io::ErrorKind::Interrupted.into())
            }
        }
        let began = Instant::now();
        let mut bytes = Vec::new();
        let result = drain(
            &mut Interrupted,
            &mut bytes,
            STDOUT_LIMIT,
            began + Duration::from_millis(12),
        );
        assert!(matches!(result, Err(RunError::Timeout)));
        assert!(began.elapsed() < Duration::from_millis(200));
        assert!(bytes.is_empty());
    }

    #[test]
    fn large_escaped_process_evidence_is_explicitly_oversized_and_the_report_stays_bounded() {
        for mode in ["long_rows", "many_rows"] {
            let fixture = Fixture::new();
            fixture.set(json!({"ps":mode}));
            let report = fixture.inspect();
            assert_eq!(report.processes.state, ProcessState::Oversized, "{mode}");
            assert!(report.processes.recognized.is_empty());
            assert!(report_fits(&report));
            assert!(report.control.identity_verified);
        }
        // The final complete-report bound also applies after serialization
        // expansion, independently of the individual census limit.
        let fixture = Fixture::new();
        let mut report = fixture.inspect();
        report.control.program = Some("\\\"".repeat(REPORT_LIMIT));
        bound_report(&mut report);
        assert!(report_fits(&report));
        assert_eq!(report.control.state, ServiceState::Oversized);
        assert!(!report.control.identity_verified);
        assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
    }

    #[test]
    fn decoder_and_census_errors_are_not_empty_success_or_absent_services() {
        for mode in ["bad_json", "permission", "oversized"] {
            let fixture = Fixture::new();
            fixture.set(json!({"plutil":mode,"ps":"permission"}));
            let report = fixture.inspect();
            assert!(!report.control.identity_verified);
            assert_ne!(report.control.state, ServiceState::Absent);
            assert_eq!(report.processes.state, ProcessState::PermissionDenied);
            assert!(report.guidance.iter().all(|row| row.commands.is_empty()));
        }
        let fixture = Fixture::new();
        fixture.set(json!({"ps":"bad_rows"}));
        assert_eq!(fixture.inspect().processes.state, ProcessState::Malformed);
    }

    #[test]
    fn child_stdin_is_closed_and_inherited_environment_is_not_forwarded() {
        let fixture = Fixture::new();
        let path = fixture.root.join("environment");
        std::fs::write(&path,"#!/usr/bin/python3\nimport json,os,sys\nprint(json.dumps({'stdin':sys.stdin.read(),'ac':[k for k in os.environ if k.startswith('AC_')],'path':os.environ.get('PATH')}))\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = run(
            &fixture.config,
            &path,
            &[],
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["stdin"], "");
        assert_eq!(value["ac"], json!([]));
        assert_eq!(value["path"], "/usr/bin:/bin:/usr/sbin:/sbin");
    }

    #[test]
    fn production_configuration_is_fixed_and_preserves_the_filename_label_difference() {
        let config = Config::production();
        assert_eq!(config.launchctl, Path::new("/bin/launchctl"));
        assert_eq!(config.plutil, Path::new("/usr/bin/plutil"));
        assert_eq!(config.ps, Path::new("/bin/ps"));
        assert_eq!(config.trusted_uid, 0);
        assert_eq!(config.control_plist, Path::new(CONTROL_PLIST));
        assert_eq!(config.driver_plist, Path::new(DRIVER_PLIST));
        assert!(!DRIVER_PLIST.ends_with(&format!("{DRIVER_LABEL}.plist")));
    }
}
