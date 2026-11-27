//! Stock 1.9.22 PM_CONFIG with the USER_BANK_A and MIXER selectors. Both are
//! reported; only USER_BANK_A is ever switched. No AFX 0x83 guesses.
use serde_json::{json, Value};

pub const SOURCES: [&str; 23] = [
    "Preamp",
    "Computer playback",
    "ADAT input",
    "S/PDIF input",
    "AFX output",
    "Mixer 1 L/R",
    "Mixer 2 L/R",
    "Mixer 3 L/R",
    "Mixer 4 L/R",
    "Line output",
    "Headphones 1",
    "Headphones 2",
    "Headphones 3",
    "Headphones 4",
    "Monitor",
    "Computer record",
    "ADAT output",
    "S/PDIF output",
    "AFX input",
    "Mixer 1 channels",
    "Mixer 2 channels",
    "Mixer 3 channels",
    "Mixer 4 channels",
];

pub fn payload(decoded: &Value, authoritative: bool) -> Value {
    if !authoritative {
        return Value::Null;
    }
    let selector = |bank: usize| {
        decoded
            .pointer(&format!("/pm_bank_src/{bank}"))
            .and_then(Value::as_u64)
            .filter(|v| *v < 23)
    };
    let (source, mixer_source) = (selector(0), selector(1));
    let mut groups = Vec::new();
    for (id, label, pointer, count) in [
        ("preamp", "Preamp", "/peaks_preamp", 4),
        ("dynamic", "Selected meter bank", "/peaks_meters", 32),
        ("mixer", "Mixer meter bank", "/peaks_mixer", 32),
        ("adat_in", "ADAT input", "/peaks_adat", 8),
        ("spdif_in", "S/PDIF input", "/peaks_spdif", 2),
        ("spdif_out", "S/PDIF output", "/peaks_spdif_out", 2),
        ("reverb_in", "Reverb input", "/peaks_reverb/0/in_peaks", 2),
        (
            "reverb_out",
            "Reverb output",
            "/peaks_reverb/0/out_peaks",
            2,
        ),
    ] {
        // Dynamic bytes have no channel identity without this same report's
        // selector. Incomplete/invalid groups stay unavailable, never zeroed.
        if (id == "dynamic" && source.is_none()) || (id == "mixer" && mixer_source.is_none()) {
            continue;
        }
        let Some(raw) = decoded.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        if raw.len() < count
            || raw
                .iter()
                .take(count)
                .any(|v| v.as_u64().is_none_or(|v| v > 255))
        {
            continue;
        }
        let meters: Vec<_> = raw.iter().take(count).enumerate().map(|(i, v)| {
            let raw = v.as_u64().unwrap();
            json!({"position": i, "raw":raw, "level":1.0-raw.min(60) as f64/60.0, "clip":raw==0})
        }).collect();
        groups.push(json!({"id":id,"label":label,"meters":meters}));
    }
    json!({"source":source,"source_name":source.map(|v|SOURCES[v as usize]),"mixer_source":mixer_source,
        "sources":SOURCES.iter().enumerate().map(|(id,name)|json!({"id":id,"name":name})).collect::<Vec<_>>(),"groups":groups})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stock_banks_scale_and_clip_match_every_byte() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/trim_meter_1.9.22.json"
        ))
        .unwrap();
        for (i, name) in SOURCES.iter().enumerate() {
            assert_eq!(fixture["meter_set_vectors"][i]["name"], *name);
        }
        for raw in 0..=255 {
            let dto = payload(
                &json!({"pm_bank_src":[14,19],"peaks_meters":vec![raw;32],"peaks_mixer":vec![raw;32],
                    "peaks_preamp":vec![raw;12],"peaks_adat":vec![raw;16],"peaks_spdif":[raw,raw]}),
                true,
            );
            for (id, count) in [
                ("preamp", 4),
                ("dynamic", 32),
                ("mixer", 32),
                ("adat_in", 8),
                ("spdif_in", 2),
            ] {
                let meters = &group(&dto, id)["meters"];
                assert_eq!(meters.as_array().unwrap().len(), count);
                assert_eq!(meters[count - 1]["clip"], raw == 0);
                assert_eq!(
                    meters[count - 1]["level"],
                    1.0 - f64::from(raw.min(60)) / 60.0
                );
            }
            assert_eq!(
                (dto["source"].as_u64(), dto["mixer_source"].as_u64()),
                (Some(14), Some(19))
            );
        }
    }
    #[test]
    fn unavailable_invalid_and_disconnected_bytes_never_become_live_meters() {
        let full = json!({"pm_bank_src":[14],"peaks_meters":vec![20;32]});
        assert!(payload(&full, false).is_null());
        for invalid in [
            json!({"peaks_meters":vec![20;32]}),
            json!({"pm_bank_src":[255],"peaks_meters":vec![20;32]}),
            json!({"pm_bank_src":[14],"peaks_meters":[0,1]}),
            json!({"pm_bank_src":[14],"peaks_meters":vec![-1;32]}),
            // The mixer bank needs its own selector, not bank 0's.
            json!({"pm_bank_src":[14],"peaks_mixer":vec![20;32]}),
            json!({"pm_bank_src":[14,23],"peaks_mixer":vec![20;32]}),
        ] {
            assert!(payload(&invalid, true)["groups"]
                .as_array()
                .unwrap()
                .is_empty());
        }
        let dto = payload(
            &json!({"peaks_spdif_out":[0,60],"peaks_reverb":[{"in_peaks":[10,20],"out_peaks":[30,40]}]}),
            true,
        );
        assert_eq!(dto["groups"].as_array().unwrap().len(), 3);
        assert_eq!(group(&dto, "reverb_out")["meters"][1]["raw"], 40);
    }
    fn group<'a>(dto: &'a Value, id: &str) -> &'a Value {
        dto["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing"))
    }
}
