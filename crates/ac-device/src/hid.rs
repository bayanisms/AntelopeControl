use ac_schema::{DISCRETE4_PID, DISCRETE4_VID};
use hidapi::{HidApi, HidDevice};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;
use tracing::debug;

/// Environment variable that must be set to exactly `I_ACCEPT_DEVICE_RISK`
/// before live SET-capable HID I/O is permitted.
pub const LIVE_HID_ENV: &str = "AC_LIVE_HID";
pub const LIVE_HID_TOKEN: &str = "I_ACCEPT_DEVICE_RISK";
pub const DISCRETE4_INTERFACE: i32 = 3;

#[derive(Debug, Error)]
pub enum HidError {
    #[error("hidapi: {0}")]
    Api(#[from] hidapi::HidError),
    #[error("no Discrete4 HID control interface found (VID={DISCRETE4_VID:04X} PID={DISCRETE4_PID:04X})")]
    NotFound,
    #[error("device busy — stock AntelopeAudioServer may hold the HID interface")]
    Busy,
    #[error("invalid hex in golden vector")]
    HexDecode,
    #[error("write failed / short write")]
    Write,
    #[error("timeout waiting for response")]
    Timeout,
    #[error(
        "live HID I/O is locked. Offline encode/list only.\n\
         Reason: unvalidated HID writes previously triggered a critical device fault.\n\
         Do not unlock until packet capture against stock ManagerServer proves framing.\n\
         (engineers only: export {LIVE_HID_ENV}={LIVE_HID_TOKEN} and pass LiveGuard)"
    )]
    LiveLocked,
    #[error("live HID writes are permanently disabled in this build path: {0}")]
    WriteDisabled(&'static str),
    #[error("more than one Discrete 4 is attached; pass --serial to choose one")]
    MultipleDevices,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub path: String,
    pub vid: u16,
    pub pid: u16,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub usage_page: u16,
    pub usage: u16,
    pub interface_number: i32,
}

/// Pure token validator (no environment access): live HID unlocks only when the
/// env var is present and byte-equal to [`LIVE_HID_TOKEN`]. Unit-testable
/// without mutating process state.
pub fn live_token_valid(value: Option<&std::ffi::OsStr>) -> bool {
    value.map(|v| v == LIVE_HID_TOKEN).unwrap_or(false)
}

/// Capability token — only constructible after env gate passes.
#[derive(Debug, Clone, Copy)]
pub struct LiveGuard {
    _private: (),
}

impl LiveGuard {
    /// Attempt to unlock live HID. Fails closed.
    pub fn try_acquire() -> Result<Self, HidError> {
        Self::from_env()
    }

    /// Alias for [`try_acquire`] (reads `AC_LIVE_HID`). The type-system gate:
    /// callers cannot obtain a LiveGuard without this check passing.
    pub fn from_env() -> Result<Self, HidError> {
        let value = std::env::var_os(LIVE_HID_ENV);
        if live_token_valid(value.as_deref()) {
            Ok(Self { _private: () })
        } else {
            Err(HidError::LiveLocked)
        }
    }
}

pub fn live_hid_allowed() -> bool {
    LiveGuard::try_acquire().is_ok()
}

/// Safe: enumeration only. Does not open or write.
pub fn enumerate_discrete4() -> Result<Vec<DeviceInfo>, HidError> {
    let api = HidApi::new()?;
    let mut out = Vec::new();
    for dev in api.device_list() {
        if dev.vendor_id() != DISCRETE4_VID || dev.product_id() != DISCRETE4_PID {
            continue;
        }
        out.push(DeviceInfo {
            path: dev.path().to_string_lossy().into_owned(),
            vid: dev.vendor_id(),
            pid: dev.product_id(),
            manufacturer: dev.manufacturer_string().map(|s| s.to_string()),
            product: dev.product_string().map(|s| s.to_string()),
            serial: dev.serial_number().map(|s| s.to_string()),
            usage_page: dev.usage_page(),
            usage: dev.usage(),
            interface_number: dev.interface_number(),
        });
    }
    Ok(out)
}

/// Select one exact read-only control interface. There is intentionally no
/// fallback to another serial, usage page, usage, or interface.
pub fn select_control_interface(
    devices: &[DeviceInfo],
    serial: &str,
    usage: u16,
    interface_number: i32,
) -> Result<DeviceInfo, HidError> {
    devices
        .iter()
        .find(|device| {
            device.vid == DISCRETE4_VID
                && device.pid == DISCRETE4_PID
                && device.usage_page == ac_schema::DISCRETE4_USAGE_PAGE
                && device.usage == usage
                && device.interface_number == interface_number
                && device.serial.as_deref() == Some(serial)
        })
        .cloned()
        .ok_or(HidError::NotFound)
}

/// HID handle that exposes reads only. It has no write or feature-report API
/// and does not require the live-write capability token.
pub struct ReadOnlyHidTransport {
    device: HidDevice,
    info: DeviceInfo,
}

pub fn open_discrete4_observer(serial: &str, usage: u16) -> Result<ReadOnlyHidTransport, HidError> {
    let info =
        select_control_interface(&enumerate_discrete4()?, serial, usage, DISCRETE4_INTERFACE)?;
    let api = HidApi::new()?;
    let descriptor = api
        .device_list()
        .find(|candidate| {
            candidate.vendor_id() == info.vid
                && candidate.product_id() == info.pid
                && candidate.usage_page() == info.usage_page
                && candidate.usage() == info.usage
                && candidate.interface_number() == info.interface_number
                && candidate.serial_number() == info.serial.as_deref()
        })
        .ok_or(HidError::NotFound)?;
    let device = descriptor.open_device(&api).map_err(|error| {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("busy") || message.contains("in use") || message.contains("permission")
        {
            HidError::Busy
        } else {
            HidError::Api(error)
        }
    })?;
    device.set_blocking_mode(false)?;
    Ok(ReadOnlyHidTransport { device, info })
}

/// Open the WRITE-capable control interface by EXACT identity: serial + usage +
/// usage page + interface number must all match one enumerated descriptor.
///
/// Requires a constructed LiveGuard (type-system gate — no env re-read here).
/// The returned transport defaults to writes OFF; enabling them is a separate
/// conscious step. Busy maps to [`HidError::Busy`] so callers can distinguish
/// stock-server contention from absence.
pub fn open_discrete4_exact(
    guard: LiveGuard,
    serial: &str,
    usage: u16,
) -> Result<(HidTransport, DeviceInfo), HidError> {
    let _ = guard; // type-system gate only; env was validated at construction
    let info =
        select_control_interface(&enumerate_discrete4()?, serial, usage, DISCRETE4_INTERFACE)?;
    let api = HidApi::new()?;
    // The observer build permits shared opens. A write owner must seize only
    // this HID control interface so another panel cannot interleave replies.
    #[cfg(target_os = "macos")]
    api.set_open_exclusive(true);

    let descriptor = api
        .device_list()
        .find(|candidate| {
            candidate.vendor_id() == info.vid
                && candidate.product_id() == info.pid
                && candidate.usage_page() == info.usage_page
                && candidate.usage() == info.usage
                && candidate.interface_number() == info.interface_number
                && candidate.serial_number() == info.serial.as_deref()
        })
        .ok_or(HidError::NotFound)?;
    let device = descriptor.open_device(&api).map_err(|error| {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("busy") || message.contains("in use") || message.contains("permission")
        {
            HidError::Busy
        } else {
            HidError::Api(error)
        }
    })?;
    device.set_blocking_mode(false)?;
    Ok((
        HidTransport {
            device,
            // HARD DEFAULT: no writes until the worker enables them consciously.
            allow_write: false,
            prefix_report_id: true,
        },
        info,
    ))
}

impl ReadOnlyHidTransport {
    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    pub fn read_timeout(&self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        let mut buffer = [0u8; 512];
        let milliseconds = timeout.as_millis().min(i32::MAX as u128) as i32;
        match self.device.read_timeout(&mut buffer, milliseconds) {
            Ok(0) => Ok(None),
            Ok(length) => Ok(Some(buffer[..length].to_vec())),
            Err(error) => {
                let message = error.to_string().to_ascii_lowercase();
                if message.contains("timed out")
                    || message.contains("timeout")
                    || message.contains("would block")
                {
                    Ok(None)
                } else {
                    Err(HidError::Api(error))
                }
            }
        }
    }
}

/// The automatic hydration owner may send only the GET identities verified
/// on the pinned device. It has no SET, generic write, or write-enable API.
pub struct GetOnlyHidTransport {
    observer: ReadOnlyHidTransport,
}

pub fn open_discrete4_get_only(serial: &str, usage: u16) -> Result<GetOnlyHidTransport, HidError> {
    validate_hydration_identity(serial, usage)?;
    Ok(GetOnlyHidTransport {
        observer: open_discrete4_observer(serial, usage)?,
    })
}

/// Automatic GETs are verified for the Discrete 4 control usage only. The
/// unit itself is whichever one is attached; it is identified by VID/PID,
/// usage page, usage and interface, never by a built-in serial.
pub fn validate_hydration_identity(serial: &str, usage: u16) -> Result<(), HidError> {
    if serial.is_empty() || usage != 1 {
        return Err(HidError::WriteDisabled(
            "automatic GETs verified only for a Discrete 4 control interface, usage 1",
        ));
    }
    Ok(())
}

/// Serial of the single attached Discrete 4 exposing the control interface.
/// No unit is `NotFound`; more than one is refused so a command can never
/// reach a different unit than the one being displayed.
pub fn detect_control_serial(
    devices: &[DeviceInfo],
    usage: u16,
    interface_number: i32,
) -> Result<String, HidError> {
    let serials: std::collections::BTreeSet<&str> = devices
        .iter()
        .filter(|device| {
            device.vid == DISCRETE4_VID
                && device.pid == DISCRETE4_PID
                && device.usage_page == ac_schema::DISCRETE4_USAGE_PAGE
                && device.usage == usage
                && device.interface_number == interface_number
        })
        .filter_map(|device| device.serial.as_deref())
        .filter(|serial| !serial.is_empty())
        .collect();
    let mut serials = serials.into_iter();
    match (serials.next(), serials.next()) {
        (None, _) => Err(HidError::NotFound),
        (Some(serial), None) => Ok(serial.to_string()),
        (Some(_), Some(_)) => Err(HidError::MultipleDevices),
    }
}

impl GetOnlyHidTransport {
    pub fn info(&self) -> &DeviceInfo {
        self.observer.info()
    }
}

/// Validate full-width header words and padding before the sole output call.
/// Schema encodability alone never expands this hardware allowlist.
pub fn validate_hydration_get_report(report: &[u8]) -> Result<(), HidError> {
    if report.len() != 320 {
        return Err(HidError::WriteDisabled("expected one padded 16-byte GET"));
    }
    let word = |offset| u32::from_le_bytes(report[offset..offset + 4].try_into().unwrap());
    // Only the two hardware-verified amp IDs. Eligibility is additionally
    // checked against the fresh current-epoch rack by the startup owner.
    if word(0) == 0x74
        && word(4) == 17
        && word(8) == 7
        && word(12) == 0x8000_0003
        && report[16] <= 1
        && report[17..].iter().all(|b| *b == 0)
    {
        return Ok(());
    }
    if word(0) != 0x74
        || word(4) != 16
        || report[16..].iter().any(|b| *b != 0)
        || !matches!(
            (word(8), word(12)),
            (3, 0..=13)
                | (4, 0..=3)
                | (9, 0)
                | (12, 0)
                | (21, 0)
                | (7, 46)
                | (11, 0..=4)
                | (10, 0)
                | (23, 0)
                | (24, 0)
                | (22, 0)
                | (14, 0)
                | (18, 0)
                | (17, 1)
        )
    {
        return Err(HidError::WriteDisabled(
            "report outside verified hydration GET allowlist",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod get_only_tests {
    use super::*;
    fn report(ext2: u32, ext3: u32) -> Vec<u8> {
        let mut out = [0x74u32, 16, ext2, ext3]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        out.resize(320, 0);
        out
    }
    fn control_interface(serial: &str, usage: u16, interface_number: i32) -> DeviceInfo {
        DeviceInfo {
            path: format!("scripted://{serial}/{usage}/{interface_number}"),
            vid: DISCRETE4_VID,
            pid: DISCRETE4_PID,
            manufacturer: None,
            product: Some("Discrete4".into()),
            serial: Some(serial.into()),
            usage_page: ac_schema::DISCRETE4_USAGE_PAGE,
            usage,
            interface_number,
        }
    }
    #[test]
    fn attached_unit_is_detected_and_ambiguity_is_refused() {
        let iface = DISCRETE4_INTERFACE;
        assert!(matches!(
            detect_control_serial(&[], 1, iface),
            Err(HidError::NotFound)
        ));
        // Other usages or interfaces of the same unit do not count.
        let one = [
            control_interface("unit-a", 1, iface),
            control_interface("unit-a", 2, iface),
            control_interface("unit-a", 1, iface + 1),
        ];
        assert_eq!(detect_control_serial(&one, 1, iface).unwrap(), "unit-a");
        let mut foreign = control_interface("unit-z", 1, iface);
        foreign.pid ^= 1;
        assert!(matches!(
            detect_control_serial(&[foreign], 1, iface),
            Err(HidError::NotFound)
        ));
        let two = [
            control_interface("unit-a", 1, iface),
            control_interface("unit-b", 1, iface),
        ];
        assert!(matches!(
            detect_control_serial(&two, 1, iface),
            Err(HidError::MultipleDevices)
        ));
    }
    #[test]
    fn hydration_owner_accepts_only_verified_full_width_get_identities() {
        assert!(validate_hydration_identity("unit-a", 1).is_ok());
        assert!(validate_hydration_identity("unit-b", 1).is_ok());
        assert!(validate_hydration_identity("unit-a", 2).is_err());
        assert!(validate_hydration_identity("", 1).is_err());
        for (a, b) in [
            (3, 0),
            (3, 8),
            (3, 9),
            (3, 13),
            (10, 0),
            (11, 0),
            (11, 1),
            (11, 2),
            (11, 3),
            (11, 4),
            (23, 0),
            (24, 0),
            (4, 0),
            (4, 3),
            (9, 0),
            (12, 0),
            (21, 0),
            (7, 46),
            (22, 0),
            (14, 0),
            (18, 0),
            (17, 1),
        ] {
            assert!(validate_hydration_get_report(&report(a, b)).is_ok());
        }
        for (a, b) in [
            (10, 1),
            (11, 5),
            (11, 256),
            (23, 1),
            (24, 1),
            (3, 14),
            (3, 256),
            (4, 4),
            (4, 256),
            (9, 1),
            (7, 45),
            (14, 1),
            (14, 2),
            (14, 256),
            (22, 1),
            (22, 256),
            (17, 0),
            (17, 2),
            (17, 3),
            (17, 257),
            (18, 1),
            (18, 256),
            (19, 0),
            (19, 1),
            (19, 256),
            (25, 0),
            (0, 0),
        ] {
            assert!(validate_hydration_get_report(&report(a, b)).is_err());
        }
        let mut set = report(4, 0);
        set[0] = 0x70;
        assert!(validate_hydration_get_report(&set).is_err());
        let mut payload = report(4, 0);
        payload[16] = 1;
        assert!(validate_hydration_get_report(&payload).is_err());
        assert!(validate_hydration_get_report(&report(4, 0)[..16]).is_err());
    }
}

impl crate::QualificationIo for GetOnlyHidTransport {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        validate_hydration_get_report(report)?;
        let actual = self.observer.device.write(report).map_err(HidError::Api)?;
        debug!(
            ext2 = u32::from_le_bytes(report[8..12].try_into().expect("validated GET header")),
            ext3 = u32::from_le_bytes(report[12..16].try_into().expect("validated GET header")),
            bytes = actual,
            "GET-only hydration report transmitted"
        );
        Ok(actual)
    }
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        self.observer.read_timeout(timeout)
    }
}

pub struct HidTransport {
    device: HidDevice,
    /// Writes are disabled until protocol is proven. Keep false.
    allow_write: bool,
    pub prefix_report_id: bool,
}

/// Open requires an explicit LiveGuard. Still defaults writes OFF.
pub fn open_discrete4(_guard: LiveGuard) -> Result<HidTransport, HidError> {
    let api = HidApi::new()?;
    let candidates: Vec<_> = api
        .device_list()
        .filter(|d| d.vendor_id() == DISCRETE4_VID && d.product_id() == DISCRETE4_PID)
        .collect();
    if candidates.is_empty() {
        return Err(HidError::NotFound);
    }

    let preferred = candidates
        .iter()
        .find(|d| d.usage_page() == 0xFFA0 || d.usage_page() == 0xFF70)
        .or_else(|| candidates.first())
        .copied()
        .ok_or(HidError::NotFound)?;

    debug!(
        path = %preferred.path().to_string_lossy(),
        usage_page = preferred.usage_page(),
        usage = preferred.usage(),
        interface = preferred.interface_number(),
        "opening Discrete4 HID (read-oriented; writes gated)"
    );

    let device = match preferred.open_device(&api) {
        Ok(d) => d,
        Err(e) => {
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("busy") || msg.contains("in use") || msg.contains("permission") {
                return Err(HidError::Busy);
            }
            return Err(HidError::Api(e));
        }
    };

    let _ = device.set_blocking_mode(false);

    Ok(HidTransport {
        device,
        // HARD DEFAULT: no writes. Must call enable_writes() with a second conscious step later.
        allow_write: false,
        prefix_report_id: true,
    })
}

impl HidTransport {
    /// Intentionally not exposed as easy. Writes stay off until protocol capture work lands.
    pub fn writes_enabled(&self) -> bool {
        self.allow_write
    }

    /// Consciously enable writes on this transport. TYPE-GATED: requires a
    /// constructed LiveGuard, so the env-token check is enforced at compile
    /// time by callers' signatures. Idempotent; returns prior state.
    pub fn enable_writes(&mut self, _guard: LiveGuard) -> bool {
        std::mem::replace(&mut self.allow_write, true)
    }

    /// Disable writes again (defensive teardown path).
    pub fn disable_writes(&mut self) {
        self.allow_write = false;
    }

    pub fn write(&self, packet: &[u8]) -> Result<usize, HidError> {
        // Default state is fail-closed. Writes work only after a conscious
        // enable_writes(LiveGuard) call — which itself required the env token.
        if !self.allow_write {
            return Err(HidError::WriteDisabled(
                "writes not enabled; call enable_writes(LiveGuard) after exact-open",
            ));
        }
        self.device.write(packet).map_err(HidError::Api)
    }

    pub fn read_timeout(&self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        let mut buf = [0u8; 512];
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        match self.device.read_timeout(&mut buf, ms) {
            Ok(0) => Ok(None),
            Ok(n) => Ok(Some(buf[..n].to_vec())),
            Err(e) => {
                let m = e.to_string().to_ascii_lowercase();
                if m.contains("timed out") || m.contains("timeout") || m.contains("would block") {
                    Ok(None)
                } else {
                    Err(HidError::Api(e))
                }
            }
        }
    }

    /// Read-only poll helper. Never writes.
    pub fn drain_reads(&self, wait: Duration) -> Result<Vec<Vec<u8>>, HidError> {
        let deadline = std::time::Instant::now() + wait;
        let mut out = Vec::new();
        while std::time::Instant::now() < deadline {
            let slice = deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(Duration::from_millis(20));
            if let Some(pkt) = self.read_timeout(slice)? {
                out.push(pkt);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(serial: &str, usage_page: u16, usage: u16) -> DeviceInfo {
        DeviceInfo {
            path: format!("path-{serial}-{usage}"),
            vid: DISCRETE4_VID,
            pid: DISCRETE4_PID,
            manufacturer: Some("Antelope Audio".into()),
            product: Some("Discrete4".into()),
            serial: Some(serial.into()),
            usage_page,
            usage,
            interface_number: 3,
        }
    }

    #[test]
    fn exact_selector_pins_serial_usage_page_and_usage() {
        let devices = vec![
            device("serial-a", 0xFFA0, 1),
            device("serial-a", 0xFFA0, 2),
            device("serial-b", 0xFFA0, 1),
        ];

        let selected =
            select_control_interface(&devices, "serial-a", 2, DISCRETE4_INTERFACE).unwrap();

        assert_eq!(selected.serial.as_deref(), Some("serial-a"));
        assert_eq!(selected.usage_page, 0xFFA0);

        let mut wrong_interface = device("serial-a", 0xFFA0, 2);
        wrong_interface.interface_number = 4;
        assert!(
            select_control_interface(&[wrong_interface], "serial-a", 2, DISCRETE4_INTERFACE)
                .is_err()
        );
        assert_eq!(selected.usage, 2);
    }
}
