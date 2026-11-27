//! Offline client broker and candidate handshake policy, not a stock plugin host.
//! Client/ticket identities are trusted local simulation context, absent from
//! stock FIFO frames. No authentication or live interoperability is implied.
use super::{
    metadata, wire, Command as PoolCommand, Pool, ReplayError, Token, MAX_COMMANDS,
    MAX_SCENARIO_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const MAX_CLIENTS: usize = 32;
const REQUEST_TIMEOUT_MS: u64 = 2000;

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
    Open {
        epoch: String,
        label: String,
        #[serde(default)]
        handshake: Handshake,
    },
    Request {
        client: ClientToken,
        endpoint: Endpoint,
        frame_hex: String,
    },
    Reply {
        ticket: Ticket,
        frame_hex: String,
    },
    Disconnect {
        client: ClientToken,
    },
    Advance {
        milliseconds: u64,
    },
    Snapshot,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ClientToken {
    epoch: String,
    id: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Ticket {
    epoch: String,
    client_id: u64,
    operation_id: u64,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Endpoint {
    Control,
    Tunnel,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    NeedsControlPing,
    ControlReady,
    NeedsTunnelPing,
    NeedsStockMetadata,
    Active,
}

/// Explicit offline policy selection. The guarded candidate remains the default
/// for old scenarios; stock 1.2.1 startup has no per-strip tunnel probe.
#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Handshake {
    #[default]
    GuardedTunnel,
    #[serde(rename = "stock_plugin_1_2_1")]
    StockPlugin1_2_1,
}

impl Handshake {
    fn is_guarded(&self) -> bool {
        *self == Self::GuardedTunnel
    }
}

#[derive(Clone, Serialize)]
struct Client {
    token: ClientToken,
    label: String,
    phase: Phase,
    lease: Option<Token>,
    confirmed_metadata: BTreeSet<metadata::Kind>,
    #[serde(skip_serializing_if = "Handshake::is_guarded")]
    handshake: Handshake,
}

impl Client {
    fn update_stock_readiness(&mut self) {
        if self.handshake == Handshake::StockPlugin1_2_1
            && self.lease.is_some()
            && self.confirmed_metadata.contains(&metadata::Kind::SplitInfo)
            && self
                .confirmed_metadata
                .contains(&metadata::Kind::AllParameters)
        {
            self.phase = Phase::Active;
        }
    }
}

#[derive(Serialize)]
struct Owner {
    client: ClientToken,
    orphaned: bool,
}

struct Pending {
    ticket: Ticket,
    deadline_ms: u64,
    after: Client,
    staged_pool: Pool,
    expected: Vec<u8>,
    json_reply: bool,
    allow_refusal: bool,
    mutating: bool,
    reply_limit: usize,
}

#[derive(Default)]
struct Broker {
    pool: Pool,
    clients: BTreeMap<u64, Client>,
    owners: BTreeMap<u64, Owner>,
    pending: Option<Pending>,
    quarantine: Option<Value>,
    now_ms: u64,
    client_seq: u64,
    operation_seq: u64,
}

fn frame(hexadecimal: &str, limit: usize) -> Result<Vec<u8>, String> {
    if hexadecimal.len() > (wire::HEADER_BYTES + limit) * 2 {
        return Err("frame exceeds the endpoint's offline payload limit".into());
    }
    hex::decode(hexadecimal).map_err(|_| "frame must be exact hexadecimal bytes".into())
}

impl Broker {
    fn client(&self, token: &ClientToken) -> Result<&Client, String> {
        if self.pool.epoch.as_deref() != Some(&token.epoch) {
            return Err("stale or disconnected client epoch".into());
        }
        self.clients
            .get(&token.id)
            .filter(|c| c.token == *token)
            .ok_or_else(|| "unknown or disconnected client session".into())
    }

    fn known_lease<'a>(&self, client: &'a Client) -> Result<&'a Token, String> {
        let lease = client
            .lease
            .as_ref()
            .ok_or("client has no confirmed simulated lease")?;
        let owner = self
            .owners
            .get(&lease.id)
            .ok_or("lease has no owner binding")?;
        if owner.client != client.token || owner.orphaned {
            return Err("lease is owned by another session or quarantined".into());
        }
        self.pool.lease(lease)?;
        Ok(lease)
    }

    fn snapshot(&self) -> Value {
        let owners: Vec<_> = self.owners.iter().map(|(id, owner)| {
            json!({"lease_id":id, "owner":owner, "strips":self.pool.leases.get(id).map(|l| &l.strip_ids)})
        }).collect();
        json!({"pool":self.pool.snapshot(), "clients":self.clients.values().collect::<Vec<_>>(),
            "owners":owners, "now_ms":self.now_ms, "quarantine":self.quarantine,
            "pending":self.pending.as_ref().map(|p| json!({"ticket":p.ticket,"deadline_ms":p.deadline_ms,"mutating":p.mutating})),
            "requests_permitted":self.pool.epoch.is_some() && self.quarantine.is_none() && self.pending.is_none(),
            "live_channel_availability":"unknown"})
    }

    fn quarantine(&mut self, pending: Pending, reason: &str) -> Value {
        let possible_strips = pending
            .after
            .lease
            .as_ref()
            .and_then(|t| pending.staged_pool.leases.get(&t.id))
            .map(|l| &l.strip_ids);
        let value = json!({"reason":reason,"ticket":pending.ticket,"mutating_request":pending.mutating,
            "possible_simulated_strips":possible_strips,"recovery":"fresh epoch required; no channel reclamation"});
        self.quarantine = Some(value.clone());
        value
    }

    fn request(
        &mut self,
        token: ClientToken,
        endpoint: Endpoint,
        hexadecimal: String,
    ) -> Result<Value, String> {
        let before = self.client(&token)?.clone();
        if self.quarantine.is_some() {
            return Err("broker quarantined; a fresh epoch is required".into());
        }
        if self.pending.is_some() {
            return Err(
                "one request is already pending; shared control replies have no request ID".into(),
            );
        }
        let raw = frame(&hexadecimal, wire::MAX_PAYLOAD_BYTES)?;
        let mut reply_limit = wire::MAX_PAYLOAD_BYTES;
        let mut staged_pool = self.pool.clone();
        let mut after = before.clone();
        let (expected, json_reply, allow_refusal, mutating) = match endpoint {
            Endpoint::Tunnel => {
                wire::decode_tunnel_ping_frame(&raw).map_err(|e| e.to_string())?;
                self.known_lease(&before)?;
                if !matches!(before.phase, Phase::NeedsTunnelPing | Phase::Active) {
                    return Err("tunnel ping requires an allocated lease".into());
                }
                after.phase = Phase::Active;
                (vec![1], false, false, false)
            }
            Endpoint::Control => {
                let command = wire::decode_control_frame(&raw).map_err(|e| e.to_string())?;
                reply_limit = command.reply_limit();
                let mut lease = None;
                match &command {
                    wire::StockCommand::Ping => {
                        if before.phase == Phase::NeedsControlPing {
                            after.phase = Phase::ControlReady;
                        }
                    }
                    wire::StockCommand::GetAfxChannel { .. }
                    | wire::StockCommand::GetAfxPair { .. } => {
                        if before.phase != Phase::ControlReady || before.lease.is_some() {
                            return Err("allocation requires a confirmed control ping and no existing lease".into());
                        }
                        after.phase = match after.handshake {
                            Handshake::GuardedTunnel => Phase::NeedsTunnelPing,
                            Handshake::StockPlugin1_2_1 => Phase::NeedsStockMetadata,
                        };
                    }
                    wire::StockCommand::PutAfxChannel { .. }
                    | wire::StockCommand::PutAfxPair { .. } => {
                        lease = Some(self.known_lease(&before)?.clone());
                        after.lease = None;
                        after.phase = Phase::ControlReady;
                    }
                    wire::StockCommand::GetSettings { .. }
                    | wire::StockCommand::SetSettings { .. } => {
                        if before.phase != Phase::Active {
                            return Err(match before.handshake {
                                Handshake::GuardedTunnel => {
                                    "settings require a confirmed tunnel ping"
                                }
                                Handshake::StockPlugin1_2_1 => {
                                    "settings require confirmed split and parameter metadata"
                                }
                            }
                            .into());
                        }
                        lease = Some(self.known_lease(&before)?.clone());
                    }
                    wire::StockCommand::Close => {
                        if before.phase == Phase::NeedsControlPing {
                            return Err("control ping required first".into());
                        }
                    }
                    wire::StockCommand::GetSplitInfo
                    | wire::StockCommand::GetAllParameters
                    | wire::StockCommand::GetDialogConf => {
                        if before.phase == Phase::NeedsControlPing {
                            return Err("control ping required before metadata".into());
                        }
                        after
                            .confirmed_metadata
                            .insert(metadata::kind(&command).expect("metadata command"));
                    }
                }
                let result = staged_pool.stock_control(&token.epoch, &hexadecimal, lease)?;
                if matches!(
                    command,
                    wire::StockCommand::GetAfxChannel { .. }
                        | wire::StockCommand::GetAfxPair { .. }
                ) {
                    after.lease = Some(
                        serde_json::from_value(result["simulated"]["lease"]["token"].clone())
                            .map_err(|e| e.to_string())?,
                    );
                }
                after.update_stock_readiness();
                let payload = hex::decode(
                    result["reply_payload_hex"]
                        .as_str()
                        .expect("internal reply hex"),
                )
                .expect("internal hex");
                let json_reply = matches!(
                    command,
                    wire::StockCommand::GetSettings { .. }
                        | wire::StockCommand::GetSplitInfo
                        | wire::StockCommand::GetAllParameters
                );
                let allow_refusal = !matches!(
                    command,
                    wire::StockCommand::Ping
                        | wire::StockCommand::Close
                        | wire::StockCommand::GetSplitInfo
                        | wire::StockCommand::GetAllParameters
                        | wire::StockCommand::GetDialogConf
                );
                let mutating = matches!(
                    command,
                    wire::StockCommand::GetAfxChannel { .. }
                        | wire::StockCommand::GetAfxPair { .. }
                        | wire::StockCommand::PutAfxChannel { .. }
                        | wire::StockCommand::PutAfxPair { .. }
                        | wire::StockCommand::SetSettings { .. }
                );
                (payload, json_reply, allow_refusal, mutating)
            }
        };
        let id = self
            .operation_seq
            .checked_add(1)
            .ok_or("request sequence exhausted")?;
        let deadline = self
            .now_ms
            .checked_add(REQUEST_TIMEOUT_MS)
            .ok_or("clock exhausted")?;
        let ticket = Ticket {
            epoch: token.epoch.clone(),
            client_id: token.id,
            operation_id: id,
        };
        let descriptor = if endpoint == Endpoint::Tunnel {
            let lease = self.pool.lease(self.known_lease(&before)?)?;
            json!({"master_strip":lease.master_strip,
                "input_path":format!("/tmp/ANTELOPE_EVENT_IN_PIPE{}",lease.master_strip),
                "output_path":format!("/tmp/ANTELOPE_EVENT_OUT_PIPE{}",lease.master_strip)})
        } else {
            json!({"input_path":"/tmp/ANTELOPE_CONTROL_PIPE_IN","output_path":"/tmp/ANTELOPE_CONTROL_PIPE_OUT"})
        };
        let reply =
            wire::encode_reply_with_limit(&expected, reply_limit).map_err(|e| e.to_string())?;
        self.operation_seq = id;
        self.pending = Some(Pending {
            ticket: ticket.clone(),
            deadline_ms: deadline,
            after,
            staged_pool,
            expected,
            json_reply,
            allow_refusal,
            mutating,
            reply_limit,
        });
        Ok(
            json!({"ticket":ticket,"deadline_ms":deadline,"endpoint":endpoint,"descriptor":descriptor,
            "synthetic_reply_frame_hex":hex::encode(reply),"state_committed":false,"transport_io":false}),
        )
    }

    fn reply(&mut self, ticket: Ticket, hexadecimal: String) -> Result<Value, String> {
        let pending = self
            .pending
            .as_ref()
            .ok_or("no pending request; stale replies cannot acquire ownership")?;
        if pending.ticket != ticket {
            return Err("reply ticket does not match the pending client and operation".into());
        }
        let token = ClientToken {
            epoch: ticket.epoch.clone(),
            id: ticket.client_id,
        };
        self.client(&token)?;
        let payload = frame(&hexadecimal, pending.reply_limit).and_then(|raw| {
            wire::decode_payload_with_limit(&raw, wire::CONTROL_EVENT, pending.reply_limit)
                .map(|p| p.to_vec())
                .map_err(|e| e.to_string())
        });
        let matches = payload.as_ref().is_ok_and(|p| {
            if pending.json_reply {
                serde_json::from_slice::<Value>(p)
                    .ok()
                    .zip(serde_json::from_slice::<Value>(&pending.expected).ok())
                    .is_some_and(|(a, b)| a == b)
            } else {
                *p == pending.expected
            }
        });
        let refused =
            pending.allow_refusal && payload.as_ref().is_ok_and(|p| p.as_slice() == [255]);
        let pending = self.pending.take().expect("checked pending request");
        if refused {
            return Ok(json!({"accepted":false,"refused":true,"state_committed":false}));
        }
        if !matches {
            let quarantine = self.quarantine(
                pending,
                "malformed or unexpected reply; shared frames cannot establish origin",
            );
            return Ok(json!({"accepted":false,"quarantine":quarantine,"state_committed":false}));
        }
        let before = self.clients.get(&token.id).expect("validated client");
        if before.lease != pending.after.lease {
            if let Some(old) = &before.lease {
                self.owners.remove(&old.id);
            }
            if let Some(new) = &pending.after.lease {
                self.owners.insert(
                    new.id,
                    Owner {
                        client: token.clone(),
                        orphaned: false,
                    },
                );
            }
        }
        self.pool = pending.staged_pool;
        self.clients.insert(token.id, pending.after);
        Ok(json!({"accepted":true,"state_committed":true,"hardware_applied":false}))
    }

    fn apply(&mut self, command: Command) -> Result<Value, String> {
        match command {
            Command::StockMetadata {
                epoch,
                featured_slots,
            } => {
                if !self.clients.is_empty() || self.pending.is_some() || self.quarantine.is_some() {
                    return Err("stock metadata must be selected before opening any clients".into());
                }
                self.pool.apply(PoolCommand::StockMetadata {
                    epoch,
                    featured_slots,
                })
            }
            Command::MetadataFixture { epoch, fixture } => {
                if !self.clients.is_empty() || self.pending.is_some() || self.quarantine.is_some() {
                    return Err(
                        "metadata fixtures must be loaded before opening any clients".into(),
                    );
                }
                self.pool
                    .apply(PoolCommand::MetadataFixture { epoch, fixture })
            }
            Command::Attach { epoch } => {
                let changed = self.pool.epoch.as_ref() != Some(&epoch);
                let result = self.pool.apply(PoolCommand::Attach { epoch })?;
                if changed {
                    self.clients.clear();
                    self.owners.clear();
                    self.pending = None;
                    self.quarantine = None;
                }
                Ok(result)
            }
            Command::Detach { epoch } => {
                let result = self.pool.apply(PoolCommand::Detach { epoch })?;
                self.clients.clear();
                self.owners.clear();
                self.pending = None;
                self.quarantine = None;
                Ok(result)
            }
            Command::Open {
                epoch,
                label,
                handshake,
            } => {
                if self.pool.epoch.as_ref() != Some(&epoch) {
                    return Err("stale or disconnected open epoch".into());
                }
                if self.clients.len() >= MAX_CLIENTS {
                    return Err("offline active-client limit reached".into());
                }
                if label.trim().is_empty() || label.len() > 128 {
                    return Err("client label must be nonblank and at most 128 bytes".into());
                }
                let id = self
                    .client_seq
                    .checked_add(1)
                    .ok_or("client sequence exhausted")?;
                let token = ClientToken { epoch, id };
                self.clients.insert(
                    id,
                    Client {
                        token: token.clone(),
                        label,
                        phase: Phase::NeedsControlPing,
                        lease: None,
                        confirmed_metadata: BTreeSet::new(),
                        handshake,
                    },
                );
                self.client_seq = id;
                Ok(
                    json!({"client":token,"identity_origin":"local simulation context; not a stock wire identity"}),
                )
            }
            Command::Request {
                client,
                endpoint,
                frame_hex,
            } => self.request(client, endpoint, frame_hex),
            Command::Reply { ticket, frame_hex } => self.reply(ticket, frame_hex),
            Command::Disconnect { client } => {
                let record = self.client(&client)?.clone();
                let quarantined = self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.ticket.client_id == client.id);
                if quarantined {
                    let pending = self.pending.take().expect("matched pending");
                    self.quarantine(pending, "client disconnected with an outstanding reply");
                }
                if let Some(lease) = record.lease {
                    self.owners
                        .get_mut(&lease.id)
                        .expect("owned lease")
                        .orphaned = true;
                }
                self.clients.remove(&client.id);
                Ok(
                    json!({"client_closed":true,"channels_reclaimed":false,"broker_quarantined":quarantined}),
                )
            }
            Command::Advance { milliseconds } => {
                if milliseconds > 60000 {
                    return Err("one virtual clock advance is limited to 60000 ms".into());
                }
                let now = self
                    .now_ms
                    .checked_add(milliseconds)
                    .ok_or("virtual clock exhausted")?;
                self.now_ms = now;
                let expired = self.pending.as_ref().is_some_and(|p| now >= p.deadline_ms);
                if expired {
                    let pending = self.pending.take().expect("expired pending");
                    self.quarantine(
                        pending,
                        "request deadline expired; late replies cannot be attributed safely",
                    );
                }
                Ok(json!({"now_ms":now,"request_expired":expired,"channels_reclaimed":false}))
            }
            Command::Snapshot => Ok(self.snapshot()),
        }
    }
}

/// Bounded offline candidate handshake and ownership replay. Request staging
/// never commits allocations/settings before an accepted synthetic reply.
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
    let mut model = Broker::default();
    let mut errors = 0;
    let results: Vec<_> = scenario
        .commands
        .into_iter()
        .enumerate()
        .map(|(index, command)| match model.apply(command) {
            Ok(result) => json!({"index":index,"ok":true,"result":result}),
            Err(error) => {
                errors += 1;
                json!({"index":index,"ok":false,"error":error})
            }
        })
        .collect();
    Ok(
        json!({"version":1,"mode":"offline_afx2daw_client_handshake_simulation",
        "hardware_io":false,"hardware_writes_enabled":false,"daw_mode_gets_enabled":false,
        "stock_plugin_interoperability_verified":false,"live_client_ownership":"unknown","license_availability":"unknown",
        "local_policy":{"request_timeout_ms":REQUEST_TIMEOUT_MS,"max_active_clients":MAX_CLIENTS,"reply_tickets_are_not_stock_wire_fields":true},
        "command_errors":errors,"results":results,"final_state":model.snapshot()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    const EPOCH: &str = "18446744073709551615";
    fn attached() -> Broker {
        let mut m = Broker::default();
        m.apply(Command::Attach {
            epoch: EPOCH.into(),
        })
        .unwrap();
        m
    }
    fn open(m: &mut Broker, label: &str) -> ClientToken {
        let result = m
            .apply(Command::Open {
                epoch: m.pool.epoch.clone().unwrap(),
                label: label.into(),
                handshake: Handshake::GuardedTunnel,
            })
            .unwrap();
        serde_json::from_value(result["client"].clone()).unwrap()
    }
    fn framed(text: &str, event: u8) -> String {
        let mut raw = wire::encode_control_reply(text.as_bytes()).unwrap();
        raw[4] = event;
        hex::encode(raw)
    }
    fn request(m: &mut Broker, client: &ClientToken, text: &str) -> Ticket {
        let result = m
            .request(client.clone(), Endpoint::Control, framed(text, 4))
            .unwrap();
        serde_json::from_value(result["ticket"].clone()).unwrap()
    }
    fn accept(m: &mut Broker, ticket: Ticket) {
        let pending = m.pending.as_ref().unwrap();
        let raw = wire::encode_reply_with_limit(&pending.expected, pending.reply_limit).unwrap();
        assert_eq!(m.reply(ticket, hex::encode(raw)).unwrap()["accepted"], true);
    }

    fn with_metadata() -> Broker {
        let mut model = attached();
        model.apply(Command::MetadataFixture {
            epoch: EPOCH.into(),
            fixture: serde_json::from_value(json!({"origin":"synthetic_offline",
                "split_info":{"comp_size":16,"comp_point":16,"afx_size":36,"afx_point":4},
                "dialog_refresh":255,"parameters":[
                    {"name":"Example#0#Gain#0","index":0,"min_value":-12.0,"max_value":12.0,"initial_value":0.5,"value":0.25},
                    {"name":"Change","index":1,"min_value":1.0,"max_value":100.0,"initial_value":0.001,"value":0.001}]})).unwrap(),
        }).unwrap();
        model
    }

    #[test]
    fn metadata_commits_only_matching_replies_without_substituting_for_tunnel_probe() {
        let mut model = with_metadata();
        let client = open(&mut model, "metadata");
        assert!(model
            .request(
                client.clone(),
                Endpoint::Control,
                framed("get_split_info", 4)
            )
            .is_err());
        control_ready(&mut model, &client);
        let ticket = request(&mut model, &client, "get_afx_pair posix");
        accept(&mut model, ticket);
        let lease = model.client(&client).unwrap().lease.clone();
        let ticket = request(&mut model, &client, "get_split_info");
        assert!(!model.pending.as_ref().unwrap().mutating);
        assert!(model.client(&client).unwrap().confirmed_metadata.is_empty());
        let payload: Value =
            serde_json::from_slice(&model.pending.as_ref().unwrap().expected).unwrap();
        let reply =
            wire::encode_control_reply(serde_json::to_string_pretty(&payload).unwrap().as_bytes())
                .unwrap();
        assert_eq!(
            model.reply(ticket, hex::encode(reply)).unwrap()["accepted"],
            true
        );
        assert!(model
            .client(&client)
            .unwrap()
            .confirmed_metadata
            .contains(&metadata::Kind::SplitInfo));
        let ticket = request(&mut model, &client, "get_all_parameters");
        accept(&mut model, ticket);
        let ticket = request(&mut model, &client, "get_dialog_conf");
        // A dialog refresh byte of ff is valid data, not allocation refusal.
        assert_eq!(model.pending.as_ref().unwrap().expected, [255]);
        accept(&mut model, ticket);
        assert!(model.client(&client).unwrap().phase == Phase::NeedsTunnelPing);
        assert_eq!(model.client(&client).unwrap().lease, lease);
        assert_eq!(model.client(&client).unwrap().confirmed_metadata.len(), 3);
        assert!(model
            .request(client, Endpoint::Control, framed("set_settings 4 {}", 4))
            .is_err());
    }

    #[test]
    fn metadata_fixture_is_immutable_before_clients_and_clears_on_a_new_epoch() {
        let mut model = with_metadata();
        let fixture = model.pool.metadata.clone().unwrap();
        assert!(model
            .apply(Command::MetadataFixture {
                epoch: "1".into(),
                fixture: fixture.clone()
            })
            .is_err());
        assert!(model
            .apply(Command::MetadataFixture {
                epoch: EPOCH.into(),
                fixture: fixture.clone()
            })
            .is_err());
        model
            .apply(Command::Attach {
                epoch: EPOCH.into(),
            })
            .unwrap();
        assert!(model.pool.metadata.is_some());
        model
            .apply(Command::Attach {
                epoch: "9007199254740993".into(),
            })
            .unwrap();
        assert!(model.pool.metadata.is_none());
        let client = open(&mut model, "new epoch");
        control_ready(&mut model, &client);
        assert!(model
            .request(client, Endpoint::Control, framed("get_split_info", 4))
            .unwrap_err()
            .contains("fixture required"));
        assert!(model.pending.is_none());
        assert!(model
            .apply(Command::MetadataFixture {
                epoch: "9007199254740993".into(),
                fixture
            })
            .is_err());
    }

    #[test]
    fn bad_metadata_and_metadata_timeouts_quarantine_without_committing_readiness() {
        let mut model = with_metadata();
        let client = open(&mut model, "bad metadata");
        control_ready(&mut model, &client);
        let ticket = request(&mut model, &client, "get_split_info");
        let reply = framed(
            "{\"comp_size\":16,\"comp_point\":16,\"afx_size\":36,\"afx_point\":5}",
            4,
        );
        assert_eq!(model.reply(ticket, reply).unwrap()["accepted"], false);
        assert!(model.quarantine.is_some());
        assert!(model.client(&client).unwrap().confirmed_metadata.is_empty());
        let mut model = with_metadata();
        let client = open(&mut model, "metadata timeout");
        control_ready(&mut model, &client);
        let ticket = request(&mut model, &client, "get_afx_pair posix");
        accept(&mut model, ticket);
        request(&mut model, &client, "get_all_parameters");
        model
            .apply(Command::Advance {
                milliseconds: REQUEST_TIMEOUT_MS,
            })
            .unwrap();
        assert!(model.quarantine.is_some());
        assert_eq!(model.pool.leases.len(), 1);
        assert!(model.client(&client).unwrap().confirmed_metadata.is_empty());
    }

    #[test]
    fn only_catalog_replies_have_the_larger_bound_and_metadata_errors_stay_uncommitted() {
        let mut model = with_metadata();
        let mut value = serde_json::to_value(model.pool.metadata.as_ref().unwrap()).unwrap();
        let template = value["parameters"][0].clone();
        let sentinel = value["parameters"][1].clone();
        let mut parameters = Vec::new();
        for index in 0..700 {
            let mut parameter = template.clone();
            parameter["index"] = json!(index);
            parameter["name"] = json!(format!("Example#0#Parameter{index}#{index}"));
            parameters.push(parameter);
        }
        let mut last = sentinel;
        last["index"] = json!(700);
        parameters.push(last);
        value["parameters"] = json!(parameters);
        let fixture: metadata::Fixture = serde_json::from_value(value).unwrap();
        fixture.validate().unwrap();
        model.pool.metadata = Some(fixture);
        let client = open(&mut model, "large catalog");
        control_ready(&mut model, &client);
        let ticket = request(&mut model, &client, "get_all_parameters");
        assert!(model.pending.as_ref().unwrap().expected.len() > wire::MAX_PAYLOAD_BYTES);
        accept(&mut model, ticket);
        assert!(model
            .client(&client)
            .unwrap()
            .confirmed_metadata
            .contains(&metadata::Kind::AllParameters));
        let ticket = request(&mut model, &client, "get_split_info");
        let oversized = wire::encode_reply_with_limit(
            &vec![b' '; wire::MAX_PAYLOAD_BYTES + 1],
            metadata::MAX_CATALOG_BYTES,
        )
        .unwrap();
        assert_eq!(
            model.reply(ticket, hex::encode(oversized)).unwrap()["accepted"],
            false
        );
        assert!(!model
            .client(&client)
            .unwrap()
            .confirmed_metadata
            .contains(&metadata::Kind::SplitInfo));
    }
    fn control_ready(m: &mut Broker, client: &ClientToken) {
        let ticket = request(m, client, "ping");
        accept(m, ticket);
    }
    fn active(m: &mut Broker, client: &ClientToken, pair: bool) {
        control_ready(m, client);
        let ticket = request(
            m,
            client,
            if pair {
                "get_afx_pair posix"
            } else {
                "get_afx_channel"
            },
        );
        accept(m, ticket);
        let result = m
            .request(
                client.clone(),
                Endpoint::Tunnel,
                framed("{\"command\":\"ping\"}", 64),
            )
            .unwrap();
        accept(m, serde_json::from_value(result["ticket"].clone()).unwrap());
    }

    #[test]
    fn ownership_requires_both_probes_and_allocation_reply_before_commit() {
        let mut m = attached();
        let a = open(&mut m, "plugin");
        assert!(m
            .request(a.clone(), Endpoint::Control, framed("get_afx_channel", 4))
            .is_err());
        control_ready(&mut m, &a);
        let ticket = request(&mut m, &a, "get_afx_pair posix");
        assert!(m.pool.leases.is_empty());
        assert!(m.owners.is_empty());
        accept(&mut m, ticket);
        assert_eq!(m.owners[&1].client, a);
        assert_eq!(m.snapshot()["clients"][0]["phase"], "needs_tunnel_ping");
        assert!(m
            .request(
                a.clone(),
                Endpoint::Control,
                framed("set_settings 4 {\"effects\":[]}", 4)
            )
            .is_err());
        let ticket = request(&mut m, &a, "ping");
        accept(&mut m, ticket);
        assert_eq!(m.snapshot()["clients"][0]["phase"], "needs_tunnel_ping");
        let result = m
            .request(
                a.clone(),
                Endpoint::Tunnel,
                framed("{\"command\":\"ping\"}", 64),
            )
            .unwrap();
        assert_eq!(
            result["descriptor"]["input_path"],
            "/tmp/ANTELOPE_EVENT_IN_PIPE4"
        );
        accept(
            &mut m,
            serde_json::from_value(result["ticket"].clone()).unwrap(),
        );
        assert_eq!(m.snapshot()["clients"][0]["phase"], "active");
    }

    #[test]
    fn shared_bus_serializes_requests_and_rejects_wrong_client_or_old_ticket() {
        let mut m = attached();
        let a = open(&mut m, "same");
        let b = open(&mut m, "same");
        assert_ne!(a, b);
        let ticket = request(&mut m, &a, "ping");
        let before = m.snapshot();
        assert!(m
            .request(b.clone(), Endpoint::Control, framed("ping", 4))
            .is_err());
        let wrong = Ticket {
            client_id: b.id,
            ..ticket.clone()
        };
        assert!(m.reply(wrong, "010000000401".into()).is_err());
        assert_eq!(m.snapshot(), before);
        accept(&mut m, ticket.clone());
        let _new = request(&mut m, &b, "ping");
        let before = m.snapshot();
        assert!(m.reply(ticket, "010000000401".into()).is_err());
        assert_eq!(m.snapshot(), before);
    }

    #[test]
    fn clients_cannot_read_write_or_release_each_others_strips() {
        let mut m = attached();
        let a = open(&mut m, "A");
        let b = open(&mut m, "B");
        active(&mut m, &a, true);
        active(&mut m, &b, false);
        assert_eq!(m.pool.leases[&1].strip_ids, [4, 5]);
        assert_eq!(m.pool.leases[&2].strip_ids, [6]);
        let before = m.snapshot();
        for text in [
            "get_settings 4",
            "set_settings 4 {}",
            "put_afx_pair 4",
            "put_afx_channel 4",
        ] {
            assert!(m
                .request(b.clone(), Endpoint::Control, framed(text, 4))
                .is_err());
            assert_eq!(m.snapshot(), before);
        }
        let t = request(&mut m, &a, "put_afx_pair 4");
        accept(&mut m, t);
        assert!(m.pool.leases.contains_key(&2));
        assert_eq!(m.owners[&2].client, b);
    }

    #[test]
    fn settings_commit_only_after_ack_and_reads_compare_json_values() {
        let mut m = attached();
        let a = open(&mut m, "A");
        active(&mut m, &a, false);
        let ticket = request(
            &mut m,
            &a,
            "set_settings 4 {\"effects\":[], \"VERSION\":\"opaque\"}",
        );
        assert!(m.pool.leases[&1].memento.is_none());
        accept(&mut m, ticket);
        let ticket = request(&mut m, &a, "get_settings 4");
        let pretty = b"{\n  \"VERSION\": \"opaque\", \"effects\": []\n}";
        assert_eq!(
            m.reply(
                ticket,
                hex::encode(wire::encode_control_reply(pretty).unwrap())
            )
            .unwrap()["accepted"],
            true
        );
        let old = m.pool.leases[&1].memento.clone();
        let t = request(&mut m, &a, "set_settings 4 []");
        accept(&mut m, t);
        assert_eq!(m.pool.leases[&1].memento, old);
    }

    #[test]
    fn explicit_refusal_never_commits_staged_allocation() {
        let mut m = attached();
        let a = open(&mut m, "A");
        control_ready(&mut m, &a);
        let ticket = request(&mut m, &a, "get_afx_pair");
        let result = m.reply(ticket, "0100000004ff".into()).unwrap();
        assert_eq!(result["refused"], true);
        assert!(m.pool.leases.is_empty());
        assert!(m.owners.is_empty());
        assert_eq!(m.snapshot()["clients"][0]["phase"], "control_ready");
        assert!(m.quarantine.is_none());
    }

    #[test]
    fn deadline_quarantines_without_freeing_lease_or_accepting_late_release() {
        let mut m = attached();
        let a = open(&mut m, "A");
        active(&mut m, &a, true);
        let ticket = request(&mut m, &a, "put_afx_pair 4");
        m.apply(Command::Advance { milliseconds: 1999 }).unwrap();
        assert!(m.pending.is_some());
        m.apply(Command::Advance { milliseconds: 1 }).unwrap();
        assert!(m.quarantine.is_some());
        assert_eq!(m.pool.leases[&1].strip_ids, [4, 5]);
        assert!(m.owners.contains_key(&1));
        assert!(m.reply(ticket, "010000000404".into()).is_err());
        assert!(m
            .request(a.clone(), Endpoint::Control, framed("ping", 4))
            .is_err());
        m.apply(Command::Attach {
            epoch: EPOCH.into(),
        })
        .unwrap();
        assert!(m.quarantine.is_some());
        m.apply(Command::Attach {
            epoch: "9007199254740993".into(),
        })
        .unwrap();
        assert!(m.quarantine.is_none());
        assert!(m.owners.is_empty());
        assert!(m.clients.is_empty());
        assert!(m.client(&a).is_err());
    }

    #[test]
    fn missing_probe_reply_and_malformed_reply_do_not_create_readiness() {
        let mut m = attached();
        let a = open(&mut m, "A");
        let t = request(&mut m, &a, "ping");
        let result = m.reply(t, "010000004001".into()).unwrap();
        assert_eq!(result["accepted"], false);
        assert!(m.quarantine.is_some());
        assert_eq!(m.snapshot()["clients"][0]["phase"], "needs_control_ping");
        assert!(m.pool.leases.is_empty());
        let mut m = attached();
        let a = open(&mut m, "A");
        let _t = request(&mut m, &a, "ping");
        m.apply(Command::Advance { milliseconds: 2000 }).unwrap();
        assert!(m.quarantine.is_some());
    }

    #[test]
    fn disconnect_leaves_orphaned_channels_reserved_and_labels_cannot_reclaim_them() {
        let mut m = attached();
        let a = open(&mut m, "same");
        active(&mut m, &a, true);
        m.apply(Command::Disconnect { client: a.clone() }).unwrap();
        assert!(m.owners[&1].orphaned);
        assert!(m.pool.leases.contains_key(&1));
        assert!(m.client(&a).is_err());
        let b = open(&mut m, "same");
        assert_ne!(a, b);
        active(&mut m, &b, false);
        assert_eq!(m.pool.leases[&2].master_strip, 6);
        assert!(m
            .request(b.clone(), Endpoint::Control, framed("put_afx_pair 4", 4))
            .is_err());
        let t = request(&mut m, &b, "close");
        assert_eq!(m.pending.as_ref().unwrap().expected, [0]);
        accept(&mut m, t);
    }

    #[test]
    fn disconnect_with_inflight_allocation_quarantines_possible_unconfirmed_channels() {
        let mut m = attached();
        let a = open(&mut m, "A");
        control_ready(&mut m, &a);
        let ticket = request(&mut m, &a, "get_afx_pair");
        m.apply(Command::Disconnect { client: a }).unwrap();
        assert!(m.pool.leases.is_empty());
        assert!(m.owners.is_empty());
        assert_eq!(
            m.quarantine.as_ref().unwrap()["possible_simulated_strips"],
            json!([4, 5])
        );
        assert!(m.reply(ticket, "010000000404".into()).is_err());
        let b = open(&mut m, "B");
        assert!(m.request(b, Endpoint::Control, framed("ping", 4)).is_err());
    }

    #[test]
    fn tunnel_endpoint_accepts_only_owned_json_ping_and_never_ui_mutations() {
        let mut m = attached();
        let a = open(&mut m, "A");
        control_ready(&mut m, &a);
        let t = request(&mut m, &a, "get_afx_channel");
        accept(&mut m, t);
        let before = m.snapshot();
        for (text, event) in [
            ("ping", 4),
            ("{\"command\":\"bypass\"}", 64),
            ("{\"command\":\"ping\",\"id\":4}", 64),
            ("2", 64),
            ("{", 64),
        ] {
            assert!(m
                .request(a.clone(), Endpoint::Tunnel, framed(text, event))
                .is_err());
            assert_eq!(m.snapshot(), before);
        }
        // A handshake failure can still be cleaned up by an explicit release.
        let t = request(&mut m, &a, "put_afx_channel 4");
        accept(&mut m, t);
        assert!(m.pool.leases.is_empty());
    }

    fn open_stock(model: &mut Broker) -> ClientToken {
        let result = model
            .apply(Command::Open {
                epoch: model.pool.epoch.clone().unwrap(),
                label: "stock plugin".into(),
                handshake: Handshake::StockPlugin1_2_1,
            })
            .unwrap();
        serde_json::from_value(result["client"].clone()).unwrap()
    }

    fn stock_metadata_ready(model: &mut Broker, client: &ClientToken) {
        for command in ["get_split_info", "get_all_parameters"] {
            let ticket = request(model, client, command);
            accept(model, ticket);
        }
    }

    #[test]
    fn stock_startup_commits_metadata_handshake_without_an_extra_tunnel_probe() {
        let mut model = with_metadata();
        let client = open_stock(&mut model);
        control_ready(&mut model, &client);
        let ticket = request(&mut model, &client, "get_afx_pair posix");
        assert!(model.client(&client).unwrap().phase == Phase::ControlReady);
        accept(&mut model, ticket);
        assert!(model.client(&client).unwrap().phase == Phase::NeedsStockMetadata);
        let ticket = request(&mut model, &client, "get_split_info");
        accept(&mut model, ticket);
        let ticket = request(&mut model, &client, "get_all_parameters");
        assert!(model.client(&client).unwrap().phase == Phase::NeedsStockMetadata);
        assert!(!model
            .client(&client)
            .unwrap()
            .confirmed_metadata
            .contains(&metadata::Kind::AllParameters));
        accept(&mut model, ticket);
        assert!(model.client(&client).unwrap().phase == Phase::Active);
        let ticket = request(
            &mut model,
            &client,
            r#"set_settings 4 {"effects":[],"VERSION":"test"}"#,
        );
        accept(&mut model, ticket);
        let ticket = request(&mut model, &client, "get_settings 4");
        accept(&mut model, ticket);
        let ticket = request(&mut model, &client, "put_afx_pair 4");
        accept(&mut model, ticket);
        assert!(model.pool.leases.is_empty());
        assert!(model.client(&client).unwrap().phase == Phase::ControlReady);
    }

    #[test]
    fn same_client_metadata_cache_survives_release_but_is_not_another_clients_cache() {
        let mut model = with_metadata();
        let client = open_stock(&mut model);
        control_ready(&mut model, &client);
        stock_metadata_ready(&mut model, &client);
        assert!(model.client(&client).unwrap().phase == Phase::ControlReady);
        for _ in 0..2 {
            let ticket = request(&mut model, &client, "get_afx_pair posix");
            accept(&mut model, ticket);
            assert!(model.client(&client).unwrap().phase == Phase::Active);
            let ticket = request(&mut model, &client, "put_afx_pair 4");
            accept(&mut model, ticket);
        }
        let other = open_stock(&mut model);
        control_ready(&mut model, &other);
        let ticket = request(&mut model, &other, "get_afx_channel");
        accept(&mut model, ticket);
        assert!(model.client(&other).unwrap().phase == Phase::NeedsStockMetadata);
        assert!(model.client(&other).unwrap().confirmed_metadata.is_empty());
    }

    #[test]
    fn stock_profile_cannot_substitute_dialog_refresh_or_tunnel_ping_for_metadata() {
        let mut model = with_metadata();
        let client = open_stock(&mut model);
        control_ready(&mut model, &client);
        let ticket = request(&mut model, &client, "get_afx_pair posix");
        accept(&mut model, ticket);
        assert!(model
            .request(
                client.clone(),
                Endpoint::Tunnel,
                framed(r#"{"command":"ping"}"#, 64)
            )
            .is_err());
        let ticket = request(&mut model, &client, "get_dialog_conf");
        accept(&mut model, ticket);
        assert!(model.client(&client).unwrap().phase == Phase::NeedsStockMetadata);
        assert!(model
            .request(
                client.clone(),
                Endpoint::Control,
                framed("set_settings 4 {}", 4)
            )
            .is_err());
        let ticket = request(&mut model, &client, "put_afx_pair 4");
        accept(&mut model, ticket);
        assert!(model.pool.leases.is_empty());
    }

    #[test]
    fn stock_metadata_mismatch_quarantines_without_promoting_readiness() {
        let mut model = with_metadata();
        let client = open_stock(&mut model);
        control_ready(&mut model, &client);
        let ticket = request(&mut model, &client, "get_afx_pair posix");
        accept(&mut model, ticket);
        let ticket = request(&mut model, &client, "get_split_info");
        let reply = wire::encode_control_reply(
            br#"{"comp_size":17,"comp_point":16,"afx_size":36,"afx_point":4}"#,
        )
        .unwrap();
        assert_eq!(
            model.reply(ticket, hex::encode(reply)).unwrap()["accepted"],
            false
        );
        assert!(model.quarantine.is_some());
        assert!(model.client(&client).unwrap().phase == Phase::NeedsStockMetadata);
        assert!(model.client(&client).unwrap().confirmed_metadata.is_empty());
        assert_eq!(model.pool.leases.len(), 1);
    }

    #[test]
    fn stock_profile_retains_exact_owner_and_epoch_guards() {
        let mut model = with_metadata();
        let a = open_stock(&mut model);
        let b = open_stock(&mut model);
        for (client, command) in [(&a, "get_afx_pair posix"), (&b, "get_afx_channel")] {
            control_ready(&mut model, client);
            let ticket = request(&mut model, client, command);
            accept(&mut model, ticket);
            stock_metadata_ready(&mut model, client);
        }
        assert!(model
            .request(b.clone(), Endpoint::Control, framed("set_settings 4 {}", 4))
            .is_err());
        assert!(model
            .request(a.clone(), Endpoint::Control, framed("put_afx_channel 4", 4))
            .is_err());
        model.apply(Command::Attach { epoch: "1".into() }).unwrap();
        assert!(model.clients.is_empty());
        assert!(model
            .request(a, Endpoint::Control, framed("ping", 4))
            .is_err());
        let new = open_stock(&mut model);
        assert!(model.client(&new).unwrap().confirmed_metadata.is_empty());
        assert!(model.client(&new).unwrap().phase == Phase::NeedsControlPing);
    }

    #[test]
    fn default_scenarios_keep_the_guarded_profile_and_unknown_profiles_are_rejected() {
        let mut model = with_metadata();
        let client = open(&mut model, "legacy");
        let view = serde_json::to_value(model.client(&client).unwrap()).unwrap();
        assert!(view.get("handshake").is_none());
        assert!(model.client(&client).unwrap().handshake == Handshake::GuardedTunnel);
        let input=serde_json::to_vec(&json!({"version":1,"commands":[{"op":"open","epoch":"1","label":"x","handshake":"unverified"}]})).unwrap();
        assert!(replay(&input).is_err());
    }

    #[test]
    fn bounds_and_schema_prevent_legacy_bypass_and_lossy_epoch_identity() {
        let mut m = attached();
        for _ in 0..MAX_CLIENTS {
            open(&mut m, "same");
        }
        let before = m.snapshot();
        assert!(m
            .apply(Command::Open {
                epoch: EPOCH.into(),
                label: "overflow".into(),
                handshake: Handshake::GuardedTunnel,
            })
            .is_err());
        assert!(m
            .apply(Command::Advance {
                milliseconds: 60001
            })
            .is_err());
        assert_eq!(m.snapshot(), before);
        for command in [
            json!({"op":"attach","epoch":9007199254740993u64}),
            json!({"op":"allocate","kind":"mono"}),
            json!({"op":"open","epoch":"1","label":"A","hardware":true}),
        ] {
            assert!(replay(
                &serde_json::to_vec(&json!({"version":1,"commands":[command]})).unwrap()
            )
            .is_err());
        }
        assert!(matches!(
            replay(&vec![0; MAX_SCENARIO_BYTES + 1]),
            Err(ReplayError::TooLarge)
        ));
    }
}
