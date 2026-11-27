//! Cached software activity for session comparison and close recovery.
//! This observation neither requests hardware state nor authorizes termination.
use crate::DaemonSnapshot;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub daemon_instance_id: String,
    #[serde(with = "crate::epoch")]
    pub mutation_revision: u64,
    #[serde(with = "crate::epoch")]
    pub unsettled_mutations: u64,
    #[serde(with = "optional_revision")]
    pub uncertain_since_revision: Option<u64>,
}

impl Summary {
    pub fn validate(&self) -> Result<(), String> {
        if self.daemon_instance_id.len() != 32
            || !self
                .daemon_instance_id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err("Session activity requires a canonical daemon boot identity".into());
        }
        if self.unsettled_mutations > self.mutation_revision {
            return Err("Session activity has an impossible unsettled mutation count".into());
        }
        if self
            .uncertain_since_revision
            .is_some_and(|revision| revision == 0 || revision > self.mutation_revision)
        {
            return Err("Session activity has an invalid uncertainty revision".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub snapshot: DaemonSnapshot,
    pub activity: Summary,
}

impl Observation {
    /// A valid summary does not claim that the cached device is connected,
    /// hydrated or comparable. Unavailable state still carries uncertainty.
    pub fn validate(&self) -> Result<(), String> {
        self.activity.validate()?;
        let epoch = self.snapshot.device_epoch;
        let hydration_epoch = self.snapshot.read_hydration.device_epoch;
        if hydration_epoch != 0 && hydration_epoch != epoch {
            return Err("Session observation contains hydration from another device epoch".into());
        }
        if self
            .snapshot
            .control_readbacks
            .values()
            .any(|readback| readback.device_epoch != epoch)
        {
            return Err("Session observation contains a readback from another device epoch".into());
        }
        Ok(())
    }
}

mod optional_revision {
    use serde::{de, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.serialize_some(&value.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<u64>, D::Error> {
        let value = Option::<String>::deserialize(deserializer)?;
        value
            .map(|value| {
                let parsed = value.parse::<u64>().map_err(de::Error::custom)?;
                if parsed.to_string() != value {
                    return Err(de::Error::custom(
                        "uncertainty revision must be canonical unsigned decimal text",
                    ));
                }
                Ok(parsed)
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ControlReadback, RpcMethod, RpcRequest, RpcResponse, RpcResult};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;

    fn summary() -> Summary {
        Summary {
            daemon_instance_id: "0123456789abcdef".repeat(2),
            mutation_revision: u64::MAX,
            unsettled_mutations: 9_007_199_254_740_993,
            uncertain_since_revision: Some(u64::MAX),
        }
    }

    #[test]
    fn complete_u64_activity_roundtrips_as_exact_text_in_the_new_rpc() {
        let activity = summary();
        activity.validate().unwrap();
        let value = serde_json::to_value(&activity).unwrap();
        assert_eq!(value["mutation_revision"], u64::MAX.to_string());
        assert_eq!(value["unsettled_mutations"], "9007199254740993");
        assert_eq!(value["uncertain_since_revision"], u64::MAX.to_string());
        assert_eq!(serde_json::from_value::<Summary>(value).unwrap(), activity);
        let observation = Observation {
            snapshot: DaemonSnapshot::default(),
            activity,
        };
        observation.validate().unwrap();
        let request = RpcRequest {
            id: 7,
            method: RpcMethod::SessionObservation,
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"id":7,"method":{"method":"session_observation"}})
        );
        let response = RpcResponse::success(7, RpcResult::SessionObservation(observation));
        assert_eq!(
            serde_json::to_value(&response).unwrap()["result"]["type"],
            "session_observation"
        );
        assert_eq!(
            serde_json::from_slice::<RpcResponse>(&serde_json::to_vec(&response).unwrap()).unwrap(),
            response
        );
    }

    #[test]
    fn uncertainty_is_required_and_is_null_or_canonical_exact_text() {
        let mut value = serde_json::to_value(summary()).unwrap();
        value["uncertain_since_revision"] = Value::Null;
        assert_eq!(
            serde_json::from_value::<Summary>(value.clone())
                .unwrap()
                .uncertain_since_revision,
            None
        );
        for invalid in [
            json!("01"),
            json!("+1"),
            json!("-1"),
            json!("18446744073709551616"),
            json!(1),
            json!(1.5),
            json!(true),
            json!({}),
        ] {
            value["uncertain_since_revision"] = invalid;
            assert!(serde_json::from_value::<Summary>(value.clone()).is_err());
        }
        value
            .as_object_mut()
            .unwrap()
            .remove("uncertain_since_revision");
        assert!(serde_json::from_value::<Summary>(value).is_err());
    }

    #[test]
    fn unknown_missing_overflow_and_noncanonical_activity_fields_are_rejected() {
        for field in ["mutation_revision", "unsettled_mutations"] {
            for invalid in [
                json!("01"),
                json!("18446744073709551616"),
                json!(-1),
                json!(1.5),
                Value::Null,
            ] {
                let mut value = serde_json::to_value(summary()).unwrap();
                value[field] = invalid;
                assert!(serde_json::from_value::<Summary>(value).is_err());
            }
            let mut value = serde_json::to_value(summary()).unwrap();
            value.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Summary>(value).is_err());
        }
        let mut value = serde_json::to_value(summary()).unwrap();
        value["idle"] = true.into();
        assert!(serde_json::from_value::<Summary>(value).is_err());
        let mut value = serde_json::to_value(Observation {
            snapshot: DaemonSnapshot::default(),
            activity: summary(),
        })
        .unwrap();
        value["coherent"] = true.into();
        assert!(serde_json::from_value::<Observation>(value).is_err());
    }

    #[test]
    fn invalid_boot_count_and_uncertainty_cannot_validate_as_activity() {
        for nonce in ["", "abc", &"A".repeat(32), &"g".repeat(32), &"1".repeat(33)] {
            assert!(Summary {
                daemon_instance_id: nonce.into(),
                ..summary()
            }
            .validate()
            .is_err());
        }
        for activity in [
            Summary {
                mutation_revision: 0,
                unsettled_mutations: 1,
                uncertain_since_revision: None,
                ..summary()
            },
            Summary {
                uncertain_since_revision: Some(0),
                ..summary()
            },
            Summary {
                mutation_revision: 1,
                unsettled_mutations: 0,
                uncertain_since_revision: Some(2),
                ..summary()
            },
        ] {
            assert!(activity.validate().is_err());
        }
    }

    #[test]
    fn unavailable_observations_retain_uncertainty_but_foreign_epochs_fail() {
        let mut observation = Observation {
            snapshot: DaemonSnapshot::default(),
            activity: summary(),
        };
        observation.validate().unwrap();
        observation.snapshot.device_epoch = 7;
        observation.snapshot.read_hydration.device_epoch = 8;
        assert!(observation.validate().is_err());
        observation.snapshot.read_hydration.device_epoch = 7;
        observation.snapshot.control_readbacks.insert(
            "test".into(),
            ControlReadback {
                command: "test".into(),
                fields: BTreeMap::new(),
                device_epoch: 8,
                readback_revision: Some(1),
            },
        );
        assert!(observation.validate().is_err());
        observation
            .snapshot
            .control_readbacks
            .get_mut("test")
            .unwrap()
            .device_epoch = 7;
        observation.validate().unwrap();
    }
}
