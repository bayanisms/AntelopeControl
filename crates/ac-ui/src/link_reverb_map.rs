//! Stock-consumed link/send/return identities, never write authority.
use ac_ipc::ReadHydration;
use serde_json::Value;
use std::sync::OnceLock;

fn map() -> &'static Value {
    static MAP: OnceLock<Value> = OnceLock::new();
    MAP.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/link_reverb_map_1.9.22.json"
        ))
        .expect("validated stock link/reverb map")
    })
}

fn observed(record: &Value, reads: &ReadHydration) -> Value {
    let mut result = record.clone();
    if record["routing_destination_uid"].as_str().is_some() {
        result["source"] = serde_json::json!(crate::channel_map::source(Some(record), reads));
    }
    result
}

/// Keep all raw records, including explicitly unconfirmed digital identities.
pub fn links(reads: &ReadHydration) -> Value {
    let mut result = serde_json::Map::new();
    for (family, flags) in &reads.stereo_links {
        let Some(identities) = map()["stereo_links"][family].as_array() else {
            continue;
        };
        if flags.len() != identities.len() {
            continue;
        }
        result.insert(
            family.clone(),
            Value::Array(
                identities
                    .iter()
                    .zip(flags)
                    .map(|(identity, linked)| {
                        let mut item = identity.clone();
                        item["linked"] = (*linked).into();
                        item["device_epoch"] = reads.device_epoch.to_string().into();
                        if let Some(members) = item["members"].as_array_mut() {
                            for member in members {
                                *member = observed(member, reads);
                            }
                        }
                        item
                    })
                    .collect(),
            ),
        );
    }
    Value::Object(result)
}

pub fn mixer_link(bank: u8, record: usize, reads: &ReadHydration) -> Option<Value> {
    if bank >= 4 || !(1..=32).contains(&record) {
        return None;
    }
    let flags = reads.stereo_links.get("mixer")?;
    if flags.len() != 64 {
        return None;
    }
    let index = usize::from(bank) * 16 + (record - 1) / 2;
    let mut result = map()["stereo_links"]["mixer"][index].clone();
    result["linked"] = flags[index].into();
    result["device_epoch"] = reads.device_epoch.to_string().into();
    Some(result)
}

pub fn afx_link(strip: u8, reads: &ReadHydration) -> Option<Value> {
    if strip >= 36 {
        return None;
    }
    let flags = reads.stereo_links.get("afx")?;
    if flags.len() != 18 {
        return None;
    }
    let index = usize::from(strip) / 2;
    let mut result = map()["stereo_links"]["afx"][index].clone();
    result["linked"] = flags[index].into();
    result["device_epoch"] = reads.device_epoch.to_string().into();
    Some(result)
}

/// The default reverb GET is independent of the currently focused mixer.
pub fn reverb(reads: &ReadHydration) -> Value {
    let sends = reads
        .reverb_sends
        .as_ref()
        .filter(|items| items.len() == 33)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .map(|(index, record)| {
                    let identity = &map()["reverb_sends"][index];
                    let mut result = serde_json::json!(record);
                    result["record_index"] = index.into();
                    result["channel"] = identity.clone();
                    result["source"] = if identity["mapping_status"] == "stock_confirmed" {
                        serde_json::json!(crate::channel_map::source(Some(identity), reads))
                    } else {
                        Value::Null
                    };
                    result
                })
                .collect::<Vec<_>>()
        });
    let returns = reads
        .reverb_returns
        .as_ref()
        .filter(|items| items.len() == 4)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .map(|(index, record)| {
                    let mut result = serde_json::json!(record);
                    result["record_index"] = index.into();
                    result["channel"] = map()["reverb_returns"][index].clone();
                    result
                })
                .collect::<Vec<_>>()
        });
    serde_json::json!({"config": reads.reverb_config, "returns": returns, "sends": sends})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reads() -> ReadHydration {
        let snapshot: ac_ipc::DaemonSnapshot = serde_json::from_str(include_str!("../../../devices/discrete4/captures/expanded-physical-reconnect-20261021T051116Z/after-snapshot.json")).unwrap();
        *snapshot.read_hydration
    }
    #[test]
    fn mapped_links_cover_pairs_and_bank_boundaries_without_master_or_digital_guesses() {
        let reads = reads();
        let view = links(&reads);
        assert_eq!(view["preamps"][0]["label"], "PREAMP 1 + PREAMP 2");
        assert_eq!(view["preamps"][0]["linked"], true);
        assert_eq!(mixer_link(0, 1, &reads).unwrap()["record_index"], 0);
        assert_eq!(mixer_link(0, 2, &reads).unwrap()["record_index"], 0);
        assert_eq!(mixer_link(0, 32, &reads).unwrap()["record_index"], 15);
        assert_eq!(mixer_link(1, 1, &reads).unwrap()["record_index"], 16);
        assert_eq!(mixer_link(3, 32, &reads).unwrap()["record_index"], 63);
        assert_eq!(
            view["mixer"][16]["members"][0]["routing_destination_uid"],
            "MIXER_IN1CH33"
        );
        assert_eq!(
            view["mixer"][16]["members"][0]["source"]["routing_bank"],
            11
        );
        assert_eq!(view["afx"][0]["members"][0]["source"]["routing_bank"], 9);
        assert!(view["afx"][2]["members"][0]["source"].is_null());
        assert!(mixer_link(0, 0, &reads).is_none() && mixer_link(4, 1, &reads).is_none());
        assert_eq!(afx_link(3, &reads).unwrap()["label"], "AFX 3 + AFX 4");
        assert_eq!(
            afx_link(4, &reads).unwrap()["label"],
            "AFX2DAW 1 + AFX2DAW 2"
        );
        assert_eq!(afx_link(35, &reads).unwrap()["record_index"], 17);
        assert!(afx_link(36, &reads).is_none());
        for family in ["adats", "spdifs"] {
            for record in view[family].as_array().unwrap() {
                assert_eq!(record["mapping_status"], "unconfirmed");
                assert!(record["members"].as_array().unwrap().is_empty());
            }
        }
    }
    #[test]
    fn reverb_visible_offsets_follow_routing_and_returns_use_stock_bus_labels() {
        let mut reads = reads();
        reads.routing_banks.get_mut(&9).unwrap()[0] = ac_ipc::RoutingSource {
            in_periph_id: 2,
            in_chann: 7,
        };
        reads.routing_banks.get_mut(&10).unwrap()[4] = ac_ipc::RoutingSource {
            in_periph_id: 3,
            in_chann: 1,
        };
        let view = reverb(&reads);
        assert_eq!(
            view["sends"][1]["channel"]["routing_destination_uid"],
            "AFX_IN0CH1"
        );
        assert_eq!(view["sends"][1]["source"]["label"], "ADAT IN 8");
        assert_eq!(
            view["sends"][5]["channel"]["routing_destination_uid"],
            "MIXER_IN0CH5"
        );
        assert_eq!(view["sends"][5]["source"]["label"], "SPDIF IN 2");
        assert_eq!(
            view["sends"][16]["channel"]["label"],
            "Monitor mixer input 16"
        );
        for index in [0, 17, 32] {
            assert_eq!(
                view["sends"][index]["channel"]["mapping_status"],
                "unconfirmed"
            );
            assert!(view["sends"][index]["source"].is_null());
        }
        assert_eq!(view["returns"][0]["channel"]["label"], "MONITOR/HP 1");
        assert_eq!(view["returns"][3]["channel"]["label"], "HEADPHONES 4");
        reads.routing_banks.clear();
        let view = reverb(&reads);
        assert_eq!(view["sends"][1]["channel"]["label"], "AFX 1 input");
        assert!(view["sends"][1]["source"].is_null());
        reads.stereo_links.clear();
        reads.reverb_returns = None;
        reads.reverb_sends = None;
        assert_eq!(links(&reads), serde_json::json!({}));
        assert!(mixer_link(0, 1, &reads).is_none() && afx_link(0, &reads).is_none());
        assert!(reverb(&reads)["sends"].is_null() && reverb(&reads)["returns"].is_null());
    }
}
