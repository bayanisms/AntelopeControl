//! Explicit loaded cabinet reads and stock DSP rendering. Never auto-hydrated.
use crate::QualificationIo;
use ac_proto::Protocol;
use ac_schema::{FieldType, Value as SchemaValue};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const REQUEST: &str = "get_guitar_cab_configs";
pub const LIBRARY_SHA256: &str = "003902b7d9d17cd78e4a60710c33a856fe7ad99d3d2380c0dda000d793fc0628";
pub const FIELDS: &[(&str, &str, f64, f64)] = &[
    ("model", "ubyte", 0., 10.),
    ("mic_a_model", "ubyte", 0., 4.),
    ("mic_a_x", "float", 0., 1.),
    ("mic_a_y", "float", 0., 1.),
    ("mic_a_dist", "float", 0., 1.),
    ("mic_a_spkr", "ubyte", 0., 3.),
    ("mic_a_phase_inv", "ubyte", 0., 1.),
    ("mic_b_model", "ubyte", 0., 4.),
    ("mic_b_x", "float", 0., 1.),
    ("mic_b_y", "float", 0., 1.),
    ("mic_b_dist", "float", 0., 1.),
    ("mic_b_spkr", "ubyte", 0., 3.),
    ("mic_b_phase_inv", "ubyte", 0., 1.),
    ("mic_a_level", "byte", -60., 0.),
    ("mic_b_level", "byte", -60., 0.),
    ("rear_mic_level", "byte", -60., 0.),
    ("mic_45_deg_level", "byte", -60., 0.),
    ("respire", "ubyte", 0., 1.),
    ("hpf", "ubyte", 0., 1.),
    ("lpf", "ubyte", 0., 1.),
    ("level", "byte", -48., 12.),
];

pub fn normalize(input: &BTreeMap<String, f64>) -> Result<BTreeMap<String, Value>, String> {
    if input.len() != FIELDS.len() {
        return Err(
            "cabinet requires exactly 21 settings, without identity or command fields".into(),
        );
    }
    FIELDS
        .iter()
        .map(|&(name, kind, min, max)| {
            let n = *input
                .get(name)
                .ok_or_else(|| format!("missing cabinet {name}"))?;
            if !n.is_finite() || n < min || n > max || (kind != "float" && n.fract() != 0.) {
                return Err(format!(
                    "invalid cabinet {name}: expected {kind} in {min}..{max}"
                ));
            }
            Ok((
                name.to_owned(),
                if kind == "float" {
                    Value::from(f64::from(n as f32))
                } else {
                    Value::from(n as i64)
                },
            ))
        })
        .collect()
}

pub fn settings_values(
    instance: u8,
    input: &BTreeMap<String, f64>,
) -> Result<BTreeMap<String, SchemaValue>, String> {
    if instance >= 4 {
        return Err("only cabinet IDs 0..3 have a supported bank profile".into());
    }
    let normalized = normalize(input)?;
    let mut fields = BTreeMap::from([
        ("type_id".into(), SchemaValue::UInt(4)),
        ("cab_cmd_type".into(), SchemaValue::UInt(2)),
        ("inst_id".into(), SchemaValue::UInt(instance.into())),
    ]);
    for &(name, kind, _, _) in FIELDS {
        fields.insert(
            name.into(),
            if kind == "float" {
                SchemaValue::Float(normalized[name].as_f64().unwrap())
            } else {
                SchemaValue::Int(normalized[name].as_i64().unwrap())
            },
        );
    }
    Ok(fields)
}

pub fn validate_schema(protocol: &Protocol) -> Result<(), String> {
    let spec = protocol.request_spec(REQUEST).map_err(|e| e.to_string())?;
    let params = spec.params.as_ref().ok_or("cabinet GET params missing")?;
    let returns = spec.returns.as_ref().ok_or("cabinet GET returns missing")?;
    let good = returns.fields.len() == FIELDS.len() + 1
        && returns.fields.iter().enumerate().all(|(i, f)| {
            f.as_simple().is_some_and(|f| {
                let (name, kind) = if i == 0 {
                    ("enabled", "ubyte")
                } else {
                    (FIELDS[i - 1].0, FIELDS[i - 1].1)
                };
                f.name == name
                    && match kind {
                        "float" => matches!(f.ty, FieldType::Float32),
                        "byte" => matches!(f.ty, FieldType::Int { bits: 8 }),
                        _ => matches!(f.ty, FieldType::UInt { bits: 8 }),
                    }
            })
        });
    if spec.header.report_id.as_deref() != Some("0x74")
        || spec.header.ext2 != 7
        || spec.header.ext3 != 4
        || returns.count != Some(1)
        || !good
        || params.fields.len() != 1
        || !params.fields[0]
            .as_simple()
            .is_some_and(|f| f.name == "id" && matches!(f.ty, FieldType::UInt { bits: 8 }))
    {
        return Err("cabinet schema differs from stock 40-byte indexed layout".into());
    }
    Ok(())
}

pub struct CabinetBankReply {
    pub raw_response: Vec<u8>,
}
impl CabinetBankReply {
    /// Decode only an explicitly selected loaded ID; unused bank bytes may
    /// contain arbitrary floats and never become semantic device state.
    pub fn record(&self, instance: u8) -> Result<BTreeMap<String, Value>, String> {
        if instance >= 4 {
            return Err("cabinet instance outside supported IDs 0..3".into());
        }
        let raw = &self.raw_response;
        if raw.len() != 320
            || raw[..16]
                != [0x75_u32, 17, 7, 0x80000004]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>()
        {
            return Err("invalid cabinet bank identity/length".into());
        }

        let mut fields = BTreeMap::new();
        let mut offset = 16 + usize::from(instance) * 40;
        fields.insert("enabled".into(), Value::from(raw[offset]));
        offset += 1;
        for &(name, kind, _, _) in FIELDS {
            let value = match kind {
                "float" => {
                    let value = f32::from_le_bytes(raw[offset..offset + 4].try_into().unwrap());
                    offset += 4;
                    if !value.is_finite() {
                        return Err(format!(
                            "nonfinite cabinet field {name} in loaded ID {instance}"
                        ));
                    }
                    Value::from(f64::from(value))
                }
                "byte" => {
                    let v = Value::from(raw[offset] as i8);
                    offset += 1;
                    v
                }
                _ => {
                    let v = Value::from(raw[offset]);
                    offset += 1;
                    v
                }
            };
            fields.insert(name.into(), value);
        }
        Ok(fields)
    }
}
pub fn report(protocol: &Protocol, instance: u8) -> Result<Vec<u8>, String> {
    validate_schema(protocol)?;
    if instance >= 4 {
        return Err("cabinet instance outside supported IDs 0..3".into());
    }
    let mut raw: Vec<u8> = [0x74_u32, 17, 7, 0x8000_0004]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    raw.push(instance);
    raw.resize(320, 0);
    Ok(raw)
}
pub fn decode(protocol: &Protocol, raw: &[u8]) -> Result<CabinetBankReply, String> {
    validate_schema(protocol)?;
    if raw.len() != 320
        || raw[..16]
            != [0x75_u32, 17, 7, 0x8000_0004]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
    {
        return Err("unexpected cabinet bank length, rejection or reply identity".into());
    }
    Ok(CabinetBankReply {
        raw_response: raw.to_vec(),
    })
}

fn command(frame: &[u8]) -> Option<u32> {
    frame
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}
pub fn read<I: QualificationIo>(
    io: &mut I,
    protocol: &Protocol,
    instance: u8,
    timeout: Duration,
) -> Result<CabinetBankReply, String> {
    if timeout.is_zero() || timeout > Duration::from_secs(2) {
        return Err("cabinet timeout outside (0,2s]".into());
    }
    let report = report(protocol, instance)?;
    let start = Instant::now();
    let mut drained = false;
    for _ in 0..256 {
        if start.elapsed() >= Duration::from_millis(100) {
            break;
        }
        match io.read_timeout(Duration::ZERO).map_err(|e| e.to_string())? {
            None => {
                drained = true;
                break;
            }
            Some(frame) if matches!(command(&frame), Some(0x73 | 0x83)) => {
                io.forward_unsolicited(&frame)
            }
            Some(_) => return Err("stale control before cabinet GET; no retry".into()),
        }
    }
    if !drained || start.elapsed() >= timeout {
        return Err("cabinet pre-GET drain exhausted".into());
    }
    if io.write_report(&report).map_err(|e| e.to_string())? != 320 {
        return Err("short cabinet GET write".into());
    }
    let mut end = start + timeout;
    let mut result = None;
    let mut count = 0;
    while Instant::now() < end {
        if let Some(frame) = io
            .read_timeout(
                end.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(10)),
            )
            .map_err(|e| e.to_string())?
        {
            count += 1;
            if count > 4096 {
                return Err("cabinet reply frame budget exceeded".into());
            }
            if matches!(command(&frame), Some(0x73 | 0x83)) {
                io.forward_unsolicited(&frame);
                continue;
            }
            let reply = decode(protocol, &frame)?;
            if result.replace(reply).is_some() {
                return Err("duplicate cabinet bank reply; no retry".into());
            }
            end = end.min(Instant::now() + super::amp_bank::DUPLICATE_WINDOW);
        }
    }
    result.ok_or_else(|| "cabinet reply timed out; no retry".into())
}

pub struct Kernel {
    pub impulse: Vec<u8>,
    pub biquads: Vec<u8>,
    pub sample_rate: u32,
    pub sha256: String,
}
fn library_path() -> Result<PathBuf, String> {
    super::cabinet_data::resolve()
}
/// Renders with the built-in renderer. The response tables come from the
/// installation's own hash-checked copy of the stock library.
pub fn render(input: &BTreeMap<String, f64>, sample_rate: u32) -> Result<Kernel, String> {
    render_native_with(&library_path()?, input, sample_rate)
}
pub fn render_native_with(
    library: &Path,
    input: &BTreeMap<String, f64>,
    sample_rate: u32,
) -> Result<Kernel, String> {
    let (bytes, params) = prepare(library, input, sample_rate)?;
    let params: [f32; 22] = params.try_into().map_err(|_| "cabinet parameter count")?;
    finish(super::cabinet_native::render(&bytes, &params)?, sample_rate)
}
/// Validates the request and builds the 22-float block the stock entry point takes.
/// The stock library's bytes, hash-checked. The check is repeated only when
/// the file's path, size or modification time changes, so a render does not
/// re-read and re-hash an unchanged file.
fn verified_library(library: &Path) -> Result<std::sync::Arc<Vec<u8>>, String> {
    type Stamp = (PathBuf, u64, Option<std::time::SystemTime>);
    static CACHE: std::sync::Mutex<Option<(Stamp, std::sync::Arc<Vec<u8>>)>> =
        std::sync::Mutex::new(None);
    let meta = std::fs::metadata(library).map_err(|e| e.to_string())?;
    let stamp: Stamp = (library.to_path_buf(), meta.len(), meta.modified().ok());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached, bytes)) = cache.as_ref() {
        if *cached == stamp && stamp.2.is_some() {
            return Ok(bytes.clone());
        }
    }
    let bytes = super::cabinet_data::read_verified(library)?;
    if hex::encode(Sha256::digest(&bytes)) != LIBRARY_SHA256 {
        *cache = None;
        return Err("stock cabinet DSP library hash mismatch".into());
    }
    let bytes = std::sync::Arc::new(bytes);
    *cache = Some((stamp, bytes.clone()));
    Ok(bytes)
}
fn prepare(
    library: &Path,
    input: &BTreeMap<String, f64>,
    sample_rate: u32,
) -> Result<(std::sync::Arc<Vec<u8>>, Vec<f32>), String> {
    let normalized = normalize(input)?;
    if ![32000, 44100, 48000, 88200, 96000, 176400, 192000].contains(&sample_rate) {
        return Err("unmapped stock cabinet sample rate".into());
    }
    let bytes = verified_library(library)?;
    let mut params: Vec<f32> = FIELDS[..20]
        .iter()
        .map(|f| normalized[f.0].as_f64().unwrap() as f32)
        .collect();
    params[0] = [0., 2., 1., 6., 7., 8., 9., 4., 3., 5., 10.][params[0] as usize];
    params.push(sample_rate as f32);
    params.push(512.);
    Ok((bytes, params))
}
/// Reference path: runs the stock library through the Intel helper. Kept for
/// comparing the built-in renderer against stock; the app no longer uses it.
pub fn render_with(
    helper: &Path,
    library: &Path,
    input: &BTreeMap<String, f64>,
    sample_rate: u32,
) -> Result<Kernel, String> {
    let (_, params) = prepare(library, input, sample_rate)?;
    let mut child = Command::new(helper)
        .arg(library)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "cannot start headless cabinet renderer (Rosetta required on Apple Silicon): {e}"
            )
        })?;
    let mut stdin = child.stdin.take().ok_or("renderer stdin unavailable")?;
    let sent = stdin.write_all(
        &params
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>(),
    );
    drop(stdin);
    if let Err(error) = sent {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error.to_string());
    }
    let end = Instant::now() + Duration::from_secs(3);
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= end => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cabinet renderer deadline reached before any SET".into());
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(2129)
        .read_to_end(&mut output)
        .map_err(|e| e.to_string())?;
    if !status.success() || output.len() != 2128 {
        let mut error = String::new();
        let _ = child
            .stderr
            .take()
            .unwrap()
            .take(2048)
            .read_to_string(&mut error);
        return Err(format!("cabinet renderer failed: {status}: {error}"));
    }
    finish(output, sample_rate)
}
fn finish(output: Vec<u8>, sample_rate: u32) -> Result<Kernel, String> {
    if output.len() != 2128 {
        return Err("cabinet renderer returned a malformed kernel".into());
    }
    let impulse = output[..1024].to_vec();
    let biquads = output[2048..].to_vec();
    if output.iter().all(|b| *b == 0) || biquads.len() != 80 {
        return Err("stock cabinet renderer returned an empty or malformed kernel".into());
    }
    let mut hash = Sha256::new();
    hash.update(&impulse);
    hash.update(&biquads);
    Ok(Kernel {
        impulse,
        biquads,
        sample_rate,
        sha256: hex::encode(hash.finalize()),
    })
}

/// Original binder order: five 240-byte impulse parts (last padded), one
/// 80-byte biquad block, then settings (authored separately with cmd_type=2).
pub fn kernel_packets(
    protocol: &mut Protocol,
    instance: u8,
    kernel: &Kernel,
) -> Result<Vec<Vec<u8>>, String> {
    if instance >= 4 || kernel.impulse.len() != 1024 || kernel.biquads.len() != 80 {
        return Err("invalid cabinet kernel/address".into());
    }
    let mut packets = Vec::new();
    for (index, bytes) in kernel.impulse.chunks(240).enumerate() {
        let mut padded = bytes.to_vec();
        padded.resize(240, 0);
        let values = BTreeMap::from([
            ("type_id".into(), SchemaValue::UInt(4)),
            ("cab_cmd_type".into(), SchemaValue::UInt(0)),
            ("inst_id".into(), SchemaValue::UInt(instance.into())),
            ("total_size".into(), SchemaValue::Int(512)),
            ("package_idx".into(), SchemaValue::UInt(index as u64)),
            (
                "package".into(),
                SchemaValue::Array(
                    padded
                        .iter()
                        .map(|b| SchemaValue::UInt(u64::from(*b)))
                        .collect(),
                ),
            ),
        ]);
        packets.push(
            protocol
                .encode_set_named("set_impulse_part", &values)
                .map_err(|e| e.to_string())?,
        );
    }
    let values = BTreeMap::from([
        ("type_id".into(), SchemaValue::UInt(4)),
        ("cab_cmd_type".into(), SchemaValue::UInt(1)),
        ("inst_id".into(), SchemaValue::UInt(instance.into())),
        (
            "package".into(),
            SchemaValue::Array(
                kernel
                    .biquads
                    .iter()
                    .map(|b| SchemaValue::UInt(u64::from(*b)))
                    .collect(),
            ),
        ),
    ]);
    packets.push(
        protocol
            .encode_set_named("set_biquads", &values)
            .map_err(|e| e.to_string())?,
    );
    Ok(packets)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn protocol() -> Protocol {
        Protocol::load(crate::default_report_format_path()).unwrap()
    }
    fn fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/cabinet_stock_contract_1.9.22.json"
        ))
        .unwrap()
    }
    /// Needs the stock library, which is not in the repository: set
    /// AC_STOCK_CABLIB or keep the local decomp copy. Skips when it is absent.
    #[test]
    fn built_in_renderer_reproduces_the_recorded_stock_kernels() {
        let library = std::env::var_os("AC_STOCK_CABLIB")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../phase1-decomp/discrete4/resources/stock/lib/CabLibMac.dylib")
            });
        if !library.is_file() {
            eprintln!("skipped: stock cabinet library not available");
            return;
        }
        let (mut exact, mut total) = (0, 0);
        for row in fixture()["vectors"].as_array().unwrap() {
            let input: BTreeMap<String, f64> = serde_json::from_value(Value::Object(
                row["state"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| k.as_str() != "bp")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ))
            .unwrap();
            let rate = row["sample_rate"].as_u64().unwrap() as u32;
            let kernel = render_native_with(&library, &input, rate).unwrap();
            let name = row["name"].as_str().unwrap();
            assert_eq!(
                hex::encode(&kernel.biquads),
                row["biquads_hex"].as_str().unwrap(),
                "{name}"
            );
            let want = hex::decode(row["impulse_hex"].as_str().unwrap()).unwrap();
            // The platform powf can differ from the Intel one in the last
            // bit, which may move a sample by one 16-bit step.
            for (a, b) in kernel.impulse.chunks(2).zip(want.chunks(2)) {
                let d = i16::from_le_bytes([a[0], a[1]]) as i32
                    - i16::from_le_bytes([b[0], b[1]]) as i32;
                assert!(d.abs() <= 1, "{name}");
            }
            total += 1;
            exact += (kernel.sha256 == row["kernel_sha256"].as_str().unwrap()) as usize;
        }
        eprintln!("built-in renderer: {exact}/{total} recorded stock kernels byte-identical");
        assert!(exact * 100 >= total * 98);
    }
    #[test]
    fn all_stock_native_kernels_match_original_seven_packet_sequences() {
        for row in fixture()["vectors"].as_array().unwrap() {
            let input: BTreeMap<String, f64> = serde_json::from_value(Value::Object(
                row["state"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| k.as_str() != "bp")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ))
            .unwrap();
            let kernel = Kernel {
                impulse: hex::decode(row["impulse_hex"].as_str().unwrap()).unwrap(),
                biquads: hex::decode(row["biquads_hex"].as_str().unwrap()).unwrap(),
                sample_rate: row["sample_rate"].as_u64().unwrap() as u32,
                sha256: row["kernel_sha256"].as_str().unwrap().into(),
            };
            let id = row["instance"].as_u64().unwrap() as u8;
            let mut p = protocol();
            let mut packets = kernel_packets(&mut p, id, &kernel).unwrap();
            packets.push(
                p.encode_set_named("set_guitar_cab_conf", &settings_values(id, &input).unwrap())
                    .unwrap(),
            );
            let expected: Vec<_> = row["stock_packets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["logical_hex"].as_str().unwrap())
                .collect();
            assert_eq!(
                packets.iter().map(hex::encode).collect::<Vec<_>>(),
                expected,
                "{}",
                row["name"].as_str().unwrap()
            );
            assert_eq!(packets.len(), 7);
        }
    }
    #[test]
    fn selected_bank_records_preserve_captured_floats_without_unused_record_authority() {
        let f: Value = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx_cabinet_bank_1.9.22.json"
        ))
        .unwrap();
        for row in f["recorded_examples"].as_array().unwrap() {
            let raw = hex::decode(row["response_hex"].as_str().unwrap()).unwrap();
            let bank = decode(&protocol(), &raw).unwrap();
            for id in 0..=1 {
                assert_eq!(
                    serde_json::to_value(bank.record(id).unwrap()).unwrap(),
                    row["expected_prefix_blocks"][usize::from(id)]["fields"]
                );
            }
            assert_eq!(bank.raw_response, raw);
            assert!(bank.record(4).is_err());
            let mut opaque = raw.clone();
            opaque[96..].fill(255);
            assert!(decode(&protocol(), &opaque).unwrap().record(0).is_ok());
            let mut nan = raw.clone();
            nan[19..23].copy_from_slice(&f32::NAN.to_le_bytes());
            assert!(decode(&protocol(), &nan).unwrap().record(0).is_err());
            assert!(decode(&protocol(), &nan).unwrap().record(1).is_ok());
            for at in [0, 4, 8, 12] {
                let mut bad = raw.clone();
                bad[at] ^= 1;
                assert!(decode(&protocol(), &bad).is_err());
            }
        }
    }
    #[test]
    fn typed_bounds_and_selectors_cannot_be_bypassed_and_gets_stay_explicit() {
        let row = &fixture()["vectors"][0];
        let mut input: BTreeMap<String, f64> = serde_json::from_value(Value::Object(
            row["state"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(k, _)| k.as_str() != "bp")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ))
        .unwrap();
        assert!(settings_values(4, &input).is_err());
        assert!(report(&protocol(), 4).is_err());
        for id in 0..4 {
            assert!(settings_values(id, &input).is_ok());
            assert!(
                crate::validate_hydration_get_report(&report(&protocol(), id).unwrap()).is_err()
            );
        }
        let values = settings_values(1, &input).unwrap();
        assert_eq!(values["type_id"].as_u64(), Some(4));
        assert_eq!(values["cab_cmd_type"].as_u64(), Some(2));
        assert_eq!(values["inst_id"].as_u64(), Some(1));
        assert!(
            crate::validate_hydration_get_report(&report(&protocol(), 0).unwrap()).is_err(),
            "cabinet GET cannot enter automatic GET-only hydration"
        );
        for (name, value) in [
            ("model", 11.),
            ("mic_a_x", f64::NAN),
            ("mic_b_y", 1.01),
            ("hpf", 0.5),
            ("level", 13.),
        ] {
            let mut bad = input.clone();
            bad.insert(name.into(), value);
            assert!(normalize(&bad).is_err(), "{name}");
        }
        input.insert("cab_cmd_type".into(), 0.);
        assert!(normalize(&input).is_err());
    }
}
