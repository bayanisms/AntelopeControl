//! Durable local scenes. This module has no device or transport access.
//!
//! Every edit locks the per-device file, reads the latest document, compares only
//! the fields being edited, and atomically replaces the file after syncing it.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_BYTES: u64 = 2_200_000;
static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Scenes {
    pub version: u8,
    pub device_serial: String,
    pub revision: String,
    pub slots: Vec<Option<Value>>,
    pub undo: Option<Value>,
    #[serde(rename = "afxUndo")]
    pub afx_undo: Option<Value>,
    #[serde(rename = "afxLinkUndo")]
    pub afx_link_undo: Option<Value>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub field: String,
    pub expected: Value,
    pub value: Value,
}

impl Scenes {
    fn empty(serial: &str) -> Self {
        Self {
            version: 1,
            device_serial: serial.into(),
            revision: "0".into(),
            slots: vec![None; 8],
            undo: None,
            afx_undo: None,
            afx_link_undo: None,
        }
    }

    fn field(&mut self, name: &str) -> Result<&mut Option<Value>, String> {
        match name {
            "undo" => Ok(&mut self.undo),
            "afxUndo" => Ok(&mut self.afx_undo),
            "afxLinkUndo" => Ok(&mut self.afx_link_undo),
            _ => match name
                .strip_prefix("slot:")
                .and_then(|s| s.parse::<usize>().ok())
            {
                Some(i) if i < 8 && name == format!("slot:{i}") => Ok(&mut self.slots[i]),
                _ => Err("Unknown local scene field".into()),
            },
        }
    }

    fn validate(&self, serial: &str) -> Result<(), String> {
        if self.version != 1
            || self.device_serial != serial
            || self.slots.len() != 8
            || self.revision.parse::<u64>().ok().map(|n| n.to_string())
                != Some(self.revision.clone())
        {
            return Err("Invalid local scene file; export or repair it before saving".into());
        }
        for value in self
            .slots
            .iter()
            .chain([&self.undo, &self.afx_undo, &self.afx_link_undo])
        {
            if value.as_ref().is_some_and(|v| !v.is_object()) {
                return Err("Local scene entries must be documents".into());
            }
            if let Some(value) = value {
                bounded(value, 0, &mut 0)?;
            }
        }
        if serde_json::to_vec(self).map_err(|e| e.to_string())?.len() as u64 > MAX_BYTES {
            return Err("Local scene storage is full; export a session file".into());
        }
        Ok(())
    }
}

// Each scene has the same structural budget as an exported observation, plus
// its small slot/recovery envelope. Eight valid scenes have separate budgets.
pub(crate) fn bounded(value: &Value, depth: usize, nodes: &mut usize) -> Result<(), String> {
    *nodes += 1;
    if depth > 20 || *nodes > 33_000 {
        return Err("Local scene structure exceeds its budget".into());
    }
    match value {
        Value::String(s) if s.chars().count() > 4096 => {
            return Err("Local scene text exceeds its budget".into())
        }
        Value::Array(a) => {
            if a.len() > 4096 {
                return Err("Too many local scene records".into());
            }
            for v in a {
                bounded(v, depth + 1, nodes)?;
            }
        }
        Value::Object(o) => {
            if o.len() > 4096 {
                return Err("Too many local scene records".into());
            }
            for (k, v) in o {
                if k.chars().count() > 128
                    || ["__proto__", "constructor", "prototype"].contains(&k.as_str())
                {
                    return Err("Invalid local scene key".into());
                }
                bounded(v, depth + 1, nodes)?;
            }
        }
        _ => (),
    }
    Ok(())
}

pub(crate) fn directory(root: &Path, serial: &str) -> Result<PathBuf, String> {
    if serial.is_empty()
        || serial.len() > 80
        || serial == "unknown"
        || !serial
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("A known device serial is required for local scenes".into());
    }
    let mut missing = Vec::new();
    let mut ancestor = root;
    while !ancestor.try_exists().map_err(|e| e.to_string())? {
        missing.push(ancestor);
        ancestor = ancestor.parent().ok_or("Invalid local scene directory")?;
    }
    std::fs::create_dir_all(root).map_err(|e| format!("Local scene directory: {e}"))?;
    if !std::fs::symlink_metadata(root)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_dir()
    {
        return Err("Local scene directory must not be a link".into());
    }
    // A first-run backup must also persist the newly created directory names.
    for path in missing.into_iter().rev() {
        File::open(path.parent().ok_or("Missing scene directory parent")?)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("Local scene directory could not be saved: {e}"))?;
    }
    Ok(root.join(serial))
}

pub(crate) fn open_options() -> OpenOptions {
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK prevents a foreign FIFO from stalling before fstat.
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    o
}

pub(crate) struct Lock(File);
impl Lock {
    pub(crate) fn acquire(base: &Path) -> Result<Self, String> {
        let f = open_options()
            .read(true)
            .write(true)
            .create(true)
            .open(base.with_extension("lock"))
            .map_err(|e| format!("Local scene lock: {e}"))?;
        if !f.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("Local scene lock must be a regular file".into());
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err("Local scene storage is busy in another window; try again".into());
            }
        }
        #[cfg(not(unix))]
        return Err("Local scene locking is unavailable on this platform".into());
        Ok(Self(f))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            unsafe {
                libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

fn read(base: &Path, serial: &str) -> Result<Scenes, String> {
    let path = base.with_extension("json");
    let file = match open_options().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Scenes::empty(serial)),
        Err(e) => return Err(format!("Local scenes could not be read: {e}")),
    };
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Local scenes must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("Local scene file exceeds its size limit".into());
    }
    let scenes: Scenes = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Local scene file is damaged; it was preserved: {e}"))?;
    scenes.validate(serial)?;
    Ok(scenes)
}

pub(crate) fn commit(base: &Path, scenes: &impl Serialize) -> Result<(), String> {
    let temp = base.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    commit_to(base, scenes, &temp)
}

fn commit_to(base: &Path, scenes: &impl Serialize, temp: &Path) -> Result<(), String> {
    let bytes = serde_json::to_vec(scenes).map_err(|e| e.to_string())?;
    // A failed create_new does not make an existing path ours to remove.
    let mut file = open_options()
        .write(true)
        .create_new(true)
        .open(temp)
        .map_err(|e| format!("Local scene backup could not be saved: {e}"))?;
    let result = (|| {
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        std::fs::rename(temp, base.with_extension("json")).map_err(|e| e.to_string())?;
        File::open(base.parent().ok_or("Missing local scene directory")?)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result.map_err(|e: String| format!("Local scene backup could not be saved: {e}"))
}

pub fn load(root: &Path, serial: &str) -> Result<Scenes, String> {
    let base = directory(root, serial)?;
    let _lock = Lock::acquire(&base)?;
    read(&base, serial)
}

pub fn edit(root: &Path, serial: &str, changes: &[Change]) -> Result<Scenes, String> {
    if changes.is_empty() || changes.len() > 11 {
        return Err("Expected 1–11 local scene edits".into());
    }
    let base = directory(root, serial)?;
    let _lock = Lock::acquire(&base)?;
    let mut scenes = read(&base, serial)?;
    let mut fields = std::collections::BTreeSet::new();
    for change in changes {
        if !fields.insert(&change.field) {
            return Err("Duplicate local scene field".into());
        }
        bounded(&change.expected, 0, &mut 0)?;
        bounded(&change.value, 0, &mut 0)?;
        let field = scenes.field(&change.field)?;
        if field.as_ref().unwrap_or(&Value::Null) != &change.expected {
            return Err("This saved scene or recovery was changed in another window. Review it before saving again".into());
        }
        *field = if change.value.is_null() {
            None
        } else {
            Some(change.value.clone())
        };
    }
    scenes.revision = scenes
        .revision
        .parse::<u64>()
        .map_err(|e| e.to_string())?
        .checked_add(1)
        .ok_or("Local scene revision exhausted")?
        .to_string();
    scenes.validate(serial)?;
    commit(&base, &scenes)?;
    Ok(scenes)
}

/// Migrate the previous webview store once. Never overwrite a native edit.
pub fn migrate(root: &Path, serial: &str, legacy: Value) -> Result<Scenes, String> {
    let base = directory(root, serial)?;
    let _lock = Lock::acquire(&base)?;
    let existing = read(&base, serial)?;
    if existing.revision != "0" {
        return Ok(existing);
    }
    let mut object = legacy.as_object().cloned().ok_or("Invalid legacy scenes")?;
    if object
        .keys()
        .any(|k| !["version", "slots", "undo", "afxUndo", "afxLinkUndo"].contains(&k.as_str()))
    {
        return Err("Unknown legacy scene field".into());
    }
    object.insert("device_serial".into(), Value::from(serial));
    object.insert("revision".into(), Value::from("1"));
    let scenes: Scenes =
        serde_json::from_value(Value::Object(object)).map_err(|e| e.to_string())?;
    scenes.validate(serial)?;
    commit(&base, &scenes)?;
    Ok(scenes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn root() -> PathBuf {
        std::env::temp_dir().join(format!(
            "ac-local-scenes-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }
    fn change(field: &str, expected: Value, value: Value) -> Change {
        Change {
            field: field.into(),
            expected,
            value,
        }
    }
    #[test]
    fn independent_windows_merge_fields_and_conflicting_edits_preserve_the_winner() {
        let r = root();
        let a = load(&r, "1234").unwrap();
        let b = load(&r, "1234").unwrap();
        assert_eq!(a, b);
        edit(
            &r,
            "1234",
            &[change("slot:0", Value::Null, json!({"name":"a"}))],
        )
        .unwrap();
        edit(
            &r,
            "1234",
            &[change("slot:1", Value::Null, json!({"name":"b"}))],
        )
        .unwrap();
        assert!(edit(
            &r,
            "1234",
            &[change("slot:0", Value::Null, json!({"name":"lost"}))]
        )
        .is_err());
        let saved = load(&r, "1234").unwrap();
        assert_eq!(saved.slots[0], Some(json!({"name":"a"})));
        assert_eq!(saved.slots[1], Some(json!({"name":"b"})));
        assert_eq!(saved.revision, "2");
        assert_eq!(load(&r, "different").unwrap().revision, "0");
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn multi_field_edits_are_atomic_and_recovery_is_durable_after_reopening() {
        let r = root();
        let backup = json!({"document":{"before":42}});
        edit(&r, "1234", &[change("undo", Value::Null, backup.clone())]).unwrap();
        let before = std::fs::read(r.join("1234.json")).unwrap();
        assert!(edit(
            &r,
            "1234",
            &[
                change("slot:0", Value::Null, json!({"new":1})),
                change("undo", Value::Null, json!({"bad":2}))
            ]
        )
        .is_err());
        assert_eq!(std::fs::read(r.join("1234.json")).unwrap(), before);
        assert_eq!(load(&r, "1234").unwrap().undo, Some(backup));
        assert!(std::fs::read_dir(&r).unwrap().all(|e| !e
            .unwrap()
            .path()
            .to_string_lossy()
            .ends_with(".tmp")));
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn legacy_migration_never_clobbers_native_scenes_or_recovery() {
        let r = root();
        let mut v = serde_json::to_value(Scenes::empty("1234")).unwrap();
        v.as_object_mut().unwrap().remove("device_serial");
        v.as_object_mut().unwrap().remove("revision");
        v["slots"][2] = json!({"legacy":true});
        let initial = migrate(&r, "1234", v.clone()).unwrap();
        assert_eq!(initial.revision, "1");
        edit(
            &r,
            "1234",
            &[change("undo", Value::Null, json!({"new":true}))],
        )
        .unwrap();
        assert_eq!(
            migrate(&r, "1234", v).unwrap().undo,
            Some(json!({"new":true}))
        );
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn damaged_oversized_invalid_and_locked_files_fail_without_clobbering() {
        let r = root();
        let base = directory(&r, "1234").unwrap();
        let lock = Lock::acquire(&base).unwrap();
        assert!(load(&r, "1234").is_err());
        drop(lock);
        for contents in [b"broken".to_vec(), vec![b' '; MAX_BYTES as usize + 1]] {
            std::fs::write(base.with_extension("json"), &contents).unwrap();
            assert!(edit(&r, "1234", &[change("undo", Value::Null, json!({}))]).is_err());
            assert_eq!(
                std::fs::read(base.with_extension("json")).unwrap(),
                contents
            );
        }
        std::fs::remove_file(base.with_extension("json")).unwrap();
        for field in ["slot:8", "slot:00", "../escape", "revision"] {
            assert!(edit(&r, "1234", &[change(field, Value::Null, json!({}))]).is_err());
        }
        assert!(edit(&r, "1234", &[change("undo", Value::Null, json!(4))]).is_err());
        assert!(load(&r, "../escape").is_err());
        assert!(load(&r, "unknown").is_err());
        std::fs::remove_dir_all(r).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn symlinks_are_refused_and_new_scene_files_are_private() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let r = root();
        std::fs::create_dir_all(&r).unwrap();
        let external = r.join("external");
        std::fs::write(&external, b"untouched").unwrap();
        symlink(&external, r.join("1234.json")).unwrap();
        assert!(load(&r, "1234").is_err());
        assert_eq!(std::fs::read(&external).unwrap(), b"untouched");
        std::fs::remove_file(r.join("1234.json")).unwrap();
        edit(&r, "1234", &[change("undo", Value::Null, json!({}))]).unwrap();
        assert_eq!(
            std::fs::metadata(r.join("1234.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        symlink(&external, r.join("5678.lock")).unwrap();
        assert!(load(&r, "5678").is_err());
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn failed_staging_and_rename_preserve_foreign_paths_and_remove_only_owned_staging() {
        let r = root();
        let base = directory(&r, "1234").unwrap();
        edit(
            &r,
            "1234",
            &[change("undo", Value::Null, json!({"before":1}))],
        )
        .unwrap();
        let original = std::fs::read(base.with_extension("json")).unwrap();
        let foreign = r.join("preexisting.tmp");
        std::fs::write(&foreign, b"foreign contents").unwrap();
        assert!(commit_to(&base, &Scenes::empty("1234"), &foreign).is_err());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign contents");
        assert_eq!(
            std::fs::read(base.with_extension("json")).unwrap(),
            original
        );
        std::fs::remove_file(base.with_extension("json")).unwrap();
        std::fs::create_dir(base.with_extension("json")).unwrap();
        let owned = r.join("owned.tmp");
        assert!(commit_to(&base, &Scenes::empty("1234"), &owned).is_err());
        assert!(!owned.exists());
        assert!(base.with_extension("json").is_dir());
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn structural_limits_and_revision_overflow_preserve_the_original_file() {
        let r = root();
        let base = directory(&r, "1234").unwrap();
        let mut current = Scenes::empty("1234");
        current.revision = u64::MAX.to_string();
        commit(&base, &current).unwrap();
        let original = std::fs::read(base.with_extension("json")).unwrap();
        assert!(edit(&r, "1234", &[change("undo", Value::Null, json!({}))]).is_err());
        assert_eq!(
            std::fs::read(base.with_extension("json")).unwrap(),
            original
        );
        std::fs::remove_file(base.with_extension("json")).unwrap();
        let mut deep = Value::Null;
        for _ in 0..22 {
            deep = json!({"nested":deep});
        }
        for invalid in [
            deep,
            json!({"text":"a".repeat(4097)}),
            json!({"__proto__":{}}),
            json!({"many":vec![Value::Null;4097]}),
        ] {
            assert!(edit(&r, "1234", &[change("undo", Value::Null, invalid)]).is_err());
            assert!(!base.with_extension("json").exists());
        }
        std::fs::remove_dir_all(r).unwrap();
    }
}
