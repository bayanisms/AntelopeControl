//! Offline cabinet renderer/packet inspector. Opens no HID device.
use ac_device::afx_config::cabinet;
use ac_proto::Protocol;
use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;
#[derive(Parser)]
struct Args {
    #[arg(long)]
    helper: PathBuf,
    #[arg(long)]
    library: PathBuf,
    #[arg(long)]
    values: String,
    #[arg(long)]
    sample_rate: u32,
    #[arg(long, default_value = "0")]
    instance: u8,
}
fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let input: BTreeMap<String, f64> = serde_json::from_str(&args.values)?;
    let kernel = cabinet::render_with(&args.helper, &args.library, &input, args.sample_rate)
        .map_err(anyhow::Error::msg)?;
    let mut protocol = Protocol::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../devices/discrete4/report_format.json"),
    )?;
    let mut packets = cabinet::kernel_packets(&mut protocol, args.instance, &kernel)
        .map_err(anyhow::Error::msg)?;
    packets.push(protocol.encode_set_named(
        "set_guitar_cab_conf",
        &cabinet::settings_values(args.instance, &input).map_err(anyhow::Error::msg)?,
    )?);
    println!(
        "{}",
        serde_json::json!({"hardware_io":false,"impulse_hex":hex::encode(kernel.impulse),"biquads_hex":hex::encode(kernel.biquads),"kernel_sha256":kernel.sha256,"normalized":cabinet::normalize(&input).map_err(anyhow::Error::msg)?,"packets":packets.into_iter().map(hex::encode).collect::<Vec<_>>() })
    );
    Ok(())
}
