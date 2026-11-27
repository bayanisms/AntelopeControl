//! Standalone bounded guitar GET diagnostic. Never invoked by hydration.
//! Offline modes do not enumerate/open HID; live mode requires the watchdog.
use ac_device::afx_config::indexed::IndexedConfig;
use ac_device::{enumerate_discrete4, select_control_interface, DeviceInfo};
use ac_proto::Protocol;
use ac_schema::Value as SchemaValue;
use anyhow::{bail, ensure, Context, Result};
use hidapi::{HidApi, HidDevice};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

const SERIAL: &str = "0000000000000";
const SCHEMA_SHA: &str = "e200b8aa5ad42a60776ac6925d72b8490a831382922301475ffb78aaf8ea366d";
const MAX_GETS: usize = 8;
const WINDOW: Duration = Duration::from_secs(2);
const TOTAL: Duration = Duration::from_secs(25);
const MAX_FRAMES: usize = 4096;

fn words(frame: &[u8]) -> Option<[u32; 4]> {
    (frame.len() >= 16).then(|| {
        std::array::from_fn(|i| u32::from_le_bytes(frame[i * 4..i * 4 + 4].try_into().unwrap()))
    })
}

fn normalized(frame: &[u8]) -> &[u8] {
    if frame.len() > 1 && frame[0] == 0 && matches!(frame[1], 0x73 | 0x83 | 0x75 | 0xff) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pair {
    type_id: u8,
    ids: [u8; 2],
    locations: BTreeMap<u8, Vec<(usize, usize)>>,
}

fn select_pair(rack: &Value) -> Result<Option<Pair>> {
    let strips = rack.as_array().context("rack is not an array")?;
    ensure!(strips.len() == 36, "rack must contain 36 strips");
    let mut pools: BTreeMap<u8, BTreeMap<u8, Vec<(usize, usize)>>> = BTreeMap::new();
    for (strip, entry) in strips.iter().enumerate() {
        let slots = entry["slots"].as_array().context("missing rack slots")?;
        ensure!(slots.len() == 4, "rack must contain four slots per strip");
        for (slot, entry) in slots.iter().enumerate() {
            let tid = entry["type"].as_u64().context("missing slot type")?;
            let instance = entry["inst"].as_u64().context("missing slot instance")?;
            if matches!(tid, 3 | 4) {
                ensure!(
                    instance < 16,
                    "loaded guitar ID exceeds audited software address range"
                );
                pools
                    .entry(tid as u8)
                    .or_default()
                    .entry(instance as u8)
                    .or_default()
                    .push((strip, slot));
            }
        }
    }
    for (type_id, locations) in pools {
        if locations.len() >= 2 {
            let ids: Vec<_> = locations.keys().copied().take(2).collect();
            return Ok(Some(Pair {
                type_id,
                ids: [ids[0], ids[1]],
                locations,
            }));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy)]
enum Query {
    Rack,
    Available,
    Indexed { type_id: u8, instance: u8 },
}

impl Query {
    fn report(self, schema: &Value) -> Result<Vec<u8>> {
        let mut bytes = match self {
            Self::Rack => [0x74_u32, 16, 9, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            Self::Available => [0x74_u32, 16, 12, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            Self::Indexed { type_id, instance } => {
                ensure!(matches!(type_id, 3 | 4), "only guitar types are permitted");
                IndexedConfig::new(type_id, instance)
                    .map_err(anyhow::Error::msg)?
                    .encode_get(schema)
                    .map_err(anyhow::Error::msg)?
            }
        };
        bytes.resize(320, 0);
        Ok(bytes)
    }

    fn decode(self, schema: &Value, protocol: &Protocol, frame: &[u8]) -> Result<Value> {
        let raw = normalized(frame);
        match self {
            Self::Indexed { type_id, instance } => {
                let decoded = IndexedConfig::new(type_id, instance)
                    .map_err(anyhow::Error::msg)?
                    .decode_observed_reply(schema, raw)
                    .map_err(anyhow::Error::msg)?;
                let width = if type_id == 3 { 17 } else { 40 };
                Ok(
                    json!({"type_id":type_id,"requested_instance":instance,"fields":decoded.fields,
                    "float_bits":decoded.float_bits,"declared_record_hex":hex::encode(&raw[16..16+width]),
                    "instance_echo_present":false,"instance_correlation_verified":false}),
                )
            }
            Self::Rack | Self::Available => {
                ensure!(raw.len() <= 320, "oversized baseline reply");
                let name = if matches!(self, Self::Rack) {
                    "get_afx_order"
                } else {
                    "get_afx_available_instances"
                };
                Ok(value_json(&protocol.decode_get_response_at(
                    name,
                    Some(0),
                    raw,
                )?))
            }
        }
    }
}

struct WriteGate {
    schema: Value,
    sent: usize,
    pair: Option<Pair>,
}

impl WriteGate {
    fn new(schema: &Value) -> Self {
        Self {
            schema: schema.clone(),
            sent: 0,
            pair: None,
        }
    }

    fn detect(&mut self, rack: &Value) -> Result<Option<Pair>> {
        ensure!(
            self.sent == 1 && self.pair.is_none(),
            "pair can only be detected after the first rack GET"
        );
        self.pair = select_pair(rack)?;
        Ok(self.pair.clone())
    }

    fn next(&self) -> Result<Query> {
        ensure!(self.sent < MAX_GETS, "GET budget exhausted");
        if self.sent == 0 {
            return Ok(Query::Rack);
        }
        let pair = self
            .pair
            .as_ref()
            .context("no detected loaded guitar pair")?;
        Ok(match self.sent {
            1 | 7 => Query::Available,
            2 | 5 => Query::Indexed {
                type_id: pair.type_id,
                instance: pair.ids[0],
            },
            3 | 4 => Query::Indexed {
                type_id: pair.type_id,
                instance: pair.ids[1],
            },
            6 => Query::Rack,
            _ => unreachable!(),
        })
    }

    fn consume(&mut self, report: &[u8]) -> Result<()> {
        let expected = self.next()?.report(&self.schema)?;
        ensure!(
            report == expected,
            "report outside exact loaded-guitar phase plan"
        );
        self.sent += 1; // Failed/partial HID transmissions also consume the budget.
        Ok(())
    }
}

trait Wire {
    fn drain(&mut self) -> Result<Vec<Vec<u8>>>;
    fn send(&mut self, gate: &mut WriteGate, report: &[u8]) -> Result<usize>;
    fn window(&mut self) -> Result<Vec<Vec<u8>>>;
}

fn owners_absent() -> Result<()> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,comm="])
        .output()?;
    ensure!(
        output.status.success(),
        "could not inspect competing owners"
    );
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if line
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            == Some(std::process::id())
        {
            continue;
        }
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
                    | "acctl"
                    | "indexed_afx_survey"
                    | "loaded_guitar_survey"
            ),
            "competing HID owner: {line}"
        );
    }
    Ok(())
}

struct LiveWire {
    device: HidDevice,
}

impl LiveWire {
    fn open() -> Result<(Self, DeviceInfo)> {
        owners_absent()?;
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
            "ambiguous exact endpoint"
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
            .context("endpoint disappeared")?;
        let device = descriptor.open_device(&api)?;
        device.set_blocking_mode(false)?;
        Ok((Self { device }, info))
    }

    fn read(&self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        let mut buffer = [0_u8; 512];
        let length = match self
            .device
            .read_timeout(&mut buffer, timeout.as_millis() as i32)
        {
            Ok(n) => n,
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

impl Wire for LiveWire {
    fn drain(&mut self) -> Result<Vec<Vec<u8>>> {
        let started = Instant::now();
        let mut frames = Vec::new();
        while frames.len() < 256 && started.elapsed() < Duration::from_millis(100) {
            match self.read(Duration::ZERO)? {
                Some(frame) => frames.push(frame),
                None => return Ok(frames),
            }
        }
        bail!("input drain did not become empty within its count/time budget")
    }

    fn send(&mut self, gate: &mut WriteGate, report: &[u8]) -> Result<usize> {
        ensure!(
            std::env::var_os("AC_LIVE_HID").is_none(),
            "AC_LIVE_HID must remain unset"
        );
        owners_absent()?;
        gate.consume(report)?;
        Ok(self.device.write(report)?) // The ONLY HID output call.
    }

    fn window(&mut self) -> Result<Vec<Vec<u8>>> {
        let started = Instant::now();
        let mut frames = Vec::new();
        while started.elapsed() < WINDOW {
            if let Some(frame) = self.read(
                WINDOW
                    .saturating_sub(started.elapsed())
                    .min(Duration::from_millis(10)),
            )? {
                frames.push(frame);
                ensure!(
                    frames.len() <= MAX_FRAMES,
                    "response window frame budget exceeded"
                );
            }
        }
        Ok(frames)
    }
}

struct ReplayWire {
    windows: VecDeque<Value>,
    reports: Vec<Vec<u8>>,
}

impl ReplayWire {
    fn new(value: &Value) -> Result<Self> {
        Ok(Self {
            windows: value["windows"]
                .as_array()
                .context("missing replay windows")?
                .clone()
                .into(),
            reports: Vec::new(),
        })
    }

    fn frames(window: &Value, key: &str) -> Result<Vec<Vec<u8>>> {
        window[key]
            .as_array()
            .context("missing replay frame array")?
            .iter()
            .map(|v| Ok(hex::decode(v.as_str().context("frame is not hex text")?)?))
            .collect()
    }
}

impl Wire for ReplayWire {
    fn drain(&mut self) -> Result<Vec<Vec<u8>>> {
        Self::frames(
            self.windows
                .front()
                .context("replay exhausted before drain")?,
            "drain_frames",
        )
    }
    fn send(&mut self, gate: &mut WriteGate, report: &[u8]) -> Result<usize> {
        gate.consume(report)?;
        self.reports.push(report.to_vec());
        Ok(report.len())
    }
    fn window(&mut self) -> Result<Vec<Vec<u8>>> {
        Self::frames(
            &self
                .windows
                .pop_front()
                .context("replay exhausted before reply")?,
            "response_frames",
        )
    }
}

fn compare(samples: &[Value], rack_same: bool, availability_same: bool) -> Value {
    let a_stable = samples[0]["decoded"]["declared_record_hex"]
        == samples[3]["decoded"]["declared_record_hex"];
    let b_stable = samples[1]["decoded"]["declared_record_hex"]
        == samples[2]["decoded"]["declared_record_hex"];
    let different = samples[0]["decoded"]["declared_record_hex"]
        != samples[1]["decoded"]["declared_record_hex"];
    let status = if !rack_same || !availability_same {
        "inconclusive_environment_changed"
    } else if !a_stable || !b_stable {
        "inconclusive_unstable_records"
    } else if different {
        "observed_stable_distinct_records"
    } else {
        "inconclusive_identical_records"
    };
    let fields = samples[0]["decoded"]["fields"]
        .as_object()
        .unwrap()
        .keys()
        .filter(|key| {
            samples[0]["decoded"]["fields"][*key] != samples[1]["decoded"]["fields"][*key]
                || samples[0]["decoded"]["float_bits"][*key]
                    != samples[1]["decoded"]["float_bits"][*key]
        })
        .cloned()
        .collect::<Vec<_>>();
    json!({"status":status,"a_record_stable":a_stable,"b_record_stable":b_stable,
        "declared_records_differ":different,"different_fields":fields,"rack_unchanged":rack_same,
        "available_counts_unchanged":availability_same,
        "a_full_frames_equal":samples[0]["raw_response_hex"]==samples[3]["raw_response_hex"],
        "b_full_frames_equal":samples[1]["raw_response_hex"]==samples[2]["raw_response_hex"],
        "a_b_full_frames_equal":samples[0]["raw_response_hex"]==samples[1]["raw_response_hex"],
        "instance_correlation_verified":false,"configuration_authoritative":false,
        "limit":"No instance echo or independently known parameter baselines; raw differences alone do not grant hydration/write authority"})
}

struct Runner<'a, W> {
    wire: W,
    gate: WriteGate,
    protocol: &'a Protocol,
    log: Option<File>,
    events: Vec<Value>,
    queries: Vec<Value>,
    completed_sends: usize,
    started: Instant,
}

impl<W: Wire> Runner<'_, W> {
    fn emit(&mut self, value: Value) -> Result<()> {
        if let Some(log) = &mut self.log {
            serde_json::to_writer(&mut *log, &value)?;
            log.write_all(b"\n")?;
            log.flush()?;
        }
        self.events.push(value);
        Ok(())
    }

    fn transaction(&mut self) -> Result<Value> {
        ensure!(
            self.started.elapsed() + WINDOW + Duration::from_millis(200) < TOTAL,
            "total query budget exceeded"
        );
        let query = self.gate.next()?;
        let report = query.report(&self.gate.schema)?;
        let index = self.gate.sent;
        let drained = self.wire.drain()?;
        let controls: Vec<_> = drained
            .iter()
            .filter(|f| !matches!(words(normalized(f)).map(|h| h[0]), Some(0x73 | 0x83)))
            .map(hex::encode)
            .collect();
        self.emit(json!({"event":"drain","index":index,"frames":drained.len(),"unexpected_control_frames":controls}))?;
        ensure!(
            controls.is_empty(),
            "stale or unknown control traffic before GET; stopping without retry"
        );
        self.emit(
            json!({"event":"request_prepared","index":index,"report_hex":hex::encode(&report)}),
        )?;
        let sent = self.wire.send(&mut self.gate, &report)?;
        ensure!(sent == report.len(), "partial GET write");
        self.completed_sends += 1;
        self.emit(json!({"event":"get_sent","index":index,"bytes":sent}))?;
        let frames = self.wire.window()?;
        ensure!(frames.len() <= MAX_FRAMES, "response frame budget exceeded");
        let mut replies = Vec::new();
        let mut commands = BTreeMap::<String, usize>::new();
        for frame in frames {
            let header = words(normalized(&frame));
            *commands
                .entry(format!("{:?}", header.map(|h| h[0])))
                .or_default() += 1;
            if matches!(header.map(|h| h[0]), Some(0x73 | 0x83)) {
                continue;
            }
            self.emit(json!({"event":"get_response_observed","index":index,
                "raw_response_hex":hex::encode(&frame),"header_words":header}))?;
            replies.push(frame);
        }
        ensure!(
            replies.len() == 1,
            "expected exactly one control reply, observed {}; no retries",
            replies.len()
        );
        let frame = &replies[0];
        let decoded = query.decode(&self.gate.schema, self.protocol, frame)?;
        let result = json!({"index":index,"report_hex":hex::encode(&report),"raw_response_hex":hex::encode(frame),
            "response_sha256":format!("{:x}",Sha256::digest(frame)),"decoded":decoded,"received_commands":commands});
        self.emit(json!({"event":"query_complete","result":result}))?;
        self.queries.push(result.clone());
        Ok(result)
    }

    fn execute(&mut self) -> Result<Value> {
        let initial = self.transaction()?;
        let Some(pair) = self.gate.detect(&initial["decoded"])? else {
            return Ok(
                json!({"status":"skipped_no_two_loaded_ids_of_same_guitar_type",
                "indexed_gets_sent":0,"loaded_pair_detected":false}),
            );
        };
        self.emit(json!({"event":"pair_detected","type_id":pair.type_id,"instance_ids":pair.ids,"locations":pair.locations}))?;
        let available = self.transaction()?;
        let mut samples = Vec::new();
        for _ in 0..4 {
            samples.push(self.transaction()?);
        }
        let final_rack = self.transaction()?;
        let final_available = self.transaction()?;
        let comparison = compare(
            &samples,
            initial["decoded"] == final_rack["decoded"],
            available["decoded"] == final_available["decoded"],
        );
        Ok(
            json!({"status":"comparison_complete","loaded_pair_detected":true,"type_id":pair.type_id,
            "instance_ids":pair.ids,"locations":pair.locations,"indexed_order":[pair.ids[0],pair.ids[1],pair.ids[1],pair.ids[0]],
            "initial_available_counts":available["decoded"],"final_available_counts":final_available["decoded"],
            "comparison":comparison,"indexed_gets_sent":4}),
        )
    }

    fn finish(&mut self, live: bool) -> Value {
        let outcome = match self.execute() {
            Ok(value) => value,
            Err(error) => json!({"status":"aborted","error":format!("{error:#}")}),
        };
        json!({"outcome":outcome,"get_attempts":self.gate.sent,"completed_get_transmissions":self.completed_sends,
            "hardware_get_attempts":if live {self.gate.sent} else {0},
            "hardware_get_transmissions":if live {self.completed_sends} else {0},"hardware_set_transmissions":0,
            "hardware_io":live,"hardware_writes_enabled":false,"new_gets_added_to_hydration":false,
            "automatic_hydration_changed":false,"daw_mode_gets_enabled":false,"retries":0,
            "configuration_authoritative":false,"instance_correlation_verified":false,
            "max_gets":MAX_GETS,"max_query_budget_ms":TOTAL.as_millis(),"elapsed_ms":self.started.elapsed().as_millis(),
            "queries":self.queries,"events":self.events})
    }
}

fn dry_run() -> Value {
    json!({"hardware_io":false,"hardware_writes_enabled":false,"new_gets_added_to_hydration":false,
        "daw_mode_gets_enabled":false,"max_gets":MAX_GETS,"per_get_window_ms":WINDOW.as_millis(),
        "max_query_budget_ms":TOTAL.as_millis(),"external_watchdog_ms":35000,"retries":0,
        "device":{"serial":SERIAL,"vid":0x23e5,"pid":0xa270,"usage_page":0xffa0,"usage":1,"interface":3},
        "phases":["rack before","available before","indexed A","indexed B","indexed B","indexed A","rack after","available after"],
        "selection":"first two distinct loaded IDs of the same guitar type from rack; amp before cabinet; sorted IDs; aliases deduplicated",
        "no_pair":"stop after one rack GET; zero indexed GETs","available_counts_are_id_bounds":false,
        "identical_records":"inconclusive","instance_correlation_verified":false,
        "configuration_authoritative":false})
}

fn validate_live_mode(writes_present: bool, watchdog: Option<&str>) -> Result<()> {
    ensure!(!writes_present, "AC_LIVE_HID must remain unset");
    ensure!(
        watchdog == Some("35"),
        "use tools/run_loaded_guitar_survey.py for bounded live execution"
    );
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    ensure!(args == ["--dry-run"] || (args.len() == 2 && matches!(args[0].as_str(), "--replay" | "--run")),
        "usage: loaded_guitar_survey --dry-run | --replay FILE | --run NEW_DIRECTORY (watchdog required)");
    let path = ac_device::default_report_format_path();
    let bytes = std::fs::read(&path)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == SCHEMA_SHA,
        "stock schema hash differs"
    );
    let schema: Value = serde_json::from_slice(&bytes)?;
    if args[0] == "--dry-run" {
        println!("{}", serde_json::to_string_pretty(&dry_run())?);
        return Ok(());
    }
    let protocol = Protocol::load(path)?;
    let result = if args[0] == "--replay" {
        let transcript: Value = serde_json::from_slice(&std::fs::read(&args[1])?)?;
        let wire = ReplayWire::new(&transcript)?;
        let mut runner = Runner {
            wire,
            gate: WriteGate::new(&schema),
            protocol: &protocol,
            log: None,
            events: Vec::new(),
            queries: Vec::new(),
            completed_sends: 0,
            started: Instant::now(),
        };
        let mut result = runner.finish(false);
        result["unused_replay_windows"] = json!(runner.wire.windows.len());
        if result["outcome"]["status"] != "aborted" && !runner.wire.windows.is_empty() {
            result["outcome"] = json!({"status":"aborted","error":"unused replay windows; transcript exceeds completed plan"});
        }
        result
    } else {
        validate_live_mode(
            std::env::var_os("AC_LIVE_HID").is_some(),
            std::env::var("AC_GUITAR_SURVEY_WATCHDOG").ok().as_deref(),
        )?;
        owners_absent()?;
        let directory = Path::new(&args[1]);
        std::fs::create_dir(directory).context("output directory must be new")?;
        let mut log = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("events.jsonl"))?;
        serde_json::to_writer(&mut log, &json!({"event":"plan","plan":dry_run()}))?;
        log.write_all(b"\n")?;
        log.flush()?;
        let (wire, info) = LiveWire::open()?;
        let mut runner = Runner {
            wire,
            gate: WriteGate::new(&schema),
            protocol: &protocol,
            log: Some(log),
            events: Vec::new(),
            queries: Vec::new(),
            completed_sends: 0,
            started: Instant::now(),
        };
        runner.emit(json!({"event":"opened","device":info}))?;
        let mut result = runner.finish(true);
        result["device"] = json!(info);
        drop(runner); // Release HID before saving the final summary.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("survey.json"))?;
        serde_json::to_writer_pretty(file, &result)?;
        result
    };
    println!("{}", serde_json::to_string_pretty(&result)?);
    ensure!(
        result["outcome"]["status"] != "aborted",
        "diagnostic aborted without retry"
    );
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
    fn rack(tid: u8) -> Value {
        let mut rack = json!((0..36)
            .map(|_| json!({"slots":vec![json!({"type":0,"inst":0});4]}))
            .collect::<Vec<_>>());
        rack[2]["slots"][1] = json!({"type":tid,"inst":5});
        rack[7]["slots"][3] = json!({"type":tid,"inst":9});
        rack
    }
    fn response(header: [u32; 4], body: &[u8]) -> Vec<u8> {
        let mut frame: Vec<_> = header.into_iter().flat_map(u32::to_le_bytes).collect();
        frame.extend_from_slice(body);
        frame.resize(320, 0);
        frame
    }
    fn rack_response(rack: &Value) -> Vec<u8> {
        let body: Vec<_> = rack
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r["slots"].as_array().unwrap().iter())
            .flat_map(|s| {
                [
                    s["type"].as_u64().unwrap() as u8,
                    s["inst"].as_u64().unwrap() as u8,
                ]
            })
            .collect();
        response([0x75, 16, 9, 0], &body)
    }
    fn available(count: u8) -> Vec<u8> {
        let mut body = vec![0_u8; 180];
        body[..4].copy_from_slice(&[3, count, 4, count]);
        response([0x75, 16, 12, 0], &body)
    }
    fn config(tid: u8, marker: u8) -> Vec<u8> {
        let mut body = vec![0_u8; if tid == 3 { 17 } else { 40 }];
        body[0] = 1;
        body[1] = marker;
        response([0x75, 17, 7, 0x80000000 | u32::from(tid)], &body)
    }
    fn window(frame: Vec<u8>) -> Value {
        json!({"drain_frames":[],"response_frames":[hex::encode([0x73_u32,0,0,0].into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>()),hex::encode(frame)]})
    }
    fn transcript(tid: u8) -> Value {
        json!({"windows":[window(rack_response(&rack(tid))),window(available(0)),
            window(config(tid,1)),window(config(tid,2)),window(config(tid,2)),window(config(tid,1)),
            window(rack_response(&rack(tid))),window(available(0))]})
    }
    fn replay(value: &Value) -> (Value, Vec<Vec<u8>>) {
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        let mut runner = Runner {
            wire: ReplayWire::new(value).unwrap(),
            gate: WriteGate::new(&schema()),
            protocol: &protocol,
            log: None,
            events: Vec::new(),
            queries: Vec::new(),
            completed_sends: 0,
            started: Instant::now(),
        };
        let result = runner.finish(false);
        (result, runner.wire.reports)
    }

    #[test]
    fn live_environment_requires_disabled_writes_and_external_watchdog() {
        assert!(validate_live_mode(false, Some("35")).is_ok());
        for watchdog in [None, Some("0"), Some("60")] {
            assert!(validate_live_mode(false, watchdog).is_err());
        }
        assert!(validate_live_mode(true, Some("35")).is_err());
    }

    #[test]
    fn selection_deduplicates_aliases_and_requires_two_ids_of_one_guitar_type() {
        let selected = select_pair(&rack(3)).unwrap().unwrap();
        assert_eq!(selected.ids, [5, 9]);
        assert_eq!(selected.locations[&5], [(2, 1)]);
        let mut aliases = rack(3);
        aliases[7]["slots"][3]["inst"] = json!(5);
        assert!(select_pair(&aliases).unwrap().is_none());
        aliases[7]["slots"][3] = json!({"type":4,"inst":9});
        assert!(select_pair(&aliases).unwrap().is_none());
        aliases[7]["slots"][3] = json!({"type":3,"inst":16});
        assert!(select_pair(&aliases).is_err());
        assert!(select_pair(&json!([])).is_err());
        let mut both = rack(4);
        both[0]["slots"][0] = json!({"type":3,"inst":0});
        both[0]["slots"][1] = json!({"type":3,"inst":1});
        assert_eq!(select_pair(&both).unwrap().unwrap().type_id, 3);
    }

    #[test]
    fn byte_gate_rejects_every_mutation_reorder_unloaded_id_set_and_daw_get() {
        let schema = schema();
        let mut gate = WriteGate::new(&schema);
        for index in 0..8 {
            let report = gate.next().unwrap().report(&schema).unwrap();
            for offset in 0..320 {
                let mut wrong = report.clone();
                wrong[offset] ^= 1;
                assert!(
                    gate.consume(&wrong).is_err(),
                    "phase {index}, offset {offset}"
                );
                assert_eq!(gate.sent, index);
            }
            assert!(gate.consume(&report[..319]).is_err());
            let mut long = report.clone();
            long.push(0);
            assert!(gate.consume(&long).is_err());
            for wrong in [
                Query::Indexed {
                    type_id: 3,
                    instance: 0,
                }
                .report(&schema)
                .unwrap(),
                Query::Indexed {
                    type_id: 4,
                    instance: 5,
                }
                .report(&schema)
                .unwrap(),
            ] {
                assert!(gate.consume(&wrong).is_err());
            }
            for header in [[0x70_u32, 16, 0, 0], [0x74, 16, 19, 0]] {
                assert!(gate.consume(&response(header, &[])).is_err());
            }
            gate.consume(&report).unwrap();
            if index == 0 {
                gate.detect(&rack(3)).unwrap();
            }
        }
        assert!(gate.next().is_err());
        assert!(gate.consume(&Query::Rack.report(&schema).unwrap()).is_err());
    }

    #[test]
    fn no_pair_stops_after_one_baseline_without_indexed_gets() {
        let mut single = rack(3);
        single[7]["slots"][3]["inst"] = json!(5);
        let (result, reports) = replay(&json!({"windows":[window(rack_response(&single))]}));
        assert_eq!(reports.len(), 1);
        assert_eq!(result["outcome"]["indexed_gets_sent"], 0);
        assert_eq!(result["outcome"]["loaded_pair_detected"], false);
    }

    #[test]
    fn sparse_loaded_ids_are_read_abba_even_with_zero_available_resources() {
        for tid in [3, 4] {
            let (result, reports) = replay(&transcript(tid));
            assert_eq!(result["outcome"]["status"], "comparison_complete");
            assert_eq!(
                result["outcome"]["comparison"]["status"],
                "observed_stable_distinct_records"
            );
            assert_eq!(reports.len(), 8);
            assert_eq!(
                reports[2..6].iter().map(|r| r[16]).collect::<Vec<_>>(),
                [5, 9, 9, 5]
            );
            for report in &reports[2..6] {
                assert!(ac_device::validate_hydration_get_report(report).is_err());
            }
            for key in [
                "hardware_io",
                "hardware_writes_enabled",
                "new_gets_added_to_hydration",
                "daw_mode_gets_enabled",
                "instance_correlation_verified",
                "configuration_authoritative",
            ] {
                assert_eq!(result[key], false);
            }
            assert_eq!(result["hardware_get_transmissions"], 0);
        }
    }

    #[test]
    fn tail_only_differences_do_not_establish_distinct_records() {
        let mut value = transcript(3);
        for (offset, index) in [2, 3, 4, 5].into_iter().enumerate() {
            let mut frame = config(3, 1);
            frame[100] = offset as u8;
            value["windows"][index] = window(frame);
        }
        let (result, _) = replay(&value);
        let comparison = &result["outcome"]["comparison"];
        assert_eq!(comparison["status"], "inconclusive_identical_records");
        assert_eq!(comparison["a_b_full_frames_equal"], false);
        assert_eq!(comparison["declared_records_differ"], false);
    }

    #[test]
    fn unstable_records_and_changed_rack_or_available_counts_stay_inconclusive() {
        let mut value = transcript(3);
        value["windows"][5] = window(config(3, 4));
        assert_eq!(
            replay(&value).0["outcome"]["comparison"]["status"],
            "inconclusive_unstable_records"
        );
        for change_available in [false, true] {
            let mut value = transcript(3);
            if change_available {
                value["windows"][7] = window(available(1));
            } else {
                let mut changed = rack(3);
                changed[0]["slots"][0] = json!({"type":46,"inst":0});
                value["windows"][6] = window(rack_response(&changed));
            }
            assert_eq!(
                replay(&value).0["outcome"]["comparison"]["status"],
                "inconclusive_environment_changed"
            );
        }
    }

    #[test]
    fn wrong_rejected_truncated_missing_and_duplicate_replies_abort_without_retry() {
        let original = config(3, 1);
        let mut faults = vec![
            Vec::new(),
            vec![hex::encode(&original), hex::encode(&original)],
            vec![hex::encode(&original[..20])],
        ];
        for (offset, value) in [(0, 0x80000075_u32), (4, 16), (12, 0x80000004)] {
            let mut wrong = original.clone();
            wrong[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            faults.push(vec![hex::encode(wrong)]);
        }
        for frames in faults {
            let mut value = transcript(3);
            value["windows"][2]["response_frames"] = json!(frames);
            let (result, reports) = replay(&value);
            assert_eq!(result["outcome"]["status"], "aborted");
            assert_eq!(reports.len(), 3);
            assert_eq!(result["retries"], 0);
            assert_eq!(result["configuration_authoritative"], false);
        }
    }

    #[test]
    fn stale_controls_and_frame_floods_abort_before_further_transmissions() {
        let mut value = transcript(3);
        value["windows"][2]["drain_frames"] = json!([hex::encode(config(3, 1))]);
        let (result, reports) = replay(&value);
        assert_eq!(result["outcome"]["status"], "aborted");
        assert_eq!(reports.len(), 2);
        let mut value = transcript(3);
        value["windows"][0]["response_frames"] = json!(vec![
            hex::encode(
                [0x73_u32, 0, 0, 0]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>()
            );
            MAX_FRAMES + 1
        ]);
        let (result, reports) = replay(&value);
        assert_eq!(result["outcome"]["status"], "aborted");
        assert_eq!(reports.len(), 1);
    }

    #[test]
    fn a_partial_send_consumes_budget_and_stops_the_session() {
        struct Short(ReplayWire);
        impl Wire for Short {
            fn drain(&mut self) -> Result<Vec<Vec<u8>>> {
                self.0.drain()
            }
            fn send(&mut self, gate: &mut WriteGate, report: &[u8]) -> Result<usize> {
                self.0.send(gate, report)?;
                Ok(319)
            }
            fn window(&mut self) -> Result<Vec<Vec<u8>>> {
                self.0.window()
            }
        }
        let protocol = Protocol::load(ac_device::default_report_format_path()).unwrap();
        let mut runner = Runner {
            wire: Short(ReplayWire::new(&transcript(3)).unwrap()),
            gate: WriteGate::new(&schema()),
            protocol: &protocol,
            log: None,
            events: Vec::new(),
            queries: Vec::new(),
            completed_sends: 0,
            started: Instant::now(),
        };
        let result = runner.finish(false);
        assert_eq!(result["outcome"]["status"], "aborted");
        assert_eq!(result["get_attempts"], 1);
        assert_eq!(result["completed_get_transmissions"], 0);
    }
}
