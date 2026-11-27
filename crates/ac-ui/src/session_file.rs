//! Bounded session files and confined exports. No device or transport access.
use std::fs::{File, Metadata, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_BYTES: usize = 256 * 1024;
static NEXT_FILE: AtomicU64 = AtomicU64::new(1);

fn parse_document(document: &str) -> Result<(serde_json::Value, &'static str), String> {
    if document.len() > MAX_BYTES {
        return Err("invalid session size".into());
    }
    let value: serde_json::Value = serde_json::from_str(document).map_err(|e| e.to_string())?;
    let object = value.as_object().ok_or("session must be an object")?;
    let exact = |keys: &[&str]| {
        object.len() == keys.len() && object.keys().all(|k| keys.contains(&k.as_str()))
    };
    let suffix = if exact(&[
        "format",
        "version",
        "name",
        "saved_at",
        "safety",
        "source",
        "observed",
        "read_errors",
    ]) && value["format"] == "antelopecontrol.observation"
        && value["version"] == 1
        && value["safety"] == "observation_only"
        && value["observed"].is_object()
    {
        "ac-session.json"
    } else if exact(&[
        "session_version",
        "session_device_name",
        "session_device_slug",
        "session_components",
    ]) && value["session_version"] == "0.0.0"
        && value["session_device_slug"] == "discrete4"
        && value["session_components"].as_object().is_some_and(|v| {
            v.len() <= 256
                && v.iter()
                    .all(|(id, c)| c["cmp_id"] == *id && c.get("cmp_session_memento").is_some())
        })
    {
        "as"
    } else if object
        .keys()
        .all(|k| ["VERSION", "effects", "linked"].contains(&k.as_str()))
        && value["VERSION"] == "1.1.0"
        && value["effects"].as_array().is_some_and(|v| {
            v.len() <= 4
                && v.iter()
                    .all(|e| e["name"].is_string() && e["state"].is_object())
        })
    {
        "afx"
    } else if exact(&[
        "TYPE",
        "VERSION",
        "color",
        "predelay",
        "early_ref_gain",
        "late_ref_delay",
        "richness",
        "reverb_time",
        "room_size",
        "reverb_level",
    ]) && value["TYPE"] == "AURAVERB"
        && value["VERSION"] == 3
        && [
            ("color", 0, 100),
            ("predelay", 0, 150),
            ("early_ref_gain", 0, 100),
            ("late_ref_delay", 0, 150),
            ("richness", 0, 100),
            ("reverb_time", 0, 100),
            ("room_size", 0, 100),
            ("reverb_level", 1, 100),
        ]
        .iter()
        .all(|(name, lo, hi)| {
            value[*name]
                .as_u64()
                .is_some_and(|v| (*lo..=*hi).contains(&v))
        })
    {
        "auraverb"
    } else {
        return Err("unsupported session/preset document".into());
    };
    Ok((value, suffix))
}

pub fn export(directory: &Path, document: &str, name: &str) -> Result<PathBuf, String> {
    if document.len() > MAX_BYTES || name.is_empty() || name.chars().count() > 120 {
        return Err("invalid session size or name".into());
    }
    let (_, suffix) = parse_document(document)?;
    let stem: String = name
        .chars()
        .take(80)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    std::fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    let path = directory.join(format!(
        "{stem}-{stamp}-{}-{}.{suffix}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    // create_new refuses existing files and symlinks; a user-selected name
    // cannot supply a directory or overwrite another document.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    if let Err(error) = file
        .write_all(document.as_bytes())
        .and_then(|_| file.flush())
    {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(error.to_string());
    }
    Ok(path)
}

/// Validate a session before asking the user for a save destination.
/// Processor/reverb presets use the existing export API, not the session chooser.
pub fn session_suffix(document: &str) -> Result<&'static str, String> {
    let (_, suffix) = parse_document(document)?;
    if matches!(suffix, "as" | "ac-session.json") {
        Ok(suffix)
    } else {
        Err("Expected a Discrete4 session or observation document".into())
    }
}

fn file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    options
}

fn regular_target(path: &Path) -> Result<Option<Metadata>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(Some(meta)),
        Ok(_) => Err("Session path must be a regular file, not a link or special file".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn require_absolute_file(path: &Path) -> Result<&Path, String> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err("Choose an absolute session file path".into());
    }
    path.parent()
        .ok_or_else(|| "Missing session directory".into())
}

/// Read only a bounded regular session file. O_NONBLOCK/O_NOFOLLOW make a
/// replaced FIFO or symlink fail before data I/O, rather than stalling the app.
pub fn read_session(path: &Path) -> Result<serde_json::Value, String> {
    require_absolute_file(path)?;
    regular_target(path)?.ok_or("Session file does not exist")?;
    let file = file_options()
        .read(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Err("Session must be a regular file no larger than 256 KiB".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    let (value, suffix) = parse_document(text)?;
    if !matches!(suffix, "as" | "ac-session.json") {
        return Err("Expected a Discrete4 session or observation document".into());
    }
    Ok(value)
}

fn same_target(before: &Option<Metadata>, after: &Option<Metadata>) -> bool {
    match (before, after) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                (
                    a.dev(),
                    a.ino(),
                    a.len(),
                    a.mtime(),
                    a.mtime_nsec(),
                    a.ctime(),
                    a.ctime_nsec(),
                ) == (
                    b.dev(),
                    b.ino(),
                    b.len(),
                    b.mtime(),
                    b.mtime_nsec(),
                    b.ctime(),
                    b.ctime_nsec(),
                )
            }
            #[cfg(not(unix))]
            {
                a.len() == b.len() && a.modified().ok() == b.modified().ok()
            }
        }
        _ => false,
    }
}

fn atomic_session_save(
    path: &Path,
    document: &str,
    write: impl FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
) -> Result<(), String> {
    // Validate before touching either the chosen file or its directory.
    session_suffix(document)?;
    let parent = require_absolute_file(path)?;
    if !parent.is_dir() {
        return Err("Choose an existing session directory".into());
    }
    let before = regular_target(path)?;
    let staged = parent.join(format!(
        ".antelope-session-{}-{}.tmp",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    // create_new refuses foreign paths and symlinks; never remove an entry we
    // did not create if this step fails.
    let mut file = file_options()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|e| e.to_string())?;
    let prepared: Result<(), String> = (|| {
        write(&mut file, document.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        if !same_target(&before, &regular_target(path)?) {
            return Err("Session file changed while saving; reopen it before replacing it".into());
        }
        std::fs::rename(&staged, path).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if prepared.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    prepared?;
    // A sync failure after the atomic replacement cannot truthfully be reported
    // as an unchanged file. Keep the replacement and make the uncertainty clear.
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| {
            format!("Session was replaced, but directory durability could not be confirmed: {e}")
        })
}

/// Save to the path explicitly accepted by the native save panel, including its
/// overwrite confirmation. Failed preparation leaves the old file untouched.
pub fn save_to(path: &Path, document: &str) -> Result<(), String> {
    atomic_session_save(path, document, |file, bytes| file.write_all(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    const STOCK: &str = r#"{"session_version":"0.0.0","session_device_name":"Discrete4","session_device_slug":"discrete4","session_components":{}}"#;
    const OBSERVATION: &str = r#"{"format":"antelopecontrol.observation","version":1,"name":"Current","saved_at":"2026-10-27T01:00:00.000Z","safety":"observation_only","source":{},"observed":{},"read_errors":{}}"#;
    fn temporary() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ac-session-file-{}-{}",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn chosen_session_paths_roundtrip_and_reread_changed_file_bytes() {
        let root = temporary();
        let path = root.join("chosen.as");
        save_to(&path, STOCK).unwrap();
        assert_eq!(
            read_session(&path).unwrap(),
            serde_json::from_str::<serde_json::Value>(STOCK).unwrap()
        );
        save_to(&path, OBSERVATION).unwrap();
        assert_eq!(read_session(&path).unwrap()["name"], "Current");
        std::fs::write(&path, OBSERVATION.replace("Current", "Externally updated")).unwrap();
        assert_eq!(read_session(&path).unwrap()["name"], "Externally updated");
        assert_eq!(session_suffix(STOCK).unwrap(), "as");
        assert_eq!(session_suffix(OBSERVATION).unwrap(), "ac-session.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn session_chooser_formats_bounds_and_invalid_json_do_not_touch_existing_data() {
        let root = temporary();
        let path = root.join("preserve.as");
        std::fs::write(&path, STOCK).unwrap();
        for wrong in [
            "{}".to_string(),
            "bad".to_string(),
            "x".repeat(MAX_BYTES + 1),
            STOCK.replace("discrete4", "zenstudio"),
            r#"{"VERSION":"1.1.0","effects":[],"linked":null}"#.to_string(),
        ] {
            assert!(save_to(&path, &wrong).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), STOCK);
            assert!(session_suffix(&wrong).is_err());
        }
        std::fs::write(&path, "x".repeat(MAX_BYTES + 1)).unwrap();
        assert!(read_session(&path).is_err());
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(read_session(&path).is_err());
        std::fs::write(&path, r#"{"VERSION":"1.1.0","effects":[]}"#).unwrap();
        assert!(read_session(&path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_partial_write_failure_preserves_the_old_session_and_removes_owned_staging() {
        let root = temporary();
        let path = root.join("preserve.as");
        std::fs::write(&path, STOCK).unwrap();
        let result = atomic_session_save(&path, OBSERVATION, |file, bytes| {
            file.write_all(&bytes[..13])?;
            Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "injected partial disk failure",
            ))
        });
        assert!(result.unwrap_err().contains("partial disk failure"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), STOCK);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_concurrent_file_change_is_not_silently_overwritten() {
        let root = temporary();
        let path = root.join("conflict.as");
        std::fs::write(&path, STOCK).unwrap();
        let replacement = OBSERVATION.replace("Current", "Another writer");
        let result = atomic_session_save(&path, OBSERVATION, |file, bytes| {
            file.write_all(bytes)?;
            std::fs::write(&path, &replacement)
        });
        assert!(result.unwrap_err().contains("changed while saving"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_or_missing_destinations_are_rejected_without_creating_directories() {
        let root = temporary();
        let missing = root.join("missing/scene.as");
        assert!(save_to(&missing, STOCK).is_err());
        assert!(!root.join("missing").exists());
        assert!(read_session(&missing).is_err());
        assert!(read_session(&root).is_err());
        assert!(save_to(&root, STOCK).is_err());
        assert!(save_to(Path::new("relative.as"), STOCK).is_err());
        assert!(read_session(Path::new("relative.as")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_fifos_fail_before_any_blocking_io_or_replacement() {
        use std::os::unix::fs::symlink;
        let root = temporary();
        let original = root.join("original.as");
        std::fs::write(&original, STOCK).unwrap();
        let link = root.join("link.as");
        symlink(&original, &link).unwrap();
        assert!(read_session(&link).is_err());
        assert!(save_to(&link, OBSERVATION).is_err());
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&original).unwrap(), STOCK);
        let fifo = root.join("fifo.as");
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(read_session(&fifo).is_err());
        assert!(save_to(&fifo, STOCK).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn export_is_bounded_confined_and_never_clobbers_an_existing_document() {
        let directory =
            std::env::temp_dir().join(format!("ac-session-export-{}", std::process::id()));
        let document = r#"{"format":"antelopecontrol.observation","version":1,"name":"local","saved_at":"2026-10-23T15:00:00.000Z","safety":"observation_only","source":{},"observed":{},"read_errors":{}}"#;
        let first = export(&directory, document, "../../name").unwrap();
        let second = export(&directory, document, "../../name").unwrap();
        assert_eq!(first.parent(), Some(directory.as_path()));
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), document);
        assert_eq!(std::fs::read_to_string(&second).unwrap(), document);
        assert!(first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".ac-session.json"));
        assert!(export(&directory, &"x".repeat(MAX_BYTES + 1), "oversize").is_err());
        assert!(export(&directory, "{}", "invalid").is_err());
        assert!(export(
            &directory,
            &document.replace("observation_only", "apply"),
            "invalid"
        )
        .is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn stock_json_sessions_and_afx_presets_export_with_their_native_extensions() {
        let dir = std::env::temp_dir().join(format!("ac-stock-export-{}", std::process::id()));
        let stock = r#"{"session_version":"0.0.0","session_device_name":"Discrete4","session_device_slug":"discrete4","session_components":{}}"#;
        let afx = r#"{"VERSION":"1.1.0","effects":[],"linked":null}"#;
        let reverb = r#"{"TYPE":"AURAVERB","VERSION":3,"color":0,"predelay":150,"early_ref_gain":100,"late_ref_delay":0,"richness":0,"reverb_time":0,"room_size":0,"reverb_level":25}"#;
        for (doc, suffix) in [(stock, ".as"), (afx, ".afx"), (reverb, ".auraverb")] {
            let path = export(&dir, doc, "../setup").unwrap();
            assert_eq!(path.parent(), Some(dir.as_path()));
            assert!(path.to_string_lossy().ends_with(suffix));
            assert_eq!(std::fs::read_to_string(path).unwrap(), doc);
        }
        assert!(export(&dir, &stock.replace("discrete4", "zenstudio"), "bad").is_err());
        assert!(export(
            &dir,
            r#"{"VERSION":"1.1.0","effects":[],"path":"/tmp/overwrite"}"#,
            "bad"
        )
        .is_err());
        assert!(export(
            &dir,
            &reverb.replace("\"reverb_level\":25", "\"reverb_level\":0"),
            "bad"
        )
        .is_err());
        assert!(export(
            &dir,
            &reverb.replace(
                "\"TYPE\":\"AURAVERB\"",
                "\"density\":100,\"TYPE\":\"AURAVERB\""
            ),
            "bad"
        )
        .is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
