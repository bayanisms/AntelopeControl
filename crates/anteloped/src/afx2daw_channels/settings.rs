//! Stock chain mementos, using the same qualified field contracts as the app.
//! Helpers are pure; only the parent sole-worker adapter transmits transactions.
use super::*;
use ac_device::afx2daw::automation::Catalog;
use ac_ipc::afx2daw::ChannelBinding;
use serde_json::{json, Map, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct Effect {
    pub type_id: u8,
    pub config: Value,
    pub enabled: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Document {
    pub effects: Vec<Effect>,
    pub slots: Vec<u8>,
}
pub(super) fn bool_byte(v: &Value) -> Result<bool, String> {
    match v {
        Value::Bool(b) => Ok(*b),
        _ => match v.as_u64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err("bypass must be a boolean or byte 0/1".into()),
        },
    }
}
pub(super) fn fields(type_id: u8, raw: &Value) -> Result<Value, String> {
    if type_id == 4 {
        let v = ac_device::afx_config::cabinet::FIELDS
            .iter()
            .map(|(n, _, _, _)| {
                Ok((
                    n.to_string(),
                    raw.get(*n)
                        .and_then(Value::as_f64)
                        .ok_or_else(|| format!("missing cabinet {n}"))?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        return serde_json::to_value(ac_device::afx_config::cabinet::normalize(&v)?)
            .map_err(|e| e.to_string());
    }
    let f = crate::afx_registry::AFX_REGISTRY
        .iter()
        .find(|e| e.1 == type_id)
        .ok_or("effect has no qualified parameter contract")?
        .3;
    let mut result = Map::new();
    for (name, kind, lo, hi) in f {
        let mut v = raw
            .get(*name)
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("missing integer effect field {name}"))?;
        if lo.is_some_and(|x| x < 0) && matches!(*kind, "ubyte" | "uint8") && v > 127 {
            v -= 256;
        }
        if lo.is_some_and(|lo| v < lo) || hi.is_some_and(|hi| v > hi) {
            return Err(format!(
                "effect field {name} is outside its qualified range"
            ));
        }
        result.insert(name.to_string(), v.into());
    }
    Ok(Value::Object(result))
}
fn identity(name: &str) -> Result<u8, String> {
    let c = Catalog::stock(4)?;
    (1..=90)
        .find(|id| {
            c.effect_identity(*id)
                .is_some_and(|(display, class)| name == display || name == class)
        })
        .ok_or_else(|| format!("unknown stock effect {name}"))
}
fn canonical_slot(v: &Value, limit: u8) -> Result<u8, String> {
    let n = match v {
        Value::String(s) => s.parse::<u8>().ok().filter(|v| v.to_string() == *s),
        _ => v.as_u64().and_then(|n| u8::try_from(n).ok()),
    };
    n.filter(|n| *n < limit)
        .ok_or_else(|| "automation slot is outside the confirmed feature profile".into())
}
/// Parse the complete request before any rack mutation. VERSION 1.0.0 uses the
/// compatible field/container shape and is normalized to 1.1.0 on output.
pub fn decode(m: &Value, featured_slots: u8) -> Result<Document, String> {
    if !(1..=4).contains(&featured_slots)
        || serde_json::to_vec(m).map_err(|e| e.to_string())?.len() > 65536
    {
        return Err("invalid feature profile or settings larger than 64 KiB".into());
    }
    if !matches!(
        m.get("VERSION").and_then(Value::as_str),
        Some("1.0.0" | "1.1.0")
    ) {
        return Err("unsupported stock chain version".into());
    }
    if m.get("linked")
        .is_some_and(|v| !v.is_null() && !v.is_boolean())
    {
        return Err("invalid stock chain link marker".into());
    }
    let input = m
        .get("effects")
        .and_then(Value::as_array)
        .ok_or("settings.effects must be an array")?;
    if input.len() > usize::from(featured_slots) {
        return Err("chain exceeds the confirmed featured slots".into());
    }
    let mut effects = Vec::new();
    for e in input {
        let tid = identity(
            e.get("name")
                .and_then(Value::as_str)
                .ok_or("missing stock effect name")?,
        )?;
        let state = e
            .get("state")
            .filter(|v| v.is_object())
            .ok_or("missing effect state")?;
        let (config, bp) = match tid {
            1 => {
                let bands = state
                    .get("strips")
                    .and_then(Value::as_array)
                    .filter(|v| v.len() == 5)
                    .ok_or("ClearQ requires five bands")?;
                let mut out = Vec::new();
                for (i, b) in bands.iter().enumerate() {
                    let mut b = b.as_object().ok_or("invalid ClearQ band")?.clone();
                    b.insert("strip_id".into(), i.into());
                    let mut v = fields(1, &Value::Object(b))?;
                    v.as_object_mut().unwrap().remove("strip_id");
                    out.push(super::automation::decode_eq_band(&v, i)?);
                }
                (json!({"biquads":out}), state.get("bp"))
            }
            2 => {
                let mut v = state.as_object().unwrap().clone();
                v.insert("ctrl".into(), 0.into());
                v.insert(
                    "linked".into(),
                    u8::from(bool_byte(state.get("link").unwrap_or(&Value::Bool(false)))?).into(),
                );
                (fields(2, &Value::Object(v))?, state.get("bypass"))
            }
            3 | 4 => (fields(tid, state)?, state.get("bp")),
            _ => {
                let mut v = state
                    .get("state")
                    .and_then(Value::as_object)
                    .ok_or("missing stock effect parameter object")?
                    .clone();
                if v.get("side_channel_uid").is_some_and(|v| {
                    !v.is_null() && v.as_i64() != Some(0) && v.as_str() != Some("")
                }) {
                    return Err("sidechain preset mapping is not qualified".into());
                }
                if let Some(link) = v.get("effect_linked") {
                    let link = bool_byte(link)?;
                    v.insert("linked".into(), u8::from(link).into());
                }
                (fields(tid, &Value::Object(v))?, state.get("bp"))
            }
        };
        effects.push(Effect {
            type_id: tid,
            config,
            enabled: !bool_byte(bp.ok_or("missing bypass state")?)?,
        });
    }
    let slots = assignments(m, &effects, featured_slots)?;
    Ok(Document { effects, slots })
}
fn assignments(m: &Value, effects: &[Effect], featured_slots: u8) -> Result<Vec<u8>, String> {
    let requested = m
        .get("daw_slots")
        .filter(|v| !v.is_null())
        .map(|v| v.as_array().ok_or("daw_slots must be an array or null"))
        .transpose()?;
    if requested.is_some_and(|v| !v.is_empty() && v.len() != effects.len()) {
        return Err("daw_slots must match the complete chain".into());
    }
    let mut used = BTreeSet::new();
    let mut slots = Vec::new();
    for (i, e) in effects.iter().enumerate() {
        let slot = if let Some(v) = requested.filter(|v| !v.is_empty()) {
            canonical_slot(&v[i], featured_slots)?
        } else {
            (0..featured_slots)
                .find(|slot| !used.contains(&(e.type_id, *slot)))
                .ok_or("automation slots exhausted")?
        };
        if !used.insert((e.type_id, slot)) {
            return Err("duplicate automation slot for the same effect".into());
        }
        slots.push(slot);
    }
    Ok(slots)
}
/// Native state retains typed hardware values independently of widget ranges.
pub fn decode_native(m: &Value, featured_slots: u8) -> Result<Document, String> {
    if !(1..=4).contains(&featured_slots)
        || m.get("VERSION").and_then(Value::as_str) != Some("antelopecontrol.afx-chain/1")
        || serde_json::to_vec(m).map_err(|e| e.to_string())?.len() > 65536
    {
        return Err("invalid native chain version, size or profile".into());
    }
    if !m.as_object().is_some_and(|v| {
        v.keys()
            .all(|k| ["VERSION", "effects", "daw_slots"].contains(&k.as_str()))
    }) {
        return Err("unknown native document field".into());
    }
    let rows = m
        .get("effects")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= usize::from(featured_slots))
        .ok_or("invalid native chain effects")?;
    let mut effects = Vec::new();
    for row in rows {
        if !row.as_object().is_some_and(|r| {
            r.len() == 3
                && r.keys()
                    .all(|k| ["type_id", "config", "enabled"].contains(&k.as_str()))
        }) {
            return Err("unknown native effect member".into());
        }
        let tid = row
            .get("type_id")
            .and_then(Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
            .ok_or("invalid native effect type")?;
        let enabled = row
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or("native enable must be boolean")?;
        let config = row
            .get("config")
            .and_then(Value::as_object)
            .ok_or("native effect configuration is missing")?;
        let mut raw = Value::Object(config.clone());
        raw["enabled"] = u8::from(enabled).into();
        let normalized = super::automation::observed(tid, &raw)?;
        if config.keys().collect::<BTreeSet<_>>()
            != normalized
                .config
                .as_object()
                .ok_or("invalid native configuration")?
                .keys()
                .collect::<BTreeSet<_>>()
        {
            return Err("native effect has unknown or missing fields".into());
        }
        if tid == 1 {
            for b in config["biquads"]
                .as_array()
                .ok_or("invalid native equalizer")?
            {
                if b.as_object()
                    .ok_or("invalid native band")?
                    .keys()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>()
                    != BTreeSet::from(["freq", "gain", "qual", "ftype"])
                {
                    return Err("native equalizer has unknown band fields".into());
                }
            }
        }
        effects.push(normalized);
    }
    let slots = assignments(m, &effects, featured_slots)?;
    Ok(Document { effects, slots })
}
pub fn encode_native(document: &Document) -> Value {
    json!({"VERSION":"antelopecontrol.afx-chain/1","effects":document.effects.iter().map(|e|json!({"type_id":e.type_id,"config":e.config,"enabled":e.enabled})).collect::<Vec<_>>(),"daw_slots":document.slots})
}

pub fn observed_chain(
    s: &ReadHydration,
    strip: u8,
    bindings: &[ChannelBinding],
) -> Result<Document, String> {
    if !s.afx_addressed.contains(&strip) {
        return Err("addressed AFX observation is required".into());
    }
    let slots = s
        .afx_strips
        .get(&strip)
        .filter(|s| s.len() == 4)
        .ok_or("complete AFX strip is required")?;
    let mut effects = Vec::new();
    let mut assigned = Vec::new();
    for (position, slot) in slots.iter().take_while(|s| s.type_id != 0).enumerate() {
        let raw = s
            .afx_configs
            .get(&format!("{}#{}", slot.type_id, slot.inst))
            .ok_or("effect parameters unavailable")?;
        effects.push(super::automation::observed(
            slot.type_id,
            &serde_json::to_value(raw).map_err(|e| e.to_string())?,
        )?);
        assigned.push(
            bindings
                .iter()
                .find(|b| {
                    b.physical_slot as usize == position
                        && b.type_id == slot.type_id
                        && b.instance == slot.inst
                })
                .ok_or("confirmed automation assignment is missing")?
                .automation_slot,
        );
    }
    Ok(Document {
        effects,
        slots: assigned,
    })
}
pub fn encode(s: &ReadHydration, strip: u8, bindings: &[ChannelBinding]) -> Result<Value, String> {
    encode_document(&observed_chain(s, strip, bindings)?)
}

fn encode_effect(tid: u8, raw: &Value) -> Result<Value, String> {
    let c = Catalog::stock(4)?;
    let bp = u8::from(!bool_byte(
        raw.get("enabled").ok_or("missing enabled byte")?,
    )?);
    let state = match tid {
        1 => {
            let bands = raw
                .get("biquads")
                .and_then(Value::as_array)
                .filter(|v| v.len() == 5)
                .ok_or("ClearQ requires five observed bands")?;
            let converted = bands
                .iter()
                .enumerate()
                .map(|(i, b)| super::automation::encode_eq_band(b, i))
                .collect::<Result<Vec<_>, _>>()?;
            json!({"bp":bp,"strips":converted})
        }
        2 => {
            let mut v = fields(2, raw)?.as_object().unwrap().clone();
            if v.remove("ctrl") != Some(0.into()) {
                return Err("unsupported PowerFFC control byte".into());
            }
            let link = bool_byte(&v.remove("linked").ok_or("missing linked field")?)?;
            v.insert("link".into(), link.into());
            v.insert("bypass".into(), bp.into());
            Value::Object(v)
        }
        3 | 4 => {
            let mut v = fields(tid, raw)?.as_object().unwrap().clone();
            v.insert("bp".into(), bp.into());
            Value::Object(v)
        }
        _ => {
            let mut v = fields(tid, raw)?.as_object().unwrap().clone();
            if let Some(l) = v.remove("linked") {
                v.insert("effect_linked".into(), bool_byte(&l)?.into());
            }
            json!({"state":v,"bp":bp})
        }
    };
    Ok(json!({"name":c.effect_identity(tid).ok_or("unknown stock effect")?.0,"state":state}))
}

/// Canonical stock widget projection for a desired chain, without observations
/// or device authority. The live readback encoder above uses the same codec.
pub fn encode_document(document: &Document) -> Result<Value, String> {
    if document.effects.len() != document.slots.len() {
        return Err("incomplete document assignments".into());
    }
    let effects = document
        .effects
        .iter()
        .map(|effect| {
            let mut raw = effect.config.clone();
            raw.as_object_mut()
                .ok_or("invalid effect parameters")?
                .insert("enabled".into(), u8::from(effect.enabled).into());
            encode_effect(effect.type_id, &raw)
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(json!({"VERSION":"1.1.0","effects":effects,"daw_slots":document.slots}))
}

pub(super) fn current<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    key: ChannelKey,
) -> Result<ReadHydration, String> {
    core.afx2daw_channels.lock().lease(key)?;
    let mut s = super::read(core, io, p, job.epoch, job)?;
    if linked(&s, key.master)? != (key.width == 2) {
        return Err(refuse("AFX2DAW channel link changed outside its ownership"));
    }
    s = load_scope_parameters(core, io, p, job, key, &s)?;
    core.afx2daw_channels
        .lock()
        .refresh_bindings(key, &s, None)?;
    Ok(s)
}
pub(super) fn load_scope_parameters<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    key: ChannelKey,
    s: &ReadHydration,
) -> Result<ReadHydration, String> {
    let identities: BTreeSet<_> = (key.master..key.master + key.width)
        .flat_map(|strip| {
            s.afx_strips[&strip]
                .iter()
                .filter(|v| v.type_id != 0)
                .map(|v| (v.type_id, v.inst))
        })
        .collect();
    let mut bank_reads = BTreeSet::new();
    for (type_id, instance) in identities {
        check(core, job.epoch, job)?;
        if matches!(type_id, 3 | 4) && !bank_reads.insert(type_id) {
            continue;
        }
        let (tx, _) = mpsc::channel();
        device_control::execute_afx_read(
            core,
            io,
            p,
            job.epoch,
            &device_control::AfxReadJob {
                epoch: job.epoch,
                type_id,
                instance,
                deadline: job.deadline,
                cancelled: Arc::clone(&job.cancelled),
                reply: tx,
            },
        )?;
    }
    let s = *core.snapshot().read_hydration;
    Ok(s)
}
pub fn observed_owned(
    s: &ReadHydration,
    key: ChannelKey,
    bindings: &[ChannelBinding],
) -> Result<Document, String> {
    let document = observed_chain(s, key.master, bindings).map_err(|e| refuse(&e))?;
    if key.width == 2 {
        let mut other = bindings.to_vec();
        for b in &mut other {
            let slot = s
                .afx_strips
                .get(&(key.master + 1))
                .and_then(|v| v.get(usize::from(b.physical_slot)))
                .ok_or_else(|| refuse("AFX2DAW stereo observation is incomplete"))?;
            if slot.type_id != b.type_id {
                return Err(refuse("AFX2DAW stereo chains differ"));
            }
            b.instance = slot.inst;
        }
        if observed_chain(s, key.master + 1, &other).map_err(|e| refuse(&e))? != document {
            return Err(refuse("AFX2DAW stereo parameter states differ"));
        }
    }
    Ok(document)
}
pub(super) fn observed_document(
    core: &DaemonCore,
    key: ChannelKey,
    s: &ReadHydration,
) -> Result<Value, String> {
    let bindings = core.afx2daw_channels.lock().lease(key)?.bindings.clone();
    encode_document(&observed_owned(s, key, &bindings)?).map_err(|e| refuse(&e))
}

pub(super) fn read<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    key: ChannelKey,
) -> Result<Value, String> {
    let s = current(core, io, p, job, key)?;
    observed_document(core, key, &s)
}
pub(super) fn configuration(
    e: &Effect,
    instance: u8,
    band: Option<usize>,
) -> Result<ControlIntent, String> {
    if e.type_id == 4 {
        let values = e
            .config
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| Ok((k.clone(), v.as_f64().ok_or("invalid cabinet value")?)))
            .collect::<Result<_, String>>()?;
        return Ok(ControlIntent::SetCabinetConf {
            inst_id: instance,
            values,
        });
    }
    let config = if let Some(i) = band {
        let mut v = e.config["biquads"][i].as_object().unwrap().clone();
        v.insert("strip_id".into(), i.into());
        Value::Object(v)
    } else {
        e.config.clone()
    };
    let values = config
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| Ok((k.clone(), v.as_i64().ok_or("invalid integer effect value")?)))
        .collect::<Result<_, String>>()?;
    let plugin = crate::afx_registry::AFX_REGISTRY
        .iter()
        .find(|v| v.1 == e.type_id)
        .ok_or("unknown effect")?
        .0
        .to_owned();
    Ok(ControlIntent::SetAfxConf {
        plugin,
        inst_id: instance,
        values,
    })
}
pub(super) fn restore<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    key: ChannelKey,
    memento: &Value,
    revision: &mut u64,
) -> Result<Value, String> {
    {
        let c = core.afx2daw_channels.lock();
        let l = c.lease(key)?;
        if l.phase != ChannelPhase::Active {
            return Err(refuse(
                "release or recover the faulted AFX2DAW channel first",
            ));
        }
    }
    let limit = core
        .snapshot()
        .read_hydration
        .afx_limits
        .ok_or_else(|| refuse("processing profile missing"))?
        .slots_per_strip;
    let (native, expected_revision) = match &job.operation {
        ChannelOperation::RestoreNativeSettings {
            binding_revision, ..
        } => (true, binding_revision.as_deref()),
        _ => (false, None),
    };
    let desired = if native {
        decode_native(memento, limit)
    } else {
        decode(memento, limit)
    }
    .map_err(|e| refuse(&e))?;
    if memento
        .get("linked")
        .and_then(Value::as_bool)
        .is_some_and(|v| v != (key.width == 2))
    {
        return Err(refuse("settings cannot change the owned channel width"));
    }
    let mut s = current(core, io, p, job, key)?;
    let bindings = core.afx2daw_channels.lock().lease(key)?.bindings.clone();
    let backup = observed_owned(&s, key, &bindings)?;
    // A lossless editor operation must never require a lossy stock backup.
    if !native {
        let _ = encode_document(&backup).map_err(|e| refuse(&e))?;
    }
    if expected_revision.is_some_and(|r| {
        core.afx2daw_channels
            .lock()
            .lease(key)
            .map(|l| l.binding_revision.to_string())
            .as_deref()
            != Ok(r)
    }) {
        return Err(refuse("native editor assignment changed"));
    }
    let targets = [
        crate::hydration::ReadTarget::AfxAvailable,
        crate::hydration::ReadTarget::AfxRemainingFeatured,
    ];
    crate::hydration::hydrate_read_domains(
        io,
        p,
        &mut s,
        job.epoch,
        &targets,
        job.deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(2)),
    )
    .map_err(|e| e.to_string())?;
    for t in &targets {
        if let Some(e) = s.errors.get(&t.key()) {
            return Err(e.clone());
        }
    }
    let before: Vec<u8> = s.afx_strips[&key.master]
        .iter()
        .filter(|v| v.type_id != 0)
        .map(|v| v.type_id)
        .collect();
    let wanted: Vec<u8> = desired.effects.iter().map(|e| e.type_id).collect();
    for tid in wanted.iter().copied().collect::<BTreeSet<_>>() {
        let copies = i32::from(key.width);
        let growth = (wanted.iter().filter(|v| **v == tid).count() as i32
            - before.iter().filter(|v| **v == tid).count() as i32)
            * copies;
        let available = s
            .afx_available
            .as_ref()
            .and_then(|v| v.iter().find(|v| v.type_id == tid))
            .map(|v| i32::from(v.count))
            .ok_or_else(|| refuse("effect capacity is unavailable"))?;
        let featured = s
            .afx_remaining_featured
            .as_ref()
            .and_then(|v| v.iter().find(|v| v.type_id == tid))
            .map(|v| i32::from(v.count))
            .ok_or_else(|| refuse("licensed effect capacity is unavailable"))?;
        let used = s
            .afx_strips
            .values()
            .flatten()
            .filter(|v| v.type_id == tid)
            .count() as i32;
        let pool = if matches!(tid, 3 | 4)
            || ac_device::afx_config::firmware_banks::TYPES.contains(&tid)
        {
            2
        } else {
            16
        };
        if growth > available || growth > featured || used + growth > pool {
            return Err(refuse(
                "insufficient available, licensed or supported effect instances",
            ));
        }
    }
    core.publish_read_hydration(s.clone())?;
    {
        let mut c = core.afx2daw_channels.lock();
        let l = c.leases.get_mut(&key.lease_id).unwrap();
        l.binding_revision = l
            .binding_revision
            .checked_add(1)
            .ok_or_else(|| refuse("automation revision exhausted"))?;
        l.phase = ChannelPhase::Restoring;
    }
    let result = (|| {
        if before != wanted {
            let prefix = before
                .iter()
                .zip(&wanted)
                .take_while(|(a, b)| a == b)
                .count();
            while s.afx_strips[&key.master]
                .iter()
                .filter(|slot| slot.type_id != 0)
                .count()
                > prefix
            {
                let slots = s.afx_strips[&key.master].clone();
                let count = slots.iter().filter(|v| v.type_id != 0).count();
                control(
                    core,
                    io,
                    p,
                    job,
                    key,
                    ControlIntent::EditAfxRack {
                        strip: key.master,
                        expected: slots,
                        edit: AfxRackEdit::Remove {
                            slot: (count - 1) as u8,
                        },
                    },
                    revision,
                )?;
                s = *core.snapshot().read_hydration;
            }
            for type_id in wanted.into_iter().skip(prefix) {
                control(
                    core,
                    io,
                    p,
                    job,
                    key,
                    ControlIntent::EditAfxRack {
                        strip: key.master,
                        expected: s.afx_strips[&key.master].clone(),
                        edit: AfxRackEdit::Load { type_id },
                    },
                    revision,
                )?;
                s = *core.snapshot().read_hydration;
            }
        }
        for (position, e) in desired.effects.iter().enumerate() {
            s = *core.snapshot().read_hydration;
            let slot = s.afx_strips[&key.master][position].clone();
            if slot.type_id != e.type_id {
                return Err("AFX2DAW effect identity changed during settings restore".into());
            }
            let (tx, _) = mpsc::channel();
            device_control::execute_afx_read(
                core,
                io,
                p,
                job.epoch,
                &device_control::AfxReadJob {
                    epoch: job.epoch,
                    type_id: slot.type_id,
                    instance: slot.inst,
                    deadline: job.deadline,
                    cancelled: Arc::clone(&job.cancelled),
                    reply: tx,
                },
            )?;
            for band in if e.type_id == 1 {
                (0..5).map(Some).collect()
            } else {
                vec![None]
            } {
                let intent = configuration(e, slot.inst, band)?;
                match control(core, io, p, job, key, intent, revision) {
                    Ok(_) => (),
                    Err(e) if super::automation::unchanged_control(&e) => (),
                    Err(e) => return Err(e),
                }
            }
            let actual = core
                .snapshot()
                .read_hydration
                .afx_configs
                .get(&format!("{}#{}", slot.type_id, slot.inst))
                .and_then(|v| v.get("enabled"))
                .and_then(Value::as_u64)
                .ok_or("missing effect enable readback")?;
            if actual != u64::from(e.enabled) {
                control(
                    core,
                    io,
                    p,
                    job,
                    key,
                    ControlIntent::SetAfxBypass {
                        type_id: slot.type_id,
                        inst_id: slot.inst,
                        bypassed: !e.enabled,
                    },
                    revision,
                )?;
            }
        }
        s = current(core, io, p, job, key)?;
        core.afx2daw_channels
            .lock()
            .refresh_bindings(key, &s, Some(&desired.slots))?;
        let final_bindings = core.afx2daw_channels.lock().lease(key)?.bindings.clone();
        let observed = observed_owned(&s, key, &final_bindings)?;
        let final_value = if native {
            encode_native(&observed)
        } else {
            encode_document(&observed).map_err(|e| refuse(&e))?
        };
        let actual = if native {
            decode_native(&final_value, limit)
        } else {
            decode(&final_value, limit)
        }
        .map_err(|e| refuse(&e))?;
        if actual.effects != desired.effects {
            return Err("AFX2DAW final settings readback differs".into());
        }
        let mut channels = core.afx2daw_channels.lock();
        let l = channels.leases.get_mut(&key.lease_id).unwrap();
        l.phase = ChannelPhase::Active;
        l.error = None;
        channels.error = None;
        Ok(final_value)
    })();
    if let Err(ref e) = result {
        core.afx2daw_channels.lock().fault(key, e);
    }
    result
}

/// Fields outside the stock automation table still use bounded, typed edits.
/// All unrelated raw fields remain part of the same freshly observed effect.
pub fn apply_native_edit(
    current: &Effect,
    edit: &ac_ipc::afx2daw::NativeParameterEdit,
) -> Result<Effect, String> {
    use ac_ipc::afx2daw::NativeParameterEdit::*;
    let mut next = current.clone();
    match edit {
        CompressorTaw { value }
            if current.type_id == 2 && [65535, 2000, 5000, 10000, 15000, 20000].contains(value) =>
        {
            next.config["taw"] = (*value).into();
        }
        AmpModel { model } if current.type_id == 3 && *model <= 10 => {
            next.config["model"] = (*model).into()
        }
        EqFilter { band, filter }
            if current.type_id == 1
                && ((*band == 0 && [0, 4].contains(filter))
                    || (*band == 4 && [1, 3].contains(filter))
                    || ((1..=3).contains(band) && *filter == 2)) =>
        {
            let b = next
                .config
                .get_mut("biquads")
                .and_then(Value::as_array_mut)
                .and_then(|v| v.get_mut(usize::from(*band)))
                .ok_or("missing native EQ band")?;
            b["ftype"] = (*filter).into();
            if [3, 4].contains(filter) {
                b["gain"] = 0.into();
            }
        }
        CabinetPosition { coordinate, value }
            if current.type_id == 4
                && [
                    "mic_a_x",
                    "mic_a_y",
                    "mic_a_dist",
                    "mic_b_x",
                    "mic_b_y",
                    "mic_b_dist",
                ]
                .contains(&coordinate.as_str())
                && value.is_finite()
                && (0.0..=1.0).contains(value) =>
        {
            // Python round(value, 3) rounds the actual binary input. Formatting
            // to fixed precision avoids a double-rounded value * 1000.
            for field in [
                "mic_a_x",
                "mic_a_y",
                "mic_a_dist",
                "mic_b_x",
                "mic_b_y",
                "mic_b_dist",
            ] {
                let n = if field == coordinate {
                    *value
                } else {
                    next.config[field]
                        .as_f64()
                        .ok_or("missing cabinet position")?
                };
                next.config[field] = format!("{n:.3}")
                    .parse::<f64>()
                    .map_err(|e| e.to_string())?
                    .into();
            }
        }
        CabinetChoice { field, value }
            if current.type_id == 4
                && [
                    "model",
                    "mic_a_model",
                    "mic_b_model",
                    "mic_a_spkr",
                    "mic_b_spkr",
                    "mic_a_phase_inv",
                ]
                .contains(&field.as_str()) =>
        {
            let maximum = ac_device::afx_config::cabinet::FIELDS
                .iter()
                .find(|f| f.0 == field)
                .ok_or("unknown cabinet field")?
                .3;
            if f64::from(*value) > maximum {
                return Err("cabinet choice is out of range".into());
            }
            next.config[field] = (*value).into();
            for name in [
                "mic_a_x",
                "mic_a_y",
                "mic_a_dist",
                "mic_b_x",
                "mic_b_y",
                "mic_b_dist",
            ] {
                let n = next.config[name]
                    .as_f64()
                    .ok_or("missing cabinet position")?;
                next.config[name] = format!("{n:.3}")
                    .parse::<f64>()
                    .map_err(|e| e.to_string())?
                    .into();
            }
        }
        _ => {
            return Err(
                "native parameter does not match the selected processor or its supported range"
                    .into(),
            )
        }
    }
    let mut raw = next.config.clone();
    raw["enabled"] = u8::from(next.enabled).into();
    super::automation::observed(next.type_id, &raw)
}
#[allow(clippy::too_many_arguments)]
pub(super) fn edit_native<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    key: ChannelKey,
    expected: &str,
    target: (u8, u8),
    edit: &ac_ipc::afx2daw::NativeParameterEdit,
    revision: &mut u64,
) -> Result<ChannelReply, String> {
    let require_assignment = || -> Result<Vec<ChannelBinding>, String> {
        let channels = core.afx2daw_channels.lock();
        let l = channels.lease(key)?;
        if l.phase != ChannelPhase::Active || l.binding_revision.to_string() != expected {
            return Err(refuse("native editor assignment changed"));
        }
        Ok(l.bindings.clone())
    };
    require_assignment()?;
    let state = current(core, io, p, job, key)?;
    let bindings = require_assignment()?;
    let doc = observed_owned(&state, key, &bindings)?;
    let (position, type_id) = target;
    let effect = doc
        .effects
        .get(usize::from(position))
        .filter(|e| e.type_id == type_id)
        .ok_or_else(|| refuse("native editor processor changed"))?;
    let next = apply_native_edit(effect, edit).map_err(|e| refuse(&e))?;
    if next == *effect {
        return Ok(ChannelReply::Automation(
            ac_ipc::afx2daw::AutomationReceipt {
                disposition: ac_ipc::afx2daw::AutomationDisposition::Unchanged,
                control: None,
                suppress_immediate_feedback: true,
            },
        ));
    }
    let instance = bindings
        .iter()
        .find(|b| b.physical_slot == position && b.type_id == type_id)
        .ok_or_else(|| refuse("native editor binding missing"))?
        .instance;
    let band = if let ac_ipc::afx2daw::NativeParameterEdit::EqFilter { band, .. } = edit {
        Some(usize::from(*band))
    } else {
        None
    };
    let result = control(
        core,
        io,
        p,
        job,
        key,
        configuration(&next, instance, band)?,
        revision,
    )
    .map(ChannelReply::Control);
    if let Err(ref e) = result {
        if !e.contains("no SET transmitted") {
            core.afx2daw_channels.lock().fault(key, e)
        }
    }
    result
}
