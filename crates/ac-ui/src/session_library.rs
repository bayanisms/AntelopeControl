//! Device-scoped last-session recovery and original-order recent local files.
//! No device, transport, GUI or automatic restore is reachable from this module.
use crate::local_scenes::{bounded, commit, directory, open_options, Lock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Read;
use std::path::{Component, Path};

const MAX_DOCUMENT_BYTES: usize = 256 * 1024;
const MAX_LIBRARY_BYTES: usize = 700_000;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Recent {
    pub path: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub version: u8,
    pub device_serial: String,
    pub revision: String,
    pub last_session: Option<Value>,
    pub recent: Vec<Recent>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RecentDocument {
    pub path: String,
    pub name: String,
    pub document: Value,
}

fn require(value: bool, message: &str) -> Result<(), String> {
    if value {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn exact(value: &Value, names: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == names.len() && o.keys().all(|k| names.contains(&k.as_str())))
}

fn timestamp(value: &Value) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    let b = s.as_bytes();
    if !(b.len() == 24
        && [4, 7].iter().all(|&i| b[i] == b'-')
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
        && b[23] == b'Z'
        && b.iter()
            .enumerate()
            .all(|(i, v)| [4, 7, 10, 13, 16, 19, 23].contains(&i) || v.is_ascii_digit()))
    {
        return false;
    }
    let number = |start, length| {
        b[start..start + length]
            .iter()
            .fold(0u32, |n, v| n * 10 + u32::from(v - b'0'))
    };
    let year = number(0, 4);
    let month = number(5, 2);
    let day = number(8, 2);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    (1..=12).contains(&month)
        && day > 0
        && day <= days[month as usize - 1]
        && number(11, 2) < 24
        && number(14, 2) < 60
        && number(17, 2) < 60
}

fn revision(value: &str) -> Option<u64> {
    value.parse::<u64>().ok().filter(|n| n.to_string() == value)
}

fn validate_stock(document: &Value) -> Result<(), String> {
    require(
        exact(
            document,
            &[
                "session_version",
                "session_device_name",
                "session_device_slug",
                "session_components",
            ],
        ) && document["session_version"] == "0.0.0"
            && document["session_device_slug"] == "discrete4"
            && document["session_device_name"]
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 120),
        "Expected a stock Discrete4 .as session",
    )?;
    require(
        document["session_components"].as_object().is_some_and(|o| {
            o.len() <= 256
                && o.iter().all(|(id, c)| {
                    c.as_object().is_some_and(|v| {
                        v.get("cmp_id") == Some(&Value::String(id.clone()))
                            && v.contains_key("cmp_session_memento")
                    })
                })
        }),
        "Invalid stock session component identity",
    )
}

fn validate_observation(document: &Value, serial: &str) -> Result<(), String> {
    require(
        exact(
            document,
            &[
                "format",
                "version",
                "name",
                "saved_at",
                "safety",
                "source",
                "observed",
                "read_errors",
            ],
        ) && document["format"] == "antelopecontrol.observation"
            && document["version"] == 1
            && document["safety"] == "observation_only"
            && document["observed"].is_object()
            && document["read_errors"].is_object()
            && document["name"]
                .as_str()
                .is_some_and(|s| s.chars().count() <= 120)
            && timestamp(&document["saved_at"]),
        "Expected an app session observation",
    )?;
    require(
        exact(
            &document["source"],
            &["device", "device_epoch", "transport_mode", "fixture_origin"],
        ) && document["source"]["device"]["serial"].as_str() == Some(serial)
            && document["source"]["device_epoch"]
                .as_str()
                .and_then(revision)
                .is_some()
            && document["source"]["transport_mode"].is_string()
            && (document["source"]["fixture_origin"].is_null()
                || document["source"]["fixture_origin"].is_string()),
        "Session observation belongs to another device or has invalid provenance",
    )
}

fn validate_document(document: &Value, serial: &str) -> Result<(), String> {
    bounded(document, 0, &mut 0)?;
    require(
        serde_json::to_vec(document)
            .map_err(|e| e.to_string())?
            .len()
            <= MAX_DOCUMENT_BYTES,
        "Session exceeds 256 KiB",
    )?;
    if document.get("format").is_some() {
        validate_observation(document, serial)
    } else {
        validate_stock(document)
    }
}

fn validate_last(value: &Value, serial: &str) -> Result<(), String> {
    require(
        exact(
            value,
            &["observation", "stock_document", "name", "saved_at"],
        ) && value["name"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 120)
            && timestamp(&value["saved_at"]),
        "Invalid last-session checkpoint",
    )?;
    validate_document(&value["observation"], serial)?;
    validate_observation(&value["observation"], serial)?;
    require(
        value["name"] == value["observation"]["name"]
            && value["saved_at"] == value["observation"]["saved_at"],
        "Last-session checkpoint metadata differs from its observation",
    )?;
    if value["stock_document"].is_null() {
        return require(
            value["observation"]["read_errors"]["stock_export"]
                .as_str()
                .is_some_and(|reason| !reason.trim().is_empty()),
            "Unavailable stock export requires an explicit recovery reason",
        );
    }
    validate_document(&value["stock_document"], serial)?;
    validate_stock(&value["stock_document"])
}

fn path_string(path: &Path) -> Result<&str, String> {
    let text = path.to_str().ok_or("Session path must be valid UTF-8")?;
    require(
        path.is_absolute()
            && text.len() <= 4096
            && !text.contains('\0')
            && !path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir)),
        "A bounded absolute session file path is required",
    )?;
    Ok(text)
}

fn file_name(path: &Path) -> Result<String, String> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Session filename is unavailable")?;
    require(
        !name.is_empty() && name.len() <= 512,
        "Session filename exceeds its limit",
    )?;
    Ok(name.into())
}

fn excluded(root: &Path, path: &Path) -> bool {
    path == root.join("defaults.as") || path == root.join("last_session.as")
}

impl Library {
    fn empty(serial: &str) -> Self {
        Self {
            version: 1,
            device_serial: serial.into(),
            revision: "0".into(),
            last_session: None,
            recent: Vec::new(),
        }
    }

    fn validate(&self, serial: &str) -> Result<(), String> {
        require(
            self.version == 1
                && self.device_serial == serial
                && revision(&self.revision).is_some()
                && self.recent.len() <= 32,
            "Invalid session library identity, revision or history",
        )?;
        if let Some(last) = &self.last_session {
            validate_last(last, serial)?;
        }
        let mut paths = std::collections::BTreeSet::new();
        for row in &self.recent {
            let path = Path::new(&row.path);
            path_string(path)?;
            require(
                row.name == file_name(path)? && paths.insert(&row.path),
                "Invalid or duplicated recent session",
            )?;
        }
        require(
            self.revision != "0" || (self.last_session.is_none() && self.recent.is_empty()),
            "Invalid zero-revision session library",
        )?;
        require(
            serde_json::to_vec(self).map_err(|e| e.to_string())?.len() <= MAX_LIBRARY_BYTES,
            "Session library exceeds its size limit",
        )
    }

    fn advance(&mut self) -> Result<(), String> {
        self.revision = revision(&self.revision)
            .ok_or("Invalid session library revision")?
            .checked_add(1)
            .ok_or("Session library revision exhausted")?
            .to_string();
        Ok(())
    }
}

fn read_bytes(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    let file = open_options()
        .read(true)
        .open(path)
        .map_err(|e| format!("Session file could not be read: {e}"))?;
    require(
        file.metadata().map_err(|e| e.to_string())?.is_file(),
        "Session file must be a regular file",
    )?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    require(bytes.len() <= max, "Session file exceeds its size limit")?;
    Ok(bytes)
}

fn read(base: &Path, serial: &str) -> Result<Library, String> {
    let path = base.with_extension("json");
    let bytes = match read_bytes(&path, MAX_LIBRARY_BYTES) {
        Ok(bytes) => bytes,
        Err(_)
            if std::fs::symlink_metadata(&path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(Library::empty(serial))
        }
        Err(error) => return Err(error),
    };
    let raw: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Session library is damaged; it was preserved: {e}"))?;
    require(
        exact(
            &raw,
            &[
                "version",
                "device_serial",
                "revision",
                "last_session",
                "recent",
            ],
        ),
        "Session library fields are damaged; the file was preserved",
    )?;
    let value: Library = serde_json::from_value(raw).map_err(|e| e.to_string())?;
    value.validate(serial)?;
    require(
        value
            .recent
            .iter()
            .all(|r| !excluded(base.parent().unwrap_or(Path::new("")), Path::new(&r.path))),
        "Configured default/recovery file cannot be a recent session",
    )?;
    Ok(value)
}

pub fn load(root: &Path, serial: &str) -> Result<Library, String> {
    let base = directory(root, serial)?;
    let _lock = Lock::acquire(&base)?;
    read(&base, serial)
}

pub fn save_last(
    root: &Path,
    serial: &str,
    expected: Option<Value>,
    value: Value,
) -> Result<Library, String> {
    validate_last(&value, serial)?;
    if let Some(previous) = &expected {
        validate_last(previous, serial)?;
    }
    let base = directory(root, serial)?;
    let _lock = Lock::acquire(&base)?;
    let mut library = read(&base, serial)?;
    if library.last_session.as_ref() == Some(&value) {
        return Ok(library);
    }
    require(
        library.last_session == expected,
        "Last-session recovery was changed in another window; review it before saving again",
    )?;
    library.last_session = Some(value);
    library.advance()?;
    library.validate(serial)?;
    commit(&base, &library)?;
    Ok(library)
}

pub fn remember(root: &Path, serial: &str, path: &Path) -> Result<Library, String> {
    let text = path_string(path)?.to_owned();
    let name = file_name(path)?;
    let base = directory(root, serial)?;
    if excluded(root, path) {
        return load(root, serial);
    }
    let document: Value = serde_json::from_slice(&read_bytes(path, MAX_DOCUMENT_BYTES)?)
        .map_err(|e| format!("Invalid recent session JSON: {e}"))?;
    validate_document(&document, serial)?;
    let _lock = Lock::acquire(&base)?;
    let mut library = read(&base, serial)?;
    if library.recent.iter().any(|r| r.path == text) {
        return Ok(library);
    }
    library.recent.insert(0, Recent { path: text, name });
    library.recent.truncate(32);
    library.advance()?;
    library.validate(serial)?;
    commit(&base, &library)?;
    Ok(library)
}

pub fn read_recent(root: &Path, serial: &str, path: &Path) -> Result<RecentDocument, String> {
    let text = path_string(path)?;
    let base = directory(root, serial)?;
    let _lock = Lock::acquire(&base)?;
    let library = read(&base, serial)?;
    let row = library
        .recent
        .iter()
        .find(|r| r.path == text)
        .ok_or("This file is not in the recent-session library")?;
    let document: Value = serde_json::from_slice(&read_bytes(path, MAX_DOCUMENT_BYTES)?)
        .map_err(|e| format!("Recent session JSON is damaged; history was preserved: {e}"))?;
    validate_document(&document, serial)?;
    Ok(RecentDocument {
        path: row.path.clone(),
        name: row.name.clone(),
        document,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    fn temp() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ac-session-library-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }
    fn observation(serial: &str) -> Value {
        json!({"format":"antelopecontrol.observation","version":1,"name":"Current","saved_at":"2026-10-27T01:00:00.000Z","safety":"observation_only","source":{"device":{"serial":serial},"device_epoch":"9007199254740993","transport_mode":"read_only","fixture_origin":null},"observed":{},"read_errors":{}})
    }
    fn stock() -> Value {
        json!({"session_version":"0.0.0","session_device_name":"Discrete4","session_device_slug":"discrete4","session_components":{}})
    }
    fn last(name: &str) -> Value {
        let mut observation = observation("1234");
        observation["name"] = json!(name);
        json!({"observation":observation,"stock_document":stock(),"name":name,"saved_at":"2026-10-27T01:00:00.000Z"})
    }
    #[test]
    fn recovery_is_atomic_scoped_conflict_checked_and_idempotent() {
        let r = temp();
        let first = save_last(&r, "1234", None, last("one")).unwrap();
        assert_eq!(first.revision, "1");
        assert_eq!(save_last(&r, "1234", None, last("one")).unwrap(), first);
        assert!(save_last(&r, "1234", None, last("two")).is_err());
        assert_eq!(load(&r, "1234").unwrap(), first);
        assert!(save_last(&r, "other", None, last("one")).is_err());
        assert!(load(&r, "../bad").is_err());
        let next = save_last(&r, "1234", first.last_session, last("two")).unwrap();
        assert_eq!(next.revision, "2");
        assert_eq!(load(&r, "different").unwrap().revision, "0");
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn recent_order_limits_exclusions_and_recovery_merge_match_stock() {
        let r = temp();
        std::fs::create_dir_all(&r).unwrap();
        let old = save_last(&r.join("data"), "1234", None, last("before")).unwrap();
        for i in 0..35 {
            let p = r.join(format!("{i}.as"));
            std::fs::write(&p, serde_json::to_vec(&stock()).unwrap()).unwrap();
            remember(&r.join("data"), "1234", &p).unwrap();
        }
        let saved = load(&r.join("data"), "1234").unwrap();
        assert_eq!(saved.recent.len(), 32);
        assert_eq!(saved.recent[0].name, "34.as");
        assert_eq!(saved.recent[31].name, "3.as");
        let reused = remember(&r.join("data"), "1234", &r.join("10.as")).unwrap();
        assert_eq!(saved, reused);
        for name in ["defaults.as", "last_session.as"] {
            let p = r.join("data").join(name);
            std::fs::write(&p, serde_json::to_vec(&stock()).unwrap()).unwrap();
            assert_eq!(remember(&r.join("data"), "1234", &p).unwrap(), saved);
        }
        let changed = save_last(&r.join("data"), "1234", old.last_session, last("after")).unwrap();
        assert_eq!(changed.recent, saved.recent);
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn registered_recent_files_are_read_fresh_and_failures_preserve_history() {
        let r = temp();
        std::fs::create_dir_all(&r).unwrap();
        let p = r.join("session.as");
        std::fs::write(&p, serde_json::to_vec(&stock()).unwrap()).unwrap();
        let library = remember(&r.join("data"), "1234", &p).unwrap();
        let mut changed = stock();
        changed["session_device_name"] = json!("Changed file");
        std::fs::write(&p, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert_eq!(
            read_recent(&r.join("data"), "1234", &p).unwrap().document,
            changed
        );
        assert!(read_recent(&r.join("data"), "1234", &r.join("unregistered.as")).is_err());
        std::fs::write(&p, b"broken").unwrap();
        assert!(read_recent(&r.join("data"), "1234", &p).is_err());
        assert_eq!(load(&r.join("data"), "1234").unwrap(), library);
        std::fs::remove_file(&p).unwrap();
        assert!(read_recent(&r.join("data"), "1234", &p).is_err());
        std::fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn malformed_cross_device_and_unbounded_documents_do_not_create_recovery() {
        let r = temp();
        for value in [
            Value::Null,
            json!({}),
            {
                let mut l = last("x");
                l["observation"]["source"]["device"]["serial"] = json!("wrong");
                l
            },
            {
                let mut l = last("x");
                l["stock_document"]["session_device_slug"] = json!("wrong");
                l
            },
            {
                let mut l = last("x");
                l["unexpected"] = json!(true);
                l
            },
        ] {
            assert!(save_last(&r, "1234", None, value).is_err());
        }
        assert!(!r.exists());
        let mut oversized = last("x");
        oversized["observation"]["observed"] =
            json!({"many":(0..100).map(|_|"a".repeat(4096)).collect::<Vec<_>>()});
        assert!(save_last(&r, "1234", None, oversized).is_err());
    }

    #[test]
    fn unavailable_stock_projection_keeps_observation_with_an_explicit_reason() {
        let r = temp();
        let mut raw = last("Unknown metadata");
        raw["stock_document"] = Value::Null;
        assert!(save_last(&r, "1234", None, raw.clone()).is_err());
        raw["observation"]["read_errors"]["stock_export"] = json!("Unknown effect metadata");
        let saved = save_last(&r, "1234", None, raw.clone()).unwrap();
        assert_eq!(load(&r, "1234").unwrap().last_session, Some(raw.clone()));
        assert_eq!(
            saved.last_session.as_ref().unwrap()["stock_document"],
            Value::Null
        );
        let projected = last("Now exportable");
        assert_eq!(
            save_last(&r, "1234", Some(raw), projected.clone())
                .unwrap()
                .last_session,
            Some(projected)
        );
        std::fs::remove_dir_all(r).unwrap();
    }
}
