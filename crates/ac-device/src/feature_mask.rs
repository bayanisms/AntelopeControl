//! Stock Discrete4 1.9.22 feature-mask projection. The first byte and unknown
//! tail remain opaque. These flags do not replace AFX resource-bank reads.
use std::collections::BTreeMap;
mod catalog {
    include!("feature_mask_catalog.rs");
}
pub fn decode(payload: &[u8]) -> Result<BTreeMap<String, u8>, String> {
    if payload.len() != 200 {
        return Err("feature mask must contain exactly 200 bytes".into());
    }
    Ok(catalog::FIELDS
        .iter()
        .map(|(name, start, width)| {
            let mut value = 0;
            for bit in 0..usize::from(*width) {
                value |= ((payload[1 + (start + bit) / 8] >> ((start + bit) % 8)) & 1) << bit;
            }
            ((*name).into(), value)
        })
        .collect())
}

/// Stock Discrete4 `_force_afx_config` defaults and `create_widgets` feature
/// overrides, bounded by the physical 4/4/32 device profile. AFX2DAW here is
/// the existing feature bit; this does not query or enable DAW mode.
pub fn stock_afx_limits(payload: &[u8]) -> Result<ac_schema::AfxLimits, String> {
    let fields = decode(payload)?;
    Ok(ac_schema::AfxLimits {
        input_channels: if fields["afx_channels_present"] == 1 {
            fields["afx_channels"].min(4)
        } else {
            2
        },
        slots_per_strip: if fields["afx_strip_size_present"] == 1 {
            fields["afx_strip_size"].min(4)
        } else {
            2
        },
        daw_channels: if fields["afx2daw_enabled"] == 1 {
            32
        } else {
            0
        },
    })
}

/// The limits this app enforces: every routed input strip gets the full
/// physical chain whatever stock's feature overrides say. The FPGA's own
/// availability and resource reads remain the real ceiling.
pub fn afx_limits(payload: &[u8]) -> Result<ac_schema::AfxLimits, String> {
    Ok(ac_schema::AfxLimits {
        input_channels: 4,
        slots_per_strip: 4,
        ..stock_afx_limits(payload)?
    })
}
#[derive(Clone, Copy, Debug)]
pub struct MicModel {
    pub feature: &'static str,
    pub pattern: Option<(u8, u8)>,
}
pub fn mic_model(target: u8, model: u8) -> Option<MicModel> {
    catalog::MIC_MODELS
        .iter()
        .find(|(t, m, ..)| *t == target && *m == model)
        .map(|(_, _, feature, pattern, lo, hi)| MicModel {
            feature,
            pattern: pattern.then_some((*lo, *hi)),
        })
}
pub fn mic_enabled(features: &BTreeMap<String, u8>, target: u8, model: u8) -> bool {
    let family = match target {
        1 => "mic_emu_edge",
        2 => "mic_emu_verge",
        3 => "mic_emu_edge_solo",
        4 => "mic_emu_edge_quadro",
        _ => return false,
    };
    features.get("device_assigned") == Some(&1)
        && features.get(family) == Some(&1)
        && mic_model(target, model).is_some_and(|m| features.get(m.feature) == Some(&1))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn afx_profile_matches_128_stock_executions_and_observed_mask() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_profile_limits_stock_1.9.22.json"
        ))
        .unwrap();
        for row in fixture["vectors"]
            .as_array()
            .unwrap()
            .iter()
            .chain([&fixture["observed"]])
        {
            let raw = hex::decode(row["payload_hex"].as_str().unwrap()).unwrap();
            let stock = stock_afx_limits(&raw).unwrap();
            assert_eq!(
                serde_json::to_value(stock).unwrap(),
                row["supported_limits"]
            );
            let limits = afx_limits(&raw).unwrap();
            assert_eq!(
                (
                    limits.input_channels,
                    limits.slots_per_strip,
                    limits.daw_channels
                ),
                (4, 4, stock.daw_channels)
            );
            for strip in 0..=255 {
                let eligible = if strip < 4 {
                    strip < limits.input_channels
                } else {
                    strip < 36 && strip - 4 < limits.daw_channels
                };
                for count in 0..=5 {
                    assert_eq!(
                        limits.allows_chain(strip, count),
                        eligible && count <= usize::from(limits.slots_per_strip)
                    );
                }
            }
        }
        assert!(afx_limits(&[0; 199]).is_err());
        assert!(!ac_schema::AfxLimits {
            input_channels: 5,
            slots_per_strip: 4,
            daw_channels: 32
        }
        .allows_strip(0));
    }
    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/mic_stock_contract_1.9.22.json"
        ))
        .unwrap()
    }
    #[test]
    fn all_277_fields_match_original_stock_parser_including_real_capture() {
        for row in fixture()["feature_vectors"].as_array().unwrap() {
            let raw = hex::decode(row["payload_hex"].as_str().unwrap()).unwrap();
            let actual = serde_json::to_value(decode(&raw).unwrap()).unwrap();
            assert_eq!(actual, row["decoded"]);
        }
    }
    #[test]
    fn every_known_bit_and_opaque_prefix_tail_have_exact_positions() {
        for bit in 0..1600 {
            let mut raw = vec![0; 200];
            raw[bit / 8] = 1 << (bit % 8);
            let decoded = decode(&raw).unwrap();
            for (name, start, width) in catalog::FIELDS {
                let expected = if bit >= 8 + start && bit < 8 + start + usize::from(*width) {
                    1 << (bit - 8 - start)
                } else {
                    0
                };
                assert_eq!(usize::from(decoded[*name]), expected, "{name} bit {bit}");
            }
        }
        for size in [0, 199, 201] {
            assert!(decode(&vec![0; size]).is_err());
        }
    }
    #[test]
    fn model_presence_does_not_grant_licensing_or_other_profiles() {
        let none = decode(&[0; 200]).unwrap();
        let all = decode(&[255; 200]).unwrap();
        for (target, model, ..) in catalog::MIC_MODELS {
            assert!(!mic_enabled(&none, *target, *model));
            assert!(mic_enabled(&all, *target, *model));
        }
        assert!(mic_model(5, 0).is_none());
        assert!(mic_model(1, 19).is_none());
        assert!(!mic_enabled(&all, 0, 0));
        let mut unassigned = all;
        unassigned.insert("device_assigned".into(), 0);
        assert!(!mic_enabled(&unassigned, 1, 0));
    }
}
