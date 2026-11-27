//! App-owned session paths. A saved file is inspected by the daemon and never
//! grants hardware authority; resume still compares the complete live scope.
use ac_ipc::{afx2daw::HostOperation, DaemonSnapshot, HydrationPhase};
use serde::Deserialize;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Start,
    Stop,
    Resume { id: String, source_sha256: String },
}

fn owned_directory(path: &Path, mode: Option<u32>) -> Result<(), String> {
    let m = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !m.is_dir()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o022 != 0
        || mode.is_some_and(|v| m.mode() & 0o777 != v)
    {
        return Err("AFX2DAW session directory has unexpected ownership or permissions".into());
    }
    Ok(())
}
pub fn root(base: &Path, create: bool) -> Result<Option<PathBuf>, String> {
    if !base.exists() && !create {
        return Ok(None);
    }
    if create && !base.exists() {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(base)
            .map_err(|e| e.to_string())?;
    }
    owned_directory(base, None)?;
    let p = base.join("afx2daw-sessions");
    if !p.exists() && !create {
        return Ok(None);
    }
    if create && !p.exists() {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&p)
            .map_err(|e| e.to_string())?;
    }
    owned_directory(&p, Some(0o700))?;
    Ok(Some(p))
}
fn valid_id(id: &str) -> bool {
    id.len() <= 96
        && id.strip_prefix("session-").is_some_and(|s| {
            let parts: Vec<_> = s.split('-').collect();
            parts.len() == 3
                && parts
                    .iter()
                    .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        })
}
pub fn recovery(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !valid_id(id) {
        return Err("invalid saved AFX2DAW session".into());
    }
    let session = root.join(id);
    owned_directory(&session, Some(0o700))?;
    Ok(session.join("journal"))
}
pub fn candidates(base: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let Some(root) = root(base, false)? else {
        return Ok(Vec::new());
    };
    let mut names = Vec::new();
    for (i, row) in fs::read_dir(&root).map_err(|e| e.to_string())?.enumerate() {
        if i >= 512 {
            return Err("too many saved AFX2DAW sessions; archive older sessions first".into());
        }
        let row = row.map_err(|e| e.to_string())?;
        let id = row.file_name().to_string_lossy().into_owned();
        if valid_id(&id) {
            if let Ok(path) = recovery(&root, &id) {
                names.push((id, path));
            }
        }
    }
    names.sort_by(|a, b| b.0.cmp(&a.0));
    names.truncate(16);
    Ok(names)
}
pub fn operation(
    snapshot: &DaemonSnapshot,
    epoch: u64,
    base: &Path,
    action: Action,
) -> Result<HostOperation, String> {
    if matches!(action, Action::Stop) {
        return Ok(HostOperation::Stop { preserve: false });
    }
    if epoch == 0
        || snapshot.device_epoch != epoch
        || !snapshot.connected
        || !snapshot.writes_enabled
        || snapshot.transport_mode != "device_control"
        || snapshot.read_hydration.progress.phase != HydrationPhase::Ready
        || snapshot.read_hydration.device_epoch != epoch
        || snapshot
            .decoded_0x73
            .as_ref()
            .and_then(|v| v.get("power_on"))
            .and_then(|v| v.as_u64())
            != Some(1)
    {
        return Err(
            "AFX2DAW requires the current connected, awake device with writes enabled".into(),
        );
    }
    let parent = root(base, true)?.ok_or("AFX2DAW session root unavailable")?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let directory = parent.join(format!(
        "session-{nanos:020}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    match action {
        Action::Start => Ok(HostOperation::StartStock {
            device_epoch: epoch,
            directory,
            auto_recover: true,
        }),
        Action::Resume { id, source_sha256 } => {
            if source_sha256.len() != 64
                || !source_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err("invalid saved AFX2DAW fingerprint".into());
            }
            Ok(HostOperation::ResumeStock {
                device_epoch: epoch,
                directory,
                recovery_directory: recovery(&parent, &id)?,
                expected_source_sha256: source_sha256,
                auto_recover: true,
            })
        }
        Action::Stop => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    fn temp() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "ac-native-path-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        p
    }
    #[test]
    fn stopped_readonly_listing_and_empty_stop_create_no_directories() {
        let parent = temp();
        let base = parent.join("absent");
        assert!(candidates(&base).unwrap().is_empty());
        assert!(!base.exists());
        assert_eq!(
            operation(&DaemonSnapshot::default(), 0, &base, Action::Stop).unwrap(),
            HostOperation::Stop { preserve: false }
        );
        assert!(operation(&DaemonSnapshot::default(), 1, &base, Action::Start).is_err());
        assert!(!base.exists());
        fs::remove_dir_all(parent).unwrap();
    }
    #[test]
    fn only_owned_guarded_session_ids_are_listed_or_resolved() {
        let base = temp();
        let root = root(&base, true).unwrap().unwrap();
        let good = root.join("session-00000000000000000001-1-0");
        fs::DirBuilder::new().mode(0o700).create(&good).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("unrelated"))
            .unwrap();
        symlink(&good, root.join("session-00000000000000000002-1-0")).unwrap();
        assert_eq!(
            candidates(&base).unwrap(),
            vec![(
                good.file_name().unwrap().to_str().unwrap().to_string(),
                good.join("journal")
            )]
        );
        for id in [
            "../escape",
            "session-1/../../escape",
            "session-1--0",
            "session-1-2-3/",
            "session-x-2-3",
        ] {
            assert!(recovery(&root, id).is_err());
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(candidates(&base).is_err());
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn base_symlinks_are_preserved_and_never_followed() {
        let p = temp();
        let real = p.join("real");
        fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        let link = p.join("link");
        symlink(&real, &link).unwrap();
        assert!(root(&link, true).is_err());
        assert!(!real.join("afx2daw-sessions").exists());
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn starts_and_saved_resumes_bind_current_epoch_and_new_private_directories() {
        let parent = temp();
        let base = parent.join("app");
        let mut s = DaemonSnapshot {
            connected: true,
            writes_enabled: true,
            transport_mode: "device_control".into(),
            device_epoch: u64::MAX,
            decoded_0x73: Some(serde_json::json!({"power_on":1})),
            ..Default::default()
        };
        s.read_hydration.device_epoch = u64::MAX;
        s.read_hydration.progress.phase = HydrationPhase::Ready;
        let first = operation(&s, u64::MAX, &base, Action::Start).unwrap();
        let HostOperation::StartStock {
            device_epoch,
            directory,
            ..
        } = first
        else {
            panic!()
        };
        assert_eq!(device_epoch, u64::MAX);
        assert!(!directory.exists());
        assert!(valid_id(directory.file_name().unwrap().to_str().unwrap()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let id = directory.file_name().unwrap().to_str().unwrap().to_string();
        let next = operation(
            &s,
            u64::MAX,
            &base,
            Action::Resume {
                id,
                source_sha256: "a".repeat(64),
            },
        )
        .unwrap();
        let HostOperation::ResumeStock {
            directory: out,
            recovery_directory,
            expected_source_sha256,
            ..
        } = next
        else {
            panic!()
        };
        assert_ne!(directory, out);
        assert!(!out.exists());
        assert_eq!(recovery_directory, directory.join("journal"));
        assert_eq!(expected_source_sha256, "a".repeat(64));
        s.read_hydration.device_epoch = 7;
        assert!(operation(&s, u64::MAX, &base, Action::Start).is_err());
        fs::remove_dir_all(parent).unwrap();
    }
}
