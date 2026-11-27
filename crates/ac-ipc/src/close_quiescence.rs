//! Software-only reservation for closing an app-owned daemon safely.
//! This contract neither releases clients nor requests any hardware I/O.
use crate::session_activity::{Observation, Summary};
use serde::{Deserialize, Serialize};

pub use crate::retry_quiescence::{Phase, PREPARED_TTL_MS};

fn nonce(value: &str) -> Result<(), String> {
    if value.len() != 32
        || !value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err("Close quiescence requires a canonical 128-bit nonce".into());
    }
    Ok(())
}

// Option fields are explicit nulls on this new contract. A missing identity or
// reply field must not silently become an absent/idle observation.
fn required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub activity: Summary,
    #[serde(with = "crate::epoch")]
    pub device_epoch: u64,
    #[serde(deserialize_with = "required_option")]
    pub device_serial: Option<String>,
    pub connected: bool,
}

impl Scope {
    pub fn from_observation(observation: &Observation) -> Self {
        Self {
            activity: observation.activity.clone(),
            device_epoch: observation.snapshot.device_epoch,
            device_serial: observation
                .snapshot
                .connected
                .then(|| {
                    observation
                        .snapshot
                        .device
                        .as_ref()
                        .map(|device| device.serial.clone())
                })
                .flatten(),
            connected: observation.snapshot.connected,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        self.activity.validate()?;
        if self.connected != (self.device_epoch != 0) {
            return Err("Close scope connection and device epoch disagree".into());
        }
        match (&self.device_serial, self.connected) {
            (None, false) => Ok(()),
            (Some(serial), true)
                if !serial.is_empty()
                    && serial.len() <= 80
                    && serial != "unknown"
                    && serial
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)) =>
            {
                Ok(())
            }
            _ => Err(
                "Close scope requires the exact connected device serial, or null offline".into(),
            ),
        }
    }

    pub fn matches(&self, observation: &Observation) -> bool {
        self.validate().is_ok()
            && observation.validate().is_ok()
            && self == &Self::from_observation(observation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Token {
    pub request_id: String,
    pub reservation_id: String,
    #[serde(with = "crate::epoch")]
    pub owner_connection_revision: u64,
    pub scope: Scope,
}

impl Token {
    pub fn validate(&self) -> Result<(), String> {
        nonce(&self.request_id)?;
        nonce(&self.reservation_id)?;
        self.scope.validate()?;
        if self.scope.activity.unsettled_mutations != 0 {
            return Err("Close quiescence cannot reserve unsettled mutations".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Begin { request_id: String, expected: Scope },
    Status { request_id: String },
    Commit { token: Token },
    Abort { token: Token },
}

impl Operation {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Begin {
                request_id,
                expected,
            } => {
                nonce(request_id)?;
                expected.validate()
            }
            Self::Status { request_id } => nonce(request_id),
            Self::Commit { token } | Self::Abort { token } => token.validate(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub phase: Phase,
    #[serde(deserialize_with = "required_option")]
    pub token: Option<Token>,
    pub process_id: u32,
    #[serde(deserialize_with = "required_option")]
    pub observation: Option<Observation>,
}

impl Reply {
    pub fn validate(&self) -> Result<(), String> {
        if self.process_id == 0 {
            return Err("Close quiescence requires the actual daemon process identity".into());
        }
        if self.phase == Phase::Absent {
            return if self.token.is_none() && self.observation.is_none() {
                Ok(())
            } else {
                Err("Absent close reservation cannot carry a token or observation".into())
            };
        }
        let token = self
            .token
            .as_ref()
            .ok_or("Close reservation token is missing")?;
        token.validate()?;
        match &self.observation {
            Some(observation) if token.scope.matches(observation) => Ok(()),
            None if matches!(self.phase, Phase::Aborted | Phase::Expired) => Ok(()),
            _ => Err("Close reservation observation is missing or differs from its scope".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DaemonSnapshot, DeviceIdentity, RpcMethod, RpcRequest, RpcResponse, RpcResult};
    use serde_json::json;

    fn observation(connected: bool) -> Observation {
        Observation {
            snapshot: DaemonSnapshot {
                connected,
                device_epoch: if connected { u64::MAX } else { 0 },
                device: connected.then(|| DeviceIdentity {
                    serial: "0000000000000".into(),
                    product: "Discrete4".into(),
                    usage_page: 65_535,
                    usage: 1,
                    interface_number: 3,
                }),
                ..Default::default()
            },
            activity: Summary {
                daemon_instance_id: "a".repeat(32),
                mutation_revision: u64::MAX,
                unsettled_mutations: 0,
                uncertain_since_revision: Some(9_007_199_254_740_993),
            },
        }
    }

    fn token(connected: bool) -> Token {
        Token {
            request_id: "b".repeat(32),
            reservation_id: "c".repeat(32),
            owner_connection_revision: u64::MAX,
            scope: Scope::from_observation(&observation(connected)),
        }
    }

    #[test]
    fn exact_connected_and_disconnected_scopes_roundtrip_all_operations() {
        assert_eq!(PREPARED_TTL_MS, 5_000);
        for connected in [false, true] {
            let token = token(connected);
            for operation in [
                Operation::Begin {
                    request_id: token.request_id.clone(),
                    expected: token.scope.clone(),
                },
                Operation::Status {
                    request_id: token.request_id.clone(),
                },
                Operation::Commit {
                    token: token.clone(),
                },
                Operation::Abort {
                    token: token.clone(),
                },
            ] {
                operation.validate().unwrap();
                let value = serde_json::to_value(&operation).unwrap();
                if let Some(token) = value.get("token") {
                    assert_eq!(token["owner_connection_revision"], u64::MAX.to_string());
                    assert_eq!(
                        token["scope"]["device_epoch"],
                        if connected {
                            u64::MAX.to_string()
                        } else {
                            "0".into()
                        }
                    );
                }
                assert_eq!(
                    serde_json::from_value::<Operation>(value).unwrap(),
                    operation
                );
                let request = RpcRequest {
                    id: 3,
                    method: RpcMethod::CloseQuiescence { operation },
                };
                assert_eq!(
                    serde_json::from_slice::<RpcRequest>(&serde_json::to_vec(&request).unwrap())
                        .unwrap(),
                    request
                );
            }
        }
    }

    #[test]
    fn every_phase_requires_only_its_exact_settled_reservation_shape() {
        for connected in [false, true] {
            for phase in [
                Phase::Prepared,
                Phase::Committed,
                Phase::Aborted,
                Phase::Expired,
                Phase::Absent,
            ] {
                let reply = Reply {
                    phase,
                    token: (phase != Phase::Absent).then(|| token(connected)),
                    process_id: 123,
                    observation: (phase != Phase::Absent).then(|| observation(connected)),
                };
                // Uncertainty may remain when the user discards recovery; an
                // active mutation can never become a close reservation token.
                reply.validate().unwrap();
                let response = RpcResponse::success(9, RpcResult::CloseQuiescence(reply.clone()));
                assert_eq!(
                    serde_json::from_slice::<RpcResponse>(&serde_json::to_vec(&response).unwrap())
                        .unwrap(),
                    response
                );
                if matches!(phase, Phase::Aborted | Phase::Expired) {
                    Reply {
                        observation: None,
                        ..reply
                    }
                    .validate()
                    .unwrap();
                }
            }
        }
    }

    #[test]
    fn scope_matches_identity_and_activity_but_not_volatile_meter_telemetry() {
        let mut current = observation(true);
        let scope = Scope::from_observation(&current);
        current.snapshot.decoded_frames = 99;
        current.snapshot.afx_0x83_frames = 123;
        assert!(scope.matches(&current));
        for field in [
            "boot",
            "revision",
            "unsettled",
            "uncertainty",
            "epoch",
            "serial",
            "connected",
            "hydration",
        ] {
            let mut changed = current.clone();
            match field {
                "boot" => changed.activity.daemon_instance_id = "d".repeat(32),
                "revision" => changed.activity.mutation_revision -= 1,
                "unsettled" => changed.activity.unsettled_mutations = 1,
                "uncertainty" => changed.activity.uncertain_since_revision = None,
                "epoch" => changed.snapshot.device_epoch -= 1,
                "serial" => changed.snapshot.device.as_mut().unwrap().serial = "other".into(),
                "connected" => changed.snapshot.connected = false,
                "hydration" => changed.snapshot.read_hydration.device_epoch = 1,
                _ => unreachable!(),
            }
            assert!(!scope.matches(&changed), "{field}");
        }
        let mut offline = observation(false);
        offline.snapshot.device = current.snapshot.device;
        assert!(Scope::from_observation(&offline).device_serial.is_none());
        assert!(Scope::from_observation(&offline).matches(&offline));
    }

    #[test]
    fn impossible_scopes_and_missing_process_or_phase_proofs_are_refused() {
        let valid = token(true).scope;
        for scope in [
            Scope {
                connected: false,
                ..valid.clone()
            },
            Scope {
                device_epoch: 0,
                ..valid.clone()
            },
            Scope {
                device_serial: None,
                ..valid.clone()
            },
            Scope {
                device_serial: Some("unknown".into()),
                ..valid.clone()
            },
            Scope {
                device_serial: Some("../foreign".into()),
                ..valid.clone()
            },
            Scope {
                device_serial: Some("a".repeat(81)),
                ..valid.clone()
            },
            Scope {
                device_serial: Some("still-offline".into()),
                ..token(false).scope
            },
        ] {
            assert!(scope.validate().is_err());
        }
        let good = Reply {
            phase: Phase::Committed,
            token: Some(token(true)),
            process_id: 123,
            observation: Some(observation(true)),
        };
        for changed in [
            Reply {
                process_id: 0,
                ..good.clone()
            },
            Reply {
                token: None,
                ..good.clone()
            },
            Reply {
                observation: None,
                ..good.clone()
            },
            Reply {
                phase: Phase::Absent,
                ..good.clone()
            },
        ] {
            assert!(changed.validate().is_err());
        }
        let mut changed = good;
        changed
            .token
            .as_mut()
            .unwrap()
            .scope
            .activity
            .unsettled_mutations = 1;
        assert!(changed.validate().is_err());
    }

    #[test]
    fn unknown_missing_noncanonical_and_overflow_fields_do_not_become_proofs() {
        for field in ["request_id", "reservation_id"] {
            for invalid in ["", "abc", &"A".repeat(32), &"g".repeat(32)] {
                let mut value = serde_json::to_value(token(true)).unwrap();
                value[field] = invalid.into();
                assert!(serde_json::from_value::<Token>(value)
                    .unwrap()
                    .validate()
                    .is_err());
            }
        }
        for invalid in [
            json!("01"),
            json!("18446744073709551616"),
            json!(-1),
            json!(1.5),
            json!(true),
        ] {
            let mut value = serde_json::to_value(token(true)).unwrap();
            value["owner_connection_revision"] = invalid.clone();
            assert!(serde_json::from_value::<Token>(value).is_err());
            let mut value = serde_json::to_value(token(true).scope).unwrap();
            value["device_epoch"] = invalid;
            assert!(serde_json::from_value::<Scope>(value).is_err());
        }
        let mut scope = serde_json::to_value(token(false).scope).unwrap();
        scope.as_object_mut().unwrap().remove("device_serial");
        assert!(serde_json::from_value::<Scope>(scope).is_err());
        let reply = Reply {
            phase: Phase::Absent,
            token: None,
            process_id: 123,
            observation: None,
        };
        for field in ["token", "observation"] {
            let mut value = serde_json::to_value(&reply).unwrap();
            value.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Reply>(value).is_err());
        }
        let mut operation = serde_json::to_value(Operation::Commit { token: token(true) }).unwrap();
        operation["force"] = true.into();
        assert!(serde_json::from_value::<Operation>(operation).is_err());
        let mut token = serde_json::to_value(token(true)).unwrap();
        token["daemon_instance_id"] = "e".repeat(32).into();
        assert!(serde_json::from_value::<Token>(token).is_err());
        let mut reply = serde_json::to_value(reply).unwrap();
        reply["connected"] = false.into();
        assert!(serde_json::from_value::<Reply>(reply).is_err());
    }
}
