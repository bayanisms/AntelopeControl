//! Bounded stdin JSON batch decoder. Does not create a device or native UI.
use ac_device::afx_meters as afx_meter_bank;

use serde_json::{json, Value};
use std::io::{self, Read};

fn main() -> Result<(), String> {
    if std::env::args_os().len() != 1 {
        return Err("offline decoder accepts stdin JSON only".into());
    }
    let mut bytes = Vec::new();
    io::stdin()
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err("input exceeds the 8MiB offline batch limit".into());
    }
    let input: Vec<Value> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if input.is_empty() || input.len() > 1024 {
        return Err("offline batch requires 1..1024 cases".into());
    }
    let out: Vec<_> = input
        .into_iter()
        .map(|v| {
            serde_json::from_value::<afx_meter_bank::Input>(v)
                .map_err(|e| e.to_string())
                .and_then(afx_meter_bank::decode)
                .map_or_else(
                    |e| json!({"ok":false,"error":e}),
                    |v| json!({"ok":true,"value":v}),
                )
        })
        .collect();
    println!("{}", json!({"hardware_io":false,"results":out}));
    Ok(())
}
