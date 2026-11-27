use crate::hid::{
    enumerate_discrete4, open_discrete4, DeviceInfo, HidError, HidTransport, LiveGuard,
};
use ac_proto::Protocol;
use ac_schema::bitpack::Value;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tracing::info;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error(transparent)]
    Hid(#[from] HidError),
    #[error(transparent)]
    Proto(#[from] ac_proto::ProtoError),
    #[error("not connected")]
    NotConnected,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("device write refused: {0}")]
    WriteRefused(&'static str),
}

pub fn default_report_format_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(root) = exe.parent().and_then(Path::parent) {
            for folder in ["Resources", "lib/AntelopeControl"] {
                let path = root
                    .join(folder)
                    .join("devices/discrete4/report_format.json");
                if path.is_file() {
                    return path;
                }
            }
        }
    }
    let relative = PathBuf::from("devices/discrete4/report_format.json");
    if relative.is_file() {
        return relative;
    }
    #[cfg(debug_assertions)]
    {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../devices/discrete4/report_format.json");
        if source.is_file() {
            return source;
        }
    }
    relative
}

pub struct DiscreteSession {
    proto: Mutex<Protocol>,
    transport: Option<HidTransport>,
    pub last_status: Mutex<Option<BTreeMap<String, Value>>>,
}

impl DiscreteSession {
    pub fn new(report_format: impl AsRef<Path>) -> Result<Self, SessionError> {
        let proto = Protocol::load(report_format)?;
        Ok(Self {
            proto: Mutex::new(proto),
            transport: None,
            last_status: Mutex::new(None),
        })
    }

    pub fn with_defaults() -> Result<Self, SessionError> {
        Self::new(default_report_format_path())
    }

    /// Always safe.
    pub fn list_devices() -> Result<Vec<DeviceInfo>, SessionError> {
        Ok(enumerate_discrete4()?)
    }

    /// Opens HID only with LiveGuard. Writes remain disabled inside transport.
    pub fn connect_readonly(&mut self, guard: LiveGuard) -> Result<DeviceInfo, SessionError> {
        let devices = enumerate_discrete4()?;
        let info = devices
            .into_iter()
            .next()
            .ok_or(SessionError::Hid(HidError::NotFound))?;
        let t = open_discrete4(guard)?;
        self.transport = Some(t);
        info!(serial = ?info.serial, product = ?info.product, "connected read-only HID");
        Ok(info)
    }

    /// @deprecated name kept so call sites fail loudly at compile/review time.
    pub fn connect_owned(&mut self) -> Result<DeviceInfo, SessionError> {
        Err(SessionError::Hid(HidError::LiveLocked))
    }

    fn transport(&self) -> Result<&HidTransport, SessionError> {
        self.transport.as_ref().ok_or(SessionError::NotConnected)
    }

    pub fn poll_status(&self) -> Result<Option<BTreeMap<String, Value>>, SessionError> {
        let t = self.transport()?;
        if let Some(raw) = t.read_timeout(std::time::Duration::from_millis(30))? {
            if let Ok(status) = self.proto.lock().decode_status_0x73(&raw) {
                *self.last_status.lock() = Some(status.clone());
                return Ok(Some(status));
            }
        }
        Ok(None)
    }

    /// Offline only — never touches HID.
    pub fn encode_set_hex(
        &self,
        name: &str,
        values: &BTreeMap<String, Value>,
    ) -> Result<String, SessionError> {
        let pkt = self.proto.lock().encode_set_named(name, values)?;
        Ok(hex::encode(pkt))
    }

    pub fn build_get(&self, name: &str, ext3: Option<u8>) -> Result<Vec<u8>, SessionError> {
        Ok(self.proto.lock().encode_get_named(name, ext3)?)
    }

    // ---- all mutating device ops refused ----

    pub fn set_pre_gain(&self, _channel_1based: u8, _gain_raw: i8) -> Result<(), SessionError> {
        Err(SessionError::WriteRefused(
            "live SET disabled after critical device fault; use encode-pre-gain for offline hex only",
        ))
    }

    pub fn set_volume(&self, _periph_id: u8, _volume: u8) -> Result<(), SessionError> {
        Err(SessionError::WriteRefused("live SET disabled"))
    }

    pub fn set_mixer(
        &self,
        _mixer_id: u8,
        _channel: u8,
        _level: u8,
        _pan: u8,
        _mute: bool,
        _solo: bool,
    ) -> Result<(), SessionError> {
        Err(SessionError::WriteRefused("live SET disabled"))
    }
}

#[cfg(test)]
mod observer_tests {
    use crate::observer::{validate_cyclic_report, CyclicReportKind};

    #[test]
    fn observer_accepts_schema_prefix_with_unmodeled_trailing_bytes() {
        let mut report = vec![0u8; 229];
        report[0] = 0x73;
        assert_eq!(
            validate_cyclic_report(&report).unwrap(),
            CyclicReportKind::MainStatus
        );

        let mut prefixed = vec![0u8; 230];
        prefixed[1] = 0x73;
        assert_eq!(
            validate_cyclic_report(&prefixed).unwrap(),
            CyclicReportKind::MainStatus
        );

        let mut padded = vec![0u8; 320];
        padded[0] = 0x73;
        assert_eq!(
            validate_cyclic_report(&padded).unwrap(),
            CyclicReportKind::MainStatus
        );

        padded[319] = 1;
        assert_eq!(
            validate_cyclic_report(&padded).unwrap(),
            CyclicReportKind::MainStatus
        );

        report.pop();
        assert!(validate_cyclic_report(&report).is_err());
    }
}
