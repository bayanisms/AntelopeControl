//! Persisted device meaning for the checkpoint-to-exit comparison.
//! Telemetry, pool addresses and unused routing tails do not change a session.
use ac_ipc::session_activity::Observation;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

fn fields(value: &Value, names: &[&str]) -> Value {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    Value::Object(
        names
            .iter()
            .filter_map(|name| object.get(*name).map(|v| ((*name).into(), v.clone())))
            .collect(),
    )
}

fn rows(value: &Value, limit: usize, project: impl Fn(usize, &Value) -> Value) -> Value {
    value.as_array().map_or_else(
        || value.clone(),
        |rows| {
            Value::Array(
                rows.iter()
                    .take(limit)
                    .enumerate()
                    .map(|(i, v)| project(i, v))
                    .collect(),
            )
        },
    )
}

pub(super) fn persisted(observation: &Observation) -> Result<Value, String> {
    observation.validate()?;
    let snapshot = serde_json::to_value(&observation.snapshot).map_err(|e| e.to_string())?;
    let c = &snapshot["decoded_0x73"];
    let d = &snapshot["read_hydration"];
    let mut cyclic = fields(
        c,
        &[
            "sync_source",
            "brightness",
            "monitor_trim",
            "freq_left",
            "freq_right",
            "level",
            "mute_left",
            "mute_right",
        ],
    );
    if let Some(cyclic) = cyclic.as_object_mut() {
        if c["sync_source"] == 0 {
            cyclic.insert("base_index".into(), c["base_index"].clone());
        }
        cyclic.insert(
            "preamps".into(),
            rows(&c["preamps"], 4, |_, v| {
                fields(v, &["type", "phase_inv", "phantom", "hpf", "zero_cross"])
            }),
        );
        for (name, count) in [("preamp_gains", 4), ("adat_gains", 8), ("spdif_gains", 2)] {
            cyclic.insert(name.into(), rows(&c[name], count, |_, v| v.clone()));
        }
        cyclic.insert(
            "volumes".into(),
            rows(&c["volumes"], 6, |i, v| {
                fields(
                    v,
                    if i < 5 {
                        &["volume", "mute", "dim_on"]
                    } else {
                        &["volume", "mute"]
                    },
                )
            }),
        );
        cyclic.insert(
            "pm_bank_src".into(),
            rows(&c["pm_bank_src"], 1, |_, v| v.clone()),
        );
    }
    let mixers: Map<String, Value> = (0..4)
        .map(|bank| {
            let key = bank.to_string();
            let value = rows(&d["mixers"][&key], 33, |i, v| {
                fields(
                    v,
                    if i == 0 {
                        &["level"]
                    } else {
                        &["level", "pan", "mute", "solo"]
                    },
                )
            });
            (key, value)
        })
        .collect();
    static ROUTING: OnceLock<Value> = OnceLock::new();
    let routing = ROUTING.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/routing_map_1.9.22.json"
        ))
        .expect("validated stock routing map")
    });
    let banks: Map<String, Value> = routing["destination_groups"]
        .as_array()
        .ok_or("Routing group metadata unavailable")?
        .iter()
        .map(|group| {
            let key = group["wire_index"].to_string();
            let count = group["channels"].as_array().map_or(0, Vec::len);
            (
                key.clone(),
                rows(&d["routing_banks"][&key], count, |_, v| {
                    fields(v, &["in_periph_id", "in_chann"])
                }),
            )
        })
        .collect();
    let strips: Map<String, Value> = (0..36)
        .map(|strip| {
            let key = strip.to_string();
            let slots = rows(&d["afx_strips"][&key], 4, |_, slot| {
                let type_id = slot["type_id"].clone();
                if type_id == 0 {
                    return json!({"type_id":0});
                }
                let address = format!("{}#{}", type_id, slot["inst"]);
                json!({"type_id":type_id,"parameters":d["afx_configs"][&address]})
            });
            (key, slots)
        })
        .collect();
    let trim = d["trim_configs"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["trim_id"] == 1))
        .cloned()
        .unwrap_or(Value::Null);
    let mut trim_projected = fields(&trim, &["control"]);
    if let Some(object) = trim_projected.as_object_mut() {
        object.insert(
            "levels".into(),
            rows(&trim["levels"], 4, |_, v| fields(v, &["whole", "fract"])),
        );
    }
    let sends = d["reverb_sends"].as_array().map_or(Value::Null, |rows| {
        Value::Array(
            rows.iter()
                .skip(1)
                .take(16)
                .map(|v| fields(v, &["level", "pan", "mute", "solo"]))
                .collect(),
        )
    });
    Ok(json!({
        "cyclic":cyclic,"mixers":mixers,"routing_banks":banks,
        "stereo_links":fields(&d["stereo_links"],&["preamps","mixer","afx"]),
        "reverb_config":fields(&d["reverb_config"],&["room_size","color","predelay","density","early_ref_gain","late_ref_delay","richness","reverb_time","reverb_level","on"]),
        "reverb_returns":rows(&d["reverb_returns"],4,|_,v|fields(v,&["level","mute"])),
        "reverb_sends":sends,"mic_emulations":rows(&d["mic_emulations"],4,|_,v|fields(v,&["target","emu_model","ch_swap","pattern"])),
        "line_out_trims":trim_projected,"panning_law":d["panning_law"],"afx_strips":strips,
        "unavailable_domains":d["errors"]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn observation() -> Observation {
        let mut snapshot = serde_json::to_value(ac_ipc::DaemonSnapshot::default()).unwrap();
        snapshot["decoded_0x73"] = json!({"sync_source":0,"base_index":0,"brightness":50,"preamp_gains":[10,20,30,40],"peaks_preamp":[1,2,3,4]});
        snapshot["read_hydration"]["afx_strips"] = json!({"0":[{"type_id":3,"inst":0},{"type_id":0,"inst":0},{"type_id":0,"inst":0},{"type_id":0,"inst":0}]});
        snapshot["read_hydration"]["afx_configs"] =
            json!({"3#0":{"enabled":1,"gain":10},"3#1":{"enabled":1,"gain":10}});
        snapshot["read_hydration"]["routing_banks"] = json!({"0":[]});
        snapshot["read_hydration"]["routing_banks"]["0"] =
            Value::Array(vec![json!({"in_periph_id":0,"in_chann":0}); 64]);
        Observation {
            snapshot: serde_json::from_value(snapshot).unwrap(),
            activity: ac_ipc::session_activity::Summary {
                daemon_instance_id: "1".repeat(32),
                mutation_revision: 0,
                unsettled_mutations: 0,
                uncertain_since_revision: None,
            },
        }
    }
    fn changed(original: &Observation, change: impl FnOnce(&mut Value)) -> Observation {
        let mut value = serde_json::to_value(original).unwrap();
        change(&mut value);
        serde_json::from_value(value).unwrap()
    }
    #[test]
    fn physical_gain_or_persistent_setting_changes_invalidate_even_without_mutation_revision() {
        let before = observation();
        let expected = persisted(&before).unwrap();
        for pointer in [
            "/snapshot/decoded_0x73/preamp_gains/0",
            "/snapshot/decoded_0x73/brightness",
            "/snapshot/read_hydration/afx_configs/3#0/gain",
        ] {
            let after = changed(&before, |v| *v.pointer_mut(pointer).unwrap() = json!(42));
            assert_eq!(after.activity, before.activity);
            assert_ne!(persisted(&after).unwrap(), expected, "{pointer}");
        }
    }
    #[test]
    fn telemetry_unused_tails_and_external_follow_rate_do_not_manufacture_unsaved_changes() {
        let before = observation();
        let after = changed(&before, |v| {
            v["snapshot"]["decoded_frames"] = json!(999);
            v["snapshot"]["decoded_0x73"]["peaks_preamp"] = json!([9, 9, 9, 9]);
            v["snapshot"]["read_hydration"]["routing_banks"]["0"][63]["in_chann"] = json!(31);
        });
        assert_eq!(persisted(&before).unwrap(), persisted(&after).unwrap());
        let external = changed(&before, |v| {
            v["snapshot"]["decoded_0x73"]["sync_source"] = json!(1)
        });
        let different_rate = changed(&external, |v| {
            v["snapshot"]["decoded_0x73"]["base_index"] = json!(5)
        });
        assert_eq!(
            persisted(&external).unwrap(),
            persisted(&different_rate).unwrap()
        );
    }
    #[test]
    fn afx_instance_reallocation_with_equal_slot_parameters_keeps_logical_meaning() {
        let before = observation();
        let after = changed(&before, |v| {
            v["snapshot"]["read_hydration"]["afx_strips"]["0"][0]["inst"] = json!(1)
        });
        assert_eq!(persisted(&before).unwrap(), persisted(&after).unwrap());
        let changed_parameter = changed(&after, |v| {
            v["snapshot"]["read_hydration"]["afx_configs"]["3#1"]["gain"] = json!(11)
        });
        assert_ne!(
            persisted(&before).unwrap(),
            persisted(&changed_parameter).unwrap()
        );
    }
}
