//! Standalone offline CLI: file/hex input only. No HID or stock IPC calls.
#[path = "support/amp_bank.rs"]
mod amp_bank;

use amp_bank::AmpBankPrefix;
use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::PathBuf;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut frame_hex = None;
    let mut frame_file = None;
    let mut schema = None;
    let mut instance = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("decode_amp_bank (--frame-hex HEX | --frame-file HEX_FILE) [--captured-instance 0|1] [--schema PATH]\nOffline four-block amp prefix inspection; no hardware I/O. Instance lookup assumes reference-capture positions only.");
                return Ok(());
            }
            "--frame-hex" if frame_hex.is_none() => {
                frame_hex = Some(args.next().context("--frame-hex needs a value")?);
            }
            "--frame-file" if frame_file.is_none() => {
                frame_file = Some(PathBuf::from(
                    args.next().context("--frame-file needs a path")?,
                ));
            }
            "--schema" if schema.is_none() => {
                schema = Some(PathBuf::from(args.next().context("--schema needs a path")?));
            }
            "--captured-instance" if instance.is_none() => {
                let value: u8 = args
                    .next()
                    .context("--captured-instance needs 0 or 1")?
                    .parse()?;
                if value > 1 {
                    bail!("only captured amp IDs 0/1 have an offline position correlation");
                }
                instance = Some(value);
            }
            _ => bail!("unknown or repeated argument: {arg}"),
        }
    }
    let frame_hex = match (frame_hex, frame_file) {
        (Some(raw), None) => raw,
        (None, Some(path)) => {
            let mut text = String::new();
            // At most 640 hex characters plus CR/LF; refuse unbounded files.
            std::fs::File::open(path)?
                .take(643)
                .read_to_string(&mut text)?;
            if text.len() > 642 {
                bail!("amp-bank hex file exceeds one supported HID frame");
            }
            text.trim_end_matches(['\r', '\n']).to_owned()
        }
        _ => bail!("provide exactly one of --frame-hex or --frame-file"),
    };
    if frame_hex.len() != amp_bank::FRAME_BYTES * 2 {
        bail!("amp-bank response requires exactly 640 hex characters");
    }
    let raw = hex::decode(frame_hex).context("invalid offline amp-bank response hex")?;
    let schema = schema.unwrap_or_else(ac_device::default_report_format_path);
    let schema: serde_json::Value = serde_json::from_slice(&std::fs::read(schema)?)?;
    let bank = AmpBankPrefix::decode(&schema, &raw).map_err(anyhow::Error::msg)?;
    let output = bank.offline_json(instance).map_err(anyhow::Error::msg)?;
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
