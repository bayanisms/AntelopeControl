//! Stock Discrete4 dedicated-channel lifecycle, simulated entirely in memory.
//!
//! This module has no transport, hardware encoder, thread, shared memory, or RPC
//! dependency. A simulated lease never proves a live strip is free or licensed.
//! See docs/afx2daw_lifecycle_1.9.22.md for stock evidence and deliberate guards.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

pub mod automation;
pub mod clients;
mod metadata;
pub mod wire;

/// Built-in stock metadata for a confirmed feature profile. This is static
/// menu/split data; no parameter values are inferred from hardware.
pub fn stock_metadata_payload(
    featured_slots: u8,
    command: &wire::StockCommand,
) -> Result<Option<Vec<u8>>, String> {
    let Some(kind) = metadata::kind(command) else {
        return Ok(None);
    };
    metadata::Fixture::stock(featured_slots)?
        .payload(kind)
        .map(Some)
}

pub const MAX_SCENARIO_BYTES: usize = 1024 * 1024;
pub const MAX_COMMANDS: usize = 256;
const FIRST_STRIP: u8 = 4;
const CHANNELS: usize = 32;
const SLOTS_PER_STRIP: usize = 4;

#[derive(Debug, Error)]
pub enum ReplayError {
    #[error("scenario exceeds the 1 MiB limit")]
    TooLarge,
    #[error("invalid scenario: {0}")]
    Json(#[from] serde_json::Error),
    #[error("only scenario version 1 is supported")]
    Version,
    #[error("scenario must contain 1..=256 commands")]
    CommandCount,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    version: u8,
    commands: Vec<Command>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Attach {
        epoch: String,
    },
    Detach {
        epoch: String,
    },
    MetadataFixture {
        epoch: String,
        fixture: metadata::Fixture,
    },
    StockMetadata {
        epoch: String,
        featured_slots: u8,
    },
    Allocate {
        kind: Kind,
        #[serde(default)]
        posix: bool,
    },
    Release {
        lease: Token,
    },
    Restore {
        lease: Token,
        memento: Value,
    },
    StockControl {
        epoch: String,
        frame_hex: String,
        #[serde(default)]
        lease: Option<Token>,
    },
    Snapshot,
    Close,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Mono,
    Stereo,
}

impl Kind {
    fn width(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Token {
    epoch: String,
    id: u64,
}

#[derive(Clone, Debug, Serialize)]
struct Lease {
    token: Token,
    kind: Kind,
    master_strip: u8,
    strip_ids: Vec<u8>,
    posix: bool,
    memento: Option<Value>,
}

#[derive(Clone, Default)]
struct Pool {
    epoch: Option<String>,
    retired_epochs: BTreeSet<String>,
    // Never reset this sequence on detach. Tokens cannot alias after reconnect.
    next_id: u64,
    occupied: [Option<u64>; CHANNELS],
    leases: BTreeMap<u64, Lease>,
    posix: bool,
    metadata: Option<metadata::Fixture>,
}

fn epoch(value: &str) -> Result<(), String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| "epoch must be an exact nonzero u64 decimal string")?;
    if parsed == 0 || parsed.to_string() != value {
        return Err("epoch must be a canonical nonzero u64 decimal string".into());
    }
    Ok(())
}

/// Validate container shape only. Effect names, parameter ranges, licensing and
/// automation slot upper bounds need separate qualification; never infer them.
fn validate_memento(value: &Value) -> Result<usize, String> {
    let object = value.as_object().ok_or("memento must be an object")?;
    let effects = object
        .get("effects")
        .and_then(Value::as_array)
        .ok_or("memento.effects must be an array")?;
    if effects.len() > SLOTS_PER_STRIP {
        return Err("memento exceeds four physical slots per strip".into());
    }
    for effect in effects {
        let name = effect
            .get("name")
            .and_then(Value::as_str)
            .ok_or("effect.name must be a string")?;
        if name.trim().is_empty() || name.len() > 128 {
            return Err("effect.name must contain 1..=128 bytes and be nonblank".into());
        }
        if !effect.get("state").is_some_and(Value::is_object) {
            return Err("effect.state must be an object".into());
        }
    }
    // Stock falls back to ordinary state restore when this list is absent or
    // empty. With a nonempty list stock zips three arrays, silently truncating
    // mismatches. Reject that ambiguous input rather than dropping effects.
    if let Some(slots) = object.get("daw_slots").filter(|v| !v.is_null()) {
        let slots = slots
            .as_array()
            .ok_or("daw_slots must be an array or null")?;
        if !slots.is_empty() && slots.len() != effects.len() {
            return Err("nonempty daw_slots must match effects length".into());
        }
        let mut assigned = BTreeSet::new();
        for (effect, slot) in effects.iter().zip(slots) {
            let slot = slot
                .as_u64()
                .or_else(|| slot.as_str()?.parse::<u64>().ok())
                .filter(|s| *s <= u64::from(u32::MAX))
                .ok_or("automation slot must be a nonnegative u32 or decimal string")?;
            let name = effect["name"]
                .as_str()
                .expect("validated name")
                .replace(' ', "");
            if !assigned.insert((name, slot)) {
                return Err("duplicate automation slot for the same normalized effect name".into());
            }
        }
    }
    Ok(effects.len())
}

impl Pool {
    fn stock_control(
        &mut self,
        expected_epoch: &str,
        frame_hex: &str,
        token: Option<Token>,
    ) -> Result<Value, String> {
        if self.epoch.as_deref() != Some(expected_epoch) {
            return Err("stale or disconnected stock-control epoch".into());
        }
        if frame_hex.len() > (wire::HEADER_BYTES + wire::MAX_PAYLOAD_BYTES) * 2 {
            return Err("stock control frame exceeds the offline limit".into());
        }
        let raw = hex::decode(frame_hex)
            .map_err(|_| "stock control frame must be exact hexadecimal bytes")?;
        let command = wire::decode_control_frame(&raw).map_err(|e| e.to_string())?;
        let needs_token = matches!(
            command,
            wire::StockCommand::PutAfxChannel { .. }
                | wire::StockCommand::PutAfxPair { .. }
                | wire::StockCommand::GetSettings { .. }
                | wire::StockCommand::SetSettings { .. }
        );
        if needs_token != token.is_some() {
            return Err(
                "channel commands require an exact local lease; other commands must omit it".into(),
            );
        }
        if let Some(token) = &token {
            let lease = self.lease(token)?;
            let (strip, kind) = match &command {
                wire::StockCommand::PutAfxChannel { strip } => (*strip, Some(Kind::Mono)),
                wire::StockCommand::PutAfxPair { strip } => (*strip, Some(Kind::Stereo)),
                wire::StockCommand::GetSettings { strip }
                | wire::StockCommand::SetSettings { strip, .. } => (*strip, None),
                _ => unreachable!("token guarded by command type"),
            };
            if lease.master_strip != strip || kind.is_some_and(|k| k != lease.kind) {
                return Err("stock channel/kind does not match the lease master".into());
            }
        }
        // Decode and validate every argument before state mutation. JSON reads
        // require a stored memento; do not fabricate a stock AFX_VERSION or state.
        let read_payload = if let wire::StockCommand::GetSettings { .. } = &command {
            let saved = self
                .lease(token.as_ref().expect("checked token"))?
                .memento
                .as_ref()
                .ok_or("no stored memento for this simulated lease")?;
            Some(serde_json::to_vec(saved).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let (simulated, payload) = match &command {
            wire::StockCommand::Ping => (json!({"ping": true}), vec![1]),
            wire::StockCommand::GetSplitInfo
            | wire::StockCommand::GetAllParameters
            | wire::StockCommand::GetDialogConf => {
                let fixture = self
                    .metadata
                    .as_ref()
                    .ok_or("metadata fixture required for current epoch")?;
                (
                    fixture.summary(),
                    fixture.payload(metadata::kind(&command).expect("metadata command"))?,
                )
            }
            wire::StockCommand::Close => {
                let state = self.apply(Command::Close)?;
                let payload = vec![u8::from(self.leases.is_empty())];
                (state, payload)
            }
            wire::StockCommand::GetAfxChannel { posix }
            | wire::StockCommand::GetAfxPair { posix } => {
                let kind = if matches!(command, wire::StockCommand::GetAfxPair { .. }) {
                    Kind::Stereo
                } else {
                    Kind::Mono
                };
                let result = self.apply(Command::Allocate {
                    kind,
                    posix: *posix,
                })?;
                let payload = hex::decode(
                    result["stock_reply_hex"]
                        .as_str()
                        .expect("allocation reply"),
                )
                .expect("internal hex");
                (result, payload)
            }
            wire::StockCommand::PutAfxChannel { .. } | wire::StockCommand::PutAfxPair { .. } => {
                let result = self.apply(Command::Release {
                    lease: token.expect("checked token"),
                })?;
                let payload =
                    hex::decode(result["stock_reply_hex"].as_str().expect("release reply"))
                        .expect("internal hex");
                (result, payload)
            }
            wire::StockCommand::GetSettings { .. } => (
                json!({"validation":"stored_container_only"}),
                read_payload.expect("prepared settings"),
            ),
            wire::StockCommand::SetSettings { memento, .. } => {
                let result = self.apply(Command::Restore {
                    lease: token.expect("checked token"),
                    memento: memento.clone(),
                })?;
                (result, vec![0])
            }
        };
        let reply = wire::encode_reply_with_limit(&payload, command.reply_limit())
            .map_err(|e| e.to_string())?;
        let reply_origin = if metadata::kind(&command).is_some() {
            self.metadata
                .as_ref()
                .expect("validated metadata")
                .origin_label()
        } else {
            "synthetic_offline"
        };
        Ok(json!({"decoded_command": command, "simulated": simulated,
            "reply_payload_hex": hex::encode(payload), "reply_frame_hex": hex::encode(reply),
            "reply_origin": reply_origin, "hardware_applied": false}))
    }

    fn clear(&mut self) -> usize {
        self.metadata = None;
        let invalidated = self.leases.len();
        self.leases.clear();
        self.occupied.fill(None);
        invalidated
    }

    fn lease(&self, token: &Token) -> Result<&Lease, String> {
        if self.epoch.as_deref() != Some(&token.epoch) {
            return Err("stale or disconnected lease epoch".into());
        }
        self.leases
            .get(&token.id)
            .filter(|lease| lease.token == *token)
            .ok_or_else(|| "unknown or already released lease".into())
    }

    fn snapshot(&self) -> Value {
        json!({"epoch": self.epoch, "connected": self.epoch.is_some(),
            "physical_dedicated_channels": CHANNELS, "first_strip": FIRST_STRIP,
            "free_simulated_channels": if self.epoch.is_some() { self.occupied.iter().filter(|v| v.is_none()).count() } else { 0 },
            "leases": self.leases.values().collect::<Vec<_>>(), "posix_preference": self.posix,
            "metadata_fixture": self.metadata.as_ref().map(metadata::Fixture::summary),
            "can_close": self.leases.is_empty()})
    }

    fn apply(&mut self, command: Command) -> Result<Value, String> {
        match command {
            Command::StockMetadata {
                epoch,
                featured_slots,
            } => {
                let fixture = metadata::Fixture::stock(featured_slots)?;
                self.apply(Command::MetadataFixture { epoch, fixture })
            }
            Command::MetadataFixture { epoch, fixture } => {
                if self.epoch.as_deref() != Some(&epoch) {
                    return Err("stale or disconnected metadata fixture epoch".into());
                }
                if self.metadata.is_some() || !self.leases.is_empty() {
                    return Err("metadata fixture requires a fresh epoch without leases or existing metadata".into());
                }
                fixture.validate()?;
                let summary = fixture.summary();
                self.metadata = Some(fixture);
                Ok(summary)
            }
            Command::Attach { epoch: new } => {
                epoch(&new)?;
                if self.epoch.as_ref() == Some(&new) {
                    return Ok(
                        json!({"epoch": new, "invalidated_leases": 0, "already_attached": true}),
                    );
                }
                if self.retired_epochs.contains(&new) {
                    return Err("cannot reuse a retired epoch".into());
                }
                if let Some(old) = self.epoch.take() {
                    self.retired_epochs.insert(old);
                }
                let invalidated = self.clear();
                self.epoch = Some(new.clone());
                Ok(json!({"epoch": new, "invalidated_leases": invalidated}))
            }
            Command::Detach { epoch: old } => {
                if self.epoch.as_ref() != Some(&old) {
                    return Err("stale or disconnected detach epoch".into());
                }
                self.retired_epochs.insert(old);
                self.epoch = None;
                let invalidated = self.clear();
                Ok(json!({"invalidated_leases": invalidated}))
            }
            Command::Allocate { kind, posix } => {
                let epoch = self.epoch.clone().ok_or("no simulated device attached")?;
                let width = kind.width();
                // Stereo searches fixed pairs, never two arbitrary free strips.
                let start = (0..CHANNELS)
                    .step_by(width)
                    .find(|i| self.occupied[*i..*i + width].iter().all(Option::is_none))
                    .ok_or("no suitable simulated channel or aligned pair available")?;
                let id = self
                    .next_id
                    .checked_add(1)
                    .ok_or("lease sequence exhausted")?;
                self.next_id = id;
                self.posix |= posix;
                let lease = Lease {
                    token: Token { epoch, id },
                    kind,
                    master_strip: FIRST_STRIP + start as u8,
                    strip_ids: (start..start + width)
                        .map(|i| FIRST_STRIP + i as u8)
                        .collect(),
                    posix: self.posix,
                    memento: None,
                };
                self.occupied[start..start + width].fill(Some(id));
                self.leases.insert(id, lease.clone());
                Ok(
                    json!({"lease": lease, "stock_reply_hex": format!("{:02x}{}", lease.master_strip, if lease.posix { "00706f73697800" } else { "" })}),
                )
            }
            Command::Release { lease: token } => {
                let lease = self.lease(&token)?.clone();
                for strip in &lease.strip_ids {
                    self.occupied[usize::from(*strip - FIRST_STRIP)] = None;
                }
                self.leases.remove(&token.id);
                Ok(
                    json!({"released_strips": lease.strip_ids, "stock_reply_hex": format!("{:02x}", lease.master_strip)}),
                )
            }
            Command::Restore {
                lease: token,
                memento,
            } => {
                self.lease(&token)?;
                // Stock ignores null/empty mementos. Inactive chains commonly
                // serialize as []; that must not erase an already restored rack.
                if memento.is_null()
                    || memento.as_array().is_some_and(Vec::is_empty)
                    || memento.as_object().is_some_and(serde_json::Map::is_empty)
                {
                    return Ok(
                        json!({"no_op": true, "stored_in_memory": false, "applied_to_hardware": false}),
                    );
                }
                let count = validate_memento(&memento)?;
                self.leases
                    .get_mut(&token.id)
                    .expect("validated lease")
                    .memento = Some(memento);
                Ok(
                    json!({"effect_count": count, "validation": "container_structure_only",
                    "stored_in_memory": true, "applied_to_hardware": false}),
                )
            }
            Command::StockControl {
                epoch,
                frame_hex,
                lease,
            } => self.stock_control(&epoch, &frame_hex, lease),
            Command::Snapshot => Ok(self.snapshot()),
            // Stock's close query reports whether clients remain; it does not
            // release their channels. Keep the simulation inspectable as well.
            Command::Close => Ok(json!({"can_close": self.leases.is_empty(),
                "stock_reply_hex": if self.leases.is_empty() { "01" } else { "00" }})),
        }
    }
}

/// Replay a bounded, explicitly offline scenario. Command errors are reported
/// individually and leave state intact; malformed scenarios fail before replay.
pub fn replay(input: &[u8]) -> Result<Value, ReplayError> {
    if input.len() > MAX_SCENARIO_BYTES {
        return Err(ReplayError::TooLarge);
    }
    let scenario: Scenario = serde_json::from_slice(input)?;
    if scenario.version != 1 {
        return Err(ReplayError::Version);
    }
    if scenario.commands.is_empty() || scenario.commands.len() > MAX_COMMANDS {
        return Err(ReplayError::CommandCount);
    }
    let mut pool = Pool::default();
    let mut errors = 0;
    let results: Vec<_> = scenario
        .commands
        .into_iter()
        .enumerate()
        .map(|(index, command)| match pool.apply(command) {
            Ok(value) => json!({"index": index, "ok": true, "result": value}),
            Err(error) => {
                errors += 1;
                json!({"index": index, "ok": false, "error": error})
            }
        })
        .collect();
    Ok(
        json!({"version": 1, "mode": "offline_afx2daw_lifecycle_simulation",
        "hardware_io": false, "hardware_writes_enabled": false, "daw_mode_gets_enabled": false,
        "live_client_ownership": "unknown", "license_availability": "unknown",
        "command_errors": errors, "results": results, "final_state": pool.snapshot()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attached() -> Pool {
        let mut pool = Pool::default();
        pool.apply(Command::Attach {
            epoch: "18446744073709551615".into(),
        })
        .unwrap();
        pool
    }
    fn allocate(pool: &mut Pool, kind: Kind) -> Token {
        let value = pool
            .apply(Command::Allocate { kind, posix: false })
            .unwrap();
        serde_json::from_value(value["lease"]["token"].clone()).unwrap()
    }
    fn memo() -> Value {
        json!({"effects": [{"name": "Reel To Reel", "state": {"raw": [1, 2, 3]}}], "daw_slots": ["0"], "VERSION": "opaque-version"})
    }

    #[test]
    fn mono_uses_only_dedicated_strips_and_exhausts_then_reuses_first_free() {
        let mut pool = attached();
        let tokens: Vec<_> = (4..36)
            .map(|strip| {
                let token = allocate(&mut pool, Kind::Mono);
                assert_eq!(pool.lease(&token).unwrap().master_strip, strip);
                token
            })
            .collect();
        let before = pool.snapshot();
        assert!(pool
            .apply(Command::Allocate {
                kind: Kind::Mono,
                posix: true
            })
            .is_err());
        assert_eq!(pool.snapshot(), before);
        pool.apply(Command::Release {
            lease: tokens[0].clone(),
        })
        .unwrap();
        let token = allocate(&mut pool, Kind::Mono);
        assert_eq!(pool.lease(&token).unwrap().master_strip, 4);
        assert!(pool.lease(&tokens[0]).is_err());
    }

    #[test]
    fn stereo_uses_sixteen_fixed_pairs_with_one_master_tunnel_and_atomic_release() {
        let mut pool = attached();
        for master in (4..36).step_by(2) {
            let token = allocate(&mut pool, Kind::Stereo);
            let lease = pool.lease(&token).unwrap();
            assert_eq!(lease.strip_ids, [master, master + 1]);
            assert_eq!(lease.master_strip, master);
        }
        assert!(pool
            .apply(Command::Allocate {
                kind: Kind::Stereo,
                posix: false
            })
            .is_err());
        let first = pool.leases[&1].token.clone();
        pool.apply(Command::Release {
            lease: first.clone(),
        })
        .unwrap();
        let before = pool.snapshot();
        assert!(pool.apply(Command::Release { lease: first }).is_err());
        assert_eq!(pool.snapshot(), before);
        assert_eq!(pool.snapshot()["free_simulated_channels"], 2);
    }

    #[test]
    fn fragmentation_does_not_turn_unaligned_free_channels_into_a_pair() {
        let mut pool = attached();
        let tokens: Vec<_> = (0..32).map(|_| allocate(&mut pool, Kind::Mono)).collect();
        for index in (0..32).step_by(2) {
            pool.apply(Command::Release {
                lease: tokens[index].clone(),
            })
            .unwrap();
        }
        assert_eq!(pool.snapshot()["free_simulated_channels"], 16);
        assert!(pool
            .apply(Command::Allocate {
                kind: Kind::Stereo,
                posix: false
            })
            .is_err());
        pool.apply(Command::Release {
            lease: tokens[1].clone(),
        })
        .unwrap();
        let token = allocate(&mut pool, Kind::Stereo);
        assert_eq!(pool.lease(&token).unwrap().strip_ids, [4, 5]);
    }

    #[test]
    fn reconnect_invalidates_leases_mementos_and_rejects_stale_or_reused_epochs() {
        let mut pool = attached();
        let old = allocate(&mut pool, Kind::Stereo);
        pool.apply(Command::Restore {
            lease: old.clone(),
            memento: memo(),
        })
        .unwrap();
        // Epochs use equality, including a new value lower than the old one.
        pool.apply(Command::Attach {
            epoch: "9007199254740993".into(),
        })
        .unwrap();
        assert!(pool.leases.is_empty());
        let new = allocate(&mut pool, Kind::Stereo);
        let before = pool.snapshot();
        for command in [
            Command::Release { lease: old.clone() },
            Command::Restore {
                lease: old.clone(),
                memento: memo(),
            },
            Command::Detach {
                epoch: old.epoch.clone(),
            },
            Command::Attach { epoch: old.epoch },
        ] {
            assert!(pool.apply(command).is_err());
            assert_eq!(pool.snapshot(), before);
        }
        pool.apply(Command::Detach {
            epoch: new.epoch.clone(),
        })
        .unwrap();
        assert_eq!(pool.snapshot()["free_simulated_channels"], 0);
        assert!(pool.apply(Command::Attach { epoch: new.epoch }).is_err());
    }

    #[test]
    fn close_is_a_query_and_duplicate_attach_preserves_clients() {
        let mut pool = attached();
        assert_eq!(pool.apply(Command::Close).unwrap()["stock_reply_hex"], "01");
        let token = allocate(&mut pool, Kind::Mono);
        assert_eq!(pool.apply(Command::Close).unwrap()["stock_reply_hex"], "00");
        pool.apply(Command::Attach {
            epoch: token.epoch.clone(),
        })
        .unwrap();
        assert!(pool.lease(&token).is_ok());
        pool.apply(Command::Release { lease: token }).unwrap();
        assert_eq!(pool.apply(Command::Close).unwrap()["can_close"], true);
    }

    #[test]
    fn posix_preference_is_sticky_and_stock_reply_is_master_plus_suffix() {
        let mut pool = attached();
        let first = pool
            .apply(Command::Allocate {
                kind: Kind::Stereo,
                posix: true,
            })
            .unwrap();
        assert_eq!(first["stock_reply_hex"], "0400706f73697800");
        let token = allocate(&mut pool, Kind::Mono);
        assert!(pool.lease(&token).unwrap().posix);
    }

    #[test]
    fn restore_preserves_opaque_state_and_checks_lengths_capacity_and_duplicate_slots() {
        let mut pool = attached();
        let token = allocate(&mut pool, Kind::Stereo);
        let value = memo();
        pool.apply(Command::Restore {
            lease: token.clone(),
            memento: value.clone(),
        })
        .unwrap();
        assert_eq!(pool.lease(&token).unwrap().memento, Some(value.clone()));
        let before = pool.snapshot();
        for bad in [
            json!([0]),
            json!({"effects": [] , "daw_slots": [0]}),
            json!({"effects": vec![value["effects"][0].clone();5]}),
            json!({"effects": [{"name":"Reel", "state": []}]}),
            json!({"effects": [value["effects"][0].clone(), value["effects"][0].clone()], "daw_slots": [0,"0"]}),
            json!({"effects": value["effects"], "daw_slots": [-1]}),
        ] {
            assert!(pool
                .apply(Command::Restore {
                    lease: token.clone(),
                    memento: bad
                })
                .is_err());
            assert_eq!(pool.snapshot(), before);
        }
        for slots in [json!([]), Value::Null] {
            let mut fallback = value.clone();
            fallback["daw_slots"] = slots;
            assert!(validate_memento(&fallback).is_ok());
        }
    }

    fn stock(pool: &mut Pool, text: &str, lease: Option<Token>) -> Result<Value, String> {
        let epoch = pool.epoch.clone().unwrap_or_default();
        let frame = wire::encode_control_reply(text.as_bytes()).unwrap();
        pool.apply(Command::StockControl {
            epoch,
            frame_hex: hex::encode(frame),
            lease,
        })
    }

    #[test]
    fn stock_control_replays_ping_pair_restore_read_release_and_close() {
        let mut pool = attached();
        assert_eq!(
            stock(&mut pool, "ping", None).unwrap()["reply_frame_hex"],
            "010000000401"
        );
        let allocation = stock(&mut pool, "get_afx_pair posix", None).unwrap();
        assert_eq!(allocation["reply_frame_hex"], "08000000040400706f73697800");
        let token: Token =
            serde_json::from_value(allocation["simulated"]["lease"]["token"].clone()).unwrap();
        assert_eq!(
            stock(&mut pool, "close", None).unwrap()["reply_payload_hex"],
            "00"
        );
        assert!(stock(&mut pool, "get_settings 4", Some(token.clone())).is_err());
        let memento = memo();
        let text = format!(
            "set_settings 4 {}",
            serde_json::to_string_pretty(&memento).unwrap()
        );
        assert_eq!(
            stock(&mut pool, &text, Some(token.clone())).unwrap()["reply_frame_hex"],
            "010000000400"
        );
        let read = stock(&mut pool, "get_settings 4", Some(token.clone())).unwrap();
        let bytes = hex::decode(read["reply_payload_hex"].as_str().unwrap()).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), memento);
        assert_eq!(
            stock(&mut pool, "put_afx_pair 4", Some(token)).unwrap()["reply_frame_hex"],
            "010000000404"
        );
        assert_eq!(
            stock(&mut pool, "close", None).unwrap()["reply_payload_hex"],
            "01"
        );
        assert_eq!(pool.snapshot()["free_simulated_channels"], 32);
    }

    #[test]
    fn stock_control_requires_token_kind_and_master_without_mutating_on_errors() {
        let mut pool = attached();
        let token = allocate(&mut pool, Kind::Stereo);
        let before = pool.snapshot();
        for (text, lease) in [
            ("put_afx_pair 4", None),
            ("put_afx_pair 5", Some(token.clone())),
            ("put_afx_channel 4", Some(token.clone())),
            ("get_settings 5", Some(token.clone())),
            ("set_settings 5 {}", Some(token.clone())),
            ("ping", Some(token.clone())),
            ("get_afx_channel", Some(token.clone())),
            ("get_daw_mode", None),
            ("load_session anything", None),
            ("set_settings 4 [] garbage", Some(token.clone())),
        ] {
            assert!(stock(&mut pool, text, lease).is_err(), "{text}");
            assert_eq!(pool.snapshot(), before);
        }
        pool.apply(Command::Release {
            lease: token.clone(),
        })
        .unwrap();
        let _new = allocate(&mut pool, Kind::Stereo);
        let before = pool.snapshot();
        assert!(stock(&mut pool, "put_afx_pair 4", Some(token)).is_err());
        assert_eq!(pool.snapshot(), before);
    }

    #[test]
    fn stock_control_rejects_stale_epochs_bad_hex_event_and_length_before_allocation() {
        let mut pool = attached();
        let frame = wire::encode_control_reply(b"get_afx_channel").unwrap();
        let before = pool.snapshot();
        let mut event = frame.clone();
        event[4] = 64;
        for (epoch, raw) in [
            ("1".into(), hex::encode(&frame)),
            (pool.epoch.clone().unwrap(), "zz".into()),
            (pool.epoch.clone().unwrap(), hex::encode(event)),
            (
                pool.epoch.clone().unwrap(),
                hex::encode(&frame[..frame.len() - 1]),
            ),
            (
                pool.epoch.clone().unwrap(),
                "00".repeat(wire::MAX_PAYLOAD_BYTES + wire::HEADER_BYTES + 1),
            ),
        ] {
            assert!(pool
                .apply(Command::StockControl {
                    epoch,
                    frame_hex: raw,
                    lease: None
                })
                .is_err());
            assert_eq!(pool.snapshot(), before);
        }
        pool.apply(Command::Attach { epoch: "1".into() }).unwrap();
        assert!(pool
            .apply(Command::StockControl {
                epoch: "18446744073709551615".into(),
                frame_hex: hex::encode(frame),
                lease: None
            })
            .is_err());
        assert!(pool.leases.is_empty());
    }

    #[test]
    fn inactive_and_null_mementos_are_no_ops_without_erasing_saved_state() {
        let mut pool = attached();
        let token = allocate(&mut pool, Kind::Mono);
        pool.apply(Command::Restore {
            lease: token.clone(),
            memento: memo(),
        })
        .unwrap();
        let before = pool.snapshot();
        for memento in [Value::Null, json!([]), json!({})] {
            let result = pool
                .apply(Command::Restore {
                    lease: token.clone(),
                    memento,
                })
                .unwrap();
            assert_eq!(result["no_op"], true);
            assert_eq!(pool.snapshot(), before);
        }
        let stale = Token {
            epoch: "1".into(),
            id: token.id,
        };
        assert!(pool
            .apply(Command::Restore {
                lease: stale,
                memento: Value::Null
            })
            .is_err());
        assert_eq!(pool.snapshot(), before);
    }

    #[test]
    fn scenario_is_bounded_strict_and_never_accepts_hardware_flags_or_lossy_epoch_numbers() {
        assert!(matches!(
            replay(&vec![b' '; MAX_SCENARIO_BYTES + 1]),
            Err(ReplayError::TooLarge)
        ));
        assert!(matches!(
            replay(br#"{"version":2,"commands":[{"op":"snapshot"}]}"#),
            Err(ReplayError::Version)
        ));
        assert!(matches!(
            replay(br#"{"version":1,"commands":[]}"#),
            Err(ReplayError::CommandCount)
        ));
        let oversized =
            json!({"version":1,"commands":vec![json!({"op":"snapshot"});MAX_COMMANDS+1]});
        assert!(matches!(
            replay(&serde_json::to_vec(&oversized).unwrap()),
            Err(ReplayError::CommandCount)
        ));
        for command in [
            json!({"op":"attach","epoch":9007199254740993u64}),
            json!({"op":"allocate","kind":"mono","hardware":true}),
            json!({"op":"get_daw_mode"}),
        ] {
            assert!(replay(
                &serde_json::to_vec(&json!({"version":1,"commands":[command]})).unwrap()
            )
            .is_err());
        }
        for value in ["0", "01", "+1", "-1", "18446744073709551616"] {
            assert!(epoch(value).is_err());
        }
        let result = replay(br#"{"version":1,"commands":[{"op":"allocate","kind":"mono"},{"op":"attach","epoch":"1"},{"op":"allocate","kind":"mono"}]}"#).unwrap();
        assert_eq!(result["command_errors"], 1);
        assert_eq!(result["results"][2]["result"]["lease"]["master_strip"], 4);
        assert_eq!(result["hardware_io"], false);
        assert_eq!(result["daw_mode_gets_enabled"], false);
    }
}
