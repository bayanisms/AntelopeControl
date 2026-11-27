//! Resolve user-owned cabinet response data. Never execute or redistribute it.
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
const MAX_EXPANDED: u64 = 1024 * 1024 * 1024;

#[derive(Clone, serde::Serialize)]
pub struct Progress {
    pub phase: &'static str,
    pub downloaded: u64,
    pub total: Option<u64>,
}

#[derive(serde::Deserialize)]
struct Download {
    url: String,
    archive_sha512: String,
}

/// Explicit opt-in only: fixed public HTTPS package, no account/device data.
pub fn download(mut progress: impl FnMut(Progress)) -> Result<(), String> {
    let manifest: Download = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/cabinet_download.json"
    ))
    .map_err(|e| e.to_string())?;
    let client = reqwest::blocking::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        // Blocking reqwest applies this limit separately to each body read.
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("AntelopeControl/0.1 cabinet-data-installer")
        .build()
        .map_err(|e| e.to_string())?;
    progress(Progress {
        phase: "connecting",
        downloaded: 0,
        total: None,
    });
    // Allow slower links to fetch the 327 MiB package, but also impose a total
    // budget: a peer sending occasional bytes must not run indefinitely.
    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    let mut response = client.get(&manifest.url).send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|e| format!("Antelope download unavailable: {e}. You can skip this step and import model data later."))?;
    if !response.status().is_success() {
        return Err("Antelope changed the download location. No data installed; import a local copy or update AntelopeControl.".into());
    }
    let total = response.content_length();
    if total.is_some_and(|n| n > MAX_ARCHIVE) {
        return Err("Cabinet download exceeds its size limit".into());
    }
    let mut archive = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let mut digest = sha2::Sha512::new();
    let mut downloaded = 0;
    let mut buffer = [0u8; 64 * 1024];
    let mut reported = Instant::now();
    loop {
        if Instant::now() >= deadline {
            return Err("Cabinet download timed out. Nothing was installed; try again later or import a local copy.".into());
        }
        let count = response
            .read(&mut buffer)
            .map_err(|e| format!("Cabinet download interrupted: {e}"))?;
        if count == 0 {
            break;
        }
        downloaded += count as u64;
        if downloaded > MAX_ARCHIVE {
            return Err("Cabinet download exceeds its size limit".into());
        }
        archive
            .write_all(&buffer[..count])
            .map_err(|e| e.to_string())?;
        digest.update(&buffer[..count]);
        if reported.elapsed() >= Duration::from_millis(200) {
            progress(Progress {
                phase: "downloading",
                downloaded,
                total,
            });
            reported = Instant::now();
        }
    }
    if hex::encode(digest.finalize()) != manifest.archive_sha512 {
        return Err(
            "Antelope package verification failed. Nothing was installed; try again later.".into(),
        );
    }
    progress(Progress {
        phase: "extracting",
        downloaded,
        total,
    });
    archive.as_file_mut().rewind().map_err(|e| e.to_string())?;
    install_archive(archive.as_file_mut(), &installed_path()?)?;
    progress(Progress {
        phase: "ready",
        downloaded,
        total,
    });
    Ok(())
}

/// Read one regular data member into memory; never unpack or execute the panel.
fn install_archive(file: impl Read, target: &Path) -> Result<(), String> {
    let decoder = bzip2::read::BzDecoder::new(file).take(MAX_EXPANDED);
    let mut archive = tar::Archive::new(decoder);
    let deadline = Instant::now() + Duration::from_secs(120);
    for entry in archive.entries().map_err(|e| e.to_string())? {
        if Instant::now() >= deadline {
            return Err("Cabinet extraction timed out".into());
        }
        let mut entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?;
        if path.ends_with("discrete4.app/Contents/Resources/resources/stock/lib/CabLibMac.dylib") {
            if !entry.header().entry_type().is_file() || entry.size() > MAX_BYTES {
                return Err("Invalid cabinet data member".into());
            }
            let mut bytes = Vec::new();
            entry
                .by_ref()
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 > MAX_BYTES
                || hex::encode(Sha256::digest(&bytes)) != super::cabinet::LIBRARY_SHA256
            {
                return Err("Cabinet model data verification failed; nothing installed".into());
            }
            return install(target, &bytes);
        }
    }
    Err("The supported cabinet data was not found in the Antelope package".into())
}

pub fn installed_path() -> Result<PathBuf, String> {
    dirs::data_local_dir()
        .map(|root| root.join("antelopecontrol/cabinet/CabLibMac.dylib"))
        .ok_or_else(|| "The local application data folder is unavailable".into())
}

pub fn read_verified(path: &Path) -> Result<Vec<u8>, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err("Choose the original CabLibMac.dylib file (at most 16 MiB)".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES
        || hex::encode(Sha256::digest(&bytes)) != super::cabinet::LIBRARY_SHA256
    {
        return Err("This cabinet data version is unsupported. Choose CabLibMac.dylib from the Discrete 4 panel version 1.9.22.".into());
    }
    Ok(bytes)
}

fn candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = std::env::var_os("AC_CABINET_DATA") {
        paths.push(PathBuf::from(path));
    }
    if let Ok(path) = installed_path() {
        paths.push(path);
    }
    #[cfg(target_os = "macos")]
    {
        let root = Path::new("/Users/Shared/.AntelopeAudio/discrete4/panels");
        if let Ok(entries) = fs::read_dir(root) {
            let mut versions: Vec<_> = entries.flatten().map(|e| e.path()).collect();
            versions.sort();
            for version in versions.into_iter().rev() {
                paths.push(
                    version.join(
                        "discrete4.app/Contents/Resources/resources/stock/lib/CabLibMac.dylib",
                    ),
                );
            }
        }
    }
    paths
}

pub fn resolve() -> Result<PathBuf, String> {
    for path in candidates() {
        if path.is_absolute() && read_verified(&path).is_ok() {
            return Ok(path);
        }
    }
    Err("Cabinet model data is not installed. Open Settings > Cabinet models to import your CabLibMac.dylib from the Discrete 4 panel 1.9.22. Preamps, routing and mixers work without it. Sample-rate changes with loaded cabinets also require this data.".into())
}

pub fn import(source: &Path) -> Result<(), String> {
    if !source.is_absolute() {
        return Err("Choose an absolute cabinet data file path".into());
    }
    if source.extension().is_some_and(|ext| ext == "bz2") {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let mut file = options.open(source).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() > MAX_ARCHIVE {
            return Err("Choose a supported panel archive smaller than 512 MiB".into());
        }
        let manifest: Download = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/cabinet_download.json"
        ))
        .map_err(|e| e.to_string())?;
        let mut hash = sha2::Sha512::new();
        let mut bytes = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let count = file.read(&mut bytes).map_err(|e| e.to_string())?;
            if count == 0 {
                break;
            }
            total += count as u64;
            if total > MAX_ARCHIVE {
                return Err("Cabinet archive exceeds its size limit".into());
            }
            hash.update(&bytes[..count]);
        }
        if hex::encode(hash.finalize()) != manifest.archive_sha512 {
            return Err("Unsupported or corrupted Antelope archive; nothing was installed".into());
        }
        file.rewind().map_err(|e| e.to_string())?;
        return install_archive(file, &installed_path()?);
    }
    let bytes = read_verified(source)?;
    install(&installed_path()?, &bytes)
}

fn install(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target.parent().ok_or("Missing cabinet data directory")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    let staged = parent.join(format!(".cabinet-{}.tmp", hex::encode(nonce)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&staged).map_err(|e| e.to_string())?;
    let result = (|| {
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&staged, target).map_err(|e| e.to_string())?;
        File::open(parent)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn downloaded_archive_extracts_only_verified_data() {
        let Some(path) = std::env::var_os("AC_TEST_CABINET_ARCHIVE") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("models/CabLibMac.dylib");
        install_archive(File::open(path).unwrap(), &target).unwrap();
        assert_eq!(read_verified(&target).unwrap().len(), 4_111_232);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn malformed_archive_does_not_replace_installed_data() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("models.dylib");
        fs::write(&target, b"original").unwrap();
        assert!(install_archive(&b"invalid archive"[..], &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
    }

    #[test]
    fn atomic_install_replaces_links_without_modifying_their_target() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("original");
            let target = dir.path().join("models.dylib");
            fs::write(&original, b"original").unwrap();
            std::os::unix::fs::symlink(&original, &target).unwrap();
            install(&target, b"replacement").unwrap();
            assert_eq!(fs::read(original).unwrap(), b"original");
            assert_eq!(fs::read(target).unwrap(), b"replacement");
        }
    }

    #[test]
    fn invalid_data_and_special_files_are_refused() {
        let root = std::env::temp_dir().join(format!("ac-cabinet-import-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("invalid.dylib");
        fs::write(&file, b"not cabinet data").unwrap();
        assert!(read_verified(&file).unwrap_err().contains("unsupported"));
        assert!(read_verified(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
