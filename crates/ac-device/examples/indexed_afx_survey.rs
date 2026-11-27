//! Manual, fixed-budget GET-only survey. This example is never called by the
//! daemon. The sole HID output call is guarded by the exact nine-frame plan.
use ac_device::afx_config::indexed::IndexedConfig;
use ac_device::{enumerate_discrete4, select_control_interface, DeviceInfo};
use ac_proto::Protocol;
use ac_schema::Value as SchemaValue;
use anyhow::{bail, ensure, Context, Result};
use hidapi::{HidApi, HidDevice};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SERIAL: &str = "0000000000000";
const MAX_GETS: usize = 9;
const WINDOW: Duration = Duration::from_secs(2);
const TOTAL: Duration = Duration::from_secs(25);
const MAX_GET_REPLIES: usize = 16;
const SCHEMA_SHA: &str = "e200b8aa5ad42a60776ac6925d72b8490a831382922301475ffb78aaf8ea366d";

#[derive(Debug)]
struct Query {
    type_id: Option<u8>,
    instance: Option<u8>,
    report: Vec<u8>,
}

fn plan(schema: &Value) -> Result<Vec<Query>> {
    let mut rack: Vec<_> = [0x74_u32, 16, 9, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    rack.resize(320, 0);
    let mut plan = vec![Query {
        type_id: None,
        instance: None,
        report: rack,
    }];
    for type_id in [3, 4, 63, 64] {
        for instance in [0, 15] {
            let query = IndexedConfig::new(type_id, instance).map_err(anyhow::Error::msg)?;
            let mut report = query.encode_get(schema).map_err(anyhow::Error::msg)?;
            report.resize(320, 0);
            plan.push(Query {
                type_id: Some(type_id),
                instance: Some(instance),
                report,
            });
        }
    }
    ensure!(plan.len() == MAX_GETS, "survey budget drift");
    Ok(plan)
}

fn check_next(plan: &[Query], sent: usize, report: &[u8]) -> Result<()> {
    ensure!(sent < MAX_GETS && sent < plan.len(), "GET budget exhausted");
    ensure!(
        report.len() == 320 && report == plan[sent].report,
        "report outside exact survey plan"
    );
    Ok(())
}

fn words(raw: &[u8]) -> Option<[u32; 4]> {
    (raw.len() >= 16).then(|| {
        std::array::from_fn(|i| u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap()))
    })
}

fn normalized(frame: &[u8]) -> &[u8] {
    if frame.len() > 1 && frame[0] == 0 && matches!(frame[1], 0x75 | 0xff) {
        &frame[1..]
    } else {
        frame
    }
}

fn value_json(value: &SchemaValue) -> Value {
    match value {
        SchemaValue::UInt(v) => json!(v),
        SchemaValue::Int(v) => json!(v),
        SchemaValue::Float(v) => json!(v),
        SchemaValue::Array(items) => items.iter().map(value_json).collect(),
        SchemaValue::Object(items) => items
            .iter()
            .map(|(k, v)| (k.clone(), value_json(v)))
            .collect(),
    }
}

fn record_reply(query: &Query, schema: &Value, protocol: &Protocol, frame: &[u8]) -> Value {
    let raw = normalized(frame);
    let header = words(raw).expect("GET-shaped frame has full header");
    let decode = if let (Some(tid), Some(instance)) = (query.type_id, query.instance) {
        match IndexedConfig::new(tid, instance)
            .unwrap()
            .decode(schema, raw)
        {
            Ok(decoded) => json!({"fields":decoded.fields,"float_bits":decoded.float_bits}),
            Err(error) => json!({"error":error}),
        }
    } else {
        match protocol.decode_get_response_at("get_afx_order", Some(0), raw) {
            Ok(value) => json!({"value":value_json(&value)}),
            Err(error) => json!({"error":error.to_string()}),
        }
    };
    json!({"raw_response_hex":hex::encode(frame),"normalized_header_words":header,
           "command_rejection_bit":header[0]&0x80000000!=0,
           "candidate_decoder":decode,"instance_echo_present":false,
           "instance_correlation_verified":false})
}

fn owners_absent() -> Result<()> {
    let result = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,comm="])
        .output()?;
    ensure!(
        result.status.success(),
        "could not inspect competing owners"
    );
    for line in String::from_utf8_lossy(&result.stdout).lines() {
        let process = line
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .join(" ");
        let name = process
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        ensure!(
            !matches!(
                name.as_str(),
                "anteloped"
                    | "antelopecontrol"
                    | "managerserver"
                    | "antelopeaudioserver"
                    | "discrete4"
                    | "afx2daw"
            ),
            "competing HID owner: {line}"
        );
    }
    Ok(())
}

struct SurveyIo {
    device: HidDevice,
    sent: usize,
}

impl SurveyIo {
    fn send_next(&mut self, plan: &[Query], report: &[u8]) -> Result<usize> {
        check_next(plan, self.sent, report)?;
        owners_absent()?;
        self.sent += 1; // A failed/partial transmission also consumes the budget.
        let actual = self.device.write(report)?; // The ONLY HID output call.
        ensure!(
            actual == report.len(),
            "short GET transmission: {actual}/{}",
            report.len()
        );
        Ok(actual)
    }

    fn read(&self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        let mut buffer = [0_u8; 512];
        let length = match self
            .device
            .read_timeout(&mut buffer, timeout.as_millis() as i32)
        {
            Ok(length) => length,
            Err(error) => {
                let message = error.to_string().to_ascii_lowercase();
                if message.contains("timeout")
                    || message.contains("timed out")
                    || message.contains("would block")
                {
                    0
                } else {
                    return Err(error.into());
                }
            }
        };
        Ok((length > 0).then(|| buffer[..length].to_vec()))
    }
}

fn open() -> Result<(SurveyIo, DeviceInfo)> {
    let devices = enumerate_discrete4()?;
    let info = select_control_interface(&devices, SERIAL, 1, 3)?;
    ensure!(
        devices
            .iter()
            .filter(|d| d.serial.as_deref() == Some(SERIAL)
                && d.usage_page == 0xffa0
                && d.usage == 1
                && d.interface_number == 3)
            .count()
            == 1,
        "ambiguous exact control interface"
    );
    let api = HidApi::new()?;
    let descriptor = api
        .device_list()
        .find(|d| {
            d.vendor_id() == 0x23e5
                && d.product_id() == 0xa270
                && d.serial_number() == Some(SERIAL)
                && d.usage_page() == 0xffa0
                && d.usage() == 1
                && d.interface_number() == 3
                && d.path().to_string_lossy() == info.path
        })
        .context("exact endpoint disappeared")?;
    let device = descriptor.open_device(&api)?;
    device.set_blocking_mode(false)?;
    Ok((SurveyIo { device, sent: 0 }, info))
}

fn event(file: &mut File, value: Value) -> Result<()> {
    serde_json::to_writer(&mut *file, &value)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

fn run(directory: &Path, schema: &Value, protocol: &Protocol, plan: &[Query]) -> Result<()> {
    ensure!(
        std::env::var_os("AC_LIVE_HID").is_none(),
        "unset AC_LIVE_HID; SET capability must stay disabled"
    );
    owners_absent()?;
    std::fs::create_dir(directory).context("survey directory must be new")?;
    let mut log = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("events.jsonl"))?;
    event(
        &mut log,
        json!({"event":"plan","max_gets":MAX_GETS,"timeout_ms":WINDOW.as_millis(),
        "total_budget_ms":TOTAL.as_millis(),"started_at_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        "hardware_set_writes_enabled":false,"automatic_hydration_changed":false,"daw_mode_gets_enabled":false,
        "requests":plan_json(plan)}),
    )?;
    let (mut io, info) = open()?;
    event(&mut log, json!({"event":"opened","device":info}))?;
    let started = Instant::now();
    let mut results = Vec::new();
    for (index, query) in plan.iter().enumerate() {
        ensure!(
            started.elapsed() + WINDOW + Duration::from_millis(200) < TOTAL,
            "total survey budget exceeded"
        );
        // Bound the drain by both count and wall time, even under cyclic traffic.
        let drain_started = Instant::now();
        let mut drained = 0;
        let mut drained_gets = Vec::new();
        while drained < 200 && drain_started.elapsed() < Duration::from_millis(100) {
            let Some(frame) = io.read(Duration::ZERO)? else {
                break;
            };
            drained += 1;
            if words(normalized(&frame)).is_some_and(|h| matches!(h[0], 0x75 | 0x80000075 | 255)) {
                drained_gets.push(hex::encode(frame));
                ensure!(
                    drained_gets.len() <= MAX_GET_REPLIES,
                    "excess stale GET traffic"
                );
            }
        }
        event(
            &mut log,
            json!({"event":"drain","index":index,"frames":drained,"stale_get_frames":drained_gets}),
        )?;
        event(
            &mut log,
            json!({"event":"get_attempt","index":index,"report_hex":hex::encode(&query.report)}),
        )?;
        let bytes = io.send_next(plan, &query.report)?;
        event(
            &mut log,
            json!({"event":"get_sent","index":index,"bytes":bytes,"sent_gets":io.sent}),
        )?;
        let sent_at = Instant::now();
        let mut counts = BTreeMap::<String, usize>::new();
        let mut replies = Vec::new();
        while sent_at.elapsed() < WINDOW {
            let remaining = WINDOW
                .saturating_sub(sent_at.elapsed())
                .min(Duration::from_millis(10));
            let Some(frame) = io.read(remaining)? else {
                continue;
            };
            let raw = normalized(&frame);
            let header = words(raw);
            let command = header
                .map(|h| format!("0x{:08x}", h[0]))
                .unwrap_or("short".into());
            *counts.entry(command).or_default() += 1;
            if header.is_some_and(|h| matches!(h[0], 0x75 | 0x80000075 | 255)) {
                let reply = record_reply(query, schema, protocol, &frame);
                event(
                    &mut log,
                    json!({"event":"get_response_observed","index":index,
                    "elapsed_ms":sent_at.elapsed().as_millis(),"reply":reply}),
                )?;
                replies.push(reply);
                ensure!(
                    replies.len() <= MAX_GET_REPLIES,
                    "excess GET reply traffic; stopping without retry"
                );
            }
        }
        let result = json!({"index":index,"type_id":query.type_id,"instance":query.instance,
            "request_header":words(&query.report),"received_commands":counts,"drained_frames":drained,
            "response_window_ms":sent_at.elapsed().as_millis(),"replies":replies});
        event(&mut log, json!({"event":"query_complete","result":result}))?;
        eprintln!(
            "GET {}/{} type={:?} instance={:?}: {} response frame(s)",
            index + 1,
            MAX_GETS,
            query.type_id,
            query.instance,
            replies.len()
        );
        results.push(result);
    }
    ensure!(io.sent == MAX_GETS, "incomplete fixed plan");
    drop(io); // Release the sole HID handle before writing the final receipt.
    let summary = json!({"scope":"manual bounded indexed AFX GET identity survey","device":info,
        "hardware_get_transmissions":MAX_GETS,"hardware_set_transmissions":0,"retries":0,
        "hardware_writes_enabled":false,"automatic_hydration_changed":false,"daw_mode_gets_enabled":false,
        "instance_correlation_verified":false,"elapsed_ms":started.elapsed().as_millis(),"queries":results});
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("survey.json"))?;
    serde_json::to_writer_pretty(file, &summary)?;
    event(
        &mut log,
        json!({"event":"complete","get_transmissions":MAX_GETS,"set_transmissions":0}),
    )?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn plan_json(plan: &[Query]) -> Value {
    plan.iter()
        .map(|q| {
            json!({"type_id":q.type_id,"instance":q.instance,
        "header_words":words(&q.report),"report_hex":hex::encode(&q.report)})
        })
        .collect()
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    ensure!(
        args == ["--dry-run"] || (args.len() == 2 && args[0] == "--run"),
        "usage: indexed_afx_survey --dry-run | --run NEW_OUTPUT_DIRECTORY"
    );
    let schema_path = ac_device::default_report_format_path();
    let bytes = std::fs::read(&schema_path)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == SCHEMA_SHA,
        "schema hash differs from audited stock schema"
    );
    let schema: Value = serde_json::from_slice(&bytes)?;
    let plan = plan(&schema)?;
    if args[0] == "--dry-run" {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"hardware_io":false,
            "max_gets":MAX_GETS,"max_wait_ms":TOTAL.as_millis(),"requests":plan_json(&plan)}))?
        );
        return Ok(());
    }
    let protocol = Protocol::load(schema_path)?;
    if let Err(error) = run(Path::new(&args[1]), &schema, &protocol, &plan) {
        bail!("survey stopped without retry: {error:#}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn schema() -> Value {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/report_format.json"
        ))
        .unwrap()
    }

    #[test]
    fn plan_is_nine_exact_gets_with_explicit_ids_and_no_hydration_expansion() {
        let plan = plan(&schema()).unwrap();
        assert_eq!(plan.len(), 9);
        for (index, query) in plan.iter().enumerate() {
            check_next(&plan, index, &query.report).unwrap();
            assert_eq!(query.report[0], 0x74);
            if index > 0 {
                assert_eq!(
                    words(&query.report).unwrap(),
                    [0x74, 17, 7, 0x80000000 | u32::from(query.type_id.unwrap())]
                );
                assert_eq!(query.report[16], query.instance.unwrap());
                assert!(query.report[17..].iter().all(|b| *b == 0));
                let qualified_amp =
                    query.report[12..16] == 0x8000_0003_u32.to_le_bytes() && query.report[16] <= 1;
                assert_eq!(
                    ac_device::validate_hydration_get_report(&query.report).is_ok(),
                    qualified_amp
                );
            }
        }
        assert!(check_next(&plan, MAX_GETS, &plan[0].report).is_err());
    }

    #[test]
    fn every_mutated_byte_wrong_length_reorder_set_or_daw_get_is_refused() {
        let plan = plan(&schema()).unwrap();
        for index in 0..plan.len() {
            for offset in 0..320 {
                let mut wrong = plan[index].report.clone();
                wrong[offset] ^= 1;
                assert!(check_next(&plan, index, &wrong).is_err());
            }
            assert!(check_next(&plan, index, &plan[index].report[..319]).is_err());
        }
        assert!(check_next(&plan, 1, &plan[2].report).is_err());
        for (cmd, e2, e3) in [(0x70, 0, 0), (0x74, 19, 0), (0x74, 7, 3)] {
            let mut wrong = plan[0].report.clone();
            for (offset, word) in [(0, cmd as u32), (8, e2), (12, e3)] {
                wrong[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
            }
            assert!(check_next(&plan, 0, &wrong).is_err());
        }
    }

    #[test]
    fn observation_retains_unflagged_and_rejected_headers_without_granting_identity() {
        let schema = schema();
        let plan = plan(&schema).unwrap();
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        for header in [
            [0x75_u32, 16, 7, 3],
            [0x75, 17, 7, 0x80000003],
            [0x80000075, 16, 0x80000007, 0x80000003],
        ] {
            let mut frame: Vec<_> = header.into_iter().flat_map(u32::to_le_bytes).collect();
            frame.resize(320, 0);
            let result = record_reply(&plan[1], &schema, &protocol, &frame);
            assert_eq!(result["normalized_header_words"], json!(header));
            assert!(result["candidate_decoder"]["error"].is_string());
            assert_eq!(result["instance_correlation_verified"], false);
            assert_eq!(result["raw_response_hex"], hex::encode(&frame));
        }
    }
}
