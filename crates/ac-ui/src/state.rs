//! Presentation state for cyclic fields and local device cardinalities.
//! Mixer/AFX GET values live separately in the epoch-scoped IPC ReadHydration.
//!
//! Based on devices/discrete4/report_format.json (163 requests + 0x73/0x83 cyclic)
//! and routing_groups.json (26 groups).

// use serde::Deserialize; // unused in current sim

pub const N_PREAMPS: usize = 4;
pub const N_ADAT: usize = 8;
pub const N_SPDIF: usize = 2;
pub const N_USB_PLAY: usize = 16;
pub const N_MIXERS: usize = 4;
pub const N_MIXER_CHS: usize = ac_proto::addressing::MIXER_RECORDS;
#[allow(dead_code)]
pub const N_VOLUMES: usize = 6;
#[allow(dead_code)]
pub const N_AFX_SLOTS: usize = 4;
pub const N_PEAKS: usize = 32;

#[allow(dead_code)]
pub const SAMPLE_RATES: &[&str] = &[
    "32.0 kHz",
    "44.1 kHz",
    "48.0 kHz",
    "88.2 kHz",
    "96.0 kHz",
    "176.4 kHz",
    "192.0 kHz",
];
#[allow(dead_code)]
pub const SYNC_SOURCES: &[&str] = &["Internal", "ADAT", "ADAT 2x", "ADAT 4x", "S/PDIF", "USB"];

#[allow(dead_code)]
pub const AFX_PLUGINS: &[&str] = &[
    "None",
    "EQ",
    "Compressor",
    "Gate/Expander",
    "De-Esser",
    "Reverb",
    "Delay",
    "Chorus",
    "Limiter",
    "Neve 1073",
    "Pultec EQP",
    "SSL Bus",
    "1176",
    "LA-2A",
    "Distortion",
    "Enhancer",
    "Exciter",
    "Multiband Comp",
    "Vintage EQ",
    "Tube Comp",
];

#[derive(Clone, Debug)]
pub struct MicEmulation {
    pub target: u8,
    pub emu_model: u8,
    pub ch_swap: bool,
    pub pattern: u8,
}

#[derive(Clone, Debug)]
pub struct PreampStrip {
    pub id: u8,
    pub gain_raw: i8,
    pub phantom: bool,
    pub phase_inv: bool,
    pub hpf: bool,
    pub pre_type: u8,
    pub meter: f32,
    pub peak: f32,
    pub emu: MicEmulation,
}

#[derive(Clone, Debug)]
pub struct DigitalStrip {
    pub id: u8,
    #[allow(dead_code)]
    pub name: String,
    pub gain_raw: i8,
    pub meter: f32,
    pub peak: f32,
}

pub type MixerSend = ac_ipc::MixerRecord;

#[derive(Clone, Debug)]
pub struct MixerBus {
    #[allow(dead_code)]
    pub name: String,
    pub sends: Vec<MixerSend>,
}

#[derive(Clone, Debug)]
pub struct VolumeOut {
    #[allow(dead_code)]
    pub name: String,
    pub volume: u8,
    pub mute: bool,
    pub dim: bool,
    pub meter: f32,
    pub peak: f32,
}

#[derive(Clone, Debug)]
pub struct RoutingChannel {
    #[allow(dead_code)]
    pub name: String,
    #[allow(dead_code)]
    pub uniqueid: String,
}

#[derive(Clone, Debug)]
pub struct RoutingGroup {
    pub group_id: String,
    pub group_name: String,
    pub channels: Vec<RoutingChannel>,
}

#[derive(Clone, Debug, Default)]
pub struct PatchAssignment {
    #[allow(dead_code)]
    pub source_uid: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DeviceState {
    pub current_preset: u8,
    pub power_on: bool,
    pub oven: bool,
    pub locked: bool,
    pub sample_rate_idx: u8,
    pub sync_source_idx: u8,
    pub brightness: u8,
    pub usb_mode: u8,

    pub preamps: Vec<PreampStrip>,
    pub adat: Vec<DigitalStrip>,
    pub spdif: Vec<DigitalStrip>,
    pub usb_play: Vec<DigitalStrip>,

    pub focused_mixer: u8,
    pub mixers: Vec<MixerBus>,
    pub volumes: Vec<VolumeOut>,

    pub source_groups: Vec<RoutingGroup>,
    pub dest_groups: Vec<RoutingGroup>,
    #[allow(dead_code)]
    pub patch: Vec<Vec<PatchAssignment>>,

    #[allow(dead_code)]
    pub peaks_meters: [u8; N_PEAKS],
    #[allow(dead_code)]
    pub peaks_preamp: [u8; 12],
    #[allow(dead_code)]
    pub peaks_adat: [u8; 16],
    #[allow(dead_code)]
    pub peaks_spdif: [u8; 2],
    pub cpu_load: u8,

    pub monitor_trim: u8,
    pub line_out_trim: u8,
    pub adc_trim: u8,
    pub afx_order: [u8; 4],
    pub mic_models: Vec<String>,
}

impl Default for DeviceState {
    fn default() -> Self {
        let preamps = (0..N_PREAMPS)
            .map(|i| PreampStrip {
                id: i as u8,
                gain_raw: 0,
                phantom: false,
                phase_inv: false,
                hpf: false,
                pre_type: 0,
                meter: 0.0,
                peak: 0.0,
                emu: MicEmulation {
                    target: 0,
                    emu_model: 0,
                    ch_swap: false,
                    pattern: 0,
                },
            })
            .collect();

        let adat = (0..N_ADAT)
            .map(|i| DigitalStrip {
                id: i as u8,
                name: format!("ADAT {}", i + 1),
                gain_raw: 0,
                meter: 0.0,
                peak: 0.0,
            })
            .collect();

        let spdif = (0..N_SPDIF)
            .map(|i| DigitalStrip {
                id: i as u8,
                name: format!("S/PDIF {}", if i == 0 { "L" } else { "R" }),
                gain_raw: 0,
                meter: 0.0,
                peak: 0.0,
            })
            .collect();

        let usb_play = (0..N_USB_PLAY)
            .map(|i| DigitalStrip {
                id: i as u8,
                name: format!("USB Play {}", i + 1),
                gain_raw: 0,
                meter: 0.0,
                peak: 0.0,
            })
            .collect();

        let mixers = (0..N_MIXERS)
            .map(|m| MixerBus {
                name: format!("Mixer {}", m + 1),
                sends: (0..N_MIXER_CHS)
                    .map(|_| MixerSend {
                        level: 0,
                        pan: 32,
                        mute: false,
                        solo: false,
                    })
                    .collect(),
            })
            .collect();

        let volumes = vec![
            VolumeOut {
                name: "Monitor".into(),
                volume: 0,
                mute: false,
                dim: false,
                meter: 0.0,
                peak: 0.0,
            },
            VolumeOut {
                name: "HP 1".into(),
                volume: 0,
                mute: false,
                dim: false,
                meter: 0.0,
                peak: 0.0,
            },
            VolumeOut {
                name: "HP 2".into(),
                volume: 0,
                mute: false,
                dim: false,
                meter: 0.0,
                peak: 0.0,
            },
            VolumeOut {
                name: "HP 3".into(),
                volume: 0,
                mute: false,
                dim: false,
                meter: 0.0,
                peak: 0.0,
            },
            VolumeOut {
                name: "HP 4".into(),
                volume: 0,
                mute: false,
                dim: false,
                meter: 0.0,
                peak: 0.0,
            },
            VolumeOut {
                name: "Line Out".into(),
                volume: 0,
                mute: false,
                dim: false,
                meter: 0.0,
                peak: 0.0,
            },
        ];

        let (sources, dests, patch) = load_full_routing();

        Self {
            current_preset: 0,
            power_on: true,
            oven: false,
            locked: true,
            sample_rate_idx: 2,
            sync_source_idx: 0,
            brightness: 180,
            usb_mode: 0,
            preamps,
            adat,
            spdif,
            usb_play,
            focused_mixer: 0,
            mixers,
            volumes,
            source_groups: sources,
            dest_groups: dests,
            patch,
            peaks_meters: [0; N_PEAKS],
            peaks_preamp: [0; 12],
            peaks_adat: [0; 16],
            peaks_spdif: [0; 2],
            cpu_load: 0,
            monitor_trim: 0,
            line_out_trim: 0,
            adc_trim: 0,
            afx_order: [0; 4],
            mic_models: vec![
                "None".into(),
                "U87".into(),
                "SM57".into(),
                "C414".into(),
                "RE20".into(),
                "MD421".into(),
            ],
        }
    }
}

fn load_full_routing() -> (
    Vec<RoutingGroup>,
    Vec<RoutingGroup>,
    Vec<Vec<PatchAssignment>>,
) {
    let text = include_str!("../../../devices/discrete4/routing_groups.json");
    let mut all_groups = vec![];
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
        if let Some(groups) = v.get("groups").and_then(serde_json::Value::as_array) {
            for g in groups {
                let gid = g["group_id"].as_str().unwrap_or("").to_string();
                let gname = g["group_name"].as_str().unwrap_or("").to_string();
                let chs: Vec<RoutingChannel> = g
                    .get("channels")
                    .and_then(|c| c.as_array())
                    .map(|arr| {
                        arr.iter()
                            .map(|ch| RoutingChannel {
                                name: ch["name"].as_str().unwrap_or("").to_string(),
                                uniqueid: ch["uniqueid"].as_str().unwrap_or("").to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                all_groups.push(RoutingGroup {
                    group_id: gid,
                    group_name: gname,
                    channels: chs,
                });
            }
        }
    }

    let source_ids = [
        "PREAMP0",
        "COM_PLAY0",
        "ADAT_IN0",
        "SPDIF_IN0",
        "AFX_OUT0",
        "MIXER_OUT0",
        "MIXER_OUT1",
        "MIXER_OUT2",
        "MIXER_OUT3",
        "MUTE0",
        "OSCILLATOR0",
        "PREAMP_EMULATED0",
    ];
    let dest_ids = [
        "LINE_OUT0",
        "HEADPHONES0",
        "HEADPHONES1",
        "HEADPHONES2",
        "HEADPHONES3",
        "MONITOR0",
        "COM_REC0",
        "ADAT_OUT0",
        "SPDIF_OUT0",
        "AFX_IN0",
        "MIXER_IN0",
        "MIXER_IN1",
        "MIXER_IN2",
        "MIXER_IN3",
    ];

    let sources: Vec<_> = source_ids
        .iter()
        .filter_map(|id| all_groups.iter().find(|g| g.group_id == *id).cloned())
        .collect();
    let dests: Vec<_> = dest_ids
        .iter()
        .filter_map(|id| all_groups.iter().find(|g| g.group_id == *id).cloned())
        .collect();

    let patch = dests
        .iter()
        .map(|g| vec![PatchAssignment::default(); g.channels.len()])
        .collect();

    (sources, dests, patch)
}

impl DeviceState {
    pub fn apply_decoded_status(
        &mut self,
        decoded: &std::collections::BTreeMap<String, ac_schema::bitpack::Value>,
    ) {
        use ac_schema::bitpack::Value;

        let scalar = |name: &str| decoded.get(name).and_then(Value::as_u64).map(|v| v as u8);
        if let Some(value) = scalar("current_preset") {
            self.current_preset = value;
        }
        if let Some(value) = scalar("power_on") {
            self.power_on = value != 0;
        }
        if let Some(value) = scalar("oven") {
            self.oven = value != 0;
        }
        if let Some(value) = scalar("locked") {
            self.locked = value != 0;
        }
        if let Some(value) = scalar("usb_mode") {
            self.usb_mode = value;
        }
        if let Some(value) = scalar("base_index") {
            self.sample_rate_idx = value;
        }
        if let Some(value) = scalar("sync_source") {
            self.sync_source_idx = value;
        }
        if let Some(value) = scalar("brightness") {
            self.brightness = value;
        }
        if let Some(value) = scalar("adc_trim") {
            self.adc_trim = value;
        }
        if let Some(value) = scalar("monitor_trim") {
            self.monitor_trim = value;
        }
        if let Some(value) = scalar("line_out_trim") {
            self.line_out_trim = value;
        }

        if let Some(Value::Array(gains)) = decoded.get("preamp_gains") {
            for (preamp, gain) in self.preamps.iter_mut().zip(gains) {
                if let Some(raw) = gain.as_i64() {
                    preamp.gain_raw = raw as i8;
                }
            }
        }
        if let Some(Value::Array(gains)) = decoded.get("adat_gains") {
            for (channel, gain) in self.adat.iter_mut().zip(gains) {
                if let Some(raw) = gain.as_i64() {
                    channel.gain_raw = raw as i8;
                }
            }
        }
        if let Some(Value::Array(gains)) = decoded.get("spdif_gains") {
            for (channel, gain) in self.spdif.iter_mut().zip(gains) {
                if let Some(raw) = gain.as_i64() {
                    channel.gain_raw = raw as i8;
                }
            }
        }
        if let Some(Value::Array(preamps)) = decoded.get("preamps") {
            for (preamp, value) in self.preamps.iter_mut().zip(preamps) {
                let Value::Object(fields) = value else {
                    continue;
                };
                if let Some(value) = fields.get("type").and_then(Value::as_u64) {
                    preamp.pre_type = value as u8;
                }
                if let Some(value) = fields.get("phantom").and_then(Value::as_u64) {
                    preamp.phantom = value != 0;
                }
                if let Some(value) = fields.get("hpf").and_then(Value::as_u64) {
                    preamp.hpf = value != 0;
                }
                if let Some(value) = fields.get("phase_inv").and_then(Value::as_u64) {
                    preamp.phase_inv = value != 0;
                }
            }
        }
        if let Some(Value::Array(volumes)) = decoded.get("volumes") {
            for (output, value) in self.volumes.iter_mut().zip(volumes) {
                let Value::Object(fields) = value else {
                    continue;
                };
                if let Some(value) = fields.get("volume").and_then(Value::as_u64) {
                    output.volume = value as u8;
                }
                if let Some(value) = fields.get("mute").and_then(Value::as_u64) {
                    output.mute = value != 0;
                }
                if let Some(value) = fields.get("dim_on").and_then(Value::as_u64) {
                    output.dim = value != 0;
                }
            }
        }
        if let Some(Value::Array(peaks)) = decoded.get("peaks_preamp") {
            for (target, value) in self.peaks_preamp.iter_mut().zip(peaks) {
                *target = value.as_u64().unwrap_or(0) as u8;
            }
            // Stock PM_CONFIG PREAMP reads the first four attenuation values,
            // one per preamp. These are neither RGB triples nor amplitude/255.
            for (preamp, value) in self.preamps.iter_mut().zip(peaks) {
                preamp.meter = stock_peak_position(value.as_u64().unwrap_or(60));
                preamp.peak = preamp.meter;
            }
        }
        if let Some(Value::Array(peaks)) = decoded.get("peaks_adat") {
            for (target, value) in self.peaks_adat.iter_mut().zip(peaks) {
                *target = value.as_u64().unwrap_or(0) as u8;
            }
        }
        if let Some(Value::Array(peaks)) = decoded.get("peaks_spdif") {
            for (target, value) in self.peaks_spdif.iter_mut().zip(peaks) {
                *target = value.as_u64().unwrap_or(0) as u8;
            }
            // Stock Discrete4 maps digital meters through a dynamic bank.
            // Preserve these bytes; do not invent physical channel identities.
        }
    }
}

pub(crate) fn stock_peak_position(attenuation: u64) -> f32 {
    1.0 - attenuation.min(60) as f32 / 60.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_meter_vectors_and_preamp_channel_identity() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/stock_workflows_1.9.22.json"
        ))
        .unwrap();
        for (raw, expected) in fixture["meter_positions_0_to_255"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            assert!(
                (f64::from(stock_peak_position(raw as u64)) - expected.as_f64().unwrap()).abs()
                    < 1e-6
            );
        }
        let mut state = DeviceState::default();
        let decoded = BTreeMap::from([(
            "peaks_preamp".into(),
            Value::Array(
                [0, 10, 30, 96, 1, 2, 3, 4, 5, 6, 7, 8]
                    .into_iter()
                    .map(Value::UInt)
                    .collect(),
            ),
        )]);
        state.apply_decoded_status(&decoded);
        for (p, raw) in state.preamps.iter().zip([0, 10, 30, 96]) {
            assert_eq!(p.meter, stock_peak_position(raw));
            assert_eq!(p.peak, p.meter);
        }
        assert_eq!(state.preamps[3].meter, 0.0);
    }
    use ac_schema::bitpack::Value;
    use std::collections::BTreeMap;

    fn object(values: &[(&str, Value)]) -> Value {
        Value::Object(
            values
                .iter()
                .map(|(name, value)| ((*name).to_string(), value.clone()))
                .collect(),
        )
    }

    #[test]
    fn decoded_cyclic_state_updates_nested_schema_fields_without_hardcoded_offsets() {
        let mut state = DeviceState::default();
        let mut decoded = BTreeMap::new();
        decoded.insert("usb_mode".into(), Value::UInt(1));
        decoded.insert("locked".into(), Value::UInt(0));
        decoded.insert("brightness".into(), Value::UInt(77));
        decoded.insert("monitor_trim".into(), Value::UInt(5));
        decoded.insert("line_out_trim".into(), Value::UInt(6));
        decoded.insert("adc_trim".into(), Value::UInt(4));
        decoded.insert(
            "preamp_gains".into(),
            Value::Array(vec![
                Value::Int(4),
                Value::Int(8),
                Value::Int(12),
                Value::Int(16),
            ]),
        );
        decoded.insert(
            "adat_gains".into(),
            Value::Array(
                (0..N_ADAT)
                    .map(|index| Value::Int(index as i64 - 4))
                    .collect(),
            ),
        );
        decoded.insert(
            "spdif_gains".into(),
            Value::Array(vec![Value::Int(-3), Value::Int(7)]),
        );
        decoded.insert(
            "peaks_adat".into(),
            Value::Array((1..=16).map(Value::UInt).collect()),
        );
        decoded.insert(
            "peaks_spdif".into(),
            Value::Array(vec![Value::UInt(64), Value::UInt(128)]),
        );
        decoded.insert(
            "preamps".into(),
            Value::Array(vec![
                object(&[
                    ("type", Value::UInt(2)),
                    ("phantom", Value::UInt(1)),
                    ("hpf", Value::UInt(1)),
                    ("phase_inv", Value::UInt(0)),
                ]),
                object(&[
                    ("type", Value::UInt(1)),
                    ("phantom", Value::UInt(0)),
                    ("hpf", Value::UInt(0)),
                    ("phase_inv", Value::UInt(1)),
                ]),
                object(&[
                    ("type", Value::UInt(0)),
                    ("phantom", Value::UInt(0)),
                    ("hpf", Value::UInt(0)),
                    ("phase_inv", Value::UInt(0)),
                ]),
                object(&[
                    ("type", Value::UInt(0)),
                    ("phantom", Value::UInt(0)),
                    ("hpf", Value::UInt(0)),
                    ("phase_inv", Value::UInt(0)),
                ]),
            ]),
        );
        decoded.insert(
            "volumes".into(),
            Value::Array(vec![
                object(&[
                    ("volume", Value::UInt(201)),
                    ("mute", Value::UInt(1)),
                    ("dim_on", Value::UInt(1))
                ]);
                N_VOLUMES
            ]),
        );

        state.apply_decoded_status(&decoded);

        assert_eq!(state.usb_mode, 1);
        assert!(!state.locked);
        assert_eq!(state.brightness, 77);
        assert_eq!(state.monitor_trim, 5);
        assert_eq!(state.line_out_trim, 6);
        assert_eq!(state.adc_trim, 4);
        assert_eq!(state.preamps[0].gain_raw, 4);
        assert_eq!(state.adat[0].gain_raw, -4);
        assert_eq!(state.adat[7].gain_raw, 3);
        assert_eq!(state.spdif[0].gain_raw, -3);
        assert_eq!(state.spdif[1].gain_raw, 7);
        assert_eq!(state.peaks_adat[0], 1);
        assert_eq!(state.peaks_adat[15], 16);
        assert_eq!(state.adat[0].meter, 0.0);
        assert_eq!(state.adat[0].peak, 0.0);
        assert_eq!(state.spdif[0].meter, 0.0);
        assert_eq!(state.spdif[1].meter, 0.0);
        assert_eq!(state.preamps[0].pre_type, 2);
        assert!(state.preamps[0].phantom);
        assert!(state.preamps[0].hpf);
        assert_eq!(state.volumes[0].volume, 201);
        assert!(state.volumes[0].mute);
        assert!(state.volumes[0].dim);
    }

    #[test]
    fn default_native_state_contains_no_fake_meter_or_afx_activity() {
        let state = DeviceState::default();

        assert!(state
            .adat
            .iter()
            .all(|channel| channel.gain_raw == 0 && channel.meter == 0.0 && channel.peak == 0.0));
        assert!(state
            .usb_play
            .iter()
            .all(|channel| channel.gain_raw == 0 && channel.meter == 0.0 && channel.peak == 0.0));
        assert!(state
            .mixers
            .iter()
            .flat_map(|mixer| &mixer.sends)
            .all(|send| send.level == 0 && send.pan == 32 && !send.mute && !send.solo));
        // AFX GET data has no default-filled native model.
        let read = ac_ipc::ReadHydration::default();
        assert!(read.afx_strips.is_empty());
        assert!(read.afx_configs.is_empty());
        assert_eq!(state.cpu_load, 0);
    }

    #[test]
    fn packaged_state_embeds_all_authoritative_routing_groups() {
        let (sources, destinations, patch) = load_full_routing();

        assert_eq!(sources.len(), 12);
        assert_eq!(destinations.len(), 14);
        assert_eq!(patch.len(), destinations.len());
        assert_eq!(
            sources
                .iter()
                .find(|group| group.group_id == "COM_PLAY0")
                .unwrap()
                .channels
                .len(),
            16
        );
        assert_eq!(
            destinations
                .iter()
                .find(|group| group.group_id == "MIXER_IN0")
                .unwrap()
                .channels
                .len(),
            32
        );
    }
}
