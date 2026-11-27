//! Bounded JSON batch adapter for the production automation dispatcher. Pure
//! file/byte operations, no device, IPC, plugin, renderer or audio ownership.
use ac_device::afx2daw::automation::{Binding, Catalog, Owner, Resolution, Session};
use anyhow::{bail, Context, Result};
use clap::Parser;
use serde::Deserialize;
use serde_json::json;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

#[derive(Parser)]
struct Args {
    input: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    version: u8,
    featured_slots: u8,
    scenarios: Vec<Scenario>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    epoch: String,
    lease: String,
    master: u8,
    width: u8,
    bindings: Vec<Binding>,
    frames_hex: Vec<String>,
}

fn exact(value: &str) -> Result<u64> {
    let number: u64 = value
        .parse()
        .context("owner must be an exact nonzero u64 decimal string")?;
    if number == 0 || number.to_string() != value {
        bail!("owner must be an exact nonzero u64 decimal string");
    }
    Ok(number)
}

fn main() -> Result<()> {
    if std::env::var_os(ac_device::LIVE_HID_ENV).is_some() {
        bail!("remove AC_LIVE_HID for this offline-only fixture");
    }
    let args = Args::parse();
    let mut bytes = Vec::new();
    File::open(args.input)?
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 16 * 1024 * 1024 {
        bail!("fixture input exceeds 16 MiB");
    }
    let batch: Batch = serde_json::from_slice(&bytes)?;
    if batch.version != 1 || batch.scenarios.is_empty() || batch.scenarios.len() > 64 {
        bail!("fixture requires version 1 and 1..64 scenarios");
    }
    let catalog = Catalog::stock(batch.featured_slots).map_err(anyhow::Error::msg)?;
    let count: usize = batch.scenarios.iter().map(|s| s.frames_hex.len()).sum();
    if count == 0 || count > 20000 {
        bail!("fixture requires 1..20000 frames");
    }
    let mut scenarios = Vec::new();
    for s in batch.scenarios {
        let owner = Owner::new(exact(&s.epoch)?, exact(&s.lease)?, s.master, s.width)
            .map_err(anyhow::Error::msg)?;
        let mut session = Session::new(owner, catalog.clone());
        session
            .replace_bindings(owner, &s.bindings)
            .map_err(anyhow::Error::msg)?;
        let mut results = Vec::new();
        for frame in s.frames_hex {
            if frame.len()
                > 2 * (ac_device::afx2daw::wire::HEADER_BYTES
                    + ac_device::afx2daw::wire::MAX_PAYLOAD_BYTES)
            {
                bail!("frame exceeds its bound");
            }
            let resolution = session
                .resolve(owner, &hex::decode(frame)?)
                .map_err(anyhow::Error::msg)?;
            let feedback = if let Resolution::Value(ref action) = resolution {
                session
                    .validate_action(owner, action)
                    .map_err(anyhow::Error::msg)?;
                Some(hex::encode(
                    session
                        .feedback(owner, action, action.ui_value() as f64)
                        .map_err(anyhow::Error::msg)?,
                ))
            } else {
                None
            };
            results.push(json!({"resolution":resolution,"feedback_frame_hex":feedback}));
        }
        session.invalidate();
        scenarios.push(results);
    }
    println!(
        "{}",
        serde_json::to_string(
            &json!({"verdict":"OFFLINE_AUTOMATION_BATCH_PASSED","hardware_io":false,
        "native_vendor_code_executed":false,"ipc_objects_opened":false,"frames":count,"scenarios":scenarios})
        )?
    );
    Ok(())
}
