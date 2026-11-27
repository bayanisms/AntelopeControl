//! Mic SET preflight against fresh stock feature flags and physical input mode.
use super::*;
pub(super) fn validate(
    intent: &ControlIntent,
    state: &ac_ipc::ReadHydration,
    cyclic: &JsonValue,
) -> Result<(), String> {
    let ControlIntent::SetMicEmulation {
        preamp,
        target,
        model,
        pattern,
        ..
    } = intent
    else {
        return Ok(());
    };
    if *preamp >= 4 {
        return Err("mic input outside 0..3; no SET transmitted".into());
    }
    // Disabled emulation retains its unused model/pattern bytes. Turning it
    // off must remain possible when features were unassigned or changed.
    if *target == 0 {
        return Ok(());
    }
    if cyclic
        .pointer(&format!("/preamps/{preamp}/type"))
        .and_then(JsonValue::as_u64)
        != Some(0)
    {
        return Err("mic emulation requires Mic input; no SET transmitted".into());
    }
    let raw = state
        .feature_mask
        .as_deref()
        .ok_or("fresh feature mask unavailable; no SET transmitted")?;
    let features = ac_device::feature_mask::decode(raw)?;
    let spec = ac_device::feature_mask::mic_model(*target, *model)
        .ok_or("unsupported Discrete4 mic target/model; no SET transmitted")?;
    if !ac_device::feature_mask::mic_enabled(&features, *target, *model) {
        return Err(
            "mic target/model is not enabled in the device feature mask; no SET transmitted".into(),
        );
    }
    if let Some((lo, hi)) = spec.pattern {
        // Stock retains the unused byte for fixed-pattern models.
        if lo != hi && !(lo..=hi).contains(pattern) {
            return Err(format!(
                "mic pattern must be {lo}..{hi}; no SET transmitted"
            ));
        }
    }
    Ok(())
}
