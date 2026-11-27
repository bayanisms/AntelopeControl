//! Preserve confirmed mirrored preamp writes for session activity observation.
//!
//! This ledger never changes raw device state. It decodes the actual packets
//! in committed daemon receipts, then adds only their command readbacks to a
//! cloned cached snapshot. The activity model still waits for cyclic state.
use ac_ipc::{ControlReadback, ControlReceipt, DaemonSnapshot};
use ac_proto::{Packet, Protocol};
use ac_schema::Value as FieldValue;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const MAX_SUPPORTING: usize = 3;
const LOGICAL_BYTES: usize = 19;
const REPORT_BYTES: usize = 320;
const MAX_RECORDS: usize = 16; // Four commands, each addressing four preamps.

#[derive(Default)]
pub struct Ledger {
    scope: Option<(String, u64)>,
    records: BTreeMap<String, ControlReadback>,
}

fn serial(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 80
        || value == "unknown"
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return Err("Confirmed preamp receipt requires a known interface serial".into());
    }
    Ok(())
}

fn value_field(command: &str) -> Option<&'static str> {
    match command {
        "set_pre_gain" => Some("gain"),
        "set_pre_type" => Some("pretype"),
        "set_pre_phase_inv" => Some("phase_inv"),
        "set_pre_phantom" => Some("phantom"),
        _ => None,
    }
}

fn protocol() -> Result<&'static Protocol, String> {
    // Parse the packaged schema once. This performs no filesystem or device I/O.
    static PROTOCOL: OnceLock<Result<Protocol, String>> = OnceLock::new();
    PROTOCOL
        .get_or_init(|| {
            serde_json::from_str(include_str!(
                "../../../devices/discrete4/report_format.json"
            ))
            .map(Protocol::from_format)
            .map_err(|e| format!("Confirmed preamp receipt schema is unavailable: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn decode(
    protocol: &Protocol,
    command: &str,
    field: &str,
    encoded: &str,
    supporting: bool,
) -> Result<(u8, BTreeMap<String, Value>), String> {
    let expected_bytes = if supporting {
        REPORT_BYTES
    } else {
        LOGICAL_BYTES
    };
    if encoded.len() != expected_bytes * 2 {
        return Err("Confirmed preamp packet has an invalid bounded length".into());
    }
    let packet = hex::decode(encoded).map_err(|_| "Invalid confirmed preamp packet hex")?;
    let spec = protocol.request_spec(command).map_err(|e| e.to_string())?;
    let params = spec.params.as_ref().ok_or("Missing preamp packet fields")?;
    if spec.header.report_id.as_deref() != Some("0x70")
        || spec.header.ext2 != 0
        || spec.header.ext3 != 0
        || packet[..4] != 0x70_u32.to_le_bytes()
        || packet[4..8] != (LOGICAL_BYTES as u32).to_le_bytes()
        || packet[8..16] != [0; 8]
        || packet[LOGICAL_BYTES..].iter().any(|b| *b != 0)
    {
        return Err("Confirmed preamp packet framing or padding changed".into());
    }
    let Packet::Set {
        ext2,
        ext3,
        payload_id,
        nparams,
        body,
    } = ac_proto::decode_packet(&packet).map_err(|e| e.to_string())?
    else {
        return Err("Confirmed preamp packet is not a SET".into());
    };
    if ext2 != 0
        || ext3 != 0
        || Some(payload_id) != params.payload_id
        || nparams != 1
        || body.len() != 2
    {
        return Err("Confirmed preamp packet command identity changed".into());
    }
    let fields = ac_schema::decode_fields(&params.fields, &body).map_err(|e| e.to_string())?;
    let logical = protocol
        .encode_set_named(command, &fields)
        .map_err(|e| e.to_string())?;
    if logical.len() != LOGICAL_BYTES || packet[..LOGICAL_BYTES] != logical {
        return Err("Confirmed preamp packet failed its schema round trip".into());
    }
    let id = fields
        .get("id")
        .and_then(FieldValue::as_u64)
        .filter(|id| *id < 4)
        .ok_or("Confirmed preamp packet has an invalid input address")? as u8;
    let value = fields
        .get(field)
        .and_then(FieldValue::as_i64)
        .ok_or("Confirmed preamp packet is missing its value")?;
    let valid = match command {
        "set_pre_gain" => (-12..=65).contains(&value),
        "set_pre_type" => (0..=2).contains(&value) && (value != 2 || id < 2),
        _ => (0..=1).contains(&value),
    };
    if fields.len() != 2 || !valid {
        return Err("Confirmed preamp packet has an invalid control value".into());
    }
    let fields = fields
        .into_iter()
        .map(|(key, value)| match value {
            FieldValue::Int(v) => Ok((key, Value::from(v))),
            FieldValue::UInt(v) => Ok((key, Value::from(v))),
            _ => Err("Confirmed preamp packet has an unsupported field".to_string()),
        })
        .collect::<Result<_, _>>()?;
    Ok((id, fields))
}

impl Ledger {
    pub fn reset(&mut self) {
        self.scope = None;
        self.records.clear();
    }

    /// Record a committed UI control response while holding the activity lock.
    /// `merge` establishes the current scope; late responses from another scope
    /// are rejected instead of replacing newer activity metadata.
    pub fn record(&mut self, device_serial: &str, receipt: &ControlReceipt) -> Result<(), String> {
        let Some(field) = value_field(&receipt.name) else {
            return Ok(());
        };
        serial(device_serial)?;
        receipt.assert_consistent().map_err(|e| e.to_string())?;
        let revision = receipt
            .readback_revision
            .filter(|v| *v > 0 && *v == receipt.operation_id)
            .ok_or("Confirmed preamp receipt lacks its operation revision")?;
        if receipt.device_epoch == 0
            || !receipt.transmitted
            || !receipt.state_committed
            || receipt.expected_response.as_deref() != Some("cyclic_0x73")
            || receipt.failure_stage.is_some()
            || receipt.supporting_encoded_hex.len() > MAX_SUPPORTING
        {
            return Err("Preamp receipt does not prove a bounded committed cyclic control".into());
        }
        let scope = (device_serial.to_string(), receipt.device_epoch);
        if self.scope.as_ref().is_some_and(|v| v != &scope) {
            return Err("Confirmed preamp receipt belongs to a different activity scope".into());
        }
        let protocol = protocol()?;
        let primary = decode(protocol, &receipt.name, field, &receipt.encoded_hex, false)?;
        let wanted = primary.1.get(field).cloned();
        let mut rows = vec![primary];
        let mut ids = BTreeSet::from([rows[0].0]);
        for encoded in &receipt.supporting_encoded_hex {
            let row = decode(protocol, &receipt.name, field, encoded, true)?;
            if !ids.insert(row.0) || row.1.get(field) != wanted.as_ref() {
                return Err(
                    "Confirmed supporting preamp packet is duplicated or has another value".into(),
                );
            }
            rows.push(row);
        }
        // Validate the entire operation before changing any ledger entry.
        let rows = rows
            .into_iter()
            .map(|(id, fields)| {
                (
                    format!("{}#{id}", receipt.name),
                    ControlReadback {
                        command: receipt.name.clone(),
                        fields,
                        device_epoch: receipt.device_epoch,
                        readback_revision: Some(revision),
                    },
                )
            })
            .collect::<Vec<_>>();
        for (key, row) in &rows {
            if self
                .records
                .get(key)
                .is_some_and(|old| old.readback_revision == row.readback_revision && old != row)
            {
                return Err(
                    "Conflicting confirmed preamp packets share an operation revision".into(),
                );
            }
        }
        self.scope = Some(scope);
        for (key, row) in rows {
            if self
                .records
                .get(&key)
                .is_none_or(|old| old.readback_revision.unwrap_or(0) < revision)
            {
                self.records.insert(key, row);
            }
        }
        debug_assert!(self.records.len() <= MAX_RECORDS);
        Ok(())
    }

    /// Add packet-derived metadata to an owned snapshot, never to raw cyclic
    /// settings or hardware. The snapshot's exact scope is authoritative.
    pub fn merge(
        &mut self,
        device_serial: &str,
        snapshot: &mut DaemonSnapshot,
    ) -> Result<(), String> {
        serial(device_serial)?;
        if snapshot.device_epoch == 0 || !snapshot.connected {
            self.reset();
            return Ok(());
        }
        if snapshot.device.as_ref().map(|v| v.serial.as_str()) != Some(device_serial) {
            self.reset();
            return Err("Session receipt snapshot belongs to a different interface".into());
        }
        let scope = (device_serial.to_string(), snapshot.device_epoch);
        if self.scope.as_ref() != Some(&scope) {
            self.reset();
            self.scope = Some(scope);
        }
        let mut additions = Vec::new();
        for (key, row) in &self.records {
            let current = snapshot
                .control_readbacks
                .get(key)
                .filter(|v| v.device_epoch == snapshot.device_epoch);
            if current
                .is_some_and(|old| old.readback_revision == row.readback_revision && old != row)
            {
                return Err("Snapshot and receipt disagree at the same preamp revision".into());
            }
            if current.is_none_or(|old| {
                old.readback_revision.unwrap_or(0) < row.readback_revision.unwrap_or(0)
            }) {
                additions.push((key.clone(), row.clone()));
            }
        }
        for (key, row) in additions {
            snapshot.control_readbacks.insert(key, row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ac_ipc::{DeviceIdentity, ReceiptStage};

    const SERIAL: &str = "0000000000000";

    fn snapshot(epoch: u64) -> DaemonSnapshot {
        DaemonSnapshot {
            connected: true,
            device_epoch: epoch,
            device: Some(DeviceIdentity {
                serial: SERIAL.into(),
                product: "Discrete4".into(),
                usage_page: 0xffa0,
                usage: 1,
                interface_number: 0,
            }),
            ..Default::default()
        }
    }

    fn packet(command: &str, id: u8, value: i64, padded: bool) -> String {
        let field = value_field(command).unwrap();
        let values = BTreeMap::from([
            ("id".into(), FieldValue::UInt(u64::from(id))),
            (field.into(), FieldValue::Int(value)),
        ]);
        let raw = protocol()
            .unwrap()
            .encode_set_named(command, &values)
            .unwrap();
        hex::encode(if padded {
            ac_proto::pad_output_report(&raw, REPORT_BYTES).unwrap()
        } else {
            raw
        })
    }

    fn receipt(
        command: &str,
        id: u8,
        value: i64,
        partners: &[u8],
        revision: u64,
    ) -> ControlReceipt {
        ControlReceipt {
            name: command.into(),
            encoded_hex: packet(command, id, value, false),
            supporting_encoded_hex: partners
                .iter()
                .map(|id| packet(command, *id, value, true))
                .collect(),
            transmitted: true,
            state_committed: true,
            reason: "hardware state confirmed by readback".into(),
            operation_id: revision,
            device_epoch: 7,
            stage: ReceiptStage::StateCommitted,
            readback_revision: Some(revision),
            expected_response: Some("cyclic_0x73".into()),
            failure_stage: None,
        }
    }

    fn merged(ledger: &mut Ledger) -> DaemonSnapshot {
        let mut s = snapshot(7);
        ledger.merge(SERIAL, &mut s).unwrap();
        s
    }

    #[test]
    fn signed_primary_and_all_three_actual_mirrors_become_readback_metadata_only() {
        let mut ledger = Ledger::default();
        let receipt = receipt("set_pre_gain", 0, -6, &[1, 2, 3], 12);
        assert_eq!(
            receipt.encoded_hex,
            "700000001300000000000000000000005000fa"
        );
        ledger.record(SERIAL, &receipt).unwrap();
        let mut s = snapshot(7);
        s.decoded_0x73 = Some(serde_json::json!({"preamp_gains":[-6,1,2,3]}));
        let raw = s.decoded_0x73.clone();
        ledger.merge(SERIAL, &mut s).unwrap();
        assert_eq!(s.decoded_0x73, raw);
        assert_eq!(s.control_readbacks.len(), 4);
        for id in 0..4 {
            let row = &s.control_readbacks[&format!("set_pre_gain#{id}")];
            assert_eq!(row.fields["id"], id);
            assert_eq!(row.fields["gain"], -6);
            assert_eq!(row.readback_revision, Some(12));
        }
    }

    #[test]
    fn all_supported_commands_and_addresses_are_bounded_to_sixteen_latest_records() {
        let mut ledger = Ledger::default();
        for revision in 1..=8 {
            for command in [
                "set_pre_gain",
                "set_pre_type",
                "set_pre_phase_inv",
                "set_pre_phantom",
            ] {
                ledger
                    .record(SERIAL, &receipt(command, 0, 1, &[1, 2, 3], revision))
                    .unwrap();
            }
        }
        assert_eq!(merged(&mut ledger).control_readbacks.len(), MAX_RECORDS);
        assert!(ledger
            .records
            .values()
            .all(|v| v.readback_revision == Some(8)));
    }

    #[test]
    fn primary_record_supersedes_old_mirrors_but_never_newer_daemon_rows() {
        let mut ledger = Ledger::default();
        ledger
            .record(SERIAL, &receipt("set_pre_gain", 0, 12, &[1], 4))
            .unwrap();
        ledger
            .record(SERIAL, &receipt("set_pre_gain", 1, 13, &[], 5))
            .unwrap();
        ledger
            .record(SERIAL, &receipt("set_pre_gain", 0, 12, &[1], 4))
            .unwrap();
        let mut s = merged(&mut ledger);
        assert_eq!(s.control_readbacks["set_pre_gain#1"].fields["gain"], 13);
        let mut newer = s.control_readbacks["set_pre_gain#1"].clone();
        newer.fields.insert("gain".into(), Value::from(14));
        newer.readback_revision = Some(6);
        s.control_readbacks
            .insert("set_pre_gain#1".into(), newer.clone());
        ledger.merge(SERIAL, &mut s).unwrap();
        assert_eq!(s.control_readbacks["set_pre_gain#1"], newer);
    }

    #[test]
    fn invalid_packet_sets_are_rejected_without_partial_ledger_changes() {
        let good = receipt("set_pre_gain", 0, 12, &[1], 4);
        let mut invalid = Vec::new();
        let mut v = good.clone();
        v.supporting_encoded_hex = vec![packet("set_pre_gain", 1, 12, true); 4];
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex
            .push(v.supporting_encoded_hex[0].clone());
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0] = packet("set_pre_gain", 0, 12, true);
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0] = packet("set_pre_gain", 1, 13, true);
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0] = packet("set_pre_type", 1, 0, true);
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0] = packet("set_pre_gain", 1, 12, false);
        invalid.push(v);
        let mut v = good.clone();
        v.encoded_hex = packet("set_pre_gain", 0, 12, true);
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0].replace_range(638..640, "01");
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0].replace_range(8..10, "14");
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0].replace_range(16..18, "01");
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0].replace_range(32..34, "d0");
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0].replace_range(36..38, "80");
        invalid.push(v);
        let mut v = good.clone();
        v.supporting_encoded_hex[0].replace_range(34..36, "04");
        invalid.push(v);
        let mut v = good.clone();
        v.encoded_hex = "z".repeat(38);
        invalid.push(v);
        for bad in invalid {
            let mut ledger = Ledger::default();
            ledger
                .record(SERIAL, &receipt("set_pre_gain", 3, 9, &[], 1))
                .unwrap();
            let before = ledger.records.clone();
            assert!(ledger.record(SERIAL, &bad).is_err(), "{bad:?}");
            assert_eq!(ledger.records, before);
        }
    }

    #[test]
    fn malformed_receipt_lifecycle_identity_values_and_scope_are_rejected() {
        let good = receipt("set_pre_gain", 0, 12, &[1], 4);
        let mut invalid = Vec::new();
        let mut v = good.clone();
        v.state_committed = false;
        invalid.push(v);
        let mut v = good.clone();
        v.transmitted = false;
        invalid.push(v);
        let mut v = good.clone();
        v.readback_revision = None;
        invalid.push(v);
        let mut v = good.clone();
        v.operation_id = 0;
        invalid.push(v);
        let mut v = good.clone();
        v.device_epoch = 0;
        invalid.push(v);
        let mut v = good.clone();
        v.expected_response = Some("get_mic_emulations".into());
        invalid.push(v);
        let mut v = good.clone();
        v.failure_stage = Some("partial".into());
        invalid.push(v);
        invalid.push(receipt("set_pre_gain", 0, -13, &[], 4));
        invalid.push(receipt("set_pre_type", 2, 2, &[], 4));
        invalid.push(receipt("set_pre_phantom", 0, 2, &[], 4));
        for bad in invalid {
            assert!(Ledger::default().record(SERIAL, &bad).is_err());
        }
        for serial in ["", "unknown", "../other", "with space"] {
            assert!(Ledger::default().record(serial, &good).is_err());
        }
        let mut ledger = Ledger::default();
        ledger.merge(SERIAL, &mut snapshot(1)).unwrap();
        assert!(
            ledger.record(SERIAL, &good).is_err(),
            "A late old-epoch receipt cannot roll back the bound scope"
        );
        assert!(ledger.record("OTHER", &good).is_err());
    }

    #[test]
    fn equal_revision_conflicts_fail_all_or_none_in_record_and_merge() {
        let mut ledger = Ledger::default();
        ledger
            .record(SERIAL, &receipt("set_pre_gain", 1, 12, &[], 4))
            .unwrap();
        let before = ledger.records.clone();
        assert!(ledger
            .record(SERIAL, &receipt("set_pre_gain", 0, 13, &[1], 4))
            .is_err());
        assert_eq!(ledger.records, before);
        let mut s = merged(&mut ledger);
        s.control_readbacks
            .get_mut("set_pre_gain#1")
            .unwrap()
            .fields
            .insert("gain".into(), Value::from(14));
        let before = s.clone();
        assert!(ledger.merge(SERIAL, &mut s).is_err());
        assert_eq!(s, before);
    }

    #[test]
    fn exact_new_scope_disconnect_and_explicit_reset_remove_old_metadata() {
        let mut ledger = Ledger::default();
        let good = receipt("set_pre_gain", 0, 12, &[1], 4);
        ledger.record(SERIAL, &good).unwrap();
        let mut next = snapshot(1);
        ledger.merge(SERIAL, &mut next).unwrap();
        assert!(next.control_readbacks.is_empty());
        let mut now = good.clone();
        now.device_epoch = 1;
        ledger.record(SERIAL, &now).unwrap();
        next.connected = false;
        ledger.merge(SERIAL, &mut next).unwrap();
        assert!(ledger.records.is_empty());
        ledger.record(SERIAL, &good).unwrap();
        let mut foreign = snapshot(7);
        foreign.device.as_mut().unwrap().serial = "OTHER".into();
        ledger.merge("OTHER", &mut foreign).unwrap();
        assert!(foreign.control_readbacks.is_empty());
        ledger.reset();
        assert!(ledger.records.is_empty());
        assert!(ledger.scope.is_none());
    }

    #[test]
    fn unrelated_receipts_are_ignored_without_interpreting_dsp_or_other_packets() {
        let mut ledger = Ledger::default();
        let mut unrelated = ControlReceipt::encoded_only("set_cabinet_conf", "not interpreted");
        unrelated.supporting_encoded_hex = vec!["not interpreted".into(); 4];
        ledger.record(SERIAL, &unrelated).unwrap();
        assert!(ledger.records.is_empty());
    }
}
