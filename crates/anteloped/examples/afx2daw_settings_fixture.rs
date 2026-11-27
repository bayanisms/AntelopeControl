//! Pure JSON batch for differential tests. No daemon, sockets, vendor native
//! code, audio or HID. Reads only the explicitly supplied bounded input file.
use ac_ipc::{afx2daw::ChannelBinding, AfxSlotIdentity, ReadHydration};
use anteloped::afx2daw_channels::settings;
use anyhow::{bail, Result};
use clap::Parser;
use serde_json::{json, Value};
use std::{fs::File, io::Read, path::PathBuf};
#[derive(Parser)]
struct Args {
    input: PathBuf,
}
fn main() -> Result<()> {
    if std::env::var_os(ac_device::LIVE_HID_ENV).is_some() {
        bail!("remove AC_LIVE_HID for the offline-only settings fixture");
    }
    let mut bytes = Vec::new();
    File::open(Args::parse().input)?
        .take(1048577)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1048576 {
        bail!("settings fixture exceeds 1 MiB");
    }
    let input: Value = serde_json::from_slice(&bytes)?;
    let cases = input
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 256)
        .ok_or_else(|| anyhow::anyhow!("expected 1..256 documents"))?;
    let mut output = Vec::new();
    for memento in cases {
        match settings::decode(memento, 4) {
            Err(error) => output.push(json!({"ok":false,"error":error})),
            Ok(doc) => {
                let mut state = ReadHydration {
                    device_epoch: 1,
                    ..Default::default()
                };
                state.afx_addressed.insert(4);
                let mut slots = vec![
                    AfxSlotIdentity {
                        type_id: 0,
                        inst: 0
                    };
                    4
                ];
                let mut bindings = Vec::new();
                let mut instances = std::collections::BTreeMap::new();
                for (i, e) in doc.effects.iter().enumerate() {
                    let inst = instances.entry(e.type_id).or_insert(0u8);
                    let instance = *inst;
                    *inst += 1;
                    slots[i] = AfxSlotIdentity {
                        type_id: e.type_id,
                        inst: instance,
                    };
                    let mut raw = e.config.as_object().unwrap().clone();
                    raw.insert("enabled".into(), u8::from(e.enabled).into());
                    if e.type_id != 1 && e.type_id != 4 {
                        for (name, kind, low, _) in anteloped::afx_registry::AFX_REGISTRY
                            .iter()
                            .find(|v| v.1 == e.type_id)
                            .unwrap()
                            .3
                        {
                            if low.is_some_and(|v| v < 0) && matches!(*kind, "ubyte" | "uint8") {
                                if let Some(v) =
                                    raw.get(*name).and_then(Value::as_i64).filter(|v| *v < 0)
                                {
                                    raw.insert(name.to_string(), (v + 256).into());
                                }
                            }
                        }
                    }
                    state.afx_configs.insert(
                        format!("{}#{instance}", e.type_id),
                        raw.into_iter().collect(),
                    );
                    bindings.push(ChannelBinding {
                        type_id: e.type_id,
                        instance,
                        physical_slot: i as u8,
                        automation_slot: doc.slots[i],
                    });
                }
                state.afx_strips.insert(4, slots);
                let encoded = settings::encode(&state, 4, &bindings).map_err(anyhow::Error::msg)?;
                output.push(json!({"ok":true,"effects":doc.effects.iter().map(|e|json!({"type_id":e.type_id,"config":e.config,"enabled":u8::from(e.enabled)})).collect::<Vec<_>>(),"slots":doc.slots,"encoded":encoded,"observed":state}));
            }
        }
    }
    println!(
        "{}",
        json!({"hardware_io":false,"vendor_native_code_executed":false,"computer_use":false,"results":output})
    );
    Ok(())
}
