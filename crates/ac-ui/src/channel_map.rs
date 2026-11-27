//! Stock-confirmed logical identities. These are routing destinations, never
//! a fixed join onto the physical-input display order or write authority.
use serde_json::Value;
use std::sync::OnceLock;

fn map() -> &'static Value {
    static MAP: OnceLock<Value> = OnceLock::new();
    MAP.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/channel_map_1.9.22.json"
        ))
        .expect("validated stock channel map")
    })
}

pub fn mixer_record(bank: u8, record: usize) -> Option<&'static Value> {
    map()["mixer_banks"].get(usize::from(bank))?.get(record)
}

pub fn afx_strip(strip: u8) -> Option<&'static Value> {
    map()["afx_strips"].get(usize::from(strip))
}

fn routing_map() -> &'static Value {
    static ROUTING: OnceLock<Value> = OnceLock::new();
    ROUTING.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/routing_map_1.9.22.json"
        ))
        .expect("validated stock routing map")
    })
}

/// Channel availability comes from this generation's cyclic report, never a
/// sample-rate guess or a previously rendered routing bank.
pub fn routing_availability(decoded: &Value, authoritative: bool, epoch: u64) -> Value {
    if !authoritative || epoch == 0 {
        return Value::Null;
    }
    let Some(count) = decoded
        .get("adat_avail_channels")
        .and_then(Value::as_u64)
        .filter(|count| *count <= 8)
    else {
        return Value::Null;
    };
    serde_json::json!({"device_epoch": epoch.to_string(), "adat_channels": count})
}

/// Read-only patchbay view. Ignore unused tail entries, preserve unknown raw IDs.
pub fn routing_banks(reads: &ac_ipc::ReadHydration) -> Vec<Value> {
    routing_map()["destination_groups"].as_array().expect("routing groups").iter().map(|group| {
        let bank = group["wire_index"].as_u64().expect("bank") as u8;
        let records = reads.routing_banks.get(&bank).filter(|r| r.len() == 64);
        let entries: Vec<_> = group["channels"].as_array().expect("channels").iter().enumerate().filter_map(|(index, channel)| {
            let raw = records?.get(index)?;
            Some(serde_json::json!({"entry_index": index, "destination_uid": channel["uniqueid"],
                "destination_label": format!("{} {}", group["group_name"].as_str().unwrap_or(""), channel["name"].as_str().unwrap_or("")),
                "source": resolve_source(channel["uniqueid"].as_str()?, reads, &mut Vec::new()), "raw": raw}))
        }).collect();
        serde_json::json!({"bank": bank, "group_id": group["group_id"], "label": group["group_name"], "observed": records.is_some(), "entries": entries})
    }).collect()
}

/// Resolve only current GET state supplied by the epoch-filtered DTO builder.
/// Destination UIDs are opaque: CH33 in bank 11 is still local entry zero.
pub fn source(identity: Option<&Value>, reads: &ac_ipc::ReadHydration) -> Option<Value> {
    let uid = identity?["routing_destination_uid"].as_str()?;
    resolve_source(uid, reads, &mut Vec::new())
}

fn resolve_source(
    uid: &str,
    reads: &ac_ipc::ReadHydration,
    visited: &mut Vec<String>,
) -> Option<Value> {
    if visited.iter().any(|old| old == uid) {
        return Some(serde_json::json!({"label": "Routing loop", "status": "routing_loop"}));
    }
    visited.push(uid.into());
    let destinations = routing_map()["destination_groups"].as_array()?;
    let (bank, entry) = destinations.iter().find_map(|group| {
        let entry = group["channels"]
            .as_array()?
            .iter()
            .position(|ch| ch["uniqueid"] == uid)?;
        Some((group["wire_index"].as_u64()? as u8, entry))
    })?;
    let records = reads.routing_banks.get(&bank)?;
    if records.len() != 64 {
        return None;
    }
    let record = records.get(entry)?;
    let group = routing_map()["source_groups"].get(usize::from(record.in_periph_id))?;
    let channel = group["channels"].get(usize::from(record.in_chann))?;
    let source_uid = channel["uniqueid"].as_str()?;
    let label = if group["group_id"] == "MUTE0" {
        "Mute".to_owned()
    } else {
        format!(
            "{} {}",
            group["group_name"].as_str()?,
            channel["name"].as_str()?
        )
    };
    let mut result = serde_json::json!({
        "label": label, "source_uid": source_uid, "in_periph_id": record.in_periph_id,
        "in_chann": record.in_chann, "routing_bank": bank, "routing_entry_index": entry,
        "device_epoch": reads.device_epoch.to_string(), "status": "observed_get"
    });
    // An AFX output has one routed input. A mixer output is a sum and must not
    // be represented as one physical input. AFX2DAW has no destination here.
    if group["group_id"] == "AFX_OUT0" {
        let afx_uid = routing_map()["destination_groups"][9]["channels"]
            .get(usize::from(record.in_chann))?["uniqueid"]
            .as_str()?;
        if let Some(upstream) = resolve_source(afx_uid, reads, visited) {
            result["label"] = format!("{label} ← {}", upstream["label"].as_str()?).into();
            result["upstream"] = upstream;
        }
    }
    Some(result)
}

/// Stock source IDs and local channel indices for the native route editor.
pub fn routing_sources() -> Value {
    routing_map()["source_groups"].clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adat_availability_is_observed_current_and_bounded() {
        for count in 0..=8 {
            assert_eq!(
                routing_availability(&serde_json::json!({"adat_avail_channels":count}), true, 9),
                serde_json::json!({"device_epoch":"9","adat_channels":count})
            );
        }
        let report = serde_json::json!({"adat_avail_channels":4});
        assert!(routing_availability(&report, false, 9).is_null());
        assert!(routing_availability(&report, true, 0).is_null());
        for report in [
            serde_json::json!({}),
            serde_json::json!({"adat_avail_channels":-1}),
            serde_json::json!({"adat_avail_channels":9}),
            serde_json::json!({"adat_avail_channels":4.0}),
        ] {
            assert!(routing_availability(&report, true, 9).is_null());
        }
    }

    fn reads() -> ac_ipc::ReadHydration {
        let mut reads = ac_ipc::ReadHydration {
            device_epoch: 17,
            ..Default::default()
        };
        for bank in 9..=13 {
            reads.routing_banks.insert(
                bank,
                vec![
                    ac_ipc::RoutingSource {
                        in_periph_id: 0,
                        in_chann: 0
                    };
                    64
                ],
            );
        }
        reads
    }

    #[test]
    fn live_sources_follow_local_entries_not_uid_suffixes_and_never_label_master_or_daw() {
        let mut reads = reads();
        reads.routing_banks.get_mut(&11).unwrap()[0] = ac_ipc::RoutingSource {
            in_periph_id: 2,
            in_chann: 7,
        };
        reads.routing_banks.get_mut(&13).unwrap()[31] = ac_ipc::RoutingSource {
            in_periph_id: 11,
            in_chann: 3,
        };
        assert_eq!(
            source(mixer_record(1, 1), &reads).unwrap()["label"],
            "ADAT IN 8"
        );
        assert_eq!(
            source(mixer_record(3, 32), &reads).unwrap()["label"],
            "EMU MIC 4"
        );
        assert_eq!(source(afx_strip(3), &reads).unwrap()["label"], "PREAMP 1");
        assert!(source(mixer_record(0, 0), &reads).is_none());
        assert!(source(afx_strip(4), &reads).is_none());
        assert!(source(afx_strip(35), &reads).is_none());
        // Unknown source/channel IDs and missing/truncated banks have no label.
        for pair in [(255, 0), (0, 4)] {
            reads.routing_banks.get_mut(&10).unwrap()[0] = ac_ipc::RoutingSource {
                in_periph_id: pair.0,
                in_chann: pair.1,
            };
            assert!(source(mixer_record(0, 1), &reads).is_none());
        }
        reads.routing_banks.remove(&11);
        assert!(source(mixer_record(1, 1), &reads).is_none());
        reads.routing_banks.get_mut(&9).unwrap().pop();
        assert!(source(afx_strip(0), &reads).is_none());
    }

    #[test]
    fn afx_outputs_resolve_upstream_only_from_observed_routing_with_loop_guard() {
        let mut reads = reads();
        reads.routing_banks.get_mut(&10).unwrap()[0] = ac_ipc::RoutingSource {
            in_periph_id: 4,
            in_chann: 2,
        };
        reads.routing_banks.get_mut(&9).unwrap()[2] = ac_ipc::RoutingSource {
            in_periph_id: 3,
            in_chann: 1,
        };
        let result = source(mixer_record(0, 1), &reads).unwrap();
        assert_eq!(result["label"], "AFX OUT 3 ← SPDIF IN 2");
        assert_eq!(result["source_uid"], "AFX_OUT0CH3");
        assert_eq!(result["upstream"]["source_uid"], "SPDIF_IN0CH2");
        reads.routing_banks.get_mut(&9).unwrap()[2] = ac_ipc::RoutingSource {
            in_periph_id: 4,
            in_chann: 2,
        };
        assert!(source(mixer_record(0, 1), &reads).unwrap()["label"]
            .as_str()
            .unwrap()
            .ends_with("Routing loop"));
        reads.routing_banks.remove(&9);
        assert_eq!(
            source(mixer_record(0, 1), &reads).unwrap()["label"],
            "AFX OUT 3"
        );
        reads.routing_banks.get_mut(&10).unwrap()[0] = ac_ipc::RoutingSource {
            in_periph_id: 5,
            in_chann: 1,
        };
        let result = source(mixer_record(0, 1), &reads).unwrap();
        assert_eq!(result["label"], "LOOPBACK HP 1/MON 2");
        assert!(
            result.get("upstream").is_none(),
            "a mix bus has no single physical source"
        );
    }

    #[test]
    fn master_offset_routed_destinations_and_afx2daw_boundaries_are_distinct() {
        assert_eq!(mixer_record(0, 0).unwrap()["role"], "master");
        assert!(mixer_record(0, 0).unwrap()["routing_destination_uid"].is_null());
        assert_eq!(
            mixer_record(0, 1).unwrap()["routing_destination_uid"],
            "MIXER_IN0CH1"
        );
        assert_eq!(mixer_record(0, 32).unwrap()["channel_index"], 31);
        // Preserve stock routing UIDs even where their displayed suffix is 33..64.
        assert_eq!(
            mixer_record(1, 1).unwrap()["routing_destination_uid"],
            "MIXER_IN1CH33"
        );
        assert_eq!(
            mixer_record(3, 32).unwrap()["routing_destination_uid"],
            "MIXER_IN3CH64"
        );
        assert_eq!(
            afx_strip(0).unwrap()["routing_destination_uid"],
            "AFX_IN0CH1"
        );
        assert_eq!(afx_strip(3).unwrap()["label"], "AFX 4");
        assert_eq!(afx_strip(4).unwrap()["label"], "AFX2DAW 1");
        assert_eq!(afx_strip(35).unwrap()["label"], "AFX2DAW 32");
        assert!(afx_strip(35).unwrap()["routing_destination_uid"].is_null());
        assert!(mixer_record(4, 1).is_none());
        assert!(mixer_record(0, 33).is_none());
        assert!(afx_strip(36).is_none());
    }
}
