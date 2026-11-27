//! Stock parameter-event dispatch to owned UI controls. No hardware I/O.
//!
//! Values here are UI manipulator values, not HID fields. A host must convert
//! them with its effect adapter, then use the sole owner's typed transactions.
use super::wire;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn decimal<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_string())
}

/// Local channel-owner context. These fields are absent from the stock wire;
/// they cannot authenticate a plugin process or grant a hardware lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Owner {
    #[serde(serialize_with = "decimal")]
    epoch: u64,
    #[serde(serialize_with = "decimal")]
    lease: u64,
    master: u8,
    width: u8,
}

impl Owner {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn lease(&self) -> u64 {
        self.lease
    }
    pub fn master(&self) -> u8 {
        self.master
    }
    pub fn width(&self) -> u8 {
        self.width
    }
    pub fn new(epoch: u64, lease: u64, master: u8, width: u8) -> Result<Self, String> {
        if epoch == 0
            || lease == 0
            || !(4..=35).contains(&master)
            || !matches!(width, 1 | 2)
            || (width == 2 && !master.is_multiple_of(2))
        {
            return Err(
                "automation requires a current local owner and dedicated mono/pair master".into(),
            );
        }
        Ok(Self {
            epoch,
            lease,
            master,
            width,
        })
    }
}

#[derive(Clone, Deserialize)]
struct Definitions {
    effects: Vec<Effect>,
}

#[derive(Clone, Deserialize)]
struct Effect {
    automation_idx: u8,
    name: String,
    source: String,
    parameters: Vec<Parameter>,
}

#[derive(Clone, Deserialize)]
struct Parameter {
    name: String,
    min_value: f64,
    max_value: f64,
    initial_value: Value,
}

#[derive(Deserialize)]
struct Targets {
    effects: Vec<Target>,
}
#[derive(Deserialize)]
struct Target {
    automation_idx: u8,
    type_id: u8,
}

#[derive(Clone)]
pub struct Catalog {
    featured_slots: u8,
    definitions: Arc<Definitions>,
    type_ids: Arc<BTreeMap<u8, u8>>,
}

impl Catalog {
    pub fn automation_index(&self, type_id: u8) -> Option<u8> {
        self.type_ids
            .iter()
            .find(|(_, id)| **id == type_id)
            .map(|(index, _)| *index)
    }
    pub fn parameter_name(&self, effect: u8, index: usize) -> Result<&str, String> {
        Ok(&self.definition(effect, index)?.1.name)
    }
    /// Stock display/class names for a qualified built-in type. Identity only;
    /// this does not establish a loaded or licensed instance.
    pub fn effect_identity(&self, type_id: u8) -> Option<(&str, &str)> {
        let index = self.type_ids.iter().find(|(_, id)| **id == type_id)?.0;
        let e = self.definitions.effects.get(usize::from(*index))?;
        Some((&e.name, e.source.rsplit('.').next()?))
    }
    /// Select a previously confirmed feature count. Does not discover licenses.
    pub fn stock(featured_slots: u8) -> Result<Self, String> {
        if !(1..=4).contains(&featured_slots) {
            return Err("automation needs an explicit featured-slot count from 1 to 4".into());
        }
        let definitions: Definitions = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx2daw_stock_catalog_1.9.22.json"
        ))
        .map_err(|e| e.to_string())?;
        let targets: Targets = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx2daw_automation_targets_1.9.22.json"
        ))
        .map_err(|e| e.to_string())?;
        let type_ids: BTreeMap<_, _> = targets
            .effects
            .iter()
            .map(|t| (t.automation_idx, t.type_id))
            .collect();
        if definitions.effects.len() != 48
            || targets.effects.len() != 48
            || type_ids.len() != 48
            || definitions.effects.iter().enumerate().any(|(i, e)| {
                usize::from(e.automation_idx) != i
                    || !type_ids.contains_key(&e.automation_idx)
                    || e.parameters.iter().any(|p| {
                        !p.min_value.is_finite()
                            || !p.max_value.is_finite()
                            || p.min_value >= p.max_value
                            || p.initial_value.as_i64().is_none()
                    })
            })
        {
            return Err("compiled stock automation definitions are inconsistent".into());
        }
        Ok(Self {
            featured_slots,
            definitions: Arc::new(definitions),
            type_ids: Arc::new(type_ids),
        })
    }

    /// Stock's generic saved-chain change indicator is the final parameter.
    /// It is a host notification only and must never become a HID operation.
    pub fn change_feedback(&self, previous: f64) -> Result<(f64, Vec<u8>), String> {
        if !previous.is_finite() || !(0.001..=1.0).contains(&previous) {
            return Err("invalid change notification value".into());
        }
        let mut value = previous + 0.001;
        if value > 1.0 {
            value = 0.001;
        }
        let index = self
            .definitions
            .effects
            .iter()
            .map(|e| e.parameters.len())
            .sum::<usize>()
            * usize::from(self.featured_slots);
        let payload=serde_json::to_vec(&serde_json::json!({"type":"set_value","data":{"name":"Change","index":index,"min_value":1,"max_value":100,"initial_value":0.001,"value":value}})).map_err(|e|e.to_string())?;
        let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
        frame.push(32);
        frame.extend(payload);
        Ok((value, frame))
    }

    fn definition(&self, effect: u8, index: usize) -> Result<(&Effect, &Parameter), String> {
        let effect = self
            .definitions
            .effects
            .get(usize::from(effect))
            .ok_or("unknown stock automation effect")?;
        Ok((
            effect,
            effect
                .parameters
                .get(index)
                .ok_or("unknown effect parameter index")?,
        ))
    }

    fn global_index(&self, effect: u8, slot: u8, index: usize) -> usize {
        self.definitions
            .effects
            .iter()
            .take(usize::from(effect))
            .map(|e| e.parameters.len() * usize::from(self.featured_slots))
            .sum::<usize>()
            + self.definitions.effects[usize::from(effect)]
                .parameters
                .len()
                * usize::from(slot)
            + index
    }
}

/// Explicit assignment produced by a confirmed chain restore. Automation slots
/// are per effect type, and need not equal the physical chain position.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub automation_idx: u8,
    pub automation_slot: u8,
    pub physical_slot: u8,
    pub instance: u8,
}

#[derive(Debug, Serialize)]
pub struct Action {
    #[serde(skip)]
    session: Arc<()>,
    owner: Owner,
    #[serde(serialize_with = "decimal")]
    revision: u64,
    binding: Binding,
    type_id: u8,
    name: String,
    local_index: usize,
    global_index: usize,
    normalized: f64,
    ui_value: i64,
    suppress_immediate_feedback: bool,
}

impl Action {
    pub fn owner(&self) -> Owner {
        self.owner
    }
    pub fn binding(&self) -> Binding {
        self.binding
    }
    pub fn type_id(&self) -> u8 {
        self.type_id
    }
    pub fn local_index(&self) -> usize {
        self.local_index
    }
    pub fn ui_value(&self) -> i64 {
        self.ui_value
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", content = "action", rename_all = "snake_case")]
pub enum Resolution {
    Value(Action),
    Change,
    Unassigned,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    // Preserve the numeric token. serde_json's default fast float parser may
    // differ by one ULP from Python float(), changing a subsequent integer tie.
    value: Box<serde_json::value::RawValue>,
}

/// A single component's automation table, owned by one local lease. Never
/// revives after invalidation. The live owner must also check its device epoch.
pub struct Session {
    identity: Arc<()>,
    owner: Owner,
    catalog: Catalog,
    revision: u64,
    active: bool,
    bindings: BTreeMap<(u8, u8), Binding>,
}

impl Session {
    pub fn new(owner: Owner, catalog: Catalog) -> Self {
        Self {
            identity: Arc::new(()),
            owner,
            catalog,
            revision: 0,
            active: true,
            bindings: BTreeMap::new(),
        }
    }

    fn require_owner(&self, owner: Owner) -> Result<(), String> {
        if !self.active || owner != self.owner {
            return Err("stale, released or different automation owner".into());
        }
        Ok(())
    }

    /// Atomically replace assignments only after hardware restoration/readback.
    /// Even an identical replacement invalidates any previously queued action.
    pub fn replace_bindings(&mut self, owner: Owner, bindings: &[Binding]) -> Result<(), String> {
        self.require_owner(owner)?;
        if bindings.len() > usize::from(self.catalog.featured_slots) {
            return Err("chain exceeds the confirmed featured slots".into());
        }
        let mut table = BTreeMap::new();
        let mut positions = BTreeSet::new();
        let mut instances = BTreeSet::new();
        for b in bindings {
            self.catalog.definition(b.automation_idx, 0)?;
            if b.automation_slot >= self.catalog.featured_slots
                || b.physical_slot >= self.catalog.featured_slots
                || table
                    .insert((b.automation_idx, b.automation_slot), *b)
                    .is_some()
                || !positions.insert(b.physical_slot)
                || !instances.insert((b.automation_idx, b.instance))
            {
                return Err("invalid, repeated or overlapping automation assignment".into());
            }
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or("automation revision exhausted")?;
        self.bindings = table;
        self.revision = revision;
        Ok(())
    }

    pub fn invalidate(&mut self) {
        self.active = false;
        self.bindings.clear();
    }

    /// Decode stock event 32. Unknown/counterfeit names and out-of-range values
    /// are refused. Unassigned slots and the stock Change sentinel are no-ops.
    pub fn resolve(&self, owner: Owner, frame: &[u8]) -> Result<Resolution, String> {
        self.require_owner(owner)?;
        let bytes = wire::decode_payload(frame, 32).map_err(|e| e.to_string())?;
        let incoming: Incoming = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if incoming.kind != "value_from_daw" {
            return Err("unsupported incoming automation message type".into());
        }
        let token = incoming.value.get();
        let text = if token.starts_with('"') {
            serde_json::from_str::<String>(token).ok()
        } else {
            Some(token.to_owned())
        };
        let normalized = text
            .filter(|v| v.len() <= 64)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
            .ok_or("automation value must be a finite number from 0 to 1")?;
        if incoming.name == "Change" {
            return Ok(Resolution::Change);
        }
        if incoming.name.len() > 256 {
            return Err("automation name exceeds its bound".into());
        }
        let parts: Vec<_> = incoming.name.split('#').collect();
        if parts.len() != 4 {
            return Err("invalid automation name".into());
        }
        let slot: u8 = parts[1].parse().map_err(|_| "invalid automation slot")?;
        let index: usize = parts[3]
            .parse()
            .map_err(|_| "invalid local parameter index")?;
        if slot >= self.catalog.featured_slots
            || slot.to_string() != parts[1]
            || index.to_string() != parts[3]
        {
            return Err("automation slot or index is outside the canonical catalog".into());
        }
        let effect = self
            .catalog
            .definitions
            .effects
            .iter()
            .find(|e| e.name.replace(' ', "") == parts[0])
            .ok_or("unknown automation effect name")?;
        let (_, p) = self.catalog.definition(effect.automation_idx, index)?;
        if p.name.replace(' ', "") != parts[2] {
            return Err("automation parameter name does not match its catalog index".into());
        }
        let Some(binding) = self.bindings.get(&(effect.automation_idx, slot)) else {
            return Ok(Resolution::Unassigned);
        };
        // Match Python's operation order and ties-to-even rounding. All 489
        // compiled stock manipulators have an integer initial value.
        let raw = normalized * (p.max_value - p.min_value) + p.min_value;
        let ui_value = raw.round_ties_even() as i64;
        Ok(Resolution::Value(Action {
            session: Arc::clone(&self.identity),
            owner,
            revision: self.revision,
            binding: *binding,
            type_id: self.catalog.type_ids[&effect.automation_idx],
            name: incoming.name,
            local_index: index,
            global_index: self
                .catalog
                .global_index(effect.automation_idx, slot, index),
            normalized,
            ui_value,
            suppress_immediate_feedback: true,
        }))
    }

    /// Recheck immediately before any adapter/transaction consumes an action.
    pub fn validate_action(&self, owner: Owner, action: &Action) -> Result<(), String> {
        self.require_owner(owner)?;
        if !Arc::ptr_eq(&self.identity, &action.session)
            || action.owner != owner
            || action.revision != self.revision
            || self.bindings.get(&(
                action.binding.automation_idx,
                action.binding.automation_slot,
            )) != Some(&action.binding)
        {
            return Err("automation assignment changed; discard the queued action".into());
        }
        Ok(())
    }

    /// Stock event-32 feedback for a later independently observed UI value.
    /// Do not call this for the immediate incoming event (stock suppresses it).
    pub fn feedback(
        &self,
        owner: Owner,
        action: &Action,
        observed_ui: f64,
    ) -> Result<Vec<u8>, String> {
        self.validate_action(owner, action)?;
        let (_, p) = self
            .catalog
            .definition(action.binding.automation_idx, action.local_index)?;
        let v = observed_ui;
        if !v.is_finite() || v < p.min_value || v > p.max_value {
            return Err("observed UI value is outside its stock range".into());
        }
        let initial = p
            .initial_value
            .as_i64()
            .ok_or("invalid compiled initial value")? as f64;
        let payload=serde_json::to_vec(&serde_json::json!({"type":"set_value","data":{
            "name":action.name,"index":action.global_index,"min_value":p.min_value,"max_value":p.max_value,
            "initial_value":(initial-p.min_value)/(p.max_value-p.min_value),"value":(v-p.min_value)/(p.max_value-p.min_value)
        }})).map_err(|e|e.to_string())?;
        let mut frame = Vec::with_capacity(payload.len() + 5);
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.push(32);
        frame.extend(payload);
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn owner() -> Owner {
        Owner::new(u64::MAX, 1, 4, 2).unwrap()
    }
    fn binding() -> Binding {
        Binding {
            automation_idx: 1,
            automation_slot: 1,
            physical_slot: 0,
            instance: 3,
        }
    }
    fn frame(name: &str, value: Value) -> Vec<u8> {
        let body = serde_json::to_vec(
            &serde_json::json!({"type":"value_from_daw","name":name,"value":value}),
        )
        .unwrap();
        let mut f = (body.len() as u32).to_le_bytes().to_vec();
        f.push(32);
        f.extend(body);
        f
    }
    fn session() -> Session {
        let mut s = Session::new(owner(), Catalog::stock(4).unwrap());
        s.replace_bindings(owner(), &[binding()]).unwrap();
        s
    }
    fn action(s: &Session, name: &str, value: Value) -> Action {
        let Resolution::Value(a) = s.resolve(owner(), &frame(name, value)).unwrap() else {
            panic!("not bound")
        };
        a
    }
    #[test]
    fn slots_use_confirmed_assignments_and_feedback_keeps_global_catalog_indexes() {
        let s = session();
        let a = action(&s, "ReelToReel#1#input#0", serde_json::json!("0.375"));
        assert_eq!(a.ui_value(), 38);
        assert_eq!(a.binding(), binding());
        assert_eq!(a.type_id(), 46);
        assert_eq!(a.global_index, 55);
        let f = s.feedback(owner(), &a, 37.0).unwrap();
        assert_eq!(f[4], 32);
        let v: Value = serde_json::from_slice(&f[5..]).unwrap();
        assert_eq!(v["data"]["index"], 55);
        assert_eq!(v["data"]["value"], 0.37);
        assert!(a.suppress_immediate_feedback);
        assert_eq!(
            serde_json::to_value(a.owner()).unwrap()["epoch"],
            u64::MAX.to_string()
        );
    }
    #[test]
    fn python_rounding_preserves_even_ties_and_rejects_clamping() {
        let s = session();
        assert_eq!(
            action(&s, "ReelToReel#1#input#0", serde_json::json!(0.125)).ui_value(),
            12
        );
        assert_eq!(
            action(&s, "ReelToReel#1#input#0", serde_json::json!(0.375)).ui_value(),
            38
        );
        for v in [
            serde_json::json!(-0.01),
            serde_json::json!(1.01),
            serde_json::json!(true),
            serde_json::json!(null),
            serde_json::json!("NaN"),
            serde_json::json!("inf"),
            serde_json::json!("1e400"),
        ] {
            assert!(s
                .resolve(owner(), &frame("ReelToReel#1#input#0", v))
                .is_err());
        }
    }

    #[test]
    fn json_numeric_tokens_keep_python_precision_before_rounding() {
        let mut s = Session::new(owner(), Catalog::stock(1).unwrap());
        s.replace_bindings(
            owner(),
            &[Binding {
                automation_idx: 0,
                automation_slot: 0,
                physical_slot: 0,
                instance: 0,
            }],
        )
        .unwrap();
        for value in ["0.9999244332493703", "\"0.9999244332493703\""] {
            let body = format!(
                r#"{{"type":"value_from_daw","name":"MasterDe-esser#0#crit_f#2","value":{value}}}"#
            );
            let mut f = (body.len() as u32).to_le_bytes().to_vec();
            f.push(32);
            f.extend(body.as_bytes());
            let Resolution::Value(a) = s.resolve(owner(), &f).unwrap() else {
                panic!("not bound")
            };
            assert_eq!(a.normalized, 0.9999244332493703);
            assert_eq!(a.ui_value, 19998);
        }
    }

    #[test]
    fn observed_feedback_keeps_fractional_ui_values_without_rounding() {
        let s = session();
        let a = action(&s, "ReelToReel#1#input#0", serde_json::json!(0.5));
        let f = s.feedback(owner(), &a, 12.25).unwrap();
        let v: Value = serde_json::from_slice(&f[5..]).unwrap();
        assert_eq!(v["data"]["value"], 0.1225);
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.01, 100.01] {
            assert!(s.feedback(owner(), &a, v).is_err());
        }
    }
    #[test]
    fn names_indices_events_and_json_shape_cannot_select_another_control() {
        let s = session();
        for name in [
            "ReelToReel#01#input#0",
            "ReelToReel#4#input#0",
            "ReelToReel#1#output#0",
            "Reel To Reel#1#input#0",
            "ReelToReel#1#input#00",
            "ReelToReel#1#input#999",
            "ReelToReel#1#input#0#x",
        ] {
            assert!(
                s.resolve(owner(), &frame(name, serde_json::json!(0.5)))
                    .is_err(),
                "{name}"
            );
        }
        let f = frame("ReelToReel#1#input#0", serde_json::json!(0.5));
        for event in [1, 2, 4, 16, 64] {
            let mut bad = f.clone();
            bad[4] = event;
            assert!(s.resolve(owner(), &bad).is_err());
        }
        assert!(s.resolve(owner(), &f[..f.len() - 1]).is_err());
        let mut cat = f.clone();
        cat.extend(&f);
        assert!(s.resolve(owner(), &cat).is_err());
        let body =
            br#"{"type":"value_from_daw","name":"ReelToReel#1#input#0","value":0.5,"value":0.1}"#;
        let mut bad = (body.len() as u32).to_le_bytes().to_vec();
        bad.push(32);
        bad.extend(body);
        assert!(s.resolve(owner(), &bad).is_err());
    }
    #[test]
    fn binding_changes_and_release_invalidate_all_previously_queued_work() {
        let mut s = session();
        let a = action(&s, "ReelToReel#1#input#0", serde_json::json!(0.5));
        let another = session();
        assert!(another.validate_action(owner(), &a).is_err());
        let wrong = Owner::new(u64::MAX, 2, 4, 2).unwrap();
        assert!(s.validate_action(wrong, &a).is_err());
        assert!(s.replace_bindings(wrong, &[]).is_err());
        s.validate_action(owner(), &a).unwrap();
        s.replace_bindings(owner(), &[binding()]).unwrap();
        assert!(s.validate_action(owner(), &a).is_err());
        assert!(s.feedback(owner(), &a, 50.0).is_err());
        s.invalidate();
        assert!(s
            .resolve(owner(), &frame("Change", serde_json::json!(0.5)))
            .is_err());
        assert!(s.replace_bindings(owner(), &[]).is_err());
    }
    #[test]
    fn invalid_assignments_are_atomic_and_leave_the_confirmed_table_intact() {
        let mut s = session();
        let a = action(&s, "ReelToReel#1#input#0", serde_json::json!(0.5));
        for bad in [
            vec![binding(), binding()],
            vec![Binding {
                automation_idx: 48,
                ..binding()
            }],
            vec![Binding {
                automation_slot: 4,
                ..binding()
            }],
            vec![Binding {
                physical_slot: 4,
                ..binding()
            }],
            vec![
                binding(),
                Binding {
                    automation_slot: 2,
                    physical_slot: 1,
                    ..binding()
                },
            ],
            vec![
                binding(),
                Binding {
                    automation_slot: 2,
                    instance: 4,
                    ..binding()
                },
            ],
        ] {
            assert!(s.replace_bindings(owner(), &bad).is_err());
            s.validate_action(owner(), &a).unwrap();
        }
        s.revision = u64::MAX;
        assert!(s.replace_bindings(owner(), &[]).is_err());
        assert_eq!(s.bindings.len(), 1);
    }
    #[test]
    fn unassigned_and_change_events_never_become_parameter_actions() {
        let s = session();
        assert!(matches!(
            s.resolve(owner(), &frame("Change", serde_json::json!(0.5)))
                .unwrap(),
            Resolution::Change
        ));
        assert!(matches!(
            s.resolve(
                owner(),
                &frame("ReelToReel#0#input#0", serde_json::json!(0.5))
            )
            .unwrap(),
            Resolution::Unassigned
        ));
        assert!(s
            .feedback(
                owner(),
                &action(&s, "ReelToReel#1#input#0", serde_json::json!(0.5)),
                101.0
            )
            .is_err());
    }
    #[test]
    fn owners_require_real_dedicated_addresses_and_explicit_feature_profiles() {
        for (epoch, lease, master, width) in [
            (0, 1, 4, 1),
            (1, 0, 4, 1),
            (1, 1, 3, 1),
            (1, 1, 36, 1),
            (1, 1, 5, 2),
            (1, 1, 35, 2),
            (1, 1, 4, 0),
            (1, 1, 4, 3),
        ] {
            assert!(Owner::new(epoch, lease, master, width).is_err());
        }
        assert!(Owner::new(1, 1, 35, 1).is_ok());
        assert!(Owner::new(1, 1, 34, 2).is_ok());
        assert!(Catalog::stock(0).is_err());
        assert!(Catalog::stock(5).is_err());
        for slots in 1..=4 {
            let c = Catalog::stock(slots).unwrap();
            assert_eq!(
                c.definitions
                    .effects
                    .iter()
                    .map(|e| e.parameters.len())
                    .sum::<usize>(),
                489
            );
        }
    }
}
