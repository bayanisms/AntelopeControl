//! Connection nonces are u64 internally and opaque decimal strings on the wire.
//! Read legacy numeric captures losslessly in Rust; never emit a JSON number
//! which JavaScript could round before checking session identity.
use serde::{de, Deserialize, Deserializer, Serializer};

pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_string())
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum WireEpoch {
        Text(String),
        Legacy(u64),
    }
    match WireEpoch::deserialize(deserializer)? {
        WireEpoch::Legacy(value) => Ok(value),
        WireEpoch::Text(value) => {
            let parsed = value.parse::<u64>().map_err(de::Error::custom)?;
            if parsed.to_string() != value {
                return Err(de::Error::custom(
                    "epoch must be canonical unsigned decimal text",
                ));
            }
            Ok(parsed)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{ControlReadback, ControlReceipt, DaemonSnapshot};
    use std::collections::BTreeMap;

    #[test]
    fn full_u64_epochs_are_strings_at_every_ipc_boundary() {
        for epoch in [0, 1, 9_007_199_254_740_993, u64::MAX] {
            let mut snapshot = DaemonSnapshot {
                device_epoch: epoch,
                ..Default::default()
            };
            snapshot.read_hydration.device_epoch = epoch;
            snapshot.control_readbacks.insert(
                "test".into(),
                ControlReadback {
                    command: "test".into(),
                    fields: BTreeMap::new(),
                    device_epoch: epoch,
                    readback_revision: None,
                },
            );
            let json = serde_json::to_value(&snapshot).unwrap();
            for value in [
                &json["device_epoch"],
                &json["read_hydration"]["device_epoch"],
                &json["control_readbacks"]["test"]["device_epoch"],
            ] {
                assert_eq!(value.as_str(), Some(epoch.to_string().as_str()));
            }
            assert_eq!(
                serde_json::from_value::<DaemonSnapshot>(json).unwrap(),
                snapshot
            );
            let mut receipt = ControlReceipt::encoded_only("test", "");
            receipt.device_epoch = epoch;
            let json = serde_json::to_value(&receipt).unwrap();
            assert_eq!(json["device_epoch"], epoch.to_string());
            assert_eq!(
                serde_json::from_value::<ControlReceipt>(json).unwrap(),
                receipt
            );
        }
    }

    #[test]
    fn legacy_capture_numbers_remain_lossless_in_rust_but_malformed_tokens_fail() {
        let mut json = serde_json::to_value(DaemonSnapshot::default()).unwrap();
        json["device_epoch"] = serde_json::json!(u64::MAX);
        assert_eq!(
            serde_json::from_value::<DaemonSnapshot>(json.clone())
                .unwrap()
                .device_epoch,
            u64::MAX
        );
        for invalid in [
            serde_json::json!("01"),
            serde_json::json!("-1"),
            serde_json::json!("18446744073709551616"),
            serde_json::json!(1.5),
            serde_json::json!(true),
        ] {
            json["device_epoch"] = invalid;
            assert!(serde_json::from_value::<DaemonSnapshot>(json.clone()).is_err());
        }
    }
}
