//! Real production host/runtime/resource processes with a simulated device.
//! This executable never constructs a device backend or opens an audio stream.
use ac_ipc::afx2daw::{
    AutomationDisposition, AutomationReceipt, ChannelKey, ChannelLease, ChannelOperation,
    ChannelPhase, ChannelReply, ChannelStatus, HostOperation,
};
use anteloped::{
    afx2daw_channels::settings,
    afx2daw_host::{runtime, Backend, Observation, Profile},
};
use anyhow::{bail, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
#[path = "../tests/support/afx2daw_host_memory.rs"]
mod memory_backend;
use memory_backend::Memory;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(result) = ac_device::afx2daw_resource_client::child_entry(&args) {
        return result.map_err(Into::into);
    }
    if std::env::var_os(ac_device::LIVE_HID_ENV).is_some() {
        bail!("remove live hardware authority before running this offline fixture");
    }
    if args.is_empty() || args.len() > 2 {
        bail!("expected absolute headless renderer path and optional --allow-stock-endpoints");
    }
    let allow_stock = args.len() == 2
        && args[1] == "--allow-stock-endpoints"
        && std::env::var("AC_AFX2DAW_STOCK_PROCESS_TEST").as_deref() == Ok("1");
    if args.len() == 2 && !allow_stock {
        bail!("stock endpoint tests require explicit command and environment opt-in");
    }
    let backend = Memory::new();
    let mut manager = runtime::Manager::with_backend_and_resources(
        Arc::clone(&backend),
        PathBuf::from(&args[0]),
        std::env::current_exe()?,
    );
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    writeln!(
        output,
        "{}",
        json!({"ready":true,"pid":std::process::id(),
        "hardware_io":false,"audio_started":false,"gui_started":false,"stock_opt_in":allow_stock})
    )?;
    output.flush()?;
    loop {
        let mut line = Vec::new();
        let count = io::Read::take(&mut input, 1024 * 1024 + 1).read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if count > 1024 * 1024 || line.last() != Some(&b'\n') {
            bail!("fixture request exceeds bounded complete line");
        }
        let result = (|| -> Result<Value, String> {
            let value: Value = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
            if let Some(operation) = value.get("host") {
                let operation: HostOperation =
                    serde_json::from_value(operation.clone()).map_err(|e| e.to_string())?;
                if !allow_stock
                    && matches!(
                        operation,
                        HostOperation::StartStock { .. } | HostOperation::ResumeStock { .. }
                    )
                {
                    return Err("fixed stock endpoints are disabled for this fixture".into());
                }
                return manager.request(operation);
            }
            match value["backend"].as_str() {
                Some("inspect") => {
                    let s = backend.state.lock();
                    Ok(
                        json!({"hardware_io":false,"epoch":s.profile.epoch.to_string(),
                        "online":backend.online.load(Ordering::Acquire),"channels":s.channels,
                        "operations":s.operations,"documents":s.docs.iter().map(|(k,d)|
                            (k.to_string(),settings::encode_native(d))).collect::<BTreeMap<_,_>>()}),
                    )
                }
                Some("disconnect") => {
                    backend.online.store(false, Ordering::Release);
                    Ok(json!({"online":false}))
                }
                Some("reconnect") => {
                    let epoch = value["epoch"]
                        .as_str()
                        .and_then(|s| s.parse::<u64>().ok())
                        .ok_or("epoch must be a decimal string")?;
                    if epoch <= backend.state.lock().profile.epoch {
                        return Err("reconnect requires a fresh epoch".into());
                    }
                    backend.reconnect(epoch);
                    Ok(json!({"online":true,"epoch":epoch.to_string()}))
                }
                Some("block") => {
                    let blocked = value["blocked"].as_bool().ok_or("missing blocked flag")?;
                    backend.block.store(blocked, Ordering::Release);
                    Ok(json!({"blocked":blocked}))
                }
                _ => Err("unknown offline fixture command".into()),
            }
        })();
        let reply = match result {
            Ok(value) => json!({"ok":true,"value":value}),
            Err(error) => json!({"ok":false,"error":error}),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}
