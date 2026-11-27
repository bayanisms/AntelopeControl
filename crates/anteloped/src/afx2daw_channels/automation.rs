//! Stock automation callbacks -> the existing owned, typed transactions.
//! Translation is pure. The worker below supplies fresh observations and lease
//! revisions before permitting any hardware operation. No feedback is echoed.
use super::*;
use ac_device::afx2daw::automation::{Action, Binding, Catalog, Owner, Resolution, Session};
use ac_ipc::afx2daw::{AutomationDisposition, AutomationReceipt};
use serde_json::{json, Value};
use std::sync::OnceLock;

fn contract() -> Result<&'static Value, String> {
    static DATA: OnceLock<Result<Value, String>> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx2daw_control_stock_1.9.22.json"
        ))
        .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(Clone::clone)
}
fn effect(type_id: u8) -> Result<&'static Value, String> {
    contract()?
        .get("effects")
        .and_then(Value::as_array)
        .and_then(|es| {
            es.iter()
                .find(|e| e["type_id"].as_u64() == Some(u64::from(type_id)))
        })
        .ok_or_else(|| "effect has no stock automation adapter".into())
}
/// The same stock widget observation used by rendering and confirmed feedback.
pub fn observed_ui_value(current: &settings::Effect, index: usize) -> Result<Option<f64>, String> {
    let c = effect(current.type_id)?["controls"]
        .as_array()
        .and_then(|v| v.get(index))
        .ok_or("unknown observed control")?;
    if c["only_model"]
        .as_u64()
        .is_some_and(|m| current.config["model"].as_u64() != Some(m))
    {
        return Ok(None);
    }
    if c["bypass"] == true {
        return Ok(Some(f64::from(u8::from(!current.enabled))));
    }
    let field = c["field"].as_str().ok_or("missing control field")?;
    let config = if let Some(band) = c["band"].as_u64() {
        current
            .config
            .get("biquads")
            .and_then(Value::as_array)
            .and_then(|v| v.get(band as usize))
            .ok_or("missing equalizer band")?
    } else {
        &current.config
    };
    let value = config[field]
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or("invalid observed control value")?;
    Ok(Some(value.clamp(
        integer(c, "minimum")? as f64,
        integer(c, "maximum")? as f64,
    )))
}
/// Controls from different amp views may address the same physical field.
pub fn control_identity(type_id: u8, index: usize) -> Result<String, String> {
    let c = effect(type_id)?["controls"]
        .as_array()
        .and_then(|v| v.get(index))
        .ok_or("unknown control identity")?;
    if c["bypass"] == true {
        return Ok("bypass".into());
    }
    Ok(format!(
        "{}:{}",
        c["field"].as_str().ok_or("control field missing")?,
        c["band"]
    ))
}
fn integer(v: &Value, name: &str) -> Result<i64, String> {
    v.get(name)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("missing integer {name}"))
}
fn eq_values(v: &Value, band: usize) -> Result<Value, String> {
    if band >= 5 {
        return Err("invalid ClearQ band".into());
    }
    let controls = effect(1)?["controls"]
        .as_array()
        .ok_or("invalid compiled ClearQ controls")?;
    let mut out = serde_json::Map::new();
    for (offset, name) in ["freq", "gain", "qual"].iter().enumerate() {
        let c = &controls[band * 3 + offset];
        out.insert(
            (*name).into(),
            integer(v, name)?
                .clamp(integer(c, "minimum")?, integer(c, "maximum")?)
                .into(),
        );
    }
    Ok(Value::Object(out))
}
/// Stock .afx stores button indices, not the wire filter-family enumeration.
/// Canonical stock export orders freq, gain, qual, filter: selecting HPF/LPF
/// last zeros gain through the original filter-button callback.
pub fn decode_eq_band(v: &Value, band: usize) -> Result<Value, String> {
    let mut out = eq_values(v, band)?;
    let f = integer(v, "ftype")?.clamp(0, if matches!(band, 0 | 4) { 3 } else { 2 });
    let wire = match band {
        0 => {
            if f == 3 {
                4
            } else {
                0
            }
        }
        4 => {
            if f == 3 {
                3
            } else {
                1
            }
        }
        _ => 2,
    };
    if matches!(band, 0 | 4) && f == 3 {
        out["gain"] = 0.into();
    }
    out["ftype"] = wire.into();
    Ok(out)
}
/// Project a fresh wire observation into a newly synchronized stock widget.
pub fn encode_eq_band(v: &Value, band: usize) -> Result<Value, String> {
    let mut out = eq_values(v, band)?;
    let f = integer(v, "ftype")?;
    let allowed = match band {
        0 => matches!(f, 0 | 4),
        4 => matches!(f, 1 | 3),
        _ => f == 2,
    };
    if !allowed {
        return Err("ClearQ filter shape is unavailable in this stock preset band; save a full session instead".into());
    }
    out["ftype"] = if (band == 0 && f == 4) || (band == 4 && f == 3) {
        3
    } else {
        match integer(&out, "gain")?.cmp(&0) {
            std::cmp::Ordering::Greater => 1,
            std::cmp::Ordering::Less => 2,
            _ => 0,
        }
    }
    .into();
    Ok(out)
}

#[derive(Debug, PartialEq)]
pub enum Plan {
    Ignored,
    Unchanged,
    Control(ControlIntent),
}

/// Complete parameter state from the addressed reply, retaining siblings and
/// converting signed-byte feedback through the same qualified field contract.
pub fn observed(type_id: u8, raw: &Value) -> Result<settings::Effect, String> {
    let config = if type_id == 1 {
        let bands = raw
            .get("biquads")
            .and_then(Value::as_array)
            .filter(|v| v.len() == 5)
            .ok_or("five observed ClearQ bands required")?;
        let mut out = Vec::new();
        for (i, b) in bands.iter().enumerate() {
            let mut b = b.as_object().ok_or("invalid ClearQ band")?.clone();
            b.insert("strip_id".into(), i.into());
            let mut v = settings::fields(1, &Value::Object(b))?;
            v.as_object_mut().unwrap().remove("strip_id");
            out.push(v);
        }
        json!({"biquads":out})
    } else {
        settings::fields(type_id, raw)?
    };
    if type_id == 2 && (config["ctrl"] != 0 || !matches!(config["linked"].as_u64(), Some(0 | 1))) {
        return Err("unsupported PowerFFC control or link byte".into());
    }
    Ok(settings::Effect {
        type_id,
        config,
        enabled: settings::bool_byte(raw.get("enabled").ok_or("missing enabled byte")?)?,
    })
}

/// The Action is produced by the stock numeric/name dispatcher. Its owner and
/// assignment revision must still be validated by its Session before use.
pub fn plan(
    catalog: &Catalog,
    action: &Action,
    current: &settings::Effect,
) -> Result<Plan, String> {
    let tid = action.type_id();
    let e = effect(tid)?;
    let c = e["controls"]
        .as_array()
        .and_then(|v| v.get(action.local_index()))
        .ok_or("missing stock control adapter")?;
    if current.type_id != tid
        || e["automation_idx"].as_u64() != Some(u64::from(action.binding().automation_idx))
        || c["name"].as_str()
            != Some(catalog.parameter_name(action.binding().automation_idx, action.local_index())?)
        || !(integer(c, "minimum")?..=integer(c, "maximum")?).contains(&action.ui_value())
    {
        return Err("automation adapter does not match its catalog or observation".into());
    }
    let value = action.ui_value();
    if c["bypass"] == true {
        if c["only_model"]
            .as_u64()
            .is_some_and(|model| current.config["model"].as_u64() != Some(model))
        {
            return Ok(Plan::Ignored);
        }
        return if current.enabled == (value == 0) {
            Ok(Plan::Unchanged)
        } else {
            Ok(Plan::Control(ControlIntent::SetAfxBypass {
                type_id: tid,
                inst_id: action.binding().instance,
                bypassed: value != 0,
            }))
        };
    }
    let field = c["field"].as_str().ok_or("missing stock field")?;
    let band = c["band"].as_u64().map(|n| n as usize);
    let mut next = current.clone();
    let target = if let Some(i) = band {
        next.config
            .get_mut("biquads")
            .and_then(Value::as_array_mut)
            .and_then(|b| b.get_mut(i))
            .ok_or("missing observed ClearQ band")?
    } else {
        &mut next.config
    };
    if target.get(field).is_none() {
        return Err("observed parameter is missing".into());
    }
    // Stock widgets clamp observations to their own range before testing
    // equality. In particular, amp views share fields with different ranges.
    let displayed = target[field]
        .as_f64()
        .ok_or("invalid observed control value")?
        .clamp(integer(c, "minimum")? as f64, integer(c, "maximum")? as f64);
    if displayed == value as f64 {
        return Ok(Plan::Unchanged);
    }
    target[field] = value.into();
    if next.config == current.config {
        return Ok(Plan::Unchanged);
    }
    if tid == 4 {
        // Stock generate_ir calls save_to_memento, which rounds the six mic
        // coordinates to three decimals. Observations are normalized float32;
        // multiplying these by 1000 is exact within binary64's precision.
        for field in [
            "mic_a_x",
            "mic_a_y",
            "mic_a_dist",
            "mic_b_x",
            "mic_b_y",
            "mic_b_dist",
        ] {
            let n = next.config[field]
                .as_f64()
                .ok_or("missing cabinet mic coordinate")?;
            next.config[field] = ((n * 1000.).round_ties_even() / 1000.).into();
        }
    }
    settings::configuration(&next, action.binding().instance, band).map(Plan::Control)
}

fn receipt(disposition: AutomationDisposition, control: Option<ControlReceipt>) -> ChannelReply {
    ChannelReply::Automation(AutomationReceipt {
        disposition,
        control,
        suppress_immediate_feedback: true,
    })
}

// Only these complete executor errors establish that this control sent no SET.
// A post-SET verification error can contain the same words as opaque IO data.
pub(super) fn unchanged_control(error: &str) -> bool {
    matches!(
        error,
        "control already has this value; no SET transmitted"
            | "AFX link already has this value; no SET transmitted"
    )
}

/// Project a pending plugin value through the same adapter, without I/O. This
/// is desired saved state, never a hardware observation or a control receipt.
pub fn project(
    catalog: &Catalog,
    action: &Action,
    current: &settings::Effect,
) -> Result<settings::Effect, String> {
    let mut next = current.clone();
    match plan(catalog, action, current)? {
        Plan::Ignored | Plan::Unchanged => {}
        Plan::Control(ControlIntent::SetAfxBypass { bypassed, .. }) => next.enabled = !bypassed,
        Plan::Control(ControlIntent::SetAfxConf { mut values, .. }) => {
            if current.type_id == 1 {
                let band = values
                    .remove("strip_id")
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n < 5)
                    .ok_or("missing ClearQ band")?;
                next.config["biquads"][band] =
                    serde_json::to_value(values).map_err(|e| e.to_string())?;
            } else {
                next.config = serde_json::to_value(values).map_err(|e| e.to_string())?;
            }
        }
        Plan::Control(ControlIntent::SetCabinetConf { values, .. }) => {
            next.config = serde_json::to_value(values).map_err(|e| e.to_string())?
        }
        _ => return Err("automation adapter returned an unsupported intent".into()),
    }
    Ok(next)
}
fn assignment(
    core: &DaemonCore,
    key: ChannelKey,
    revision: &str,
) -> Result<ac_ipc::afx2daw::ChannelLease, String> {
    let channels = core.afx2daw_channels.lock();
    let l = channels.lease(key)?;
    if l.phase != ChannelPhase::Active || l.binding_revision.to_string() != revision {
        return Err(refuse(
            "AFX2DAW automation assignment changed; discard the queued event",
        ));
    }
    Ok(l.clone())
}
pub(super) fn execute<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    revision: &mut u64,
) -> Result<ChannelReply, String> {
    let ChannelOperation::Automate {
        key,
        binding_revision: version,
        frame_hex: frame,
    } = &job.operation
    else {
        return Err(refuse("expected an automation operation"));
    };
    let key = *key;
    let l = assignment(core, key, version)?;
    if frame.len()
        > 2 * (ac_device::afx2daw::wire::HEADER_BYTES + ac_device::afx2daw::wire::MAX_PAYLOAD_BYTES)
    {
        return Err(refuse("automation frame exceeds its bound"));
    }
    let frame = hex::decode(frame).map_err(|_| refuse("invalid automation frame hex"))?;
    let slots = core
        .snapshot()
        .read_hydration
        .afx_limits
        .ok_or_else(|| refuse("processing profile missing"))?
        .slots_per_strip;
    let catalog = Catalog::stock(slots).map_err(|e| refuse(&e))?;
    let owner = Owner::new(key.device_epoch, key.lease_id, key.master, key.width)
        .map_err(|e| refuse(&e))?;
    let mut session = Session::new(owner, catalog.clone());
    let bindings = l
        .bindings
        .iter()
        .map(|b| {
            Ok(Binding {
                automation_idx: catalog
                    .automation_index(b.type_id)
                    .ok_or_else(|| refuse("effect has no automation index"))?,
                automation_slot: b.automation_slot,
                physical_slot: b.physical_slot,
                instance: b.instance,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    session
        .replace_bindings(owner, &bindings)
        .map_err(|e| refuse(&e))?;
    let action = match session.resolve(owner, &frame).map_err(|e| refuse(&e))? {
        Resolution::Value(a) => a,
        Resolution::Change | Resolution::Unassigned => {
            return Ok(receipt(AutomationDisposition::Ignored, None))
        }
    };
    let s = settings::current(core, io, p, job, key)?;
    assignment(core, key, version)?;
    session
        .validate_action(owner, &action)
        .map_err(|e| refuse(&e))?;
    // Confirm both owned states before using the ordinary stereo transaction.
    settings::observed_document(core, key, &s)?;
    let raw = s
        .afx_configs
        .get(&format!(
            "{}#{}",
            action.type_id(),
            action.binding().instance
        ))
        .ok_or_else(|| refuse("fresh automation parameters missing"))?;
    let observed = observed(
        action.type_id(),
        &serde_json::to_value(raw).map_err(|e| refuse(&e.to_string()))?,
    )
    .map_err(|e| refuse(&e))?;
    match plan(&catalog, &action, &observed).map_err(|e| refuse(&e))? {
        Plan::Ignored => Ok(receipt(AutomationDisposition::Ignored, None)),
        Plan::Unchanged => Ok(receipt(AutomationDisposition::Unchanged, None)),
        Plan::Control(intent) => {
            assignment(core, key, version)?;
            session
                .validate_action(owner, &action)
                .map_err(|e| refuse(&e))?;
            match super::control(core, io, p, job, key, intent, revision) {
                Ok(r) => Ok(receipt(AutomationDisposition::Applied, Some(r))),
                Err(e) if unchanged_control(&e) => {
                    Ok(receipt(AutomationDisposition::Unchanged, None))
                }
                Err(e) => {
                    if e.starts_with("after SET read failed: ") || !e.contains("no SET transmitted")
                    {
                        core.afx2daw_channels.lock().fault(key, &e);
                    }
                    Err(e)
                }
            }
        }
    }
}
