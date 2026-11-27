//! Pure batch for the production adapter and encoder. No owner, IPC, audio or
//! vendor native code is opened; cabinet output is its settings packet only.
use ac_device::afx2daw::automation::{Binding, Catalog, Owner, Resolution, Session};
use ac_ipc::{ControlIntent, RpcMethod, RpcRequest, RpcResult};
use anteloped::afx2daw_channels::automation::{self, Plan};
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
        bail!("remove AC_LIVE_HID for this offline fixture");
    }
    let mut bytes = Vec::new();
    File::open(Args::parse().input)?
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 8 * 1024 * 1024 {
        bail!("fixture exceeds 8 MiB");
    }
    let input: Value = serde_json::from_slice(&bytes)?;
    let controls = input
        .get("controls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let eq = input
        .get("eq_cases")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if controls.len() + eq.len() == 0 || controls.len() + eq.len() > 10000 {
        bail!("fixture requires 1..10000 cases");
    }
    let catalog = Catalog::stock(4).map_err(anyhow::Error::msg)?;
    let schema = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../devices/discrete4/report_format.json");
    let protocol = ac_proto::Protocol::load(&schema)?;
    let core = anteloped::DaemonCore::new(&schema)?;
    let owner = Owner::new(9007199254740993, 7, 4, 1).map_err(anyhow::Error::msg)?;
    let mut output = Vec::new();
    for c in controls {
        let result = (|| -> Result<Value, String> {
            let tid = c["type_id"]
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .ok_or("invalid type")?;
            let instance = c["instance"]
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .ok_or("invalid instance")?;
            let mut session = Session::new(owner, catalog.clone());
            session.replace_bindings(
                owner,
                &[Binding {
                    automation_idx: catalog.automation_index(tid).ok_or("unknown type")?,
                    automation_slot: 0,
                    physical_slot: 0,
                    instance,
                }],
            )?;
            let frame = hex::decode(c["frame_hex"].as_str().ok_or("missing frame")?)
                .map_err(|e| e.to_string())?;
            let Resolution::Value(action) = session.resolve(owner, &frame)? else {
                return Ok(json!({"plan":"ignored"}));
            };
            session.validate_action(owner, &action)?;
            let observed = automation::observed(tid, &c["raw"])?;
            let projected = automation::project(&catalog, &action, &observed)?;
            let projected = json!({"type_id":projected.type_id,"config":projected.config,"enabled":projected.enabled});
            match automation::plan(&catalog, &action, &observed)? {
                Plan::Ignored => Ok(json!({"plan":"ignored","projected":projected})),
                Plan::Unchanged => Ok(json!({"plan":"unchanged","projected":projected})),
                Plan::Control(intent) => {
                    let packet = if let ControlIntent::SetCabinetConf { inst_id, values } = &intent
                    {
                        protocol
                            .encode_set_named(
                                "set_guitar_cab_conf",
                                &ac_device::afx_config::cabinet::settings_values(*inst_id, values)?,
                            )
                            .map_err(|e| e.to_string())?
                    } else {
                        let r = core.handle_request(RpcRequest {
                            id: 1,
                            method: RpcMethod::Control(intent.clone()),
                        });
                        if let Some(error) = r.error {
                            return Err(error);
                        }
                        let Some(RpcResult::Control(receipt)) = r.result else {
                            return Err("encoder did not return a receipt".into());
                        };
                        if receipt.transmitted || receipt.state_committed {
                            return Err("offline encoder claimed hardware activity".into());
                        }
                        hex::decode(receipt.encoded_hex).map_err(|e| e.to_string())?
                    };
                    Ok(
                        json!({"plan":"control","intent":intent,"encoded_hex":hex::encode(packet),"projected":projected}),
                    )
                }
            }
        })();
        output.push(match result {
            Ok(v) => v,
            Err(e) => json!({"plan":"error","error":e}),
        });
    }
    let mut bands = Vec::new();
    for c in eq {
        let i = c["band"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("invalid band"))? as usize;
        bands.push(json!({"decoded":automation::decode_eq_band(&c["memento"],i).map_err(anyhow::Error::msg)?,
            "encoded":automation::encode_eq_band(&c["wire"],i).map_err(anyhow::Error::msg)?}));
    }
    println!(
        "{}",
        json!({"hardware_io":false,"vendor_native_code_executed":false,"ipc_opened":false,"cabinet_kernel_executed":false,"controls":output,"eq_cases":bands})
    );
    Ok(())
}
