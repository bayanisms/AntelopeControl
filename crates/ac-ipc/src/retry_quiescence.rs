//! Local software proof required before replacing a live owned daemon.
//! No operation here describes a hardware request or releases a plugin lease.
use serde::{Deserialize, Serialize};

pub const PREPARED_TTL_MS: u64 = 5_000;

pub fn validate_nonce(value: &str) -> Result<(), String> {
    if value.len() != 32
        || !value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err("Retry quiescence requires a canonical 128-bit nonce".into());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Token {
    pub daemon_instance_id: String,
    pub request_id: String,
    pub reservation_id: String,
    #[serde(with = "crate::epoch")]
    pub owner_connection_revision: u64,
}
impl Token {
    pub fn validate(&self) -> Result<(), String> {
        validate_nonce(&self.daemon_instance_id)?;
        validate_nonce(&self.request_id)?;
        validate_nonce(&self.reservation_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Begin {
        request_id: String,
        #[serde(with = "crate::epoch")]
        expected_device_epoch: u64,
    },
    Status {
        request_id: String,
    },
    Commit {
        token: Token,
    },
    Abort {
        token: Token,
    },
}
impl Operation {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Begin {
                request_id,
                expected_device_epoch,
            } => {
                validate_nonce(request_id)?;
                if *expected_device_epoch != 0 {
                    return Err("Retry quiescence requires a disconnected zero epoch".into());
                }
                Ok(())
            }
            Self::Status { request_id } => validate_nonce(request_id),
            Self::Commit { token } | Self::Abort { token } => token.validate(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Prepared,
    Committed,
    Aborted,
    Expired,
    Absent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub phase: Phase,
    pub token: Option<Token>,
    pub process_id: u32,
    #[serde(with = "crate::epoch")]
    pub device_epoch: u64,
    pub connected: bool,
}
impl Reply {
    pub fn validate(&self) -> Result<(), String> {
        if self.process_id == 0 || self.connected || self.device_epoch != 0 {
            return Err("Invalid disconnected retry-quiescence proof".into());
        }
        match (&self.phase, &self.token) {
            (Phase::Absent, None) => Ok(()),
            (Phase::Absent, Some(_)) | (_, None) => {
                Err("Invalid retry-quiescence token presence".into())
            }
            (_, Some(token)) => token.validate(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn token() -> Token {
        Token {
            daemon_instance_id: "1".repeat(32),
            request_id: "2".repeat(32),
            reservation_id: "3".repeat(32),
            owner_connection_revision: u64::MAX,
        }
    }
    #[test]
    fn local_contract_roundtrips_all_phases_with_exact_revisions_and_no_hardware_fields() {
        let token = token();
        for operation in [
            Operation::Begin {
                request_id: token.request_id.clone(),
                expected_device_epoch: 0,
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
            if value["operation"] == "begin" {
                assert_eq!(value["expected_device_epoch"], "0");
            }
            if value.get("token").is_some() {
                assert_eq!(
                    value["token"]["owner_connection_revision"],
                    u64::MAX.to_string()
                );
            }
            assert_eq!(
                serde_json::from_value::<Operation>(value).unwrap(),
                operation
            );
        }
        for phase in [
            Phase::Prepared,
            Phase::Committed,
            Phase::Aborted,
            Phase::Expired,
            Phase::Absent,
        ] {
            let reply = Reply {
                phase,
                token: (phase != Phase::Absent).then(|| token.clone()),
                process_id: 123,
                device_epoch: 0,
                connected: false,
            };
            reply.validate().unwrap();
            assert_eq!(
                serde_json::from_value::<Reply>(serde_json::to_value(&reply).unwrap()).unwrap(),
                reply
            );
        }
    }
    #[test]
    fn malformed_or_ambiguous_contracts_do_not_become_proofs() {
        for nonce in ["", "abc", &"A".repeat(32), &"g".repeat(32), &"1".repeat(33)] {
            assert!(validate_nonce(nonce).is_err());
        }
        assert!(Operation::Begin {
            request_id: "a".repeat(32),
            expected_device_epoch: 1
        }
        .validate()
        .is_err());
        let operation = Operation::Commit { token: token() };
        let mut value = serde_json::to_value(operation).unwrap();
        value["force"] = true.into();
        assert!(serde_json::from_value::<Operation>(value).is_err());
        let mut value = serde_json::to_value(token()).unwrap();
        value["owner_connection_revision"] = "01".into();
        assert!(serde_json::from_value::<Token>(value).is_err());
    }
    #[test]
    fn connected_missing_or_foreign_shapes_never_validate_as_committed_proof() {
        let good = Reply {
            phase: Phase::Committed,
            token: Some(token()),
            process_id: 123,
            device_epoch: 0,
            connected: false,
        };
        for changed in [
            Reply {
                connected: true,
                ..good.clone()
            },
            Reply {
                device_epoch: 1,
                ..good.clone()
            },
            Reply {
                process_id: 0,
                ..good.clone()
            },
            Reply {
                token: None,
                ..good.clone()
            },
            Reply {
                phase: Phase::Absent,
                ..good
            },
        ] {
            assert!(changed.validate().is_err());
        }
    }
}
