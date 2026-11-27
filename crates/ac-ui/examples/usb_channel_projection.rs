//! File-only replay through the production patchbay projection. No app/transport.
#[path = "../src/channel_map.rs"]
pub mod channel_map;

use anyhow::{ensure, Context};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Write;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .context("usage: usb_channel_projection CAPTURE.json")?;
    ensure!(args.next().is_none(), "one input file required");
    let meta = std::fs::metadata(&path)?;
    ensure!(
        meta.is_file() && meta.len() <= 16 * 1024 * 1024,
        "bounded JSON file required"
    );
    let report: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let channels = report["channels"]
        .as_array()
        .context("channel records required")?;
    ensure!(
        channels.len() == 16,
        "all sixteen recorded channels required"
    );
    let mut plays = BTreeSet::new();
    let mut records = BTreeSet::new();
    let mut views = Vec::new();
    for channel in channels {
        let play = channel["playback"].as_u64().context("playback index")?;
        let record = channel["record"].as_u64().context("record index")?;
        ensure!(
            play < 16 && record < 16 && plays.insert(play) && records.insert(record),
            "distinct channel addresses required"
        );
        let snapshot: ac_ipc::DaemonSnapshot =
            serde_json::from_value(channel["guard_snapshot"].clone())?;
        let epoch = snapshot.device_epoch.to_string();
        ensure!(
            snapshot.connected
                && snapshot.device_epoch != 0
                && snapshot.read_hydration.device_epoch == snapshot.device_epoch
                && snapshot.read_hydration.fixture_origin.is_none()
                && snapshot.read_hydration.progress.phase == ac_ipc::HydrationPhase::Ready,
            "fresh current hardware hydration required"
        );
        let banks = channel_map::routing_banks(&snapshot.read_hydration);
        let bank = banks
            .iter()
            .find(|b| b["bank"] == 6)
            .context("USB record bank")?;
        let entries = bank["entries"].as_array().context("USB entries")?;
        ensure!(
            entries.len() == 16 && bank["group_id"] == "COM_REC0" && bank["observed"] == true,
            "complete USB bank required"
        );
        for (i, entry) in entries.iter().enumerate() {
            ensure!(
                entry["destination_label"] == format!("COMPUTER REC {}", i + 1)
                    && entry["destination_uid"] == format!("COM_REC0CH{}", i + 1)
                    && entry["source"]["device_epoch"].as_str() == Some(epoch.as_str())
                    && entry["source"]["status"] == "observed_get",
                "exact observed destination identity required"
            );
            if i == record as usize {
                ensure!(
                    entry["source"]["label"] == format!("COMPUTER PLAY {}", play + 1)
                        && entry["source"]["source_uid"] == format!("COM_PLAY0CH{}", play + 1)
                        && entry["raw"]["in_periph_id"] == 1
                        && entry["raw"]["in_chann"] == play,
                    "recorded playback identity must match production projection"
                );
            } else {
                ensure!(
                    entry["source"]["label"] == "Mute"
                        && entry["raw"]["in_periph_id"] == 9
                        && entry["raw"]["in_chann"] == 0,
                    "other USB record channels must remain muted"
                );
            }
        }
        views.push(json!({"playback_channel":play,"record_channel":record,
            "device_epoch":epoch,"routing_bank":bank}));
    }
    let value = json!({"hardware_io":false,"computer_use":false,"source":"recorded hardware guard snapshots",
        "views":views,"routing_sources":channel_map::routing_sources()});
    std::io::stdout().write_all(&serde_json::to_vec_pretty(&value)?)?;
    println!();
    Ok(())
}
