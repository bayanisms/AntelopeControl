//! Reconstructed decoded stock-log replay. Never opens or enumerates HID.
use crate::hydration::{hydrate_read_domains, LinkGroup, ReadTarget};
use ac_device::{HidError, QualificationIo};
use ac_ipc::{HydrationPhase, HydrationProgress, ReadHydration};
use ac_proto::{decode_packet, Packet, Protocol};
use ac_schema::{encode_fields, Value};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

const FIXTURE: &str =
    include_str!("../../../devices/discrete4/fixtures/extended_hydration_stock_log_1.9.22.json");
const RAW_FIXTURE: &str =
    include_str!("../../../devices/discrete4/fixtures/mic_trim_stock_gets_1.9.22.json");
const DEVICE_CONFIG_FIXTURE: &str =
    include_str!("../../../devices/discrete4/fixtures/device_config_gets_1.9.22.json");
const AFX_CONFIG_FIXTURE: &str =
    include_str!("../../../devices/discrete4/fixtures/afx_config_reads_1.9.22.json");

#[derive(Default)]
struct ReplayIo {
    bodies: BTreeMap<(u8, u8), Vec<u8>>,
    pending: VecDeque<Vec<u8>>,
    gets: usize,
}
impl QualificationIo for ReplayIo {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        let Packet::Get { ext2, ext3, .. } = decode_packet(report).map_err(|_| HidError::Write)?
        else {
            return Err(HidError::Write);
        };
        if !self.pending.is_empty() {
            return Err(HidError::Write);
        }
        self.gets += 1;
        let body = self.bodies.get(&(ext2, ext3)).ok_or(HidError::Write)?;
        let mut reply: Vec<u8> = [0x75u32, 16, u32::from(ext2), u32::from(ext3)]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        reply.extend(body);
        self.pending.push_back(reply);
        Ok(report.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
        Ok(self.pending.pop_front())
    }
}
fn value(json: &serde_json::Value) -> Result<Value, String> {
    Ok(match json {
        serde_json::Value::Number(n) => Value::Int(n.as_i64().ok_or("invalid fixture number")?),
        serde_json::Value::Array(a) => Value::Array(a.iter().map(value).collect::<Result<_, _>>()?),
        serde_json::Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| Ok((k.clone(), value(v)?)))
                .collect::<Result<_, String>>()?,
        ),
        _ => return Err("non-schema fixture value".into()),
    })
}

/// Fixed fixture, no caller-selected file/request/address or hardware access.
/// Only archived targets are replayed; missing ADAT/SPDIF captures stay absent.
pub fn replay(protocol: &mut Protocol, epoch: u64) -> Result<ReadHydration, String> {
    let fixture: serde_json::Value = serde_json::from_str(FIXTURE).map_err(|e| e.to_string())?;
    let mut io = ReplayIo::default();
    let mut targets = Vec::new();
    for example in fixture["examples"].as_array().ok_or("missing examples")? {
        let name = example["request"].as_str().ok_or("missing request")?;
        let address = example["ext3"].as_u64().ok_or("missing address")? as u8;
        let target = match name {
            "get_routing" => ReadTarget::Routing(address),
            "get_preamps_links" => ReadTarget::StereoLinks(LinkGroup::Preamps),
            "get_mixer_links" => ReadTarget::StereoLinks(LinkGroup::Mixer),
            "get_afx_links" => ReadTarget::StereoLinks(LinkGroup::Afx),
            "get_reverb_config" => ReadTarget::ReverbConfig,
            "get_reverb_returns" => ReadTarget::ReverbReturns,
            "get_reverb_sends" => ReadTarget::ReverbSends,
            _ => return Err("unexpected fixture request".into()),
        };
        let spec = protocol.request_spec(name).map_err(|e| e.to_string())?;
        let returns = spec.returns.as_ref().ok_or("missing returns")?;
        let decoded = value(&example["value"])?;
        let records = if let Some(count) = returns.count {
            let Value::Array(records) = decoded else {
                return Err("expected counted fixture".into());
            };
            if records.len() != count as usize {
                return Err("fixture count mismatch".into());
            }
            records
        } else {
            vec![decoded]
        };
        let mut body = Vec::new();
        for record in records {
            let Value::Object(fields) = record else {
                return Err("expected fixture object".into());
            };
            body.extend(encode_fields(&returns.fields, &fields).map_err(|e| e.to_string())?);
        }
        io.bodies.insert((spec.header.ext2, address), body);
        targets.push(target);
    }
    let raw_fixture: serde_json::Value =
        serde_json::from_str(RAW_FIXTURE).map_err(|e| e.to_string())?;
    for example in raw_fixture["examples"]
        .as_array()
        .ok_or("missing raw examples")?
    {
        let name = example["request"].as_str().ok_or("missing raw request")?;
        let target = match name {
            "get_mic_emulations" => ReadTarget::MicEmulations,
            "get_trim_configs" => ReadTarget::TrimConfigs,
            _ => return Err("unexpected raw fixture request".into()),
        };
        let frame = hex::decode(
            example["raw_response_hex"]
                .as_str()
                .ok_or("missing frame")?,
        )
        .map_err(|e| e.to_string())?;
        // Validate the exact archived identity and payload before replaying its body.
        protocol
            .decode_get_response_named(name, &frame)
            .map_err(|e| e.to_string())?;
        let Packet::GetResponse {
            ext2, ext3, body, ..
        } = decode_packet(&frame).map_err(|e| e.to_string())?
        else {
            return Err("expected raw GET response".into());
        };
        io.bodies.insert((ext2, ext3), body);
        targets.push(target);
    }
    let config: serde_json::Value =
        serde_json::from_str(DEVICE_CONFIG_FIXTURE).map_err(|e| e.to_string())?;
    let raw = config["examples"]
        .as_array()
        .ok_or("missing config examples")?;
    let synthetic = config["synthetic_examples"]
        .as_array()
        .ok_or("missing synthetic config examples")?;
    for example in raw.iter().chain(synthetic) {
        let name = example["request"]
            .as_str()
            .ok_or("missing config request")?;
        let target = match name {
            "get_panning_law" => ReadTarget::PanningLaw,
            "get_daw_mode" => ReadTarget::DawMode,
            "get_feature_mask" => ReadTarget::FeatureMask,
            _ => return Err("unexpected config fixture request".into()),
        };
        let spec = protocol.request_spec(name).map_err(|e| e.to_string())?;
        if example["ext2"].as_u64() != Some(u64::from(spec.header.ext2))
            || example["ext3"].as_u64() != Some(u64::from(spec.header.ext3))
        {
            return Err("config fixture address mismatch".into());
        }
        let frame = if let Some(raw) = example["raw_response_hex"].as_str() {
            hex::decode(raw).map_err(|e| e.to_string())?
        } else {
            if name != "get_daw_mode" || example["evidence_kind"] != "synthetic_offline_only" {
                return Err("unexpected synthetic config fixture".into());
            }
            let mut frame: Vec<_> = [0x75u32, 16, 19, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            frame.extend(
                hex::decode(
                    example["body_hex"]
                        .as_str()
                        .ok_or("missing synthetic body")?,
                )
                .map_err(|e| e.to_string())?,
            );
            frame
        };
        protocol
            .decode_get_response_named(name, &frame)
            .map_err(|e| e.to_string())?;
        io.bodies
            .insert((spec.header.ext2, spec.header.ext3), frame[16..].to_vec());
        targets.push(target);
    }
    let mut state = ReadHydration::default();
    hydrate_read_domains(
        &mut io,
        protocol,
        &mut state,
        epoch,
        &targets,
        Duration::from_millis(5),
    )
    .map_err(|e| e.to_string())?;
    if !state.errors.is_empty() || io.gets != targets.len() {
        return Err(format!("offline replay failed: {:?}", state.errors));
    }
    // These three archived configurations come from separate captures. Their
    // placement in one rack is explicitly synthetic, not a captured topology.
    let afx: serde_json::Value =
        serde_json::from_str(AFX_CONFIG_FIXTURE).map_err(|e| e.to_string())?;
    for strip in 0..36 {
        state.afx_strips.insert(
            strip,
            vec![
                ac_ipc::AfxSlotIdentity {
                    type_id: 0,
                    inst: 0
                };
                4
            ],
        );
    }
    for (strip, example) in [0, 1, 35]
        .into_iter()
        .zip(afx["examples"].as_array().ok_or("missing AFX examples")?)
    {
        let type_id = example["type_id"].as_u64().ok_or("missing AFX type")? as u8;
        let page = ac_device::afx_config::ConfigPage::for_instance(type_id, 0)?;
        let raw = hex::decode(
            example["response_hex"]
                .as_str()
                .ok_or("missing AFX response")?,
        )
        .map_err(|e| e.to_string())?;
        page.decode(protocol, &raw, 0)?;
        state.afx_strips.get_mut(&strip).expect("fixture strip")[0] =
            ac_ipc::AfxSlotIdentity { type_id, inst: 0 };
        io.bodies.insert((7, page.ext3()), raw[16..].to_vec());
    }
    let afx_plan = crate::hydration::plan_loaded_afx_configs(&state, epoch)?;
    if !afx_plan.deferred.is_empty() {
        return Err("unexpected deferred offline AFX example".into());
    }
    hydrate_read_domains(
        &mut io,
        protocol,
        &mut state,
        epoch,
        &afx_plan.targets,
        Duration::from_millis(5),
    )
    .map_err(|e| e.to_string())?;
    targets.extend(afx_plan.targets);
    if !state.errors.is_empty() {
        return Err(format!("offline AFX replay failed: {:?}", state.errors));
    }
    state.fixture_origin =
        Some("stock_1.9.22_offline_including_synthetic_daw_mode_and_afx_rack_placement".into());
    state.progress = HydrationProgress {
        phase: HydrationPhase::Ready,
        attempted_gets: io.gets as u8,
        completed_gets: io.gets as u8,
        planned_gets: targets.len() as u8,
        max_gets: targets.len() as u8,
    };
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_replay_has_twenty_eight_gets_including_archived_afx_and_synthetic_rack() {
        let mut protocol = Protocol::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../devices/discrete4/report_format.json"),
        )
        .unwrap();
        let state = replay(&mut protocol, 7).unwrap();
        assert_eq!(state.routing_banks.len(), 14);
        assert!(state.routing_banks.values().all(|r| r.len() == 64));
        assert_eq!(state.stereo_links.len(), 3);
        assert_eq!(state.stereo_links["mixer"].len(), 64);
        assert!(!state.stereo_links.contains_key("adats"));
        assert_eq!(state.reverb_config.unwrap()["mixer_id"], 0);
        assert_eq!(state.reverb_returns.unwrap().len(), 4);
        assert_eq!(state.reverb_sends.unwrap().len(), 33);
        assert_eq!(state.mic_emulations.unwrap().len(), 4);
        let trim = state.trim_configs.unwrap();
        assert_eq!(trim.len(), 1);
        assert_eq!(trim[0].trim_id, 1); // request ext3=0 is not MONITOR trim_id=0
        assert_eq!(trim[0].levels.len(), 4);
        assert_eq!(state.panning_law, Some(3));
        assert_eq!(state.daw_mode.unwrap().enabled, 0);
        assert_eq!(state.feature_mask.unwrap().len(), 200);
        assert!(state.fixture_origin.unwrap().contains("synthetic_daw_mode"));
        assert_eq!(state.afx_configs.len(), 3);
        assert_eq!(state.afx_configs["45#0"]["gain"], 60);
        assert_eq!(state.afx_configs["44#0"]["out_vol"], 81);
        assert_eq!(state.afx_configs["46#0"]["input"], 50);
        assert_eq!(state.progress.completed_gets, 28);
    }
}
