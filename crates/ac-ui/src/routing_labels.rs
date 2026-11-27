//! Local routing-name overrides. No device, transport or GUI access.
//!
//! Imported stock metadata may contain blank or long names. Interactive editor
//! limits belong to the UI; this store preserves bounded metadata exactly.
use crate::local_scenes::{commit, directory, open_options, Lock};
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

const MAX_BYTES: usize = 256 * 1024;
const MAX_TEXT_UNITS: usize = 4096;
const MAX_CHANGES: usize = 247;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub version: u8,
    pub device_serial: String,
    pub revision: String,
    #[serde(deserialize_with = "unique_labels")]
    pub channels: BTreeMap<String, String>,
    #[serde(deserialize_with = "unique_labels")]
    pub groups: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub field: String,
    pub expected: Value,
    pub value: Value,
}

fn unique_labels<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct Labels;
    impl<'de> Visitor<'de> for Labels {
        type Value = BTreeMap<String, String>;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a routing-label object without duplicate IDs")
        }
        fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
        where
            M: MapAccess<'de>,
        {
            let mut labels = BTreeMap::new();
            while let Some((id, value)) = map.next_entry::<String, String>()? {
                if labels.insert(id, value).is_some() {
                    return Err(M::Error::custom("Duplicate routing-label ID"));
                }
            }
            Ok(labels)
        }
    }
    deserializer.deserialize_map(Labels)
}

struct Catalog {
    channels: BTreeMap<String, String>,
    groups: BTreeMap<String, String>,
}

fn catalog() -> Result<&'static Catalog, String> {
    static CATALOG: OnceLock<Result<Catalog, String>> = OnceLock::new();
    CATALOG
        .get_or_init(|| {
            let raw: Value = serde_json::from_str(include_str!(
                "../../../devices/discrete4/routing_map_1.9.22.json"
            ))
            .map_err(|e| e.to_string())?;
            let mut result = Catalog {
                channels: BTreeMap::new(),
                groups: BTreeMap::new(),
            };
            for kind in ["source_groups", "destination_groups"] {
                for group in raw[kind].as_array().ok_or("Missing stock routing groups")? {
                    let id = group["group_id"]
                        .as_str()
                        .ok_or("Missing routing group ID")?;
                    let name = group["group_name"]
                        .as_str()
                        .ok_or("Missing routing group name")?;
                    if result.groups.insert(id.into(), name.into()).is_some() {
                        return Err("Duplicate stock routing group ID".into());
                    }
                    for channel in group["channels"]
                        .as_array()
                        .ok_or("Missing routing channels")?
                    {
                        let id = channel["uniqueid"]
                            .as_str()
                            .ok_or("Missing routing channel ID")?;
                        let name = channel["name"]
                            .as_str()
                            .ok_or("Missing routing channel name")?;
                        if result.channels.insert(id.into(), name.into()).is_some() {
                            return Err("Duplicate stock routing channel ID".into());
                        }
                    }
                }
            }
            if result.channels.len() != 221 || result.groups.len() != 26 {
                return Err("Unexpected Discrete4 routing-label catalog".into());
            }
            Ok(result)
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn text(value: &str) -> Result<(), String> {
    if value.len() > MAX_TEXT_UNITS * 4
        || value.contains('\0')
        || value.encode_utf16().count() > MAX_TEXT_UNITS
    {
        return Err("Routing label must contain at most 4096 UTF-16 units and no NUL".into());
    }
    Ok(())
}

fn exact_revision(value: &str) -> Option<u64> {
    value.parse::<u64>().ok().filter(|n| n.to_string() == value)
}

fn local_error(value: String) -> String {
    value
        .replace("Local scene", "Routing label")
        .replace("local scene", "routing label")
}

fn base(root: &Path, serial: &str) -> Result<PathBuf, String> {
    if !root.is_absolute()
        || root
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("An absolute routing-label directory is required".into());
    }
    directory(root, serial).map_err(local_error)
}

impl Library {
    fn empty(serial: &str) -> Self {
        Self {
            version: 1,
            device_serial: serial.into(),
            revision: "0".into(),
            channels: BTreeMap::new(),
            groups: BTreeMap::new(),
        }
    }

    fn validate(&self, serial: &str) -> Result<(), String> {
        if self.version != 1
            || self.device_serial != serial
            || exact_revision(&self.revision).is_none()
            || (self.revision == "0" && (!self.channels.is_empty() || !self.groups.is_empty()))
        {
            return Err("Invalid routing-label file; it was preserved".into());
        }
        let known = catalog()?;
        for (labels, defaults) in [
            (&self.channels, &known.channels),
            (&self.groups, &known.groups),
        ] {
            if labels.len() > defaults.len() {
                return Err("Too many routing labels".into());
            }
            for (id, value) in labels {
                let canonical = defaults.get(id).ok_or("Unknown routing-label ID")?;
                text(value)?;
                if value == canonical {
                    return Err("Canonical routing names must not be stored as overrides".into());
                }
            }
        }
        if serde_json::to_vec(self).map_err(|e| e.to_string())?.len() > MAX_BYTES {
            return Err("Routing-label file exceeds 256 KiB".into());
        }
        Ok(())
    }
}

fn read(base: &Path, serial: &str) -> Result<Library, String> {
    let file = match open_options().read(true).open(base.with_extension("json")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Library::empty(serial))
        }
        Err(error) => return Err(format!("Routing labels could not be read: {error}")),
    };
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Routing labels must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err("Routing-label file exceeds 256 KiB; it was preserved".into());
    }
    let labels: Library = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Routing-label file is damaged; it was preserved: {e}"))?;
    labels.validate(serial)?;
    Ok(labels)
}

pub fn load(root: &Path, serial: &str) -> Result<Library, String> {
    let base = base(root, serial)?;
    let _lock = Lock::acquire(&base).map_err(local_error)?;
    read(&base, serial)
}

struct Edit<'a> {
    group: bool,
    id: &'a str,
    expected: Option<String>,
    value: Option<String>,
}

fn edits(changes: &[Change]) -> Result<Vec<Edit<'_>>, String> {
    if changes.len() > MAX_CHANGES {
        return Err("Expected at most 247 routing-label edits".into());
    }
    let known = catalog()?;
    let mut seen = BTreeSet::new();
    changes
        .iter()
        .map(|change| {
            if !seen.insert(&change.field) {
                return Err("Duplicate routing-label field".into());
            }
            let (kind, id) = change
                .field
                .split_once(':')
                .ok_or("Invalid routing-label field")?;
            let (group, defaults) = match kind {
                "channel" => (false, &known.channels),
                "group" => (true, &known.groups),
                _ => return Err("Unknown routing-label field".into()),
            };
            let canonical = defaults.get(id).ok_or("Unknown routing-label ID")?;
            let normalize = |value: &Value| -> Result<Option<String>, String> {
                if value.is_null() {
                    return Ok(None);
                }
                let value = value
                    .as_str()
                    .ok_or("Routing labels must be strings or null")?;
                text(value)?;
                Ok((value != canonical).then(|| value.into()))
            };
            Ok(Edit {
                group,
                id,
                expected: normalize(&change.expected)?,
                value: normalize(&change.value)?,
            })
        })
        .collect()
}

pub fn edit(root: &Path, serial: &str, changes: &[Change]) -> Result<Library, String> {
    let edits = edits(changes)?;
    let base = base(root, serial)?;
    let _lock = Lock::acquire(&base).map_err(local_error)?;
    let mut labels = read(&base, serial)?;
    let before = labels.clone();
    for change in edits {
        let fields = if change.group {
            &mut labels.groups
        } else {
            &mut labels.channels
        };
        if fields.get(change.id) != change.expected.as_ref() {
            return Err(
                "This routing label changed in another window. Review it before saving again"
                    .into(),
            );
        }
        match change.value {
            Some(value) => {
                fields.insert(change.id.into(), value);
            }
            None => {
                fields.remove(change.id);
            }
        }
    }
    if labels == before {
        return Ok(labels);
    }
    labels.revision = exact_revision(&labels.revision)
        .ok_or("Invalid routing-label revision")?
        .checked_add(1)
        .ok_or("Routing-label revision exhausted")?
        .to_string();
    labels.validate(serial)?;
    commit(&base, &labels).map_err(local_error)?;
    Ok(labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    fn root() -> PathBuf {
        std::env::temp_dir().join(format!(
            "ac-routing-labels-{}-{}",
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
    fn field_conflicts_are_atomic_while_other_windows_merge_distinct_labels() {
        let root = root();
        assert_eq!(load(&root, "device").unwrap().revision, "0");
        edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH1", Value::Null, json!("Vocal"))],
        )
        .unwrap();
        edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH2", Value::Null, json!("Guitar"))],
        )
        .unwrap();
        let before = std::fs::read(root.join("device.json")).unwrap();
        assert!(edit(
            &root,
            "device",
            &[
                change("group:PREAMP0", Value::Null, json!("Inputs")),
                change("channel:PREAMP0CH1", Value::Null, json!("Lost")),
            ]
        )
        .is_err());
        assert_eq!(std::fs::read(root.join("device.json")).unwrap(), before);
        let saved = load(&root, "device").unwrap();
        assert_eq!(saved.channels.len(), 2);
        assert!(saved.groups.is_empty());
        assert_eq!(saved.revision, "2");
        assert!(load(&root, "other").unwrap().channels.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn complete_catalog_defaults_and_imported_blank_unicode_metadata_round_trip() {
        let root = root();
        let known = catalog().unwrap();
        assert_eq!((known.channels.len(), known.groups.len()), (221, 26));
        let long = "\u{1f3b8}".repeat(2048);
        let first = edit(
            &root,
            "device",
            &[
                change("channel:PREAMP0CH1", Value::Null, json!("")),
                change("channel:LINE_OUT0CH1", Value::Null, json!(&long)),
                change("group:PREAMP0", Value::Null, json!("  ")),
            ],
        )
        .unwrap();
        assert_eq!(load(&root, "device").unwrap(), first);
        assert_eq!(first.channels["PREAMP0CH1"], "");
        assert_eq!(first.channels["LINE_OUT0CH1"].encode_utf16().count(), 4096);
        let no_op = edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH1", json!(""), json!(""))],
        )
        .unwrap();
        assert_eq!(no_op, first);
        let reset = edit(
            &root,
            "device",
            &[
                change("channel:PREAMP0CH1", json!(""), json!("1")),
                change("channel:LINE_OUT0CH1", json!(&long), Value::Null),
                change("group:PREAMP0", json!("  "), json!("PREAMP")),
            ],
        )
        .unwrap();
        assert!(reset.channels.is_empty() && reset.groups.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn invalid_ids_duplicates_text_and_whole_document_budget_preserve_saved_data() {
        let root = root();
        edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH1", Value::Null, json!("First"))],
        )
        .unwrap();
        let original = std::fs::read(root.join("device.json")).unwrap();
        for invalid in [
            vec![change("channel:PREAMP0CH0", Value::Null, json!("No"))],
            vec![change("channels:PREAMP0CH1", Value::Null, json!("No"))],
            vec![
                change("channel:PREAMP0CH2", Value::Null, json!("No")),
                change("channel:PREAMP0CH2", Value::Null, json!("Other")),
            ],
            vec![change("channel:PREAMP0CH2", Value::Null, json!("\0"))],
            vec![change(
                "channel:PREAMP0CH2",
                Value::Null,
                json!("\u{1f3b8}".repeat(2049)),
            )],
            vec![change("channel:PREAMP0CH2", Value::Null, json!(7))],
        ] {
            assert!(edit(&root, "device", &invalid).is_err());
        }
        let oversized: Vec<_> = catalog()
            .unwrap()
            .channels
            .keys()
            .filter(|id| id.as_str() != "PREAMP0CH1")
            .map(|id| {
                change(
                    &format!("channel:{id}"),
                    Value::Null,
                    json!("x".repeat(4096)),
                )
            })
            .collect();
        assert!(edit(&root, "device", &oversized)
            .unwrap_err()
            .contains("256 KiB"));
        assert_eq!(std::fs::read(root.join("device.json")).unwrap(), original);
        assert!(load(Path::new("relative"), "device").is_err());
        assert!(load(&root, "../escape").is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn damaged_duplicate_or_noncanonical_records_and_revision_exhaustion_are_preserved() {
        let root = root();
        let base = base(&root, "device").unwrap();
        let mut exhausted = Library::empty("device");
        exhausted.revision = u64::MAX.to_string();
        commit(&base, &exhausted).unwrap();
        let original = std::fs::read(base.with_extension("json")).unwrap();
        assert!(edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH1", Value::Null, json!("No"))]
        )
        .is_err());
        assert_eq!(
            std::fs::read(base.with_extension("json")).unwrap(),
            original
        );
        for contents in [
            b"broken".to_vec(), vec![b' '; MAX_BYTES + 1],
            br#"{"version":1,"device_serial":"device","revision":"1","channels":{"PREAMP0CH1":"A","PREAMP0CH1":"B"},"groups":{}}"#.to_vec(),
            br#"{"version":1,"device_serial":"device","revision":"01","channels":{},"groups":{}}"#.to_vec(),
            br#"{"version":1,"device_serial":"other","revision":"1","channels":{},"groups":{}}"#.to_vec(),
            br#"{"version":1,"device_serial":"device","revision":"1","channels":{"PREAMP0CH1":"1"},"groups":{}}"#.to_vec(),
        ] {
            std::fs::write(base.with_extension("json"), &contents).unwrap();
            assert!(edit(&root, "device", &[change("channel:PREAMP0CH1", Value::Null, json!("No"))]).is_err());
            assert_eq!(std::fs::read(base.with_extension("json")).unwrap(), contents);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn a_held_lock_rejects_edits_without_altering_the_current_file() {
        let root = root();
        let base = base(&root, "device").unwrap();
        let lock = Lock::acquire(&base).unwrap();
        assert!(load(&root, "device").unwrap_err().contains("busy"));
        assert!(edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH1", Value::Null, json!("No"))]
        )
        .is_err());
        assert!(!base.with_extension("json").exists());
        drop(lock);
        edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH1", Value::Null, json!("Saved"))],
        )
        .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn symlinks_and_fifos_are_refused_promptly_and_new_files_are_private() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = root();
        let base = base(&root, "device").unwrap();
        let outside = root.join("outside");
        std::fs::write(&outside, "untouched").unwrap();
        for suffix in ["json", "lock"] {
            let path = base.with_extension(suffix);
            if path.exists() {
                std::fs::remove_file(&path).unwrap();
            }
            symlink(&outside, &path).unwrap();
            assert!(load(&root, "device").is_err());
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
            std::fs::remove_file(&path).unwrap();
            let path_c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(path_c.as_ptr(), 0o600) }, 0);
            assert!(load(&root, "device").is_err());
            std::fs::remove_file(path).unwrap();
        }
        edit(
            &root,
            "device",
            &[change("channel:PREAMP0CH1", Value::Null, json!("Saved"))],
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(base.with_extension("json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
