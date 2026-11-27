//! Standalone offline file/hex decoder. No HID, RPC or stock code execution.
#[path = "support/cabinet_bank.rs"]
mod cabinet_bank;

use anyhow::{bail, Context, Result};
use cabinet_bank::CabinetBankPrefix;
use std::io::Read;
use std::path::PathBuf;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut frame_hex = None;
    let mut frame_file = None;
    let mut schema = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("decode_cabinet_bank (--frame-hex HEX | --frame-file HEX_FILE) [--schema PATH]\nOffline cabinet prefix inspection only. No instance-ID mapping or hardware I/O.");
                return Ok(());
            }
            "--frame-hex" if frame_hex.is_none() => {
                frame_hex = Some(args.next().context("--frame-hex needs a value")?)
            }
            "--frame-file" if frame_file.is_none() => {
                frame_file = Some(PathBuf::from(
                    args.next().context("--frame-file needs a path")?,
                ))
            }
            "--schema" if schema.is_none() => {
                schema = Some(PathBuf::from(args.next().context("--schema needs a path")?))
            }
            _ => bail!("unknown or repeated argument: {arg}"),
        }
    }
    let frame_hex = match (frame_hex, frame_file) {
        (Some(raw), None) => raw,
        (None, Some(path)) => {
            let mut text = String::new();
            std::fs::File::open(path)?
                .take(643)
                .read_to_string(&mut text)?;
            if text.len() > 642 {
                bail!("cabinet-bank hex file exceeds one supported HID frame");
            }
            text.trim_end_matches(['\r', '\n']).to_owned()
        }
        _ => bail!("provide exactly one of --frame-hex or --frame-file"),
    };
    if frame_hex.len() != cabinet_bank::FRAME_BYTES * 2 {
        bail!("cabinet-bank response requires exactly 640 hex characters");
    }
    let raw = hex::decode(frame_hex).context("invalid offline cabinet-bank response hex")?;
    let schema = schema.unwrap_or_else(ac_device::default_report_format_path);
    let schema = serde_json::from_slice(&std::fs::read(schema)?)?;
    let bank = CabinetBankPrefix::decode(&schema, &raw).map_err(anyhow::Error::msg)?;
    println!("{}", serde_json::to_string_pretty(&bank.offline_json())?);
    Ok(())
}
