//! First-launch setup for the Linux AppImage.
//!
//! The AppImage is its own installer: the console asks this module what is
//! still missing (a copy in the user's home folder with a menu entry, the udev
//! rule that lets the logged-in user open the Discrete 4 control endpoint, a
//! reachable interface) and offers to do each step. Nothing here talks to the
//! device; detection only reads sysfs.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

const USB_VENDOR: &str = "23e5";
const USB_PRODUCT: &str = "a270";
const RULE_PATH: &str = "/etc/udev/rules.d/70-discrete4.rules";
const RULE_COMMENT: &str =
    "# AntelopeControl: let the logged-in user open the Discrete 4 control endpoint.";
const APPIMAGE_NAME: &str = "AntelopeControl.AppImage";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SetupStatus {
    /// False everywhere but Linux; the console then never shows the screen.
    pub applicable: bool,
    /// `not_applicable` (not running from an AppImage), `missing`, `update`
    /// (an installed copy exists but is not this build), or `installed`.
    pub install: &'static str,
    pub install_path: String,
    /// `current`, `outdated` or `missing`.
    pub rule: &'static str,
    pub rule_path: &'static str,
    /// `usable`, `not_attached`, `no_access` or `no_hidraw`.
    pub device: &'static str,
    pub device_name: String,
    pub device_node: String,
    pub pkexec: bool,
    /// Optional model data; never a prerequisite for USB access.
    pub cabinet_data: bool,
    /// What to paste into a terminal when the password prompt is unavailable.
    pub manual_rule_command: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceScan {
    state: &'static str,
    name: String,
    node: String,
}

struct Locations {
    home: PathBuf,
    data_home: PathBuf,
}

impl Locations {
    fn discover() -> Result<Self, String> {
        let home = dirs::home_dir().ok_or("The home folder could not be determined")?;
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        Ok(Self { home, data_home })
    }

    fn appimage(&self) -> PathBuf {
        self.data_home.join("antelopecontrol").join(APPIMAGE_NAME)
    }

    /// Where an earlier, unpacked install keeps the app.
    fn unpacked_app(&self) -> PathBuf {
        self.data_home.join("antelopecontrol-app").join("AppRun")
    }

    fn launcher(&self) -> PathBuf {
        self.home.join(".local/bin/antelopecontrol")
    }

    fn desktop_entry(&self) -> PathBuf {
        self.data_home.join("applications/antelopecontrol.desktop")
    }

    fn icon(&self) -> PathBuf {
        self.data_home
            .join("icons/hicolor/512x512/apps/antelopecontrol.png")
    }
}

fn rule_text(seat_managed: bool, group: &str) -> String {
    let access = if seat_managed {
        "TAG+=\"uaccess\"".to_string()
    } else {
        format!("GROUP=\"{group}\", MODE=\"0660\"")
    };
    format!(
        "{RULE_COMMENT}\nKERNEL==\"hidraw*\", ATTRS{{idVendor}}==\"{USB_VENDOR}\", ATTRS{{idProduct}}==\"{USB_PRODUCT}\", {access}\n"
    )
}

fn rule_state(installed: Option<&str>, wanted: &str) -> &'static str {
    match installed {
        None => "missing",
        Some(text) if text.trim() == wanted.trim() => "current",
        Some(_) => "outdated",
    }
}

fn manual_rule_command(rule: &str) -> String {
    let lines: Vec<String> = rule.lines().map(shell_quote).collect();
    format!(
        "printf '%s\\n' {} | sudo tee {RULE_PATH} >/dev/null && sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=hidraw",
        lines.join(" ")
    )
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Quote a path for the `Exec=` key of a desktop entry.
fn desktop_exec_quote(path: &str) -> String {
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for character in path.chars() {
        match character {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '%' => quoted.push_str("%%"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn desktop_entry_text(target: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=AntelopeControl\nComment=Control surface for the Discrete 4 audio interface\nExec=env APPIMAGE_EXTRACT_AND_RUN=1 {}\nIcon=antelopecontrol\nTerminal=false\nCategories=AudioVideo;Audio;Mixer;\nStartupWMClass=ac-ui\n",
        desktop_exec_quote(target)
    )
}

fn launcher_text(target: &str) -> String {
    format!(
        "#!/bin/sh\n# Starts AntelopeControl without requiring FUSE.\nexport APPIMAGE_EXTRACT_AND_RUN=1\nexec {} \"$@\"\n",
        shell_quote(target)
    )
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
}

#[cfg(unix)]
fn read_write_allowed(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string for the whole call.
    unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn read_write_allowed(_path: &Path) -> bool {
    false
}

/// Find the interface in sysfs and the hidraw node that belongs to it.
fn scan_device(sys_root: &Path, dev_root: &Path, usable: &dyn Fn(&Path) -> bool) -> DeviceScan {
    let mut scan = DeviceScan {
        state: "not_attached",
        name: String::new(),
        node: String::new(),
    };
    let mut usb_devices = Vec::new();
    if let Ok(entries) = fs::read_dir(sys_root.join("bus/usb/devices")) {
        for entry in entries.flatten() {
            let path = entry.path();
            let vendor = read_trimmed(&path.join("idVendor"));
            let product = read_trimmed(&path.join("idProduct"));
            if vendor.as_deref() != Some(USB_VENDOR) || product.as_deref() != Some(USB_PRODUCT) {
                continue;
            }
            if scan.name.is_empty() {
                scan.name = read_trimmed(&path.join("product")).unwrap_or_default();
            }
            if let Ok(canonical) = fs::canonicalize(&path) {
                usb_devices.push(canonical);
            }
        }
    }
    if usb_devices.is_empty() {
        return scan;
    }
    scan.state = "no_hidraw";
    let Ok(entries) = fs::read_dir(sys_root.join("class/hidraw")) else {
        return scan;
    };
    let mut nodes: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    nodes.sort();
    for hidraw in nodes {
        let Ok(parent) = fs::canonicalize(hidraw.join("device")) else {
            continue;
        };
        if !usb_devices.iter().any(|device| parent.starts_with(device)) {
            continue;
        }
        let Some(name) = hidraw.file_name() else {
            continue;
        };
        let node = dev_root.join(name);
        if usable(&node) {
            scan.state = "usable";
            scan.node = node.display().to_string();
            return scan;
        }
        scan.state = "no_access";
        if scan.node.is_empty() {
            scan.node = node.display().to_string();
        }
    }
    scan
}

fn same_contents(left: &Path, right: &Path) -> bool {
    let (Ok(left_meta), Ok(right_meta)) = (fs::metadata(left), fs::metadata(right)) else {
        return false;
    };
    if left_meta.len() != right_meta.len() {
        return false;
    }
    let (Ok(mut left_file), Ok(mut right_file)) = (fs::File::open(left), fs::File::open(right))
    else {
        return false;
    };
    let mut left_buffer = vec![0u8; 1 << 16];
    let mut right_buffer = vec![0u8; 1 << 16];
    loop {
        let Ok(count) = left_file.read(&mut left_buffer) else {
            return false;
        };
        if count == 0 {
            return true;
        }
        if right_file.read_exact(&mut right_buffer[..count]).is_err()
            || left_buffer[..count] != right_buffer[..count]
        {
            return false;
        }
    }
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// The AppImage this process was started from, when there is one.
fn running_appimage() -> Option<PathBuf> {
    std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
}

fn install_state(locations: &Locations, running: Option<&Path>) -> &'static str {
    let Some(running) = running else {
        return "not_applicable";
    };
    let target = locations.appimage();
    let entry = locations.desktop_entry().is_file();
    if target.is_file() {
        if entry && (same_file(running, &target) || same_contents(running, &target)) {
            return "installed";
        }
        return "update";
    }
    // An earlier, unpacked install: leave that copy alone.
    if entry && locations.unpacked_app().is_file() {
        return "installed";
    }
    "missing"
}

fn primary_group() -> Result<String, String> {
    let output = system_command("id")
        .arg("-gn")
        .output()
        .map_err(|error| format!("Could not read the user's group: {error}"))?;
    let group = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let valid = !group.is_empty()
        && group
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if output.status.success() && valid {
        Ok(group)
    } else {
        Err("Could not read the user's group".into())
    }
}

fn wanted_rule() -> Result<String, String> {
    if Path::new("/run/systemd/seats").exists() {
        Ok(rule_text(true, ""))
    } else {
        Ok(rule_text(false, &primary_group()?))
    }
}

/// A system tool, started without the library paths the AppImage sets for its
/// own bundled libraries.
fn system_command(program: &str) -> Command {
    let mut command = Command::new(program);
    for variable in [
        "LD_LIBRARY_PATH",
        "LD_PRELOAD",
        "GTK_PATH",
        "GIO_MODULE_DIR",
    ] {
        command.env_remove(variable);
    }
    command
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

fn status() -> Result<SetupStatus, String> {
    let locations = Locations::discover()?;
    let rule = wanted_rule()?;
    let installed_rule = fs::read_to_string(RULE_PATH).ok();
    let device = scan_device(Path::new("/sys"), Path::new("/dev"), &read_write_allowed);
    let running = running_appimage();
    Ok(SetupStatus {
        applicable: true,
        install: install_state(&locations, running.as_deref()),
        install_path: locations.appimage().display().to_string(),
        rule: rule_state(installed_rule.as_deref(), &rule),
        rule_path: RULE_PATH,
        device: device.state,
        device_name: device.name,
        device_node: device.node,
        pkexec: on_path("pkexec"),
        cabinet_data: ac_device::afx_config::cabinet_data::resolve().is_ok(),
        manual_rule_command: manual_rule_command(&rule),
    })
}

fn not_applicable() -> SetupStatus {
    SetupStatus {
        applicable: false,
        install: "not_applicable",
        install_path: String::new(),
        rule: "missing",
        rule_path: RULE_PATH,
        device: "not_attached",
        device_name: String::new(),
        device_node: String::new(),
        pkexec: false,
        cabinet_data: false,
        manual_rule_command: String::new(),
    }
}

fn write_file(path: &Path, contents: &[u8], executable: bool) -> Result<(), String> {
    let describe = |error: std::io::Error| format!("Could not write {}: {error}", path.display());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(describe)?;
    }
    fs::write(path, contents).map_err(describe)?;
    set_mode(path, if executable { 0o755 } else { 0o644 }).map_err(describe)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

fn install_app(locations: &Locations, running: &Path, icon: Option<&Path>) -> Result<(), String> {
    let target = locations.appimage();
    let target_text = target
        .to_str()
        .ok_or("The install folder name is not valid text")?
        .to_string();
    if target_text.contains('\n') {
        return Err("The install folder name contains a line break".into());
    }
    if !same_file(running, &target) {
        let folder = target.parent().ok_or("The install folder is not valid")?;
        fs::create_dir_all(folder)
            .map_err(|error| format!("Could not create {}: {error}", folder.display()))?;
        // Copy beside the target, then rename: a half-written file never
        // carries the final name, and a running older copy keeps working.
        let partial = folder.join(format!(".{APPIMAGE_NAME}.part"));
        let copied = fs::copy(running, &partial)
            .map_err(|error| format!("Could not copy the app: {error}"))
            .and_then(|_| {
                set_mode(&partial, 0o755)
                    .and_then(|()| fs::rename(&partial, &target))
                    .map_err(|error| format!("Could not install the app: {error}"))
            });
        if copied.is_err() {
            let _ = fs::remove_file(&partial);
        }
        copied?;
    }
    write_file(
        &locations.launcher(),
        launcher_text(&target_text).as_bytes(),
        true,
    )?;
    write_file(
        &locations.desktop_entry(),
        desktop_entry_text(&target_text).as_bytes(),
        false,
    )?;
    if let Some(icon) = icon {
        if let Ok(bytes) = fs::read(icon) {
            write_file(&locations.icon(), &bytes, false)?;
        }
    }
    Ok(())
}

/// The icon the AppImage carries at its mount point.
fn bundled_icon() -> Option<PathBuf> {
    let app_dir = PathBuf::from(std::env::var_os("APPDIR")?);
    ["AntelopeControl.png", ".DirIcon"]
        .iter()
        .map(|name| app_dir.join(name))
        .find(|path| path.is_file())
}

/// Menu and icon caches are optional; a missing tool is not an error.
fn refresh_desktop_caches(locations: &Locations) {
    if let Some(applications) = locations.desktop_entry().parent() {
        let _ = system_command("update-desktop-database")
            .arg(applications)
            .output();
    }
    let _ = system_command("gtk-update-icon-cache")
        .args(["-q", "-t", "-f"])
        .arg(locations.data_home.join("icons/hicolor"))
        .output();
}

const INSTALL_RULE_SCRIPT: &str = "umask 022; printf '%s' \"$1\" > \"$2\" && udevadm control --reload-rules && udevadm trigger --subsystem-match=hidraw";

fn install_rule() -> Result<(), String> {
    let rule = wanted_rule()?;
    let output = system_command("pkexec")
        .args(["/bin/sh", "-c", INSTALL_RULE_SCRIPT, "sh", &rule, RULE_PATH])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("The password prompt could not be started: {error}"))?;
    match output.status.code() {
        Some(0) => {}
        Some(126) => return Err("The password prompt was cancelled.".into()),
        Some(127) => {
            return Err(
                "Authorization failed, or no password prompt is available in this session.".into(),
            )
        }
        _ => {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = detail.lines().last().unwrap_or("").trim();
            return Err(format!("Installing the rule failed. {detail}")
                .trim()
                .to_string());
        }
    }
    let _ = system_command("udevadm")
        .args(["settle", "--timeout=5"])
        .output();
    Ok(())
}

/// What is still missing. Reads files only.
#[tauri::command(async)]
pub fn linux_setup_status() -> Result<SetupStatus, String> {
    if cfg!(target_os = "linux") {
        status()
    } else {
        Ok(not_applicable())
    }
}

/// Copy the running AppImage into the user's home folder and add the menu
/// entry, launcher and icon.
#[tauri::command(async)]
pub fn linux_setup_install_app() -> Result<SetupStatus, String> {
    if !cfg!(target_os = "linux") {
        return Err("Setup is only available on Linux".into());
    }
    let locations = Locations::discover()?;
    let running = running_appimage().ok_or("This copy was not started from an AppImage")?;
    install_app(&locations, &running, bundled_icon().as_deref())?;
    refresh_desktop_caches(&locations);
    status()
}

/// Install the udev rule through the desktop's password prompt.
#[tauri::command(async)]
pub fn linux_setup_install_rule() -> Result<SetupStatus, String> {
    if !cfg!(target_os = "linux") {
        return Err("Setup is only available on Linux".into());
    }
    install_rule()?;
    status()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ac-linux-setup-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn usb_device(sys: &Path, name: &str, vendor: &str, product: &str) -> PathBuf {
        let device = sys.join("devices/usb1").join(name);
        fs::create_dir_all(&device).unwrap();
        fs::write(device.join("idVendor"), format!("{vendor}\n")).unwrap();
        fs::write(device.join("idProduct"), format!("{product}\n")).unwrap();
        fs::write(device.join("product"), "Discrete 4\n").unwrap();
        fs::create_dir_all(sys.join("bus/usb/devices")).unwrap();
        symlink(&device, sys.join("bus/usb/devices").join(name)).unwrap();
        device
    }

    fn hidraw(sys: &Path, device: &Path, name: &str) {
        let hid = device.join("1-2:1.3/0003:0001").join(name);
        fs::create_dir_all(&hid).unwrap();
        fs::create_dir_all(sys.join("class/hidraw").join(name)).unwrap();
        symlink(&hid, sys.join("class/hidraw").join(name).join("device")).unwrap();
    }

    #[test]
    fn rule_text_is_stable() {
        assert_eq!(
            rule_text(true, ""),
            "# AntelopeControl: let the logged-in user open the Discrete 4 control endpoint.\nKERNEL==\"hidraw*\", ATTRS{idVendor}==\"23e5\", ATTRS{idProduct}==\"a270\", TAG+=\"uaccess\"\n"
        );
        assert!(rule_text(false, "users").ends_with("GROUP=\"users\", MODE=\"0660\"\n"));
    }

    #[test]
    fn rule_state_compares_the_text() {
        let wanted = rule_text(true, "");
        assert_eq!(rule_state(None, &wanted), "missing");
        assert_eq!(rule_state(Some(&format!("{wanted}\n")), &wanted), "current");
        assert_eq!(rule_state(Some("# something else"), &wanted), "outdated");
    }

    #[test]
    fn device_scan_reports_each_state() {
        let root = scratch("scan");
        let sys = root.join("sys");
        let dev = root.join("dev");
        fs::create_dir_all(&sys).unwrap();
        let always = |_: &Path| true;
        let never = |_: &Path| false;

        assert_eq!(scan_device(&sys, &dev, &always).state, "not_attached");

        let other = usb_device(&sys, "1-1", "046d", "c52b");
        hidraw(&sys, &other, "hidraw0");
        assert_eq!(scan_device(&sys, &dev, &always).state, "not_attached");

        let device = usb_device(&sys, "1-2", USB_VENDOR, USB_PRODUCT);
        let scan = scan_device(&sys, &dev, &always);
        assert_eq!(
            (scan.state, scan.name.as_str()),
            ("no_hidraw", "Discrete 4")
        );

        hidraw(&sys, &device, "hidraw3");
        let scan = scan_device(&sys, &dev, &never);
        assert_eq!(scan.state, "no_access");
        assert_eq!(scan.node, dev.join("hidraw3").display().to_string());

        let scan = scan_device(&sys, &dev, &always);
        assert_eq!(scan.state, "usable");
        assert_eq!(scan.node, dev.join("hidraw3").display().to_string());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_copies_the_app_and_writes_the_entries() {
        let root = scratch("install");
        let locations = Locations {
            home: root.join("home"),
            data_home: root.join("home/.local/share"),
        };
        let running = root.join("Downloads/Antelope Control.AppImage");
        fs::create_dir_all(running.parent().unwrap()).unwrap();
        fs::write(&running, b"first build").unwrap();
        let icon = root.join("icon.png");
        fs::write(&icon, b"png").unwrap();

        assert_eq!(install_state(&locations, None), "not_applicable");
        assert_eq!(install_state(&locations, Some(&running)), "missing");

        install_app(&locations, &running, Some(&icon)).unwrap();
        let target = locations.appimage();
        assert_eq!(fs::read(&target).unwrap(), b"first build");
        assert_eq!(install_state(&locations, Some(&running)), "installed");
        assert_eq!(install_state(&locations, Some(&target)), "installed");
        assert_eq!(fs::read(locations.icon()).unwrap(), b"png");
        let entry = fs::read_to_string(locations.desktop_entry()).unwrap();
        assert!(entry.contains(&format!(
            "Exec=env APPIMAGE_EXTRACT_AND_RUN=1 \"{}\"\n",
            target.display()
        )));
        let launcher = fs::read_to_string(locations.launcher()).unwrap();
        assert!(launcher.contains(&format!("exec '{}' \"$@\"", target.display())));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(locations.launcher())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        fs::write(&running, b"second build").unwrap();
        assert_eq!(install_state(&locations, Some(&running)), "update");
        install_app(&locations, &running, None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second build");
        // Installing from the installed copy leaves it in place.
        install_app(&locations, &target, None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second build");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unpacked_copy_counts_as_installed() {
        let root = scratch("unpacked");
        let locations = Locations {
            home: root.join("home"),
            data_home: root.join("home/.local/share"),
        };
        let running = root.join("AntelopeControl.AppImage");
        fs::write(&running, b"build").unwrap();
        write_file(&locations.unpacked_app(), b"#!/bin/sh\n", true).unwrap();
        assert_eq!(install_state(&locations, Some(&running)), "missing");
        write_file(&locations.desktop_entry(), b"[Desktop Entry]\n", false).unwrap();
        assert_eq!(install_state(&locations, Some(&running)), "installed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quoting_survives_awkward_paths() {
        assert_eq!(desktop_exec_quote("/a b/$x%"), "\"/a b/\\$x%%\"");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        let command = manual_rule_command(&rule_text(true, ""));
        assert!(command.starts_with("printf '%s\\n' '# AntelopeControl"));
        assert!(command.contains("| sudo tee /etc/udev/rules.d/70-discrete4.rules >/dev/null"));
    }
}
