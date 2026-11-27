//! Stock Discrete4 input limits and mic-emulation interlocks.
use super::*;
pub(super) fn channel(intent: &ControlIntent) -> Option<u8> {
    match intent {
        ControlIntent::SetPreGain { channel, .. }
        | ControlIntent::SetPreType { channel, .. }
        | ControlIntent::SetPrePhase { channel, .. }
        | ControlIntent::SetPrePhantom { channel, .. } => Some(*channel),
        _ => None,
    }
}
pub(super) fn gain_range(kind: u64) -> Result<(i64, i64), String> {
    match kind {
        0 => Ok((-12, 65)),
        1 => Ok((-6, 20)),
        2 => Ok((0, 40)),
        _ => Err("unknown preamp input type; no SET transmitted".into()),
    }
}
pub(super) fn targets(
    intent: &ControlIntent,
    state: &ac_ipc::ReadHydration,
) -> Result<Vec<ControlIntent>, String> {
    let Some(channel) = channel(intent) else {
        return Ok(vec![]);
    };
    if channel >= 4 {
        return Err("preamp channel outside 0..3; no SET transmitted".into());
    }
    let rows = state
        .mic_emulations
        .as_ref()
        .filter(|v| v.len() == 4)
        .ok_or("complete mic state required; no SET transmitted")?;
    if rows.iter().any(|r| r.target > 5) {
        return Err("unknown mic target; no SET transmitted".into());
    }
    if rows[usize::from(channel)].target == 4 {
        if rows.iter().any(|r| r.target != 4) {
            return Err("incomplete Quadro mic group; no SET transmitted".into());
        }
        if let ControlIntent::SetPreGain { gain_raw, .. } = intent {
            return Ok((0..4)
                .filter(|v| *v != channel)
                .map(|channel| ControlIntent::SetPreGain {
                    channel,
                    gain_raw: *gain_raw,
                })
                .collect());
        }
    }
    if rows[usize::from(channel)].target == 1 {
        if rows[usize::from(channel ^ 1)].target != 1 {
            return Err("incomplete Duo mic group; no SET transmitted".into());
        }
        if let ControlIntent::SetPreGain { gain_raw, .. } = intent {
            return Ok(vec![ControlIntent::SetPreGain {
                channel: channel ^ 1,
                gain_raw: *gain_raw,
            }]);
        }
    }
    Ok(linked_partner(intent, state).into_iter().collect())
}
pub(super) fn validate(
    intent: &ControlIntent,
    state: &ac_ipc::ReadHydration,
    cyclic: &JsonValue,
) -> Result<(), String> {
    let Some(channel) = channel(intent) else {
        return Ok(());
    };
    if channel >= 4 {
        return Err("preamp channel outside 0..3; no SET transmitted".into());
    }
    let kind = cyclic
        .pointer(&format!("/preamps/{channel}/type"))
        .and_then(JsonValue::as_u64)
        .ok_or("preamp input type unavailable; no SET transmitted")?;
    let (lo, hi) = gain_range(kind)?;
    let target = state
        .mic_emulations
        .as_ref()
        .and_then(|v| v.get(usize::from(channel)))
        .ok_or("mic state unavailable; no SET transmitted")?
        .target;
    match intent {
        ControlIntent::SetPreGain { gain_raw, .. }
            if !(lo..=hi).contains(&i64::from(*gain_raw)) =>
        {
            Err(format!(
                "gain must be {lo}..{hi} dB for this input mode; no SET transmitted"
            ))
        }
        ControlIntent::SetPreType { pre_type, .. }
            if *pre_type > 2 || (*pre_type == 2 && channel >= 2) =>
        {
            Err("Instrument is available on preamps 1/2 only; no SET transmitted".into())
        }
        ControlIntent::SetPreType { pre_type, .. }
            if u64::from(*pre_type) != kind && target != 0 =>
        {
            Err("disable mic emulation before changing input type; no SET transmitted".into())
        }
        ControlIntent::SetPrePhase { .. } | ControlIntent::SetPrePhantom { .. } if target != 0 => {
            Err("phantom and polarity require emulation off; no SET transmitted".into())
        }
        // Hardware-verified on 1.9.22: line/instrument modes ignore 48V on.
        ControlIntent::SetPrePhantom { enabled: true, .. } if kind != 0 => {
            Err("48V requires mic input mode; no SET transmitted".into())
        }
        _ => Ok(()),
    }
}
