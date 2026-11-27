//! Schema-driven command encoding. Never touches HID write path.
//!
//! Every UI mutation enqueues a named SET with field values; we encode via
//! ac_proto::Protocol and keep a rolling log of hex packets for validation.

use ac_proto::Protocol;
use ac_schema::bitpack::Value;
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

const LOG_CAP: usize = 200;

#[derive(Clone, Debug)]
pub struct CmdLogEntry {
    pub name: String,
    pub summary: String,
    pub hex: String,
    pub ok: bool,
    pub error: Option<String>,
}

pub type CommandResult = Result<CmdLogEntry, CmdLogEntry>;

pub struct CommandBus {
    proto: Mutex<Protocol>,
    log: Mutex<VecDeque<CmdLogEntry>>,
}

impl CommandBus {
    pub fn new() -> anyhow::Result<Arc<Self>> {
        let path = ac_device::default_report_format_path();
        let proto = Protocol::load(&path)?;
        Ok(Self::from_protocol(proto))
    }

    pub fn from_protocol(proto: Protocol) -> Arc<Self> {
        Arc::new(Self {
            proto: Mutex::new(proto),
            log: Mutex::new(VecDeque::with_capacity(LOG_CAP)),
        })
    }

    pub fn log_snapshot(&self) -> Vec<CmdLogEntry> {
        self.log.lock().iter().cloned().collect()
    }

    pub fn decode_status(
        &self,
        packet: &[u8],
    ) -> Result<BTreeMap<String, Value>, ac_proto::ProtoError> {
        self.proto.lock().decode_status_0x73(packet)
    }

    fn push_log(&self, entry: CmdLogEntry) {
        let mut log = self.log.lock();
        if log.len() >= LOG_CAP {
            log.pop_front();
        }
        log.push_back(entry);
    }

    pub fn encode_set(
        &self,
        name: &str,
        values: BTreeMap<String, Value>,
        summary: impl Into<String>,
    ) -> CommandResult {
        let summary = summary.into();
        match self.proto.lock().encode_set_named(name, &values) {
            Ok(pkt) => {
                let entry = CmdLogEntry {
                    name: name.into(),
                    summary,
                    hex: hex::encode(&pkt),
                    ok: true,
                    error: None,
                };
                self.push_log(entry.clone());
                Ok(entry)
            }
            Err(e) => {
                let entry = CmdLogEntry {
                    name: name.into(),
                    summary,
                    hex: String::new(),
                    ok: false,
                    error: Some(e.to_string()),
                };
                self.push_log(entry.clone());
                Err(entry)
            }
        }
    }

    // ---- high-level helpers bound to Discrete4 schema ----

    pub fn set_pre_gain(&self, id: u8, gain: i8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("gain".into(), Value::Int(gain as i64));
        self.encode_set("set_pre_gain", v, format!("preamp {id} gain {gain} dB"))
    }

    pub fn set_pre_phantom(&self, id: u8, on: bool) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("phantom".into(), Value::UInt(on as u64));
        self.encode_set("set_pre_phantom", v, format!("preamp {id} 48V={on}"))
    }

    pub fn set_pre_phase(&self, id: u8, inv: bool) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("phase_inv".into(), Value::UInt(inv as u64));
        self.encode_set("set_pre_phase_inv", v, format!("preamp {id} phase={inv}"))
    }

    pub fn set_pre_type(&self, id: u8, pretype: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("pretype".into(), Value::UInt(pretype as u64));
        self.encode_set("set_pre_type", v, format!("preamp {id} type={pretype}"))
    }

    pub fn set_mixer(
        &self,
        mixer_id: u8,
        channel: u8,
        level: u8,
        pan: u8,
        mute: bool,
        solo: bool,
    ) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("mixer_id".into(), Value::UInt(mixer_id as u64));
        v.insert("channel".into(), Value::UInt(channel as u64));
        v.insert("level".into(), Value::UInt(level as u64));
        v.insert("pan".into(), Value::UInt(pan as u64));
        v.insert("mute".into(), Value::UInt(mute as u64));
        v.insert("solo".into(), Value::UInt(solo as u64));
        self.encode_set(
            "set_mixer",
            v,
            format!("mix{mixer_id} ch{channel} lvl={level} pan={pan} m={mute} s={solo}"),
        )
    }

    pub fn set_volume(&self, id: u8, volume: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("volume".into(), Value::UInt(volume as u64));
        self.encode_set("set_volume", v, format!("vol id={id} v={volume}"))
    }

    pub fn set_mute(&self, id: u8, mute: bool) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("mute".into(), Value::UInt(mute as u64));
        self.encode_set("set_mute", v, format!("mute id={id} ={mute}"))
    }

    pub fn set_dim(&self, periph_id: u8, dim: bool) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("periph_id".into(), Value::UInt(periph_id as u64));
        v.insert("dim".into(), Value::UInt(dim as u64));
        self.encode_set("set_dim", v, format!("dim id={periph_id} ={dim}"))
    }

    pub fn set_samp_rate(&self, idx: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("srate_idx".into(), Value::UInt(idx as u64));
        self.encode_set("set_samp_rate", v, format!("sample rate idx={idx}"))
    }

    pub fn set_sync_source(&self, idx: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("src_index".into(), Value::UInt(idx as u64));
        self.encode_set("set_sync_source", v, format!("sync src idx={idx}"))
    }

    pub fn set_brightness(&self, b: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("brightness".into(), Value::UInt(b as u64));
        self.encode_set("set_brightness", v, format!("brightness={b}"))
    }

    pub fn preset_recall(&self, idx: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("preset_idx".into(), Value::UInt(idx as u64));
        self.encode_set("preset_recall", v, format!("recall preset {idx}"))
    }

    pub fn preset_save(&self, idx: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("preset_idx".into(), Value::UInt(idx as u64));
        self.encode_set("preset_save", v, format!("save preset {idx}"))
    }

    #[allow(dead_code)]
    pub fn set_monitor_out(&self, out: u8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("monitor_out".into(), Value::UInt(out as u64));
        self.encode_set("set_monitor_out", v, format!("monitor_out={out}"))
    }

    pub fn set_adat_gain(&self, id: u8, gain: i8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("gain".into(), Value::Int(gain as i64));
        self.encode_set("set_adat_gain", v, format!("adat {id} gain={gain}"))
    }

    pub fn set_spdif_gain(&self, id: u8, gain: i8) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("id".into(), Value::UInt(id as u64));
        v.insert("gain".into(), Value::Int(gain as i64));
        self.encode_set("set_spdif_gain", v, format!("spdif {id} gain={gain}"))
    }

    pub fn set_mic_emulation(
        &self,
        preamp_ch: u8,
        target: u8,
        emu_model: u8,
        ch_swap: bool,
        pattern: u8,
    ) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("preamp_ch".into(), Value::UInt(preamp_ch as u64));
        v.insert("target".into(), Value::UInt(target as u64));
        v.insert("emu_model".into(), Value::UInt(emu_model as u64));
        v.insert("ch_swap".into(), Value::UInt(ch_swap as u64));
        v.insert("pattern".into(), Value::UInt(pattern as u64));
        self.encode_set(
            "set_mic_emulation",
            v,
            format!(
                "mic emu ch={preamp_ch} target={target} model={emu_model} swap={ch_swap} pattern={pattern}"
            ),
        )
    }

    #[allow(dead_code)]
    pub fn set_stereo_link(&self, periph_id: u8, channel_id: u8, linked: bool) -> CommandResult {
        let mut v = BTreeMap::new();
        v.insert("periph_id".into(), Value::UInt(periph_id as u64));
        v.insert("channel_id".into(), Value::UInt(channel_id as u64));
        v.insert("linked".into(), Value::UInt(linked as u64));
        self.encode_set(
            "set_stereo_link",
            v,
            format!("stereo link periph={periph_id} ch={channel_id} linked={linked}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_returns_the_encoded_command_for_handler_error_propagation() {
        let bus = CommandBus::new().expect("schema-backed command bus");

        let entry = bus.set_pre_gain(2, 12).expect("valid schema command");

        assert_eq!(entry.name, "set_pre_gain");
        assert!(entry.ok);
        assert!(entry.hex.starts_with("70"));
        assert_eq!(bus.log_snapshot().last().unwrap().name, "set_pre_gain");
    }

    #[test]
    fn encoding_failure_is_returned_instead_of_being_reported_as_success() {
        let bus = CommandBus::new().expect("schema-backed command bus");

        let err = bus
            .encode_set("set_pre_gain", BTreeMap::new(), "missing fields")
            .expect_err("missing fields must fail");

        assert!(!err.ok);
        assert!(err
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("missing field"));
    }
}
