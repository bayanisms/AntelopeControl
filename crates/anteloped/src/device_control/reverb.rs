//! Stock Auraverb widget bounds and confirmed channel addresses.
use super::*;
pub(super) fn validate(intent: &ControlIntent) -> Result<(), String> {
    use ControlIntent::*;
    let valid = match intent {
        SetReverbConfig {
            mixer_id,
            room_size,
            color,
            predelay,
            density,
            early_ref_gain,
            late_ref_delay,
            richness,
            reverb_time,
            reverb_level,
            ..
        } => {
            *mixer_id == 0
                && *room_size <= 100
                && *color <= 100
                && *predelay <= 150
                && *density == 100
                && *early_ref_gain <= 100
                && *late_ref_delay <= 150
                && *richness <= 100
                && *reverb_time <= 100
                && (1..=100).contains(reverb_level)
        }
        SetReverbReturn {
            mixer_id, level, ..
        } => *mixer_id < 4 && (*level <= 90 || *level == 96),
        SetReverbSend {
            mixer_id,
            channel,
            level,
            pan,
            ..
        } => {
            *mixer_id == 0
                && (1..=16).contains(channel)
                && (0..=96).contains(level)
                && (2..=62).contains(pan)
        }
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err("Auraverb value/address outside the stock controls; no SET transmitted".into())
    }
}
