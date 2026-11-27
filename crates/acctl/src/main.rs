use ac_device::{
    default_report_format_path, open_discrete4_observer, run_generic_qualification,
    run_qualification, DiscreteObserver, DiscreteSession, GenericCyclePlan, ObserverError,
    QualificationConfig, QUALIFICATION_TOKEN,
};
use ac_schema::bitpack::Value;
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::{BufWriter, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;

const APPROVED_SCHEMA_SHA256: &str =
    "e200b8aa5ad42a60776ac6925d72b8490a831382922301475ffb78aaf8ea366d";
const APPROVED_CORPUS_SHA256: &str =
    "f245a85c47720c4604c41ce99dc9795afc2bf730524470033574d0aca5f1a973";
const APPROVED_SOURCE_HASHES: &[(&str, &str)] = &[
    (
        "framing_sha256",
        "a04643c0fd9c01e1ae08fdaae47b30ea17f2a63c62a5a6aab1171e6c9bb9ad77",
    ),
    (
        "codec_sha256",
        "6b8cb05b0b91c4d9e0372aa3cea0542bc523895187ddef09472ef95f1b10e582",
    ),
    (
        "reel_codec_sha256",
        "626c2581d94dbbd0b5f21cbb22870b8ee94fc4841a545684ca3ffa3a0c674712",
    ),
    (
        "qualification_transport_sha256",
        "1a8e0379853897e8444690ded879710428d0f4b9c97657123f8fa773482e2f3b",
    ),
];

#[derive(Parser, Debug)]
#[command(
    name = "acctl",
    about = "Antelope Discrete4 CLI; device writes require an authorized daemon and an exact epoch"
)]
struct Cli {
    /// Path to report_format.json
    #[arg(long, global = true)]
    schema: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Decode supplied GET response bytes (NO I/O; never hydrates live state).
    DecodeGetResponse {
        name: String,
        frame_hex: String,
        /// Exact logical APP request; omit to inspect the unchanged legacy decoder.
        #[arg(long)]
        request_hex: Option<String>,
    },
    /// Decode a supplied indexed AFX frame with the observed seq17 identity (NO I/O).
    DecodeAfxIndexedConfig {
        type_id: u8,
        instance: u8,
        frame_hex: String,
    },
    /// Decode one archived AFX response for a logical instance (NO device I/O).
    DecodeAfxConfig {
        type_id: u8,
        instance: u8,
        frame_hex: String,
    },
    /// Simulate AFX2DAW client handshake/ownership (NO devices or stock IPC).
    Afx2dawClientReplay { scenario: std::path::PathBuf },
    /// Simulate stock dedicated AFX2DAW allocation/release/restore (NO device I/O).
    Afx2dawReplay {
        /// Version-1 JSON scenario, at most 1 MiB / 256 commands.
        scenario: std::path::PathBuf,
    },
    /// Read the daemon snapshot over RPC. No HID enumeration or control intent.
    Snapshot {
        #[arg(long, default_value = ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
    },
    /// Read coherent cached session state and actual pending mutation activity.
    /// No HID enumeration, GET refresh or control intent.
    SessionObservation {
        #[arg(long, default_value = ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
    },
    /// Inspect or explicitly operate the dedicated-channel backend. No native
    /// plugin endpoint is published by this command.
    /// Inspect or explicitly supervise the private native editor service.
    Afx2dawHost {
        #[arg(long,default_value=ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
        /// Typed HostOperation JSON file. Omit for read-only status.
        #[arg(long)]
        operation: Option<std::path::PathBuf>,
    },
    Afx2dawChannels {
        #[arg(long, default_value = ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
        #[arg(long, requires = "operation")]
        device_epoch: Option<u64>,
        /// Typed ChannelOperation JSON file. Omit to read status only.
        #[arg(long, requires = "device_epoch")]
        operation: Option<std::path::PathBuf>,
    },
    /// Explicitly queue one verified GET-only batch on the existing daemon owner.
    RefreshReads {
        /// Epoch from snapshot; stale/disconnected/busy requests are refused.
        #[arg(long)]
        device_epoch: u64,
        #[arg(long, default_value = ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
    },
    /// Apply a typed JSON intent through the authorized daemon, with readback.
    Control {
        #[arg(long)]
        device_epoch: u64,
        #[arg(long, default_value = ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
        /// Typed ControlIntent JSON (never raw reports or arbitrary request names).
        intent_json: String,
    },
    /// Explicit read of one loaded AFX instance, through the existing owner.
    AfxRead {
        #[arg(long)]
        device_epoch: u64,
        #[arg(long, default_value = ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
        type_id: u8,
        inst_id: u8,
    },
    /// Read all 36 addressed AFX strips through the existing daemon owner.
    AfxRackRead {
        #[arg(long)]
        device_epoch: u64,
        #[arg(long,default_value=ac_ipc::DEFAULT_SOCKET_PATH)]
        socket: std::path::PathBuf,
    },
    /// List Discrete4 HID interfaces (read-only USB enum)
    Devices,
    /// Show schema path + request count
    Schema,
    /// Encode a set_pre_gain packet (NO device I/O)
    EncodePreGain {
        #[arg(value_name = "CH")]
        channel: u8,
        #[arg(value_name = "DB")]
        gain: i8,
    },
    /// Encode set_mixer packet (NO device I/O)
    EncodeMixer {
        mixer: u8,
        channel: u8,
        level: u8,
        #[arg(long, default_value_t = 32)]
        pan: u8,
        #[arg(long, default_value_t = false)]
        mute: bool,
    },
    /// Dump hex for named set with JSON object (NO device I/O)
    EncodeSet {
        name: String,
        /// JSON object, e.g. '{"id":1,"gain":10}'
        json: String,
    },
    /// Encode get_* request hex (NO device I/O)
    EncodeGet {
        name: String,
        #[arg(long)]
        ext3: Option<u32>,
        /// Explicit parameter object for offline APP GET serialization only.
        /// Does not enable this request in live GETs or automatic hydration.
        #[arg(long, value_name = "JSON")]
        params: Option<String>,
    },
    /// Read-only live GET of a named request (ONE bounded transmission, no writes)
    GetField {
        #[arg(long)]
        serial: String,
        name: String,
        /// Structured decoded values, matching raw response and diagnostics.
        #[arg(long)]
        json: bool,
        /// Mixer bank or AFX strip address; effect config ext3 is its type ID.
        #[arg(long)]
        ext3: Option<u8>,
        /// HID usage of the control endpoint (device exposes 1 and 2)
        #[arg(long, default_value_t = 1)]
        usage: u16,
    },
    /// Passively observe exact cyclic reports (physically write-incapable)
    Listen {
        #[arg(long)]
        serial: String,
        #[arg(long, default_value_t = 1)]
        usage: u16,
        #[arg(long, default_value_t = 3)]
        seconds: u64,
    },
    /// Capture exact raw HID input reports to a new JSONL file (read-only device I/O)
    Capture {
        #[arg(long)]
        serial: String,
        #[arg(long, default_value_t = 1)]
        usage: u16,
        #[arg(long, default_value_t = 2)]
        frames: usize,
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        #[arg(long)]
        output: String,
    },
    /// Supervised Reel To Reel meter_select 0→1→0 qualification transmission.
    /// Requires all safety gates: exact golden vectors, schema hash, corpus hash,
    /// user token, and the stock ManagerServer stopped.
    QualifyReelRtt {
        /// Path to the qualification manifest JSON.
        #[arg(long)]
        manifest: String,
        /// Path to the golden-set-vectors.jsonl corpus.
        #[arg(long)]
        corpus: String,
    },
    /// Supervised reversible GET→SET→GET→SET(restore)→GET cycle for any
    /// qualified family. Gates: governed schema, no competing HID owners,
    /// explicit user token, pinned serial.
    QualifyGeneric {
        /// get_* request for authoritative live state (e.g. get_panning_law)
        #[arg(long)]
        get_request: String,
        /// set_* request applying the change (e.g. set_panning_law)
        #[arg(long)]
        set_request: String,
        /// Field being qualified (e.g. panning)
        #[arg(long)]
        field: String,
        /// Value written during qualification
        #[arg(long)]
        target_value: i64,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let cli = Cli::parse();
    let schema = cli
        .schema
        .map(Into::into)
        .unwrap_or_else(default_report_format_path);

    match cli.cmd {
        Cmd::DecodeGetResponse {
            name,
            frame_hex,
            request_hex,
        } => {
            let max_hex = ac_proto::MAX_OFFLINE_GET_BYTES * 2;
            if frame_hex.len() > max_hex || request_hex.as_ref().is_some_and(|r| r.len() > max_hex)
            {
                bail!("offline GET hex exceeds frame budget");
            }
            if name == "get_daw_mode" {
                bail!("DAW response decoding excluded");
            }
            let protocol = ac_proto::Protocol::load(&schema)?;
            let frame = hex::decode(frame_hex).context("invalid response hex")?;
            let data = if let Some(request_hex) = request_hex {
                let request = hex::decode(request_hex).context("invalid request hex")?;
                let decoded = protocol.decode_get_response_offline(&name, &request, &frame)?;
                serde_json::json!({"value":schema_value_json(&decoded.value), "header":decoded.header,
                    "consumed_bytes":decoded.consumed_bytes, "opaque_tail_hex":hex::encode(decoded.opaque_tail),
                    "decoder":"explicit_offline_request_context"})
            } else {
                let decoded = protocol.decode_get_response_named(&name, &frame)?;
                serde_json::json!({"value":schema_value_json(&decoded), "decoder":"legacy_live_policy_offline_inspection"})
            };
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({"decoded":data,
                "hardware_io":false, "configuration_authoritative":false, "hardware_writes_enabled":false,
                "new_gets_added_to_hydration":false, "daw_gets_enabled":false}))?
            );
        }
        Cmd::DecodeAfxIndexedConfig {
            type_id,
            instance,
            frame_hex,
        } => {
            if frame_hex.len() > 640 {
                bail!("indexed AFX response hex exceeds one supported HID frame");
            }
            let query = ac_device::afx_config::indexed::IndexedConfig::new(type_id, instance)
                .map_err(anyhow::Error::msg)?;
            let schema_json: serde_json::Value = serde_json::from_slice(&std::fs::read(&schema)?)?;
            let request = query.encode_get(&schema_json).map_err(anyhow::Error::msg)?;
            let raw = hex::decode(frame_hex).context("invalid offline indexed AFX response hex")?;
            let decoded = query
                .decode_observed_reply(&schema_json, &raw)
                .map_err(anyhow::Error::msg)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "type_id":type_id,"instance":instance,"request":query.request(),
                    "ext3":query.ext3(),"encoded_get_hex":hex::encode(request),
                    "fields":decoded.fields,"float_bits":decoded.float_bits,
                    "stock_single_mode":query.stock_single_mode(),
                    "stock_call_flag_mismatch":!query.stock_single_mode(),
                    "response_identity_policy":"observed_pinned_unit_cmd75_seq17_ext2_7_full_flagged_ext3",
                    "header_observation_scope":{"serial":"0000000000000","instances":[0,15],"types":[3,4,63,64]},
                    "configuration_authoritative":false,
                    "configuration_instance_mapping_qualified":false,
                    "instance_correlation_verified":false,
                    "evidence_kind":"caller_supplied_offline_frame",
                    "hardware_io":false,"hardware_writes_enabled":false,
                    "automatic_hydration_changed":false,"hardware_qualified":false,
                    "daw_mode_gets_enabled":false
                }))?
            );
        }
        Cmd::DecodeAfxConfig {
            type_id,
            instance,
            frame_hex,
        } => {
            if frame_hex.len() > 640 {
                bail!("AFX response hex exceeds one supported HID frame");
            }
            let query = ac_device::afx_config::ConfigPage::for_instance(type_id, instance)
                .map_err(anyhow::Error::msg)?;
            let mut protocol = ac_proto::Protocol::load(&schema)?;
            let request = query
                .encode_get(&mut protocol)
                .map_err(anyhow::Error::msg)?;
            let raw = hex::decode(frame_hex).context("invalid archived AFX response hex")?;
            let fields = query
                .decode(&protocol, &raw, instance)
                .map_err(anyhow::Error::msg)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "type_id":type_id,"instance":instance,"request":query.spec().request,
                    "part":query.part(),"ext3":query.ext3(),"encoded_get_hex":hex::encode(request),
                    "fields":schema_value_json(&Value::Object(fields)),
                    "evidence_kind":"caller_supplied_archived_or_synthetic_frame",
                "hardware_io":false,"hardware_writes_enabled":false,"automatic_hydration_changed":false,
                "hardware_qualified":false,"daw_mode_gets_enabled":false
                }))?
            );
        }
        Cmd::Afx2dawClientReplay { scenario } => {
            use std::io::Read;
            let file =
                std::fs::File::open(&scenario).context("open offline AFX2DAW client scenario")?;
            let mut input = Vec::new();
            file.take((ac_device::afx2daw::MAX_SCENARIO_BYTES + 1) as u64)
                .read_to_end(&mut input)?;
            let result = ac_device::afx2daw::clients::replay(&input)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Cmd::Afx2dawReplay { scenario } => {
            use std::io::Read;
            let file = std::fs::File::open(&scenario).context("open offline AFX2DAW scenario")?;
            let mut input = Vec::new();
            file.take((ac_device::afx2daw::MAX_SCENARIO_BYTES + 1) as u64)
                .read_to_end(&mut input)?;
            let result = ac_device::afx2daw::replay(&input)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Cmd::RefreshReads {
            socket,
            device_epoch,
        } => {
            let reply = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest {
                    id: 1,
                    method: ac_ipc::RpcMethod::RefreshReads { device_epoch },
                },
                Duration::from_secs(2),
            )?;
            if let Some(error) = reply.error {
                bail!("daemon: {error}");
            }
            let Some(ac_ipc::RpcResult::ReadRefresh(status)) = reply.result else {
                bail!("daemon did not return refresh status");
            };
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        Cmd::SessionObservation { socket } => {
            let reply = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest {
                    id: 1,
                    method: ac_ipc::RpcMethod::SessionObservation,
                },
                Duration::from_secs(2),
            )?;
            if let Some(error) = reply.error {
                bail!("daemon: {error}");
            }
            let Some(ac_ipc::RpcResult::SessionObservation(observation)) = reply.result else {
                bail!("daemon did not return a session observation");
            };
            observation.validate().map_err(anyhow::Error::msg)?;
            println!("{}", serde_json::to_string_pretty(&observation)?);
        }
        Cmd::Snapshot { socket } => {
            let reply = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest {
                    id: 1,
                    method: ac_ipc::RpcMethod::GetSnapshot,
                },
                Duration::from_secs(2),
            )?;
            if let Some(error) = reply.error {
                bail!("daemon: {error}");
            }
            let Some(ac_ipc::RpcResult::Snapshot(snapshot)) = reply.result else {
                bail!("daemon did not return a snapshot");
            };
            println!("{}", serde_json::to_string_pretty(&snapshot)?);
        }
        Cmd::Afx2dawHost { socket, operation } => {
            let operation = if let Some(path) = operation {
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(path)?
                    .take(ac_ipc::MAX_MESSAGE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > ac_ipc::MAX_MESSAGE_BYTES {
                    bail!("host operation exceeds RPC bound");
                }
                serde_json::from_slice(&bytes)?
            } else {
                ac_ipc::afx2daw::HostOperation::Status
            };
            let reply = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest {
                    id: 1,
                    method: ac_ipc::RpcMethod::Afx2dawHost { operation },
                },
                Duration::from_secs(2),
            )?;
            if let Some(error) = reply.error {
                bail!("daemon: {error}");
            }
            let Some(ac_ipc::RpcResult::Afx2dawHost(status)) = reply.result else {
                bail!("daemon did not return host status");
            };
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        Cmd::Afx2dawChannels {
            socket,
            device_epoch,
            operation,
        } => {
            let method = if let Some(path) = operation {
                let mut bytes = Vec::new();
                std::fs::File::open(path)?
                    .take((ac_ipc::MAX_MESSAGE_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > ac_ipc::MAX_MESSAGE_BYTES {
                    bail!("channel operation exceeds 64 KiB");
                }
                ac_ipc::RpcMethod::Afx2dawAtEpoch {
                    device_epoch: device_epoch
                        .context("channel operation requires a device epoch")?,
                    operation: serde_json::from_slice(&bytes)?,
                }
            } else {
                ac_ipc::RpcMethod::Afx2dawStatus
            };
            let response = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest { id: 1, method },
                Duration::from_secs(42),
            )?;
            if let Some(error) = response.error {
                bail!("daemon: {error}");
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&response.result.context("missing daemon result")?)?
            );
        }
        Cmd::Devices => {
            let list = DiscreteSession::list_devices()?;
            if list.is_empty() {
                println!("No Discrete4 HID devices found (VID 23E5 PID A270).");
                return Ok(());
            }
            for (i, d) in list.iter().enumerate() {
                println!(
                    "[{i}] if={} usage_page=0x{:04X} usage=0x{:04X} product={:?} serial={:?}\n     path={}",
                    d.interface_number,
                    d.usage_page,
                    d.usage,
                    d.product,
                    d.serial,
                    d.path
                );
            }
            println!();
            println!("note: enumeration is read-only; authorized controls use the daemon and an exact device epoch.");
        }
        Cmd::Schema => {
            let _s = DiscreteSession::new(&schema)?;
            let fmt = ac_schema::load_report_format(&schema)?;
            println!("schema: {}", schema.display());
            println!("requests: {}", fmt.requests.len());
            println!(
                "cyclic: {:?}",
                fmt.cyclic_reports.keys().collect::<Vec<_>>()
            );
        }
        Cmd::EncodePreGain { channel, gain } => {
            let s = DiscreteSession::new(&schema)?;
            let mut map = BTreeMap::new();
            map.insert("id".into(), Value::UInt(channel as u64));
            map.insert("gain".into(), Value::Int(gain as i64));
            println!("{}", s.encode_set_hex("set_pre_gain", &map)?);
        }
        Cmd::EncodeMixer {
            mixer,
            channel,
            level,
            pan,
            mute,
        } => {
            let p = ac_proto::Protocol::load(&schema)?;
            let pkt = p.set_mixer(mixer, channel, level, pan, mute, false)?;
            println!("{}", hex::encode(pkt));
        }
        Cmd::EncodeSet { name, json } => {
            let v: serde_json::Value = serde_json::from_str(&json)?;
            let obj = v.as_object().context("json must be object")?;
            let mut map = BTreeMap::new();
            for (k, val) in obj {
                map.insert(k.clone(), json_to_value(val)?);
            }
            if name == "set_tb_latency" {
                let protocol = ac_proto::Protocol::load(&schema)?;
                println!("{}", hex::encode(protocol.encode_tb_latency_set(&map)?));
            } else {
                let s = DiscreteSession::new(&schema)?;
                println!("{}", s.encode_set_hex(&name, &map)?);
            }
        }
        Cmd::EncodeGet { name, ext3, params } => {
            let pkt = if name == "get_tb_latency" {
                if params.is_some() || ext3.is_some() {
                    bail!("Thunderbolt latency GET accepts no parameters or address overrides");
                }
                ac_proto::Protocol::load(&schema)?.encode_tb_latency_get()?
            } else if let Some(json) = params {
                let value: serde_json::Value = serde_json::from_str(&json)?;
                let object = value
                    .as_object()
                    .context("GET params must be a JSON object")?;
                let values = object
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), json_to_value(value)?)))
                    .collect::<Result<BTreeMap<_, _>>>()?;
                ac_proto::Protocol::load(&schema)?
                    .encode_parameterized_get_named(&name, &values, ext3)?
            } else {
                let ext3 = ext3
                    .map(u8::try_from)
                    .transpose()
                    .context("empty-body GET ext3 must fit in one byte")?;
                let s = DiscreteSession::new(&schema)?;
                s.build_get(&name, ext3)?
            };
            println!("{}", hex::encode(pkt));
        }
        Cmd::Control {
            device_epoch,
            socket,
            intent_json,
        } => {
            if intent_json.len() > 16384 || device_epoch == 0 {
                bail!("control requires a bounded typed intent and nonzero epoch");
            }
            let intent: ac_ipc::ControlIntent =
                serde_json::from_str(&intent_json).context("typed intent JSON")?;
            let response = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest {
                    id: 1,
                    method: ac_ipc::RpcMethod::ControlAtEpoch {
                        device_epoch,
                        intent,
                    },
                },
                Duration::from_secs(15),
            )?;
            if let Some(error) = response.error {
                bail!("{error}");
            }
            match response.result {
                Some(ac_ipc::RpcResult::Control(receipt)) => {
                    println!("{}", serde_json::to_string_pretty(&receipt)?)
                }
                _ => bail!("unexpected control RPC result"),
            }
        }
        Cmd::AfxRead {
            device_epoch,
            socket,
            type_id,
            inst_id,
        } => {
            if device_epoch == 0 {
                bail!("AFX read requires a nonzero epoch");
            }
            let response = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest {
                    id: 1,
                    method: ac_ipc::RpcMethod::ReadAfxParameters {
                        device_epoch,
                        type_id,
                        inst_id,
                    },
                },
                Duration::from_secs(15),
            )?;
            if let Some(error) = response.error {
                bail!(error);
            }
            println!("{}", serde_json::to_string_pretty(&response.result)?);
        }
        Cmd::AfxRackRead {
            device_epoch,
            socket,
        } => {
            if device_epoch == 0 {
                bail!("AFX read requires a nonzero epoch");
            }
            let response = ac_ipc::call(
                &socket,
                &ac_ipc::RpcRequest {
                    id: 1,
                    method: ac_ipc::RpcMethod::ReadAfxRack { device_epoch },
                },
                Duration::from_secs(15),
            )?;
            if let Some(error) = response.error {
                bail!(error);
            }
            println!("{}", serde_json::to_string_pretty(&response.result)?);
        }
        Cmd::GetField {
            serial,
            name,
            usage,
            ext3,
            json,
        } => {
            // Read-only survey: ONE bounded GET transmission over an
            // exact-identity open (pinned serial + interface 3). No latch,
            // no SET bytes, no retries. Fails closed ("busy") if any other
            // owner holds the control interface.
            let mut protocol = ac_proto::Protocol::load(std::path::Path::new(&schema))?;
            match ac_device::run_read_only_query_on_device(
                &serial,
                usage,
                &mut protocol,
                &name,
                ext3,
            ) {
                Ok(reply) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&survey_reply_json(
                                &name,
                                ext3.unwrap_or(protocol.request_spec(&name)?.header.ext3),
                                &reply
                            ))?
                        );
                    } else {
                        println!("{:#?}", reply.value);
                        if has_firmware_bank_profile(&name) {
                            eprintln!("Value is the stock schema projection. Use afx-read for verified loaded-instance state; this firmware adds a byte to each bank record.");
                        }
                        eprintln!("GET diagnostics: {:?}", reply.diagnostics);
                    }
                }
                Err(e) => {
                    eprintln!("get-field failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Listen {
            serial,
            usage,
            seconds,
        } => {
            let observer = DiscreteObserver::connect_exact(&schema, &serial, usage)?;
            println!(
                "observing serial={} usage_page=0x{:04X} usage=0x{:04X} (read-only)",
                serial,
                observer.device_info().usage_page,
                observer.device_info().usage
            );
            let deadline = Instant::now() + Duration::from_secs(seconds);
            let mut decoded = 0u64;
            let mut rejected = 0u64;
            while Instant::now() < deadline {
                match observer.poll_main_status(Duration::from_millis(100)) {
                    Ok(Some(event)) => {
                        decoded += 1;
                        if decoded == 1 || decoded.is_multiple_of(100) {
                            println!(
                                "0x73 decoded={} raw_bytes={} fields={} unmodeled_trailing={}",
                                decoded,
                                event.raw.len(),
                                event.decoded.len(),
                                event.unmodeled_trailing.len()
                            );
                        }
                    }
                    Ok(None) => {}
                    Err(error @ ObserverError::UnexpectedCommand(_))
                    | Err(error @ ObserverError::InvalidMainStatusLength { .. }) => {
                        rejected += 1;
                        if rejected <= 5 {
                            println!("rejected frame: {error}");
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            println!("summary decoded_0x73={decoded} rejected_frames={rejected}");
        }
        Cmd::Capture {
            serial,
            usage,
            frames,
            seconds,
            output,
        } => {
            if !(1..=1000).contains(&frames) {
                bail!("frames must be in 1..=1000");
            }
            if !(1..=300).contains(&seconds) {
                bail!("seconds must be in 1..=300");
            }
            let transport = open_discrete4_observer(&serial, usage)?;
            let info = transport.info().clone();
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)
                .with_context(|| format!("create new capture file {output}"))?;
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(
                &mut writer,
                &serde_json::json!({
                    "type": "capture_metadata",
                    "format": 1,
                    "vid": info.vid,
                    "pid": info.pid,
                    "usage_page": info.usage_page,
                    "usage": info.usage,
                    "interface_number": info.interface_number,
                    "serial_redacted": true,
                    "device_io": "read_only"
                }),
            )?;
            writer.write_all(b"\n")?;

            let deadline = Instant::now() + Duration::from_secs(seconds);
            let mut captured = 0usize;
            while captured < frames && Instant::now() < deadline {
                if let Some(raw) = transport.read_timeout(Duration::from_millis(100))? {
                    serde_json::to_writer(
                        &mut writer,
                        &serde_json::json!({
                            "type": "hid_input_report",
                            "index": captured,
                            "command": raw.first().copied(),
                            "length": raw.len(),
                            "hex": hex::encode(&raw)
                        }),
                    )?;
                    writer.write_all(b"\n")?;
                    captured += 1;
                }
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
            if captured != frames {
                bail!(
                    "capture timed out after {seconds}s: wrote {captured}/{frames} input reports to {output}"
                );
            }
            println!("captured {captured} read-only HID reports to {output}");
        }
        Cmd::QualifyReelRtt { manifest, corpus } => {
            // Gate 1: load manifest
            let manifest_data: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&manifest)
                    .with_context(|| format!("read manifest {manifest}"))?,
            )?;
            validate_pinned_hashes(&manifest_data)?;
            let serial = manifest_data["device"]["serial"]
                .as_str()
                .context("manifest device.serial must be a string")?
                .to_string();
            let usage = parse_manifest_hex_u16(
                manifest_data["device"]["usage"]
                    .as_str()
                    .context("manifest device.usage must be a hex string")?,
            )?;
            let usage_page = parse_manifest_hex_u16(
                manifest_data["device"]["usage_page"]
                    .as_str()
                    .context("manifest device.usage_page must be a hex string")?,
            )?;
            let vid = parse_manifest_hex_u16(
                manifest_data["device"]["vid"]
                    .as_str()
                    .context("manifest device.vid must be a hex string")?,
            )?;
            let pid = parse_manifest_hex_u16(
                manifest_data["device"]["pid"]
                    .as_str()
                    .context("manifest device.pid must be a hex string")?,
            )?;
            let interface = manifest_data["device"]["interface"]
                .as_u64()
                .context("manifest device.interface must be an integer")?;
            if serial != "0000000000000"
                || vid != ac_schema::DISCRETE4_VID
                || pid != ac_schema::DISCRETE4_PID
                || usage_page != ac_schema::DISCRETE4_USAGE_PAGE
                || usage != ac_schema::DISCRETE4_USAGE
                || interface != 3
            {
                bail!(
                    "manifest device identity is not the pinned Discrete4 control interface: serial={serial} vid=0x{vid:04X} pid=0x{pid:04X} usage_page=0x{usage_page:04X} usage=0x{usage:04X} interface={interface}"
                );
            }
            let target_schema_hash = manifest_data["governed_hashes"]["schema_sha256"]
                .as_str()
                .context("manifest governed_hashes.schema_sha256 must be a string")?;
            let target_corpus_hash = manifest_data["governed_hashes"]["golden_set_vectors_sha256"]
                .as_str()
                .context("manifest governed_hashes.golden_set_vectors_sha256 must be a string")?;

            // Gate 2: verify schema hash
            let schema_bytes = std::fs::read(&schema)?;
            let schema_hash = sha256_hex(&schema_bytes);
            if schema_hash != target_schema_hash {
                bail!("schema hash mismatch:\n  expected: {target_schema_hash}\n  actual:   {schema_hash}\nRefusing to proceed — schema has changed.");
            }
            println!("[gate 1/5] schema hash verified: {schema_hash}");

            // Gate 3: verify corpus hash
            let corpus_bytes = std::fs::read(&corpus)?;
            let corpus_hash = sha256_hex(&corpus_bytes);
            if corpus_hash != target_corpus_hash {
                bail!("corpus hash mismatch:\n  expected: {target_corpus_hash}\n  actual:   {corpus_hash}\nRefusing to proceed — golden vectors have changed.");
            }
            println!("[gate 2/5] corpus hash verified: {corpus_hash}");
            verify_governed_source_hash(
                &manifest_data,
                "framing_sha256",
                "crates/ac-proto/src/framing.rs",
            )?;
            verify_governed_source_hash(
                &manifest_data,
                "codec_sha256",
                "crates/ac-proto/src/codec.rs",
            )?;
            verify_governed_source_hash(
                &manifest_data,
                "reel_codec_sha256",
                "crates/ac-proto/src/reel.rs",
            )?;
            verify_governed_source_hash(
                &manifest_data,
                "qualification_transport_sha256",
                "crates/ac-device/src/qualification.rs",
            )?;
            println!("[integrity] governed transport source hashes verified");

            // Gate 3: verify every HID owner is absent. Direct qualification
            // is a separate ownership mode from anteloped.
            assert_process_absent("AntelopeAudioServer", "AntelopeAudioServer")?;
            assert_process_absent("stock discrete4 panel", "discrete4.app")?;
            ensure_project_daemon_absent(std::path::Path::new("/tmp/anteloped.sock"))?;
            println!("[gate 3/5] stock server, stock panel, and project daemon confirmed absent");

            // Gate 4: validate the immutable corpus as evidence only. The
            // production transport never sends these captured full-config
            // reports; it generates each SET from the live GET state.
            let (has_ms0, has_ms1) = validate_reel_corpus(&corpus_bytes)?;
            if !has_ms0 || !has_ms1 {
                bail!("golden corpus must contain both meter_select=0 and meter_select=1 vectors");
            }
            println!("[gate 4/5] golden corpus contains both reversible meter_select values");

            // Gate 5: require the exact authorization token after every
            // non-destructive gate has passed.
            print!(
                "This will transmit exactly five reports: GET → SET(0) → GET → SET(1) → GET.\nType '{QUALIFICATION_TOKEN}' to authorize:\n> "
            );
            std::io::Write::flush(&mut std::io::stdout())?;
            let mut token = String::new();
            std::io::stdin().read_line(&mut token)?;
            if token.trim() != QUALIFICATION_TOKEN {
                bail!("token mismatch — qualification aborted. No bytes sent.");
            }
            println!("[authorization] user token verified; five-report cycle armed");

            let latch_path = std::env::temp_dir().join("antelopecontrol-qualify-reel-rtt.latch");
            let config = QualificationConfig {
                serial,
                usage,
                schema_path: schema.clone(),
                latch_path,
            };
            let result = run_qualification(&config)
                .with_context(|| "supervised Reel To Reel cycle failed; latch remains set")?;

            println!("=== QUALIFICATION COMPLETE ===");
            println!(
                "transmissions: {} (GET → SET(0) → GET → SET(1) → GET)",
                result.transmissions
            );
            println!(
                "initial meter_select: {}",
                result.initial_state.meter_select
            );
            println!(
                "restored meter_select: {}",
                result.restored_state.meter_select
            );
            println!("restore readback: confirmed");
            println!("SET reports were generated from live GET state, not corpus fixtures");
        }
        Cmd::QualifyGeneric {
            get_request,
            set_request,
            field,
            target_value,
        } => {
            const GENERIC_TOKEN: &str = "QUALIFY_GENERIC";

            // Gate 1: both requests must exist in the governed schema.
            let protocol = ac_proto::Protocol::load(&schema)?;
            if protocol.request_spec(&get_request).is_err() {
                bail!("get request '{get_request}' not found in governed schema");
            }
            let set_spec_ok = protocol
                .request_spec(&set_request)
                .map(|spec| spec.params.is_some())
                .unwrap_or(false);
            if !set_spec_ok {
                bail!("set request '{set_request}' has no params in governed schema");
            }
            println!("[gate 1/3] requests verified against governed schema");

            // Gate 2: no competing HID owners.
            assert_process_absent("AntelopeAudioServer", "AntelopeAudioServer")?;
            assert_process_absent("stock discrete4 panel", "discrete4.app")?;
            ensure_project_daemon_absent(std::path::Path::new("/tmp/anteloped.sock"))?;
            println!("[gate 2/3] stock server, stock panel, and project daemon confirmed absent");

            // Gate 3: explicit typed token.
            println!(
                "This will transmit exactly five reports:\n  GET → SET({field}={target_value}) → GET → SET({field}=restore) → GET\nThe restore value is captured from the live device, never assumed.\nType '{GENERIC_TOKEN}' to authorize:\n> "
            );
            std::io::Write::flush(&mut std::io::stdout())?;
            let mut token = String::new();
            std::io::stdin().read_line(&mut token)?;
            if token.trim() != GENERIC_TOKEN {
                bail!("token mismatch — qualification aborted. No bytes sent.");
            }
            println!("[authorization] user token verified; five-report cycle armed");

            // Governance gate (library-side): the (get,set,field) triple must be
            // on GOVERNED_PLANS and the target within its safe range. This runs
            // BEFORE device enumeration so ungoverned plans never touch USB.
            let governed = ac_device::lookup_plan(&get_request, &set_request, &field)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "plan {get_request}/{set_request}/{field} is not on the governed allowlist; \
                         refusing live hardware writes"
                    )
                })?;
            governed.validate_target(target_value)?;
            println!("[gate 0/4] plan is governed: {}", governed.note);
            println!(
                "[gate 0/4] target {} validated for wire type {:?} in range {}..={}",
                target_value, governed.field_type, governed.min, governed.max
            );

            // Pinned serial: enumerate, then require EXACTLY one matching
            // interface-3 device whose serial matches the pinned value. Never
            // silently pick the first candidate.
            let devices = DiscreteSession::list_devices()?;
            let target = select_qualification_target(&devices)?;
            let serial = target
                .serial
                .clone()
                .context("control interface has no serial; refusing ambiguous open")?;

            let latch_path = std::env::temp_dir().join(format!(
                "antelopecontrol-qualify-{}-{}.latch",
                set_request, field
            ));
            // Latch name safety: components are schema-derived identifiers that
            // cannot contain path separators; assert defensively anyway.
            if latch_path
                .components()
                .any(|c| c.as_os_str().to_string_lossy().contains(".."))
            {
                bail!("latch path traversal detected; refusing");
            }
            let config = QualificationConfig {
                serial,
                usage: target.usage,
                schema_path: schema.clone(),
                latch_path,
            };
            let plan = GenericCyclePlan {
                get_request,
                set_request,
                field,
                target_value,
                restore_value: None, // always captured from the live initial GET
            };

            let result = run_generic_qualification(&config, &plan)
                .with_context(|| "supervised generic cycle failed; latch remains set")?;

            println!("=== QUALIFICATION COMPLETE ===");
            println!(
                "transmissions: {} (GET → SET → GET → SET(restore) → GET)",
                result.transmissions
            );
            println!(
                "initial {}: {:?}",
                plan.field,
                result.initial_fields.get(&plan.field)
            );
            println!(
                "restored {}: {:?}",
                plan.field,
                result.restored_fields.get(&plan.field)
            );
            println!("SET reports were generated from live GET state (RMW), not fixtures");
        }
    }
    Ok(())
}

fn schema_value_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Int(n) => (*n).into(),
        Value::UInt(n) => (*n).into(),
        Value::Float(n) => (*n).into(),
        Value::Array(items) => items.iter().map(schema_value_json).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| (k.clone(), schema_value_json(v)))
            .collect(),
    }
}

fn survey_reply_json(name: &str, address: u8, reply: &ac_device::GetReply) -> serde_json::Value {
    let mut result = serde_json::json!({"request": name, "ext3": address, "value": schema_value_json(&reply.value),
        "raw_response_hex": hex::encode(&reply.raw_response), "raw_response_bytes": reply.raw_response.len(),
        "diagnostics": {"received_frames": reply.diagnostics.received_frames,
            "identity_mismatches": reply.diagnostics.identity_mismatches,
            "unsolicited_frames": reply.diagnostics.unsolicited_frames}});
    if has_firmware_bank_profile(name) {
        result["value_interpretation"] = "stock_schema_projection_only".into();
        result["loaded_instance_state"] = "Use afx-read; this firmware adds an opaque byte to each bank record. Only loaded IDs 0/1 are qualified.".into();
    }
    result
}

fn has_firmware_bank_profile(name: &str) -> bool {
    use ac_device::afx_config::firmware_banks::{profile, TYPES};
    TYPES
        .iter()
        .any(|tid| profile(*tid).is_ok_and(|(request, _)| request == name))
}

fn assert_process_absent(label: &str, pattern: &str) -> Result<()> {
    let pgrep = std::process::Command::new("pgrep")
        .args(["-f", pattern])
        .output()
        .with_context(|| format!("running pgrep for {label}"))?;
    if !pgrep.status.success() && pgrep.status.code() != Some(1) {
        bail!("could not reliably inspect {label} process state");
    }
    let pids = String::from_utf8_lossy(&pgrep.stdout).trim().to_string();
    if !pids.is_empty() {
        bail!("{label} is still running (PID {pids})");
    }
    Ok(())
}

fn ensure_project_daemon_absent(socket_path: &std::path::Path) -> Result<()> {
    assert_process_absent(
        "project anteloped daemon",
        "antelopecontrol/target/.*/anteloped|/anteloped",
    )?;
    if socket_path.exists() {
        #[cfg(unix)]
        if UnixStream::connect(socket_path).is_ok() {
            bail!("project daemon socket {} is active", socket_path.display());
        }
        std::fs::remove_file(socket_path).with_context(|| {
            format!(
                "remove stale project daemon socket {}",
                socket_path.display()
            )
        })?;
    }
    Ok(())
}

fn validate_pinned_hashes(manifest: &serde_json::Value) -> Result<()> {
    let schema = manifest["governed_hashes"]["schema_sha256"]
        .as_str()
        .context("manifest governed_hashes.schema_sha256 must be a string")?;
    let corpus = manifest["governed_hashes"]["golden_set_vectors_sha256"]
        .as_str()
        .context("manifest governed_hashes.golden_set_vectors_sha256 must be a string")?;
    if schema != APPROVED_SCHEMA_SHA256 || corpus != APPROVED_CORPUS_SHA256 {
        bail!("manifest hashes do not match the compile-time-approved qualification scope");
    }
    for (key, expected) in APPROVED_SOURCE_HASHES {
        let actual = manifest["governed_hashes"][*key]
            .as_str()
            .with_context(|| format!("manifest governed_hashes.{key} must be a string"))?;
        if actual != *expected {
            bail!("manifest source hash {key} is outside the compile-time-approved scope");
        }
    }
    Ok(())
}

fn parse_manifest_hex_u16(value: &str) -> Result<u16> {
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .with_context(|| format!("expected 0x-prefixed hexadecimal value, got {value:?}"))?;
    u16::from_str_radix(digits, 16)
        .with_context(|| format!("invalid 16-bit hexadecimal value {value:?}"))
}

fn verify_governed_source_hash(
    manifest: &serde_json::Value,
    key: &str,
    relative_path: &str,
) -> Result<()> {
    let expected = manifest["governed_hashes"][key]
        .as_str()
        .with_context(|| format!("manifest governed_hashes.{key} must be a string"))?;
    let bytes = std::fs::read(relative_path)
        .with_context(|| format!("read governed source {relative_path}"))?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        bail!(
            "governed source hash mismatch for {relative_path}: expected {expected}, actual {actual}"
        );
    }
    Ok(())
}

fn validate_reel_corpus(data: &[u8]) -> Result<(bool, bool)> {
    let text = std::str::from_utf8(data).context("golden corpus is not valid UTF-8")?;
    let mut has_ms0 = false;
    let mut has_ms1 = false;
    let mut entries = 0usize;
    for (line_number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("invalid golden corpus JSON at line {}", line_number + 1))?;
        let hex_str = value
            .get("hex")
            .and_then(serde_json::Value::as_str)
            .with_context(|| format!("golden corpus line {} has no hex field", line_number + 1))?;
        let bytes = hex::decode(hex_str)
            .with_context(|| format!("invalid hex at golden corpus line {}", line_number + 1))?;
        if bytes.len() != 320 {
            bail!(
                "golden corpus line {} is {} bytes; expected a 320-byte HID report",
                line_number + 1,
                bytes.len()
            );
        }
        if bytes[0] != 0x70 || bytes[4..8] != 30u32.to_le_bytes() {
            bail!(
                "golden corpus line {} is not a 0x70/30-byte Reel To Reel SET",
                line_number + 1
            );
        }
        entries += 1;
        match bytes[28] {
            0 => has_ms0 = true,
            1 => has_ms1 = true,
            _ => {}
        }
    }
    if entries == 0 {
        bail!("golden corpus contains no entries");
    }
    Ok((has_ms0, has_ms1))
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

fn json_to_value(v: &serde_json::Value) -> Result<Value> {
    Ok(match v {
        serde_json::Value::Bool(b) => Value::UInt(*b as u64),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i < 0 {
                    Value::Int(i)
                } else {
                    Value::UInt(i as u64)
                }
            } else if let Some(u) = n.as_u64() {
                Value::UInt(u)
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                Value::Float(f)
            } else {
                bail!("unsupported number {n}")
            }
        }
        serde_json::Value::Array(a) => {
            Value::Array(a.iter().map(json_to_value).collect::<Result<Vec<_>>>()?)
        }
        serde_json::Value::Object(o) => {
            let mut m = BTreeMap::new();
            for (k, val) in o {
                m.insert(k.clone(), json_to_value(val)?);
            }
            Value::Object(m)
        }
        other => bail!("unsupported json value {other}"),
    })
}

/// Test fixture: a Discrete4 control-interface entry with the given usage.
#[cfg(test)]
fn device_entry(usage: u16) -> ac_device::DeviceInfo {
    ac_device::DeviceInfo {
        path: format!("DevSrvsID:{usage}"),
        vid: 0x23e5,
        pid: 0xa270,
        manufacturer: Some("Antelope Audio".into()),
        product: Some("Discrete4".into()),
        serial: Some("0000000000000".into()),
        usage_page: 0xFFA0,
        usage,
        interface_number: 3,
    }
}

/// Exact qualification-target selection for the real device topology:
/// the pinned serial exposes interface 3 twice (usage 0x0001 control +
/// usage 0x0002 alternate). Select ONLY the usage-1 entry; fail closed
/// when zero or multiple exact candidates remain.
const QUALIFICATION_USAGE: u16 = 0x0001;
const QUALIFICATION_SERIAL: &str = "0000000000000";

fn select_qualification_target(
    devices: &[ac_device::DeviceInfo],
) -> Result<ac_device::DeviceInfo, anyhow::Error> {
    let exact: Vec<_> = devices
        .iter()
        .filter(|d| {
            d.usage == QUALIFICATION_USAGE
                && d.interface_number == ac_device::DISCRETE4_INTERFACE
                && d.serial.as_deref() == Some(QUALIFICATION_SERIAL)
        })
        .collect();
    match exact.len() {
        1 => Ok(exact[0].clone()),
        0 => bail!("no usage-{QUALIFICATION_USAGE} control endpoint for serial {QUALIFICATION_SERIAL}; refusing"),
        n => bail!("{n} exact control endpoints found; refusing ambiguous qualification"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survey_json_keeps_signed_fields_arrays_and_exact_raw_frame() {
        let reply = ac_device::GetReply {
            value: Value::Array(vec![Value::Object(
                [
                    ("mute".into(), Value::Int(-1)),
                    ("level".into(), Value::UInt(127)),
                ]
                .into_iter()
                .collect(),
            )]),
            raw_response: vec![0x75, 0, 0xff],
            diagnostics: ac_device::GetDiagnostics {
                received_frames: 3,
                identity_mismatches: 1,
                unsolicited_frames: 1,
            },
        };
        let json = survey_reply_json("get_reverb_returns", 0, &reply);
        assert_eq!(json["value"][0]["mute"], -1);
        assert_eq!(json["value"][0]["level"], 127);
        assert_eq!(json["raw_response_hex"], "7500ff");
        assert_eq!(json["raw_response_bytes"], 3);
        assert_eq!(json["diagnostics"]["received_frames"], 3);
        assert_eq!(json["diagnostics"]["identity_mismatches"], 1);
        let cli = Cli::try_parse_from([
            "acctl",
            "get-field",
            "--serial",
            "0000000000000",
            "get_adats_links",
            "--json",
        ])
        .unwrap();
        assert!(matches!(cli.cmd, Cmd::GetField { json: true, .. }));
    }

    #[test]
    fn raw_firmware_bank_surveys_label_the_legacy_projection_without_changing_it() {
        let reply = ac_device::GetReply {
            value: Value::UInt(173),
            raw_response: vec![0x75, 0xab],
            diagnostics: ac_device::GetDiagnostics::default(),
        };
        for tid in ac_device::afx_config::firmware_banks::TYPES {
            let (name, _) = ac_device::afx_config::firmware_banks::profile(*tid).unwrap();
            let json = survey_reply_json(name, *tid, &reply);
            assert_eq!(json["value_interpretation"], "stock_schema_projection_only");
            assert_eq!(json["value"], 173);
            assert_eq!(json["raw_response_hex"], "75ab");
        }
        assert!(survey_reply_json("get_reverb_config", 0, &reply)
            .get("value_interpretation")
            .is_none());
    }

    #[test]
    fn qualification_target_selects_usage_one_not_ambiguous() {
        // Real device topology: same serial exposes interface 3 twice
        // (usage 0x0001 control + usage 0x0002 alternate). Selection must
        // pick usage 1 exactly, not refuse as ambiguous.
        let devices = vec![device_entry(1), device_entry(2)];
        let picked = select_qualification_target(&devices).expect("usage-1 must be selected");
        assert_eq!(picked.usage, 1);
        assert_eq!(picked.serial.as_deref(), Some("0000000000000"));
    }

    #[test]
    fn qualification_target_fails_closed_without_usage_one() {
        let devices = vec![device_entry(2)];
        assert!(select_qualification_target(&devices).is_err());
    }

    #[test]
    fn forged_manifest_hashes_are_rejected_before_live_gates() {
        let manifest = serde_json::json!({
            "governed_hashes": {
                "schema_sha256": "forged-schema",
                "golden_set_vectors_sha256": "forged-corpus"
            }
        });
        assert!(validate_pinned_hashes(&manifest).is_err());
    }

    #[test]
    fn listen_command_requires_an_exact_serial_and_parses_usage() {
        let cli = Cli::try_parse_from([
            "acctl",
            "listen",
            "--serial",
            "0000000000000",
            "--usage",
            "2",
            "--seconds",
            "5",
        ])
        .unwrap();

        match cli.cmd {
            Cmd::Listen {
                serial,
                usage,
                seconds,
            } => {
                assert_eq!(serial, "0000000000000");
                assert_eq!(usage, 2);
                assert_eq!(seconds, 5);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn capture_command_is_bounded_and_requires_an_output_path() {
        let cli = Cli::try_parse_from([
            "acctl",
            "capture",
            "--serial",
            "0000000000000",
            "--usage",
            "1",
            "--frames",
            "2",
            "--output",
            "/tmp/discrete4-capture.jsonl",
        ])
        .unwrap();

        match cli.cmd {
            Cmd::Capture {
                serial,
                usage,
                frames,
                seconds,
                output,
            } => {
                assert_eq!(serial, "0000000000000");
                assert_eq!(usage, 1);
                assert_eq!(frames, 2);
                assert_eq!(seconds, 5);
                assert_eq!(output, "/tmp/discrete4-capture.jsonl");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
