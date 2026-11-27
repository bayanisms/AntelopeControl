//! Explicit Discrete4 bank profiles with a captured opaque trailing byte.
//! Stock schema decoding remains independent; only loaded IDs 0/1 are selected.
use ac_proto::Protocol;
use ac_schema::FieldType;
use serde_json::Value;
use std::collections::BTreeMap;

pub const TYPES: &[u8] = &[9, 29, 32, 33, 34, 36, 37, 41];
pub fn profile(tid: u8) -> Result<(&'static str, &'static [&'static str]), String> {
    Ok(match tid {
        9 => (
            "get_uad_1176_conf",
            &["enabled", "input", "output", "attack", "release", "ratio"],
        ),
        29 => (
            "get_X903_conf",
            &["enabled", "threshold", "ratio", "output"],
        ),
        32 => (
            "get_tube_176_conf",
            &["enabled", "input", "ratio", "attack", "release", "output"],
        ),
        33 => (
            "get_VCA160_conf",
            &["enabled", "threshold", "compression", "output"],
        ),
        34 => (
            "get_staylevin_conf",
            &["enabled", "input", "output", "release", "attack"],
        ),
        36 => (
            "get_summit_100a_conf",
            &["enabled", "output", "attack", "release", "input"],
        ),
        37 => (
            "get_uad_1178_conf",
            &["enabled", "input", "output", "attack", "release", "ratio"],
        ),
        41 => (
            "get_tubechild670_conf",
            &["enabled", "input", "threshold", "time_const", "output"],
        ),
        _ => return Err("no captured firmware bank profile for this type".into()),
    })
}
pub struct Bank {
    raw: Vec<u8>,
    names: &'static [&'static str],
}
pub fn decode(protocol: &Protocol, tid: u8, raw: &[u8]) -> Result<Bank, String> {
    let (request, names) = profile(tid)?;
    let spec = protocol.request_spec(request).map_err(|e| e.to_string())?;
    let returns = spec
        .returns
        .as_ref()
        .ok_or("missing firmware bank returns")?;
    if spec.header.report_id.as_deref() != Some("0x74")
        || spec.header.ext2 != 7
        || spec.header.ext3 != tid
        || returns.count != Some(16)
        || returns.fields.len() != names.len()
        || !returns.fields.iter().zip(names).all(|(f, n)| {
            f.as_simple()
                .is_some_and(|f| f.name == *n && matches!(f.ty, FieldType::UInt { bits: 8 }))
        })
    {
        return Err("stock schema differs from the explicit firmware profile".into());
    }
    if raw.len() != 320
        || raw[..16]
            != [0x75_u32, 16, 7, u32::from(tid)]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
    {
        return Err("firmware bank response length/header mismatch".into());
    }
    Ok(Bank {
        raw: raw.to_vec(),
        names,
    })
}
impl Bank {
    pub fn record(&self, instance: u8) -> Result<BTreeMap<String, Value>, String> {
        if instance > 1 {
            return Err("only firmware bank IDs0/1 have loaded correlation coverage".into());
        }
        let n = self.names.len();
        let at = 16 + usize::from(instance) * (n + 1);
        let bytes = &self.raw[at..at + n + 1];
        if bytes[0] > 1 {
            return Err("loaded firmware bank has an unrecognized enabled byte".into());
        }
        let mut fields: BTreeMap<_, _> = self
            .names
            .iter()
            .zip(&bytes[..n])
            .map(|(name, value)| ((*name).into(), (*value).into()))
            .collect();
        fields.insert("_opaque_tail".into(), bytes[n].into());
        Ok(fields)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn captured_two_instance_fet_stride_and_opaque_byte_are_preserved() {
        let f: Value = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/fet_a76_live_1.9.22.json"
        ))
        .unwrap();
        let p = Protocol::load(crate::default_report_format_path()).unwrap();
        for row in f["frames"].as_array().unwrap() {
            let raw = hex::decode(row["raw_hex"].as_str().unwrap()).unwrap();
            let bank = decode(&p, 9, &raw).unwrap();
            for id in [0, 1] {
                assert_eq!(
                    serde_json::to_value(bank.record(id).unwrap()).unwrap(),
                    row["records"][usize::from(id)]
                );
            }
            assert!(bank.record(2).is_err());
            assert!(decode(&p, 9, &raw[..319]).is_err());
            for at in [0, 4, 8, 12] {
                let mut bad = raw.clone();
                bad[at] ^= 1;
                assert!(decode(&p, 9, &bad).is_err());
            }
            let mut opaque = raw.clone();
            opaque[22] = 173;
            assert_eq!(
                decode(&p, 9, &opaque).unwrap().record(0).unwrap()["_opaque_tail"],
                173
            );
        }
    }
    #[test]
    fn eight_explicit_profiles_match_synthetic_stock_fields_without_publishing_unused_ids() {
        let f: Value = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/bulk_afx_plan_1.9.22.json"
        ))
        .unwrap();
        let p = Protocol::load(crate::default_report_format_path()).unwrap();
        for row in f["families"].as_array().unwrap() {
            let tid = row["type_id"].as_u64().unwrap() as u8;
            if !TYPES.contains(&tid) {
                continue;
            }
            let raw = hex::decode(row["bank_reply_hex"].as_str().unwrap()).unwrap();
            let bank = decode(&p, tid, &raw).unwrap();
            for id in [0, 1] {
                let mut expected = row["defaults"].clone();
                expected["enabled"] = 1.into();
                expected["_opaque_tail"] = 0.into();
                assert_eq!(
                    serde_json::to_value(bank.record(id).unwrap()).unwrap(),
                    expected
                );
            }
            assert!(bank.record(2).is_err());
        }
    }
}
