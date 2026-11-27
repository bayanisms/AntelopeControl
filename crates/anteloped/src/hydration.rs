//! GET-only hydration over injected, single-owner I/O. Automatic startup uses
//! the bounded subset verified by the archived 2026-10-20 hardware survey.

use ac_device::{afx_config::ConfigPage, run_read_only_query, GetError, QualificationIo};
use ac_ipc::{
    AfxInstanceCount, AfxSlotIdentity, DawModeReadback, MicEmulationRecord, MixerRecord,
    ReadHydration, ReverbReturn, RoutingSource, TrimConfig, TrimLevel,
};
use ac_proto::Protocol;
use ac_schema::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Bounded, typed addresses; there is no arbitrary request/SET escape hatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadTarget {
    Mixer(u8),
    Routing(u8),
    StereoLinks(LinkGroup),
    ReverbConfig,
    ReverbReturns,
    ReverbSends,
    MicEmulations,
    TrimConfigs,
    PanningLaw,
    DawMode,
    FeatureMask,
    AfxOrder,
    AfxStrip(u8),
    AfxAvailable,
    AfxRemainingFeatured,
    AfxConfig {
        type_id: u8,
        instance: u8,
    },
    /// Offline/candidate bulk read; never added to automatic startup policy.
    LoadedAfxConfigs {
        type_id: u8,
        part: u8,
    },
    /// One verified GET, retaining configs only for observed loaded instances.
    LoadedReelConfigs,
}

/// Exact schema families. Counts are wire records, not inferred physical pairs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkGroup {
    Preamps,
    Adats,
    Spdifs,
    Mixer,
    Afx,
}
impl LinkGroup {
    pub fn name(self) -> &'static str {
        match self {
            Self::Preamps => "preamps",
            Self::Adats => "adats",
            Self::Spdifs => "spdifs",
            Self::Mixer => "mixer",
            Self::Afx => "afx",
        }
    }
    fn count(self) -> usize {
        match self {
            Self::Preamps => 2,
            Self::Adats => 8,
            Self::Spdifs => 1,
            Self::Mixer => 64,
            Self::Afx => 18,
        }
    }
}

#[derive(Debug)]
pub enum HydrationError {
    InvalidBatch(String),
    Transport(String),
}

#[derive(Debug)]
pub struct AfxConfigPlan {
    pub targets: Vec<ReadTarget>,
    /// Exact loaded identities that cannot use the bounded bulk reader.
    pub deferred: BTreeMap<String, String>,
}

/// Build a bounded candidate plan from the current rack, deduplicating shared
/// instances/pages. Planning has no I/O and grants no startup/transport approval.
pub fn plan_loaded_afx_configs(state: &ReadHydration, epoch: u64) -> Result<AfxConfigPlan, String> {
    if epoch == 0 || state.device_epoch != epoch {
        return Err("AFX config plan requires current-epoch rack identities".into());
    }
    if state
        .afx_strips
        .iter()
        .any(|(strip, slots)| *strip >= 36 || slots.len() != 4)
    {
        return Err("AFX config plan requires 0..35 strips with four slots each".into());
    }
    let mut pages = BTreeSet::new();
    let mut deferred = BTreeMap::new();
    for slot in state
        .afx_strips
        .values()
        .flatten()
        .filter(|slot| slot.type_id != 0)
    {
        match ConfigPage::for_instance(slot.type_id, slot.inst) {
            Ok(page) => {
                pages.insert((slot.type_id, page.part()));
            }
            Err(error) => {
                deferred.insert(format!("afx_config#{}:{}", slot.type_id, slot.inst), error);
            }
        }
    }
    debug_assert!(pages.len() <= 47);
    Ok(AfxConfigPlan {
        targets: pages
            .into_iter()
            .map(|(type_id, part)| ReadTarget::LoadedAfxConfigs { type_id, part })
            .collect(),
        deferred,
    })
}

impl std::fmt::Display for HydrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBatch(s) | Self::Transport(s) => f.write_str(s),
        }
    }
}

impl ReadTarget {
    pub fn key(&self) -> String {
        match self {
            Self::Mixer(i) => format!("get_mixer#{i}"),
            Self::Routing(i) => format!("get_routing#{i}"),
            Self::StereoLinks(group) => format!("get_{}_links", group.name()),
            Self::ReverbConfig => "get_reverb_config".into(),
            Self::ReverbReturns => "get_reverb_returns".into(),
            Self::ReverbSends => "get_reverb_sends".into(),
            Self::MicEmulations => "get_mic_emulations".into(),
            Self::TrimConfigs => "get_trim_configs".into(),
            Self::PanningLaw => "get_panning_law".into(),
            Self::DawMode => "get_daw_mode".into(),
            Self::FeatureMask => "get_feature_mask".into(),
            Self::AfxOrder => "get_afx_order".into(),
            Self::AfxStrip(i) => format!("get_afx_strip_order#{i}"),
            Self::AfxAvailable => "get_afx_available_instances".into(),
            Self::AfxRemainingFeatured => "get_afx_remaining_featured_instances".into(),
            Self::AfxConfig { type_id, instance } => format!("afx_config#{type_id}:{instance}"),
            Self::LoadedAfxConfigs { type_id, part } => format!("afx_config_page#{type_id}:{part}"),
            Self::LoadedReelConfigs => "get_reel_to_reel_conf".into(),
        }
    }

    fn request(&self, protocol: &Protocol) -> Result<(String, Option<u8>), String> {
        let (name, address) = match self {
            Self::Mixer(i) if *i < 4 => ("get_mixer".into(), Some(*i)),
            Self::Routing(i) if *i < 14 => ("get_routing".into(), Some(*i)),
            Self::StereoLinks(_)
            | Self::ReverbConfig
            | Self::ReverbReturns
            | Self::ReverbSends
            | Self::MicEmulations
            | Self::TrimConfigs
            | Self::PanningLaw
            | Self::DawMode
            | Self::FeatureMask => (self.key(), None),
            Self::AfxOrder => ("get_afx_order".into(), None),
            Self::AfxStrip(i) if *i < 36 => ("get_afx_strip_order".into(), Some(*i)),
            Self::AfxAvailable => ("get_afx_available_instances".into(), None),
            Self::AfxRemainingFeatured => ("get_afx_remaining_featured_instances".into(), None),
            Self::LoadedReelConfigs => ("get_reel_to_reel_conf".into(), None),
            Self::AfxConfig { type_id, instance } => {
                let page = ConfigPage::for_instance(*type_id, *instance)?;
                page.validate_schema(protocol)?;
                (page.spec().request.into(), Some(page.ext3()))
            }
            Self::LoadedAfxConfigs { type_id, part } => {
                let page = ConfigPage::for_part(*type_id, *part)?;
                page.validate_schema(protocol)?;
                (page.spec().request.into(), Some(page.ext3()))
            }
            _ => return Err(format!("{}: address outside device scope", self.key())),
        };
        Ok((name, address))
    }

    fn invalidate(&self, state: &mut ReadHydration) {
        state.errors.remove(&self.key());
        match self {
            Self::Mixer(i) => {
                state.mixers.remove(i);
            }
            Self::Routing(i) => {
                state.routing_banks.remove(i);
            }
            Self::StereoLinks(group) => {
                state.stereo_links.remove(group.name());
            }
            Self::ReverbConfig => state.reverb_config = None,
            Self::ReverbReturns => state.reverb_returns = None,
            Self::ReverbSends => state.reverb_sends = None,
            Self::MicEmulations => state.mic_emulations = None,
            Self::TrimConfigs => state.trim_configs = None,
            Self::PanningLaw => state.panning_law = None,
            Self::DawMode => state.daw_mode = None,
            Self::FeatureMask => {
                state.feature_mask = None;
                state.afx_limits = None;
            }
            Self::AfxOrder => {
                state.afx_strips.clear();
                state.afx_configs.clear();
                state.afx_addressed.clear();
                state.afx_bulk_unverified = true;
            }
            Self::AfxStrip(i) => {
                state.afx_strips.remove(i);
                state.afx_addressed.remove(i);
                let loaded: BTreeSet<_> = state
                    .afx_strips
                    .values()
                    .flatten()
                    .filter(|slot| slot.type_id == 3 && slot.inst <= 1)
                    .map(|slot| format!("3#{}", slot.inst))
                    .collect();
                state
                    .afx_configs
                    .retain(|key, _| !key.starts_with("3#") || loaded.contains(key));
            }
            Self::AfxAvailable => state.afx_available = None,
            Self::AfxRemainingFeatured => state.afx_remaining_featured = None,
            Self::AfxConfig { type_id, instance } => {
                state.afx_configs.remove(&format!("{type_id}#{instance}"));
            }
            Self::LoadedAfxConfigs { type_id, part } => {
                let page = ConfigPage::for_part(*type_id, *part).expect("validated page");
                let prefix = format!("{type_id}#");
                state.afx_configs.retain(|key, _| {
                    !key.strip_prefix(&prefix)
                        .and_then(|instance| instance.parse::<u8>().ok())
                        .is_some_and(|instance| page.contains(instance))
                });
            }
            Self::LoadedReelConfigs => state.afx_configs.retain(|key, _| !key.starts_with("46#")),
        }
    }

    fn store(&self, state: &mut ReadHydration, value: Value) -> Result<(), String> {
        // Routing is an object containing a counted array, unlike mixer/AFX.
        // Match the payload bank as well as the response header before storing.
        if let Self::Routing(bank) = self {
            let r = object(&value)?;
            if byte(r, "bank_idx")? != *bank {
                return Err("routing payload bank does not match requested bank".into());
            }
            let Some(Value::Array(records)) = r.get("bank_configs") else {
                return Err("routing bank_configs must be an array".into());
            };
            require_count(records, 64)?;
            let entries = records
                .iter()
                .map(|record| {
                    let r = object(record)?;
                    Ok(RoutingSource {
                        in_periph_id: byte(r, "in_periph_id")?,
                        in_chann: byte(r, "in_chann")?,
                    })
                })
                .collect::<Result<_, String>>()?;
            state.routing_banks.insert(*bank, entries);
            return Ok(());
        }
        if let Self::ReverbConfig = self {
            let fields = object(&value)?;
            if byte(fields, "mixer_id")? != 0 {
                return Err("unverified reverb config mixer_id (expected 0)".into());
            }
            let mut config = BTreeMap::new();
            for key in [
                "mixer_id",
                "room_size",
                "color",
                "predelay",
                "density",
                "early_ref_gain",
                "late_ref_delay",
                "richness",
                "reverb_time",
                "reverb_level",
                "on",
            ] {
                config.insert(
                    key.into(),
                    if key == "on" {
                        bounded(fields, key, 1)?
                    } else {
                        byte(fields, key)?
                    },
                );
            }
            state.reverb_config = Some(config);
            return Ok(());
        }
        match self {
            Self::PanningLaw => {
                state.panning_law = Some(byte(object(&value)?, "panning")?);
                return Ok(());
            }
            Self::DawMode => {
                let fields = object(&value)?;
                let word = |key| {
                    fields
                        .get(key)
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| format!("{key} missing/outside uint32"))
                };
                state.daw_mode = Some(DawModeReadback {
                    enabled: word("enabled")?,
                    split_point: word("split_point")?,
                });
                return Ok(());
            }
            Self::FeatureMask => {
                let fields = object(&value)?;
                let Some(Value::Array(bytes)) = fields.get("payload") else {
                    return Err("feature payload must be an array".into());
                };
                require_count(bytes, 200)?;
                let payload = bytes
                    .iter()
                    .map(|value| {
                        value
                            .as_u64()
                            .and_then(|n| u8::try_from(n).ok())
                            .ok_or_else(|| "feature payload byte outside 0..=255".to_string())
                    })
                    .collect::<Result<Vec<u8>, _>>()?;
                state.afx_limits = Some(ac_device::feature_mask::afx_limits(&payload)?);
                state.feature_mask = Some(payload);
                return Ok(());
            }
            _ => {}
        }
        let records = match value {
            Value::Array(records) => records,
            _ => return Err("expected schema-counted records".into()),
        };
        match self {
            Self::Routing(_)
            | Self::ReverbConfig
            | Self::PanningLaw
            | Self::DawMode
            | Self::FeatureMask => unreachable!("handled object response above"),
            Self::MicEmulations => {
                require_count(&records, 4)?;
                let records = records
                    .iter()
                    .map(|r| {
                        let fields = object(r)?;
                        Ok(MicEmulationRecord {
                            target: byte(fields, "target")?,
                            emu_model: byte(fields, "emu_model")?,
                            ch_swap: byte(fields, "ch_swap")?,
                            pattern: byte(fields, "pattern")?,
                        })
                    })
                    .collect::<Result<_, String>>()?;
                state.mic_emulations = Some(records);
            }
            Self::TrimConfigs => {
                require_count(&records, 1)?;
                let fields = object(&records[0])?;
                let Some(Value::Array(levels)) = fields.get("levels") else {
                    return Err("trim levels must be an array".into());
                };
                require_count(levels, 4)?;
                let config = TrimConfig {
                    trim_id: byte(fields, "trim_id")?,
                    control: byte(fields, "control")?,
                    levels: levels
                        .iter()
                        .map(|level| {
                            let level = object(level)?;
                            Ok(TrimLevel {
                                whole: byte(level, "whole")?,
                                fract: byte(level, "fract")?,
                            })
                        })
                        .collect::<Result<_, String>>()?,
                };
                state.trim_configs = Some(vec![config]);
            }
            Self::StereoLinks(group) => {
                require_count(&records, group.count())?;
                let links = records
                    .iter()
                    .map(|r| Ok(bounded(object(r)?, "linked", 1)? != 0))
                    .collect::<Result<_, String>>()?;
                state.stereo_links.insert(group.name().into(), links);
            }
            Self::ReverbReturns => {
                require_count(&records, 4)?;
                let returns = records
                    .iter()
                    .map(|r| {
                        let fields = object(r)?;
                        let mute = fields
                            .get("mute")
                            .and_then(Value::as_i64)
                            .ok_or("missing mute")?;
                        if ![-1, 0].contains(&mute) {
                            return Err("signed one-bit mute must be 0 or -1".into());
                        }
                        Ok(ReverbReturn {
                            level: bounded(fields, "level", 127)?,
                            mute: mute != 0,
                        })
                    })
                    .collect::<Result<_, String>>()?;
                state.reverb_returns = Some(returns);
            }
            Self::ReverbSends => {
                require_count(&records, 33)?;
                let mut temporary = ReadHydration::default();
                Self::Mixer(0).store(&mut temporary, Value::Array(records))?;
                state.reverb_sends = temporary.mixers.remove(&0);
            }
            Self::AfxOrder => {
                require_count(&records, 36)?;
                // Live-verified on a Discrete 4 (2026-11-13): the bulk reply
                // gives each strip 16 bytes with its four slots in the first
                // eight, so input strip n is 8-byte record 2n. Only the four
                // input strips were checked; the rest are left empty until
                // they are read individually.
                const BULK_VERIFIED_STRIPS: u8 = 4;
                let mut strips = ReadHydration::default();
                for strip in 0..BULK_VERIFIED_STRIPS {
                    let source = records[usize::from(strip) * 2].clone();
                    Self::AfxStrip(strip).store(&mut strips, Value::Array(vec![source]))?;
                }
                for strip in BULK_VERIFIED_STRIPS..36 {
                    strips.afx_strips.insert(
                        strip,
                        vec![
                            ac_ipc::AfxSlotIdentity {
                                type_id: 0,
                                inst: 0
                            };
                            4
                        ],
                    );
                }
                state.afx_strips = strips.afx_strips;
                state.afx_bulk_unverified = true;
                // Replacing the map also replaces its provenance: older
                // individually addressed observations no longer describe it.
                state.afx_addressed.clear();
                state.afx_addressed.extend(0..BULK_VERIFIED_STRIPS);
            }
            Self::Mixer(i) => {
                require_count(&records, 33)?;
                let sends = records
                    .iter()
                    .map(|record| {
                        let r = object(record)?;
                        Ok(MixerRecord {
                            level: byte(r, "level")?,
                            pan: bounded(r, "pan", 63)?,
                            mute: bounded(r, "mute", 1)? != 0,
                            solo: bounded(r, "solo", 1)? != 0,
                        })
                    })
                    .collect::<Result<_, String>>()?;
                state.mixers.insert(*i, sends);
            }
            Self::AfxStrip(i) => {
                require_count(&records, 1)?;
                let Value::Array(slots) =
                    object(&records[0])?.get("slots").ok_or("missing slots")?
                else {
                    return Err("slots must be an array".into());
                };
                require_count(slots, 4)?;
                let slots = slots
                    .iter()
                    .map(|slot| {
                        let s = object(slot)?;
                        Ok(AfxSlotIdentity {
                            type_id: byte(s, "type")?,
                            inst: byte(s, "inst")?,
                        })
                    })
                    .collect::<Result<_, String>>()?;
                state.afx_strips.insert(*i, slots);
                state.afx_addressed.insert(*i);
                // Once every strip has been read by address, nothing in the
                // map still rests on the bulk reply.
                if (0..36).all(|strip| state.afx_addressed.contains(&strip)) {
                    state.afx_bulk_unverified = false;
                }
            }
            Self::AfxAvailable | Self::AfxRemainingFeatured => {
                let featured = matches!(self, Self::AfxRemainingFeatured);
                require_count(&records, if featured { 91 } else { 90 })?;
                let counts = records
                    .iter()
                    .map(|record| {
                        let r = object(record)?;
                        let n = r
                            .get("inst_count")
                            .and_then(Value::as_i64)
                            .ok_or("missing inst_count")?;
                        let range = if featured { -128..=127 } else { 0..=255 };
                        if !range.contains(&n) {
                            return Err("instance count outside schema range".into());
                        }
                        Ok(AfxInstanceCount {
                            type_id: byte(r, "type_id")?,
                            count: n as i16,
                        })
                    })
                    .collect::<Result<_, String>>()?;
                if featured {
                    state.afx_remaining_featured = Some(counts);
                } else {
                    state.afx_available = Some(counts);
                }
            }
            Self::AfxConfig { type_id, instance } => {
                let page = ConfigPage::for_instance(*type_id, *instance)?;
                let fields = page.record(&records, *instance)?;
                state.afx_configs.insert(
                    format!("{type_id}#{instance}"),
                    fields
                        .iter()
                        .map(|(k, v)| (k.clone(), json_value(v)))
                        .collect(),
                );
            }
            Self::LoadedAfxConfigs { .. } | Self::LoadedReelConfigs => {
                let (type_id, part) = match self {
                    Self::LoadedAfxConfigs { type_id, part } => (*type_id, *part),
                    Self::LoadedReelConfigs => (46, 0),
                    _ => unreachable!(),
                };
                let page = ConfigPage::for_part(type_id, part)?;
                require_count(&records, usize::from(page.spec().records))?;
                if state
                    .afx_strips
                    .values()
                    .flatten()
                    .any(|slot| slot.type_id == type_id && slot.inst >= page.spec().max_instances)
                {
                    return Err("loaded AFX instance outside the stock config layout".into());
                }
                let instances: BTreeSet<_> = state
                    .afx_strips
                    .values()
                    .flatten()
                    .filter(|slot| slot.type_id == type_id && page.contains(slot.inst))
                    .map(|slot| slot.inst)
                    .collect();
                let mut configs = BTreeMap::new();
                for instance in instances {
                    let fields = page.record(&records, instance)?;
                    configs.insert(
                        format!("{type_id}#{instance}"),
                        fields
                            .iter()
                            .map(|(key, value)| (key.clone(), json_value(value)))
                            .collect(),
                    );
                }
                state.afx_configs.extend(configs);
            }
        }
        Ok(())
    }
}

/// Sequential batch, one bounded GET per target, no retries or wake commands.
/// Failed targets lose authority; unrelated successful targets remain usable.
/// Invalid batches are rejected in full before any transport call.
pub fn hydrate_read_domains<I: QualificationIo>(
    io: &mut I,
    protocol: &mut Protocol,
    state: &mut ReadHydration,
    device_epoch: u64,
    targets: &[ReadTarget],
    timeout: Duration,
) -> Result<(), HydrationError> {
    if device_epoch == 0
        || targets.is_empty()
        || targets.len() > 48
        || timeout.is_zero()
        || timeout > Duration::from_secs(2)
    {
        return Err(HydrationError::InvalidBatch(
            "hydration requires a nonzero epoch, 1..=48 targets, and a timeout in (0, 2s]".into(),
        ));
    }
    let mut keys = BTreeSet::new();
    let requests = targets
        .iter()
        .map(|target| {
            if !keys.insert(target.key()) {
                return Err("duplicate hydration target".into());
            }
            target.request(protocol)
        })
        .collect::<Result<Vec<_>, String>>()
        .map_err(HydrationError::InvalidBatch)?;
    if state.device_epoch != device_epoch {
        *state = ReadHydration {
            device_epoch,
            ..ReadHydration::default()
        };
    }
    for (target, (name, address)) in targets.iter().zip(requests) {
        target.invalidate(state);
        let result = match run_read_only_query(io, protocol, &name, address, timeout) {
            Ok(reply) => target.store(state, reply.value),
            Err(error @ (GetError::Hid(_) | GetError::ShortWrite { .. })) => {
                *state = ReadHydration {
                    device_epoch,
                    ..ReadHydration::default()
                };
                return Err(HydrationError::Transport(error.to_string()));
            }
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = result {
            state.errors.insert(target.key(), error);
        }
    }
    Ok(())
}

fn require_count(items: &[Value], expected: usize) -> Result<(), String> {
    if items.len() == expected {
        Ok(())
    } else {
        Err(format!("expected {expected} records, got {}", items.len()))
    }
}

fn object(value: &Value) -> Result<&BTreeMap<String, Value>, String> {
    match value {
        Value::Object(v) => Ok(v),
        _ => Err("expected record object".into()),
    }
}

fn byte(fields: &BTreeMap<String, Value>, key: &str) -> Result<u8, String> {
    bounded(fields, key, 255)
}

fn bounded(fields: &BTreeMap<String, Value>, key: &str, max: u64) -> Result<u8, String> {
    fields
        .get(key)
        .and_then(Value::as_u64)
        .filter(|n| *n <= max)
        .map(|n| n as u8)
        .ok_or_else(|| format!("{key} missing/outside 0..={max}"))
}

fn json_value(value: &Value) -> serde_json::Value {
    match value {
        Value::UInt(n) => (*n).into(),
        Value::Int(n) => (*n).into(),
        Value::Float(n) => (*n).into(),
        Value::Array(items) => items.iter().map(json_value).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| (k.clone(), json_value(v)))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_rack_replacement_invalidates_older_individually_addressed_provenance() {
        let mut state = ReadHydration {
            device_epoch: 7,
            afx_addressed: (0..36).collect(),
            ..Default::default()
        };
        let slot = Value::Object(BTreeMap::from([
            ("type".into(), Value::UInt(0)),
            ("inst".into(), Value::UInt(0)),
        ]));
        let record = Value::Object(BTreeMap::from([(
            "slots".into(),
            Value::Array(vec![slot.clone(); 4]),
        )]));
        let typed = |type_id: u64| {
            let mut slots = vec![slot.clone(); 4];
            slots[0] = Value::Object(BTreeMap::from([
                ("type".into(), Value::UInt(type_id)),
                ("inst".into(), Value::UInt(0)),
            ]));
            Value::Object(BTreeMap::from([("slots".into(), Value::Array(slots))]))
        };
        // Bulk layout: strip n sits at 8-byte record 2n.
        let mut bulk = vec![record.clone(); 36];
        bulk[8] = typed(9);
        for strip in 0..4u64 {
            bulk[strip as usize * 2] = typed(5 + strip);
        }
        ReadTarget::AfxOrder
            .store(&mut state, Value::Array(bulk))
            .unwrap();
        assert_eq!(
            state.afx_addressed,
            std::collections::BTreeSet::from([0, 1, 2, 3])
        );
        assert!(state.afx_bulk_unverified);
        for strip in 0..4u8 {
            assert_eq!(
                u64::from(state.afx_strips[&strip][0].type_id),
                5 + u64::from(strip)
            );
        }
        assert_eq!(state.afx_strips.len(), 36);
        // Record 8 would be strip 4 under either layout guess; it stays blank.
        assert!((4..36u8).all(|strip| state.afx_strips[&strip].iter().all(|s| s.type_id == 0)));
        ReadTarget::AfxStrip(5)
            .store(&mut state, Value::Array(vec![record.clone()]))
            .unwrap();
        assert_eq!(
            state.afx_addressed,
            std::collections::BTreeSet::from([0, 1, 2, 3, 5])
        );
        assert!(state.afx_bulk_unverified);
        // Reading every remaining strip by address retires the bulk caveat.
        for strip in 4..36u8 {
            ReadTarget::AfxStrip(strip)
                .store(&mut state, Value::Array(vec![record.clone()]))
                .unwrap();
        }
        assert!(!state.afx_bulk_unverified);
    }
    use ac_device::HidError;
    use ac_proto::{decode_packet, Packet};
    use std::collections::VecDeque;
    use std::path::PathBuf;

    fn protocol() -> Protocol {
        Protocol::load(schema()).unwrap()
    }

    fn afx_vectors() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_config_reads_1.9.22.json"
        ))
        .unwrap()
    }

    #[test]
    fn loaded_config_plan_deduplicates_pages_and_explains_unsupported_identities() {
        let mut state = ReadHydration {
            device_epoch: 7,
            ..Default::default()
        };
        for (strip, identities) in [
            (0, [(1, 0), (1, 8), (1, 15), (2, 15)]),
            (35, [(2, 15), (3, 0), (77, 0), (255, 0)]),
        ] {
            state.afx_strips.insert(
                strip,
                identities
                    .into_iter()
                    .map(|(type_id, inst)| AfxSlotIdentity { type_id, inst })
                    .collect(),
            );
        }
        let plan = plan_loaded_afx_configs(&state, 7).unwrap();
        assert_eq!(plan.targets.len(), 3);
        assert_eq!(
            plan.targets.iter().map(ReadTarget::key).collect::<Vec<_>>(),
            [
                "afx_config_page#1:0",
                "afx_config_page#1:1",
                "afx_config_page#2:0"
            ]
        );
        assert_eq!(plan.deferred.len(), 3);
        assert!(plan.deferred["afx_config#3:0"].contains("indexed"));
        assert!(plan.deferred["afx_config#77:0"].contains("304"));
        assert!(plan_loaded_afx_configs(&state, 6).is_err());
        assert!(plan_loaded_afx_configs(&state, 0).is_err());
        state.afx_strips.get_mut(&0).unwrap().pop();
        assert!(plan_loaded_afx_configs(&state, 7).is_err());
    }

    #[test]
    fn all_supported_config_pages_replay_once_and_retain_only_loaded_instances() {
        let fixture = afx_vectors();
        let mut io = FakeIo::default();
        let mut identities = Vec::new();
        for example in fixture["synthetic_examples"].as_array().unwrap() {
            let type_id = example["type_id"].as_u64().unwrap() as u8;
            let part = example["part"].as_u64().unwrap() as u8;
            let page = ConfigPage::for_part(type_id, part).unwrap();
            let raw = hex::decode(example["response_hex"].as_str().unwrap()).unwrap();
            io.bodies.insert((7, page.ext3()), raw[16..].to_vec());
            for instance in example["loaded_instances"].as_array().unwrap() {
                identities.push(AfxSlotIdentity {
                    type_id,
                    inst: instance.as_u64().unwrap() as u8,
                });
            }
        }
        let expected = identities.len();
        while !identities.len().is_multiple_of(4) {
            identities.push(AfxSlotIdentity {
                type_id: 0,
                inst: 0,
            });
        }
        let mut state = ReadHydration {
            device_epoch: 7,
            ..Default::default()
        };
        for (strip, slots) in identities.chunks(4).enumerate() {
            state.afx_strips.insert(strip as u8, slots.to_vec());
        }
        let plan = plan_loaded_afx_configs(&state, 7).unwrap();
        assert!(plan.deferred.is_empty());
        run(&mut io, &mut state, 7, &plan.targets);
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        assert_eq!(io.writes.len(), 47);
        assert_eq!(state.afx_configs.len(), expected);
        assert_eq!(state.afx_configs["1#15"]["biquads"][0]["gain"], -16);
        assert_eq!(state.afx_configs["2#15"]["attack"], 17);
        assert!(!state.afx_configs.contains_key("2#1"));
        // A failed high-page refresh clears only that page's old values.
        io.bodies.remove(&(7, 1));
        run(
            &mut io,
            &mut state,
            7,
            &[ReadTarget::LoadedAfxConfigs {
                type_id: 1,
                part: 1,
            }],
        );
        assert!(!state.afx_configs.contains_key("1#15"));
        assert!(!state.afx_configs.contains_key("1#8"));
        assert!(state.afx_configs.contains_key("1#0"));
        assert!(state.afx_configs.contains_key("2#15"));
        assert!(state.errors["afx_config_page#1:1"].contains("timeout"));
        // A new epoch cannot retain an old rack or configuration authority.
        io.bodies.insert((4, 0), vec![0; 66]);
        run(&mut io, &mut state, 8, &[ReadTarget::Mixer(0)]);
        assert!(state.afx_strips.is_empty() && state.afx_configs.is_empty());
    }

    #[test]
    fn indexed_oversized_and_bad_config_addresses_are_refused_before_any_io() {
        for target in [
            ReadTarget::AfxConfig {
                type_id: 3,
                instance: 0,
            },
            ReadTarget::AfxConfig {
                type_id: 4,
                instance: 0,
            },
            ReadTarget::AfxConfig {
                type_id: 63,
                instance: 0,
            },
            ReadTarget::AfxConfig {
                type_id: 77,
                instance: 0,
            },
            ReadTarget::AfxConfig {
                type_id: 1,
                instance: 16,
            },
            ReadTarget::LoadedAfxConfigs {
                type_id: 1,
                part: 2,
            },
        ] {
            let mut io = FakeIo::default();
            let mut state = ReadHydration {
                device_epoch: 9,
                ..Default::default()
            };
            assert!(hydrate_read_domains(
                &mut io,
                &mut protocol(),
                &mut state,
                10,
                &[target],
                Duration::from_millis(2)
            )
            .is_err());
            assert!(io.writes.is_empty());
            assert_eq!(state.device_epoch, 9);
        }
    }
    fn schema() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../devices/discrete4/report_format.json")
    }

    #[derive(Default)]
    struct FakeIo {
        bodies: BTreeMap<(u8, u8), Vec<u8>>,
        input: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl QualificationIo for FakeIo {
        fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
            assert!(self.input.is_empty(), "requests must be single-flight");
            let Packet::Get { ext2, ext3, .. } = decode_packet(report).unwrap() else {
                panic!("hydration attempted a non-GET report")
            };
            self.writes.push(report.to_vec());
            if let Some(body) = self.bodies.get(&(ext2, ext3)) {
                let mut frame = [0x75u32, 16, u32::from(ext2), u32::from(ext3)]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>();
                frame.extend_from_slice(body);
                self.input.push_back(frame);
            }
            Ok(report.len())
        }
        fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
            Ok(self.input.pop_front())
        }
    }

    fn run(io: &mut FakeIo, state: &mut ReadHydration, epoch: u64, targets: &[ReadTarget]) {
        hydrate_read_domains(
            io,
            &mut protocol(),
            state,
            epoch,
            targets,
            Duration::from_millis(2),
        )
        .unwrap();
    }

    #[test]
    fn actual_extended_hardware_captures_replay_offline_with_verified_get_identities() {
        let capture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../devices/discrete4/captures/extended-get-verification-20261021T044347Z");
        let targets: Vec<_> = (0..=8)
            .map(ReadTarget::Routing)
            .chain([
                ReadTarget::StereoLinks(LinkGroup::Preamps),
                ReadTarget::StereoLinks(LinkGroup::Adats),
                ReadTarget::StereoLinks(LinkGroup::Spdifs),
                ReadTarget::StereoLinks(LinkGroup::Mixer),
                ReadTarget::StereoLinks(LinkGroup::Afx),
                ReadTarget::ReverbConfig,
                ReadTarget::ReverbReturns,
                ReadTarget::ReverbSends,
            ])
            .collect();
        let mut io = FakeIo::default();
        let mut expected = Vec::new();
        for (index, target) in targets.iter().enumerate() {
            let (name, address) = target.request(&protocol()).unwrap();
            let spec = protocol().request_spec(&name).unwrap().clone();
            let address = address.unwrap_or(spec.header.ext3);
            let prefix = format!("{index:02}-{name}-{address}");
            let frame = std::fs::read(capture.join(format!("{prefix}-response.bin"))).unwrap();
            assert_eq!(&frame[..4], &0x75u32.to_le_bytes());
            // These are actual received frames, including their real tails.
            io.bodies
                .insert((spec.header.ext2, address), frame[16..].to_vec());
            let decoded: serde_json::Value = serde_json::from_slice(
                &std::fs::read(capture.join(format!("{prefix}-decoded.json"))).unwrap(),
            )
            .unwrap();
            expected.push(decoded);
        }
        let mut state = ReadHydration::default();
        run(&mut io, &mut state, 42, &targets);
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        assert_eq!(io.writes.len(), 17);
        assert_eq!(state.routing_banks.len(), 9);
        for bank in 0..=8 {
            assert_eq!(
                serde_json::to_value(&state.routing_banks[&bank]).unwrap(),
                expected[usize::from(bank)]["bank_configs"]
            );
        }
        for (index, group) in ["preamps", "adats", "spdifs", "mixer", "afx"]
            .iter()
            .enumerate()
        {
            let flags: Vec<_> = expected[index + 9]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["linked"] == 1)
                .collect();
            assert_eq!(state.stereo_links[*group], flags);
        }
        assert_eq!(
            serde_json::to_value(state.reverb_config.as_ref().unwrap()).unwrap(),
            expected[14]
        );
        for (index, record) in state.reverb_returns.as_ref().unwrap().iter().enumerate() {
            assert_eq!(
                u64::from(record.level),
                expected[15][index]["level"].as_u64().unwrap()
            );
            assert_eq!(record.mute, expected[15][index]["mute"] != 0);
        }
        for (index, record) in state.reverb_sends.as_ref().unwrap().iter().enumerate() {
            let raw = &expected[16][index];
            assert_eq!(u64::from(record.level), raw["level"].as_u64().unwrap());
            assert_eq!(u64::from(record.pan), raw["pan"].as_u64().unwrap());
            assert_eq!(record.mute, raw["mute"] == 1);
            assert_eq!(record.solo, raw["solo"] == 1);
        }
        for report in &io.writes {
            assert!(
                ac_device::validate_hydration_get_report(report).is_ok(),
                "only the hardware-verified GET identities enter automatic hydration"
            );
        }
    }

    #[test]
    fn all_link_families_keep_wire_counts_and_reject_invalid_flags() {
        let mut io = FakeIo::default();
        let groups = [
            LinkGroup::Preamps,
            LinkGroup::Adats,
            LinkGroup::Spdifs,
            LinkGroup::Mixer,
            LinkGroup::Afx,
        ];
        for (address, group) in groups.iter().enumerate() {
            io.bodies.insert(
                (11, address as u8),
                (0..group.count()).map(|i| (i % 2) as u8).collect(),
            );
        }
        let targets: Vec<_> = groups
            .iter()
            .copied()
            .map(ReadTarget::StereoLinks)
            .collect();
        let mut state = ReadHydration::default();
        run(&mut io, &mut state, 9, &targets);
        assert!(state.errors.is_empty());
        assert_eq!(io.writes.len(), 5);
        for group in groups {
            assert_eq!(state.stereo_links[group.name()].len(), group.count());
        }
        assert_eq!(
            state.stereo_links["adats"],
            [false, true, false, true, false, true, false, true]
        );
        io.bodies.insert((11, 3), vec![2; 64]);
        run(
            &mut io,
            &mut state,
            9,
            &[ReadTarget::StereoLinks(LinkGroup::Mixer)],
        );
        assert!(!state.stereo_links.contains_key("mixer"));
        assert_eq!(state.stereo_links.len(), 4);
        assert!(state.errors.contains_key("get_mixer_links"));
        io.bodies.remove(&(11, 0));
        run(
            &mut io,
            &mut state,
            9,
            &[ReadTarget::StereoLinks(LinkGroup::Preamps)],
        );
        assert!(!state.stereo_links.contains_key("preamps"));
        run(
            &mut io,
            &mut state,
            8,
            &[ReadTarget::StereoLinks(LinkGroup::Spdifs)],
        );
        assert_eq!(
            state.stereo_links.len(),
            1,
            "decreasing opaque epoch also clears old reads"
        );
    }

    #[test]
    fn reverb_signed_mute_raw_send_levels_and_failures_are_scoped() {
        let mut io = FakeIo::default();
        io.bodies
            .insert((10, 0), vec![0, 81, 100, 0, 100, 11, 13, 24, 66, 50, 1]);
        io.bodies.insert((23, 0), vec![0x80, 0x7f, 0xff, 0]);
        io.bodies
            .insert((24, 0), (0..33).flat_map(|_| [255, 0xff]).collect());
        let mut state = ReadHydration::default();
        run(
            &mut io,
            &mut state,
            3,
            &[
                ReadTarget::ReverbConfig,
                ReadTarget::ReverbReturns,
                ReadTarget::ReverbSends,
            ],
        );
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        let returns = state.reverb_returns.as_ref().unwrap();
        assert_eq!(
            returns[0],
            ReverbReturn {
                level: 0,
                mute: true
            }
        );
        assert_eq!(
            returns[1],
            ReverbReturn {
                level: 127,
                mute: false
            }
        );
        assert_eq!(
            returns[2],
            ReverbReturn {
                level: 127,
                mute: true
            }
        );
        let send = &state.reverb_sends.as_ref().unwrap()[32];
        assert_eq!(send.level, 255);
        assert_eq!(send.pan, 63);
        assert!(send.mute && send.solo);
        io.bodies.get_mut(&(10, 0)).unwrap()[0] = 1;
        run(&mut io, &mut state, 3, &[ReadTarget::ReverbConfig]);
        assert!(state.reverb_config.is_none());
        assert!(state.errors["get_reverb_config"].contains("mixer_id"));
        io.bodies.insert((23, 0), vec![0; 3]);
        run(&mut io, &mut state, 3, &[ReadTarget::ReverbReturns]);
        assert!(state.reverb_returns.is_none());
        assert!(state.reverb_sends.is_some());
        io.bodies.remove(&(24, 0));
        run(&mut io, &mut state, 3, &[ReadTarget::ReverbSends]);
        assert!(state.reverb_sends.is_none());
        assert_eq!(io.writes.len(), 6, "no retries");
    }

    #[test]
    fn expanded_domains_publish_partial_authority_without_write_baselines() {
        let core = crate::DaemonCore::new(schema()).unwrap();
        core.enable_fake_transport();
        core.snapshot.write().connected = true;
        let mut state = crate::offline_hydration::replay(&mut protocol(), 1).unwrap();
        core.publish_read_hydration(state.clone()).unwrap();
        let snapshot = core.snapshot();
        assert!(snapshot.hydrated_domains.contains(&"routing".into()));
        assert!(snapshot.hydrated_domains.contains(&"reverb".into()));
        assert!(!snapshot.hydrated_domains.contains(&"links".into()));
        for (group, count) in [("adats", 8), ("spdifs", 1)] {
            state.stereo_links.insert(group.into(), vec![false; count]);
        }
        core.publish_read_hydration(state.clone()).unwrap();
        assert!(core.snapshot().hydrated_domains.contains(&"links".into()));
        state.routing_banks.remove(&0);
        state.reverb_config = None;
        core.publish_read_hydration(state).unwrap();
        let snapshot = core.snapshot();
        assert!(!snapshot.hydrated_domains.contains(&"routing".into()));
        assert!(!snapshot.hydrated_domains.contains(&"reverb".into()));
        assert!(!snapshot.writes_enabled && snapshot.control_readbacks.is_empty());
        assert!(snapshot.write_capabilities.iter().all(|cap| !cap.ready));
        core.disconnect("offline test");
        let snapshot = core.snapshot();
        assert!(snapshot.read_hydration.stereo_links.is_empty());
        assert!(snapshot.read_hydration.reverb_sends.is_none());
    }

    #[test]
    fn mixed_get_batch_preserves_records_signed_counts_and_selected_config_instance() {
        let mut io = FakeIo::default();
        io.bodies
            .insert((4, 2), (0..33u8).flat_map(|i| [i, 0x60]).collect());
        io.bodies.insert((25, 35), vec![46, 2, 0, 0, 0, 0, 0, 0]);
        io.bodies
            .insert((12, 0), (0..90u8).flat_map(|i| [i, 16]).collect());
        io.bodies
            .insert((21, 0), (0..91u8).flat_map(|i| [i, 255]).collect());
        // Synthetic counted config response: 16 instances, 11 fields each.
        io.bodies.insert(
            (7, 46),
            (0..16u8)
                .flat_map(|i| [1, i, 0, 0, 0, 0, 0, 0, i, 0, 0])
                .collect(),
        );
        let mut state = ReadHydration::default();
        run(
            &mut io,
            &mut state,
            7,
            &[
                ReadTarget::Mixer(2),
                ReadTarget::AfxStrip(35),
                ReadTarget::AfxAvailable,
                ReadTarget::AfxRemainingFeatured,
                ReadTarget::AfxConfig {
                    type_id: 46,
                    instance: 2,
                },
            ],
        );
        assert_eq!(io.writes.len(), 5);
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        assert_eq!(state.mixers[&2].len(), 33);
        assert_eq!(state.mixers[&2][32].level, 32);
        assert!(state.mixers[&2][32].mute);
        assert_eq!(state.afx_strips[&35][0].type_id, 46);
        assert_eq!(state.afx_available.as_ref().unwrap().len(), 90);
        assert_eq!(state.afx_remaining_featured.as_ref().unwrap()[0].count, -1);
        assert_eq!(state.afx_configs["46#2"]["input"], 2);
        assert!(!state.afx_configs.contains_key("46#0"));
    }

    #[test]
    fn timeout_and_decode_failure_invalidate_only_the_refreshed_target() {
        let mut io = FakeIo::default();
        io.bodies.insert((4, 0), vec![0; 66]);
        io.bodies.insert((25, 1), vec![0; 8]);
        let mut state = ReadHydration::default();
        run(
            &mut io,
            &mut state,
            3,
            &[ReadTarget::Mixer(0), ReadTarget::AfxStrip(1)],
        );
        io.bodies.remove(&(4, 0));
        run(&mut io, &mut state, 3, &[ReadTarget::Mixer(0)]);
        assert!(state.mixers.is_empty());
        assert_eq!(state.afx_strips.len(), 1);
        assert!(state.errors["get_mixer#0"].contains("received=0"));
        io.bodies.insert((4, 0), vec![0; 65]);
        run(&mut io, &mut state, 3, &[ReadTarget::Mixer(0)]);
        assert!(!state.errors["get_mixer#0"].contains("timeout"));
        io.bodies.insert((4, 0), vec![0; 66]);
        run(&mut io, &mut state, 3, &[ReadTarget::Mixer(0)]);
        assert!(state.errors.is_empty());
        assert_eq!(io.writes.len(), 5, "no hidden retries");
    }

    #[test]
    fn reconnect_clears_every_prior_domain_before_hydration() {
        let mut io = FakeIo::default();
        io.bodies.insert((4, 0), vec![0; 66]);
        io.bodies.insert((25, 0), vec![0; 8]);
        let mut state = ReadHydration::default();
        run(
            &mut io,
            &mut state,
            3,
            &[ReadTarget::Mixer(0), ReadTarget::AfxStrip(0)],
        );
        run(&mut io, &mut state, 4, &[ReadTarget::Mixer(0)]);
        assert_eq!(state.device_epoch, 4);
        assert!(state.afx_strips.is_empty());
    }

    #[test]
    fn invalid_batches_never_touch_io() {
        for (epoch, targets) in [
            (0, vec![ReadTarget::Mixer(0)]),
            (1, vec![ReadTarget::Mixer(0), ReadTarget::Mixer(4)]),
            (1, vec![ReadTarget::AfxStrip(36)]),
            (1, vec![ReadTarget::Routing(14)]),
            (1, vec![ReadTarget::Mixer(0), ReadTarget::Mixer(0)]),
            (
                1,
                vec![ReadTarget::AfxConfig {
                    type_id: 255,
                    instance: 0,
                }],
            ),
            (
                1,
                vec![ReadTarget::AfxConfig {
                    type_id: 46,
                    instance: 16,
                }],
            ),
        ] {
            let mut io = FakeIo::default();
            assert!(hydrate_read_domains(
                &mut io,
                &mut protocol(),
                &mut ReadHydration::default(),
                epoch,
                &targets,
                Duration::from_millis(2)
            )
            .is_err());
            assert!(io.writes.is_empty());
        }
    }

    #[test]
    fn captured_routing_preserves_all_records_and_rejects_payload_bank_mismatch() {
        let capture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../devices/discrete4/captures/routing-get-verification-20261021T023139Z");
        let mut io = FakeIo::default();
        let mut state = ReadHydration::default();
        for bank in 9..=13 {
            let value: serde_json::Value = serde_json::from_slice(
                &std::fs::read(capture.join(format!("{bank}-decoded.json"))).unwrap(),
            )
            .unwrap();
            let mut body = vec![bank];
            for record in value["bank_configs"].as_array().unwrap() {
                body.extend([
                    record["in_periph_id"].as_u64().unwrap() as u8,
                    record["in_chann"].as_u64().unwrap() as u8,
                ]);
            }
            io.bodies.insert((3, bank), body);
            run(&mut io, &mut state, 11, &[ReadTarget::Routing(bank)]);
            assert_eq!(
                serde_json::to_value(&state.routing_banks[&bank]).unwrap(),
                value["bank_configs"]
            );
        }
        assert_eq!(io.writes.len(), 5);
        assert!(state.errors.is_empty());
        io.bodies.get_mut(&(3, 10)).unwrap()[0] = 11;
        run(&mut io, &mut state, 11, &[ReadTarget::Routing(10)]);
        assert!(!state.routing_banks.contains_key(&10));
        assert_eq!(state.routing_banks.len(), 4);
        assert!(state.errors["get_routing#10"].contains("payload bank"));
        // A matching but truncated object is a decode error, never old state.
        io.bodies.insert((3, 9), vec![9; 128]);
        run(&mut io, &mut state, 11, &[ReadTarget::Routing(9)]);
        assert!(!state.routing_banks.contains_key(&9));
        assert!(!state.errors["get_routing#9"].contains("timeout"));
        // Silence invalidates only its own routing bank and is not retried.
        io.bodies.remove(&(3, 13));
        run(&mut io, &mut state, 11, &[ReadTarget::Routing(13)]);
        assert!(!state.routing_banks.contains_key(&13));
        assert!(state.errors["get_routing#13"].contains("timeout"));
        assert_eq!(io.writes.len(), 8);
        run(&mut io, &mut state, 12, &[ReadTarget::Mixer(0)]);
        assert!(
            state.routing_banks.is_empty(),
            "new epoch clears routing too"
        );
    }

    #[test]
    fn decoded_stock_log_examples_replay_through_query_and_hydration() {
        // These are decoded stock log values, NOT golden raw HID bytes.
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/hydration_stock_log_1.9.22.json"
        ))
        .unwrap();
        let mut io = FakeIo::default();
        let examples = fixture["examples"].as_array().unwrap();
        for example in examples {
            let name = example["request"].as_str().unwrap();
            let records = example["records"].as_array().unwrap();
            let body = match name {
                "get_mixer" => records
                    .iter()
                    .flat_map(|r| {
                        [
                            r["level"].as_u64().unwrap() as u8,
                            r["pan"].as_u64().unwrap() as u8
                                | ((r["mute"].as_u64().unwrap() as u8) << 6)
                                | ((r["solo"].as_u64().unwrap() as u8) << 7),
                        ]
                    })
                    .collect(),
                "get_afx_strip_order" => records[0]["slots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|s| {
                        [
                            s["type"].as_u64().unwrap() as u8,
                            s["inst"].as_u64().unwrap() as u8,
                        ]
                    })
                    .collect(),
                "get_afx_available_instances" => records
                    .iter()
                    .flat_map(|r| {
                        [
                            r["type_id"].as_u64().unwrap() as u8,
                            r["inst_count"].as_u64().unwrap() as u8,
                        ]
                    })
                    .collect(),
                _ => panic!(),
            };
            let spec = protocol();
            io.bodies
                .insert((spec.request_spec(name).unwrap().header.ext2, 0), body);
        }
        let mut state = ReadHydration::default();
        run(
            &mut io,
            &mut state,
            5,
            &[
                ReadTarget::Mixer(0),
                ReadTarget::AfxStrip(0),
                ReadTarget::AfxAvailable,
            ],
        );
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        let observed = serde_json::to_value(&state.mixers[&0]).unwrap();
        assert_eq!(
            observed,
            examples[0]["records"]
                .clone()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| serde_json::json!({"level":v["level"],"pan":v["pan"],
                "mute":v["mute"] == 1,"solo":v["solo"] == 1}))
                .collect::<serde_json::Value>()
        );
        assert_eq!(state.afx_strips[&0][0].type_id, 45);
        assert_eq!(state.afx_available.as_ref().unwrap().len(), 90);
    }

    #[test]
    fn publishing_gets_never_unlocks_writes_and_stale_batches_are_refused() {
        let core = crate::DaemonCore::new(schema()).unwrap();
        core.enable_fake_transport();
        core.snapshot.write().connected = true;
        let mut io = FakeIo::default();
        for i in 0..4 {
            io.bodies.insert((4, i), vec![0; 66]);
        }
        let mut state = ReadHydration::default();
        run(&mut io, &mut state, 1, &[ReadTarget::Mixer(0)]);
        core.publish_read_hydration(state.clone()).unwrap();
        assert!(!core.snapshot().hydrated_domains.contains(&"mixers".into()));
        run(
            &mut io,
            &mut state,
            1,
            &[
                ReadTarget::Mixer(1),
                ReadTarget::Mixer(2),
                ReadTarget::Mixer(3),
            ],
        );
        core.publish_read_hydration(state.clone()).unwrap();
        let snap = core.snapshot();
        assert!(snap.hydrated_domains.contains(&"mixers".into()));
        assert!(snap.hydrated);
        assert!(!snap.writes_enabled);
        assert!(snap.write_capabilities.iter().all(|cap| !cap.ready));
        assert!(snap.control_readbacks.is_empty());
        core.reconnect_fake_device();
        assert!(core.snapshot().read_hydration.mixers.is_empty());
        assert!(core.publish_read_hydration(state).is_err());
        core.disconnect("test");
        assert!(core.snapshot().read_hydration.mixers.is_empty());
    }

    #[test]
    fn transport_failure_aborts_the_batch_and_clears_all_get_authority() {
        struct DisconnectedIo {
            writes: usize,
        }
        impl QualificationIo for DisconnectedIo {
            fn write_report(&mut self, _: &[u8]) -> Result<usize, HidError> {
                self.writes += 1;
                Err(HidError::Write)
            }
            fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
                panic!()
            }
        }
        let mut io = DisconnectedIo { writes: 0 };
        let mut state = ReadHydration {
            device_epoch: 2,
            ..Default::default()
        };
        state.afx_strips.insert(0, Vec::new());
        state.mic_emulations = Some(Vec::new());
        state.trim_configs = Some(Vec::new());
        state.panning_law = Some(3);
        state.daw_mode = Some(DawModeReadback {
            enabled: 1,
            split_point: 32,
        });
        state.feature_mask = Some(vec![255; 200]);
        let error = hydrate_read_domains(
            &mut io,
            &mut protocol(),
            &mut state,
            2,
            &[ReadTarget::Mixer(0), ReadTarget::Mixer(1)],
            Duration::from_millis(2),
        )
        .unwrap_err();
        assert!(matches!(error, HydrationError::Transport(_)));
        assert_eq!(io.writes, 1);
        assert!(state.afx_strips.is_empty());
        assert!(state.mic_emulations.is_none());
        assert!(state.trim_configs.is_none());
        assert!(state.panning_law.is_none());
        assert!(state.daw_mode.is_none());
        assert!(state.feature_mask.is_none());
        assert!(state.afx_limits.is_none());
    }

    #[test]
    fn internal_worker_seam_runs_get_batch_on_the_existing_owner() {
        use crate::{run_live_worker, LiveWorkerRequest};
        let mut io = FakeIo::default();
        io.bodies.insert((4, 3), vec![0; 66]);
        let (tx, rx) = std::sync::mpsc::channel();
        let (cyclic_tx, _cyclic_rx) = std::sync::mpsc::sync_channel(8);
        let worker = std::thread::spawn(move || run_live_worker(io, schema(), 9, rx, cyclic_tx));
        let (reply, result) = std::sync::mpsc::channel();
        tx.send(LiveWorkerRequest::HydrateReadDomains {
            targets: vec![ReadTarget::Mixer(3)],
            reply,
        })
        .unwrap();
        let hydration = result
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        assert_eq!(hydration.device_epoch, 9);
        assert_eq!(hydration.mixers[&3].len(), 33);
        tx.send(LiveWorkerRequest::Shutdown).unwrap();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn mic_trim_raw_gets_are_epoch_scoped_and_never_authorize_writes() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/mic_trim_stock_gets_1.9.22.json"
        ))
        .unwrap();
        let mut io = FakeIo::default();
        for example in fixture["examples"].as_array().unwrap() {
            let raw = hex::decode(example["raw_response_hex"].as_str().unwrap()).unwrap();
            io.bodies.insert(
                (example["ext2"].as_u64().unwrap() as u8, 0),
                raw[16..].to_vec(),
            );
        }
        let targets = [ReadTarget::MicEmulations, ReadTarget::TrimConfigs];
        let mut state = ReadHydration::default();
        run(&mut io, &mut state, 9, &targets);
        assert!(state.errors.is_empty());
        assert_eq!(state.mic_emulations.as_ref().unwrap()[3].pattern, 50);
        let trims = state.trim_configs.as_ref().unwrap();
        assert_eq!(trims[0].trim_id, 1); // default ext3=0 returns LINE_OUT
        assert_eq!(trims[0].levels.len(), 4);
        assert_eq!(io.writes.len(), 2);
        // A failed target refresh drops only its own value.
        io.bodies.insert((22, 0), vec![0; 15]);
        run(&mut io, &mut state, 9, &targets[..1]);
        assert!(state.mic_emulations.is_none());
        assert!(state.trim_configs.is_some());
        assert!(state.errors.contains_key("get_mic_emulations"));
        // Reconnection may have a lower epoch; it must discard every old domain.
        io.bodies.insert((22, 0), vec![255; 16]);
        run(&mut io, &mut state, 2, &targets[..1]);
        assert!(state.trim_configs.is_none());
        assert_eq!(state.mic_emulations.as_ref().unwrap()[0].ch_swap, 255);
        assert!(state.errors.is_empty());
        // GET publication is separate from write receipts/capabilities.
        let core = crate::DaemonCore::new(schema()).unwrap();
        core.enable_fake_transport();
        core.snapshot.write().connected = true;
        state.device_epoch = 1;
        core.publish_read_hydration(state).unwrap();
        let snap = core.snapshot();
        assert!(snap.hydrated_domains.contains(&"mic_emulations".into()));
        assert!(!snap.writes_enabled);
        assert!(snap.write_capabilities.iter().all(|c| !c.ready));
        assert!(snap.control_readbacks.is_empty());
        core.reconnect_fake_device();
        assert!(core.snapshot().read_hydration.mic_emulations.is_none());
    }

    #[test]
    fn mic_trim_store_is_atomic_strict_about_shape_and_preserves_unknown_bytes() {
        fn record(fields: &[(&str, i64)]) -> Value {
            Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| ((*k).into(), Value::Int(*v)))
                    .collect(),
            )
        }
        let mic = record(&[
            ("target", 255),
            ("emu_model", 254),
            ("ch_swap", 253),
            ("pattern", 252),
        ]);
        let mut state = ReadHydration::default();
        assert!(ReadTarget::MicEmulations
            .store(&mut state, Value::Array(vec![mic.clone(); 3]))
            .is_err());
        ReadTarget::MicEmulations
            .store(&mut state, Value::Array(vec![mic; 4]))
            .unwrap();
        assert_eq!(state.mic_emulations.as_ref().unwrap()[0].target, 255);
        let saved = state.clone();
        let invalid = record(&[
            ("target", 256),
            ("emu_model", 0),
            ("ch_swap", 0),
            ("pattern", 0),
        ]);
        assert!(ReadTarget::MicEmulations
            .store(&mut state, Value::Array(vec![invalid; 4]))
            .is_err());
        assert_eq!(state, saved);
        for count in [3, 4, 32] {
            let mut fields = BTreeMap::from([
                ("trim_id".into(), Value::Int(255)),
                ("control".into(), Value::Int(254)),
            ]);
            fields.insert(
                "levels".into(),
                Value::Array(vec![record(&[("whole", 255), ("fract", 255)]); count]),
            );
            let result = ReadTarget::TrimConfigs
                .store(&mut state, Value::Array(vec![Value::Object(fields)]));
            assert_eq!(result.is_ok(), count == 4);
        }
        assert_eq!(state.trim_configs.as_ref().unwrap()[0].levels[3].fract, 255);
        assert!(ReadTarget::TrimConfigs
            .store(&mut state, Value::Array(vec![]))
            .is_err());
    }

    #[test]
    fn device_config_replay_invalidates_failed_targets_and_resets_epochs_without_write_authority() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/device_config_gets_1.9.22.json"
        ))
        .unwrap();
        let mut io = FakeIo::default();
        for example in fixture["examples"].as_array().unwrap() {
            let raw = hex::decode(example["raw_response_hex"].as_str().unwrap()).unwrap();
            io.bodies.insert(
                (
                    example["ext2"].as_u64().unwrap() as u8,
                    example["ext3"].as_u64().unwrap() as u8,
                ),
                raw[16..].to_vec(),
            );
        }
        io.bodies.insert(
            (19, 0),
            [u32::MAX.to_le_bytes(), u32::MAX.to_le_bytes()].concat(),
        );
        let targets = [
            ReadTarget::PanningLaw,
            ReadTarget::DawMode,
            ReadTarget::FeatureMask,
        ];
        let mut state = ReadHydration::default();
        run(&mut io, &mut state, 9, &targets);
        assert_eq!(state.panning_law, Some(3));
        assert_eq!(state.daw_mode.as_ref().unwrap().enabled, u32::MAX);
        assert_eq!(state.feature_mask.as_ref().unwrap().len(), 200);
        assert!(state.afx_limits.is_some());
        assert_eq!(io.writes.len(), 3);
        io.bodies.insert((17, 1), vec![0; 199]);
        run(&mut io, &mut state, 9, &targets[2..]);
        assert!(state.feature_mask.is_none());
        assert!(state.afx_limits.is_none());
        assert!(state.errors.contains_key("get_feature_mask"));
        assert_eq!(state.panning_law, Some(3));
        let core = crate::DaemonCore::new(schema()).unwrap();
        core.enable_fake_transport();
        core.snapshot.write().connected = true;
        state.device_epoch = 1;
        core.publish_read_hydration(state.clone()).unwrap();
        let snapshot = core.snapshot();
        assert!(snapshot
            .hydrated_domains
            .contains(&"panning_law_read".into()));
        assert!(snapshot.hydrated_domains.contains(&"daw_mode_read".into()));
        assert!(!snapshot
            .hydrated_domains
            .contains(&"feature_mask_read".into()));
        assert!(!snapshot.writes_enabled && snapshot.control_readbacks.is_empty());
        assert!(snapshot.write_capabilities.iter().all(|cap| !cap.ready));
        run(&mut io, &mut state, 2, &targets[1..2]);
        assert!(state.panning_law.is_none() && state.feature_mask.is_none());
        assert!(state.errors.is_empty());
        assert_eq!(state.daw_mode.unwrap().split_point, u32::MAX);
    }

    #[test]
    fn captured_daw_rejection_clears_stale_daw_state_without_losing_verified_reads() {
        struct RawIo {
            replies: VecDeque<Vec<u8>>,
            writes: Vec<Vec<u8>>,
        }
        impl QualificationIo for RawIo {
            fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
                assert!(matches!(decode_packet(report).unwrap(), Packet::Get { .. }));
                self.writes.push(report.to_vec());
                Ok(report.len())
            }
            fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
                Ok(self.replies.pop_front())
            }
        }
        let mut io = RawIo {
            replies: [
                include_bytes!("../../../devices/discrete4/captures/device-config-get-verification-20261021T144513Z/00-get_panning_law-0-response.bin").to_vec(),
                include_bytes!("../../../devices/discrete4/captures/device-config-get-verification-20261021T144513Z/01-get_daw_mode-0-response.bin").to_vec(),
                include_bytes!("../../../devices/discrete4/captures/device-config-get-verification-20261021T144513Z/remaining-feature-mask/00-get_feature_mask-1-response.bin").to_vec(),
            ].into(),
            writes: Vec::new(),
        };
        let mut state = ReadHydration {
            device_epoch: 42,
            daw_mode: Some(DawModeReadback {
                enabled: 1,
                split_point: 16,
            }),
            ..ReadHydration::default()
        };
        hydrate_read_domains(
            &mut io,
            &mut protocol(),
            &mut state,
            42,
            &[
                ReadTarget::PanningLaw,
                ReadTarget::DawMode,
                ReadTarget::FeatureMask,
            ],
            Duration::from_millis(20),
        )
        .unwrap();
        assert_eq!(state.panning_law, Some(3));
        assert_eq!(state.feature_mask.as_ref().unwrap().len(), 200);
        assert!(state.afx_limits.is_some());
        assert!(state.daw_mode.is_none());
        assert_eq!(state.errors.len(), 1);
        assert!(state.errors["get_daw_mode"].contains("device rejected GET"));
        assert_eq!(io.writes.len(), 3);
        assert!(io.replies.is_empty());
    }

    #[test]
    fn device_config_store_requires_uint_shapes_and_exact_feature_payload_without_partial_commits()
    {
        let mut state = ReadHydration::default();
        let panning = |n| Value::Object(BTreeMap::from([("panning".into(), Value::UInt(n))]));
        ReadTarget::PanningLaw
            .store(&mut state, panning(255))
            .unwrap();
        assert!(ReadTarget::PanningLaw
            .store(&mut state, panning(256))
            .is_err());
        assert_eq!(state.panning_law, Some(255));
        let mode = |enabled, split| {
            Value::Object(BTreeMap::from([
                ("enabled".into(), Value::UInt(enabled)),
                ("split_point".into(), Value::UInt(split)),
            ]))
        };
        ReadTarget::DawMode
            .store(&mut state, mode(u64::from(u32::MAX), u64::from(u32::MAX)))
            .unwrap();
        let valid = state.clone();
        assert!(ReadTarget::DawMode
            .store(&mut state, mode(0, u64::from(u32::MAX) + 1))
            .is_err());
        assert_eq!(state, valid);
        let mask = |n, byte| {
            Value::Object(BTreeMap::from([(
                "payload".into(),
                Value::Array(vec![Value::UInt(byte); n]),
            )]))
        };
        ReadTarget::FeatureMask
            .store(&mut state, mask(200, 255))
            .unwrap();
        let valid = state.clone();
        for bad in [mask(199, 0), mask(201, 0), mask(200, 256)] {
            assert!(ReadTarget::FeatureMask.store(&mut state, bad).is_err());
            assert_eq!(state, valid);
        }
        assert_eq!(state.feature_mask.unwrap()[199], 255);
    }
}
