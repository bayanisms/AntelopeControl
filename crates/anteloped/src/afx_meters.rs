//! Passive meter authority for the synchronous primary owner. Never issues I/O.
use ac_ipc::{HydrationPhase, ReadHydration};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub(crate) const MAX_AGE: Duration = Duration::from_millis(750);

#[derive(Default)]
pub(crate) struct MeterCache {
    epoch: u64,
    generation: u64,
    revision: u64,
    fingerprint: Option<Value>,
    layout: Option<Value>,
    configs: Value,
    pending_write: bool,
    armed: bool,
    observed_at: Option<Instant>,
    sample: Option<Value>,
    clips: BTreeMap<String, u64>,
}

fn template(state: &ReadHydration, epoch: u64) -> Option<(Value, Value)> {
    if epoch == 0
        || state.device_epoch != epoch
        || state.fixture_origin.is_some()
        || !matches!(
            state.progress.phase,
            HydrationPhase::Ready | HydrationPhase::Partial
        )
        || state.afx_addressed.len() != 36
        || state.afx_strips.len() != 36
        || state
            .errors
            .keys()
            .any(|k| k == "get_afx_order" || k.starts_with("get_afx_strip_order#"))
    {
        return None;
    }
    let limits = state.afx_limits.as_ref()?;
    if !(1..=4).contains(&limits.slots_per_strip) {
        return None;
    }
    let mut strips = vec![];
    let mut configs = serde_json::Map::new();
    for channel in 0..36 {
        if !state.afx_addressed.contains(&channel) {
            return None;
        }
        let slots = state.afx_strips.get(&channel)?;
        if slots.len() != 4 {
            return None;
        }
        let active =
            channel < limits.input_channels || (4..4 + limits.daw_channels).contains(&channel);
        if active
            && slots.iter().filter(|s| s.type_id != 0).count() > usize::from(limits.slots_per_strip)
        {
            return None;
        }
        for slot in slots.iter().filter(|s| s.type_id != 0) {
            let key = format!("{}#{}", slot.type_id, slot.inst);
            let value = state.afx_configs.get(&key);
            configs.insert(
                key,
                json!({"enabled":value.and_then(|v|v.get("enabled")),
                "meter_select":value.and_then(|v|v.get("meter_select"))}),
            );
        }
        strips.push(json!({"channel":channel,"visible":true,"slots":slots}));
    }
    let layout = json!({"input_channels":limits.input_channels,"daw_channels":limits.daw_channels,
        "strips":strips,"created":true,"data_hex":"00".repeat(304)});
    let input = serde_json::from_value(layout.clone()).ok()?;
    ac_device::afx_meters::decode(input).ok()?;
    Some((layout, Value::Object(configs)))
}

fn clip_point(type_id: u8, mode: Option<u64>) -> Option<(u8, bool)> {
    static SPECS: OnceLock<Value> = OnceLock::new();
    let specs = SPECS.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_meter_display_1.9.22.json"
        ))
        .expect("stock meter display metadata")
    });
    let peak = &specs["effects"][type_id.to_string()]["peakmeter"];
    if peak["tape"] == true {
        return Some((
            specs["tape_behaviors"].get(usize::try_from(mode?).ok()?)?["clip"]
                .as_u64()?
                .try_into()
                .ok()?,
            true,
        ));
    }
    if peak["clip_only"] == true {
        return Some((0, false));
    }
    if peak["clip_on_min"] == true {
        return Some((peak["min"].as_u64()?.try_into().ok()?, false));
    }
    None
}

impl MeterCache {
    pub fn update_layout(&mut self, state: &ReadHydration, epoch: u64) {
        let candidate = template(state, epoch);
        let fingerprint = candidate
            .as_ref()
            .map(|(l, c)| json!({"epoch":epoch.to_string(),"layout":l,"configs":c}));
        let changed = self.epoch != epoch || self.fingerprint != fingerprint;
        if changed {
            let Some(generation) = self.generation.checked_add(1) else {
                self.layout = None;
                self.fingerprint = None;
                self.sample = None;
                self.armed = false;
                self.pending_write = true;
                return;
            };
            self.generation = generation;
            self.armed = false;
            self.sample = None;
            self.observed_at = None;
            self.clips.clear();
        }
        self.epoch = epoch;
        self.fingerprint = fingerprint;
        self.layout = candidate.as_ref().map(|v| v.0.clone());
        self.configs = candidate.map(|v| v.1).unwrap_or(Value::Null);
        // Publication is required after a potentially mutating write. A
        // pre-GET drain during the transaction cannot renew old authority.
        self.pending_write = false;
    }

    pub fn invalidate_before_set(&mut self, epoch: u64) {
        if self.epoch == epoch {
            self.pending_write = true;
            self.armed = false;
            self.sample = None;
            self.observed_at = None;
        }
    }

    pub fn needs_drain(&self, epoch: u64) -> bool {
        self.epoch == epoch && self.layout.is_some() && !self.pending_write && !self.armed
    }

    pub fn queue_drained(&mut self, epoch: u64) {
        if self.needs_drain(epoch) {
            self.armed = true;
        }
    }

    pub fn reject_sample(&mut self, epoch: u64) {
        if self.epoch == epoch {
            self.armed = false;
            self.sample = None;
            self.observed_at = None;
        }
    }

    pub fn observe(&mut self, epoch: u64, data: &[u8], now: Instant) {
        if epoch != self.epoch || self.pending_write || !self.armed {
            return;
        }
        let Some(mut layout) = self.layout.clone() else {
            return;
        };
        layout["data_hex"] = Value::String(hex::encode(data));
        let Ok(input) = serde_json::from_value(layout) else {
            return;
        };
        let Ok(mut decoded) = ac_device::afx_meters::decode(input) else {
            self.reject_sample(epoch);
            return;
        };
        let Some(revision) = self.revision.checked_add(1) else {
            self.armed = false;
            self.sample = None;
            return;
        };
        self.revision = revision;
        for row in decoded["records"].as_array_mut().expect("meter records") {
            let tid = row["type_id"].as_u64().unwrap() as u8;
            let key = format!("{}#{}", tid, row["inst"]);
            let config = &self.configs[&key];
            row["enabled"] = config["enabled"].clone();
            row["meter_select"] = config["meter_select"].clone();
            let identity = format!("{}:{}:{}", row["channel"], row["slot"], key);
            if config["enabled"] == 1
                && clip_point(tid, config["meter_select"].as_u64()).is_some_and(
                    |(point, clamps)| {
                        if clamps {
                            row["peak_raw"].as_u64().unwrap() <= u64::from(point)
                        } else {
                            row["peak_raw"] == point
                        }
                    },
                )
            {
                self.clips.insert(identity.clone(), revision);
            }
            row["clip_revision"] =
                Value::String(self.clips.get(&identity).copied().unwrap_or(0).to_string());
        }
        self.sample = Some(
            json!({"epoch":epoch.to_string(),"generation":self.generation.to_string(),
            "revision":revision.to_string(),"readings":decoded["records"],
            "unconsumed_hex":decoded["unconsumed_hex"],"consumed_bytes":decoded["consumed_bytes"]}),
        );
        self.observed_at = Some(now);
    }

    pub fn snapshot(&self, state: &ReadHydration, epoch: u64, now: Instant) -> Option<Value> {
        if self.epoch != epoch || self.pending_write || !self.armed {
            return None;
        }
        let age = now.saturating_duration_since(self.observed_at?);
        if age > MAX_AGE {
            return None;
        }
        let (layout, configs) = template(state, epoch)?;
        if self.fingerprint.as_ref()
            != Some(&json!({"epoch":epoch.to_string(),"layout":layout,"configs":configs}))
        {
            return None;
        }
        let mut sample = self.sample.clone()?;
        sample["age_ms"] = Value::from(age.as_millis() as u64);
        Some(sample)
    }
}

pub(crate) fn affects_meters(report: &[u8]) -> bool {
    report.get(..4) == Some(&[0x70, 0, 0, 0])
        && report
            .get(16)
            .is_some_and(|b| matches!(b & 63, 1 | 3 | 4 | 5 | 6 | 21 | 23 | 24 | 25 | 42))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ac_ipc::AfxSlotIdentity;

    fn state(epoch: u64) -> ReadHydration {
        let mut s = ReadHydration {
            device_epoch: epoch,
            afx_limits: Some(ac_schema::AfxLimits {
                input_channels: 2,
                slots_per_strip: 2,
                daw_channels: 32,
            }),
            ..Default::default()
        };
        s.progress.phase = HydrationPhase::Ready;
        for channel in 0..36 {
            s.afx_addressed.insert(channel);
            s.afx_strips.insert(
                channel,
                vec![
                    AfxSlotIdentity {
                        type_id: 0,
                        inst: 0
                    };
                    4
                ],
            );
        }
        s.afx_strips.get_mut(&0).unwrap()[1] = AfxSlotIdentity {
            type_id: 3,
            inst: 0,
        };
        s.afx_strips.get_mut(&0).unwrap()[3] = AfxSlotIdentity {
            type_id: 3,
            inst: 1,
        };
        for id in 0..2 {
            s.afx_configs.insert(
                format!("3#{id}"),
                BTreeMap::from([("enabled".into(), json!(1))]),
            );
        }
        s
    }

    #[test]
    fn full_addressed_scope_requires_empty_queue_and_preserves_sparse_offsets_and_tail() {
        let now = Instant::now();
        let s = state(7);
        let mut cache = MeterCache::default();
        let mut data = vec![50; 304];
        data[..4].copy_from_slice(&[20, 0, 30, 0]);
        cache.observe(7, &data, now);
        assert!(cache.snapshot(&s, 7, now).is_none());
        cache.update_layout(&s, 7);
        assert!(cache.needs_drain(7));
        cache.observe(7, &data, now);
        assert!(cache.snapshot(&s, 7, now).is_none());
        cache.queue_drained(6);
        assert!(cache.needs_drain(7));
        cache.queue_drained(7);
        cache.observe(7, &data, now);
        let v = cache.snapshot(&s, 7, now).unwrap();
        assert_eq!(v["epoch"], "7");
        assert_eq!(v["readings"][0]["slot"], 1);
        assert_eq!(v["readings"][1]["slot"], 3);
        assert_eq!(v["readings"][1]["offset"], 2);
        assert_eq!(v["readings"][1]["peak_raw"], 30);
        assert_eq!(v["unconsumed_hex"], "32".repeat(300));
        assert!(cache
            .snapshot(&s, 7, now + MAX_AGE + Duration::from_millis(1))
            .is_none());
    }

    #[test]
    fn before_set_barrier_cannot_be_renewed_by_transaction_drain_and_clips_survive_poll_gaps() {
        let now = Instant::now();
        let s = state(7);
        let mut cache = MeterCache::default();
        cache.update_layout(&s, 7);
        cache.queue_drained(7);
        cache.observe(7, &vec![0; 304], now);
        cache.observe(7, &vec![96; 304], now);
        assert_eq!(
            cache.snapshot(&s, 7, now).unwrap()["readings"][0]["clip_revision"],
            "1"
        );
        cache.invalidate_before_set(7);
        cache.queue_drained(7);
        cache.observe(7, &vec![0; 304], now);
        assert!(cache.snapshot(&s, 7, now).is_none());
        cache.update_layout(&s, 7);
        assert!(cache.needs_drain(7));
        cache.queue_drained(7);
        cache.observe(7, &vec![96; 304], now);
        assert_eq!(
            cache.snapshot(&s, 7, now).unwrap()["readings"][0]["clip_revision"],
            "1"
        );
        cache.observe(7, &vec![0; 304], now);
        assert_eq!(
            cache.snapshot(&s, 7, now).unwrap()["readings"][0]["clip_revision"],
            "4"
        );
    }

    #[test]
    fn new_layout_bypass_mode_epoch_and_malformed_frames_retire_authority() {
        let now = Instant::now();
        let mut s = state(7);
        let mut cache = MeterCache::default();
        cache.update_layout(&s, 7);
        cache.queue_drained(7);
        cache.observe(7, &vec![0; 304], now);
        let generation = cache.snapshot(&s, 7, now).unwrap()["generation"].clone();
        s.afx_configs
            .get_mut("3#0")
            .unwrap()
            .insert("enabled".into(), json!(0));
        assert!(cache.snapshot(&s, 7, now).is_none());
        cache.update_layout(&s, 7);
        cache.queue_drained(7);
        cache.observe(7, &vec![0; 304], now);
        let v = cache.snapshot(&s, 7, now).unwrap();
        assert_ne!(v["generation"], generation);
        assert_eq!(v["readings"][0]["clip_revision"], "0");
        s.device_epoch = 9;
        cache.update_layout(&s, 9);
        cache.queue_drained(7);
        cache.observe(7, &vec![0; 304], now);
        assert!(cache.snapshot(&s, 9, now).is_none());
        cache.queue_drained(9);
        cache.observe(9, &vec![96; 304], now);
        assert_eq!(cache.snapshot(&s, 9, now).unwrap()["epoch"], "9");
        cache.observe(9, &vec![96; 303], now);
        assert!(cache.snapshot(&s, 9, now).is_none());
        assert!(cache.needs_drain(9));
    }

    #[test]
    fn bulk_partial_duplicate_fixture_and_out_of_profile_topology_are_unavailable() {
        for fault in 0..8 {
            let mut s = state(7);
            match fault {
                0 => {
                    s.afx_addressed.remove(&35);
                }
                1 => {
                    s.afx_strips.remove(&35);
                }
                2 => {
                    s.errors
                        .insert("get_afx_strip_order#4".into(), "timeout".into());
                }
                3 => {
                    s.fixture_origin = Some("offline replay".into());
                }
                4 => {
                    s.afx_strips.get_mut(&0).unwrap()[3].inst = 0;
                }
                5 => {
                    s.afx_limits.as_mut().unwrap().slots_per_strip = 1;
                }
                6 => {
                    s.afx_limits = None;
                }
                7 => {
                    s.progress.phase = HydrationPhase::Hydrating;
                }
                _ => unreachable!(),
            }
            let mut cache = MeterCache::default();
            cache.update_layout(&s, 7);
            assert!(!cache.needs_drain(7), "fault{fault}");
        }
    }

    #[test]
    fn reel_vu_clamped_clip_region_is_retained_between_polls() {
        let now = Instant::now();
        let mut s = state(7);
        s.afx_strips.get_mut(&0).unwrap()[1] = AfxSlotIdentity {
            type_id: 46,
            inst: 0,
        };
        s.afx_configs.insert(
            "46#0".into(),
            BTreeMap::from([
                ("enabled".into(), json!(1)),
                ("meter_select".into(), json!(1)),
            ]),
        );
        let mut cache = MeterCache::default();
        cache.update_layout(&s, 7);
        cache.queue_drained(7);
        cache.observe(7, &vec![4; 304], now);
        cache.observe(7, &vec![96; 304], now);
        assert_eq!(
            cache.snapshot(&s, 7, now).unwrap()["readings"][0]["clip_revision"],
            "1"
        );
    }

    #[test]
    fn only_related_set_payloads_retire_meter_authority() {
        for id in 0..64 {
            let mut raw = vec![0; 320];
            raw[0] = 0x70;
            raw[16] = id;
            assert_eq!(
                affects_meters(&raw),
                matches!(id, 1 | 3 | 4 | 5 | 6 | 21 | 23 | 24 | 25 | 42)
            );
            raw[0] = 0x74;
            assert!(!affects_meters(&raw));
        }
    }

    #[test]
    fn primary_core_publishes_only_after_barrier_and_clears_on_wire_error_and_reconnect() {
        let schema = ac_device::default_report_format_path();
        let core = crate::DaemonCore::new(&schema).unwrap();
        let protocol = ac_proto::Protocol::load(&schema).unwrap();
        let device = ac_device::DeviceInfo {
            path: "scripted://meter-unit".into(),
            vid: 0x23e5,
            pid: 0xa270,
            manufacturer: None,
            product: Some("Discrete4".into()),
            serial: Some("0000000000000".into()),
            usage_page: 0xffa0,
            usage: 1,
            interface_number: 3,
        };
        let epoch = core.begin_read_only_session(&device).unwrap();
        core.publish_read_hydration(state(epoch)).unwrap();
        let mut raw = vec![0; 320];
        raw[0] = 0x83;
        raw[16..].fill(96);
        core.read_only_frame(epoch, &protocol, &raw);
        assert!(core.snapshot().afx_meters.is_none());
        core.meter_queue_drained(epoch);
        core.read_only_frame(epoch, &protocol, &raw);
        assert_eq!(
            core.snapshot().afx_meters.unwrap()["epoch"],
            epoch.to_string()
        );
        core.read_only_frame(epoch, &protocol, &raw[..200]);
        assert!(core.snapshot().afx_meters.is_none());
        core.meter_queue_drained(epoch);
        core.read_only_frame(epoch, &protocol, &raw);
        assert!(core.snapshot().afx_meters.is_some());
        core.end_read_only_session(epoch, "scripted removal");
        assert!(!core.snapshot().connected);
        assert!(core.snapshot().afx_meters.is_none());
        let next = core.begin_read_only_session(&device).unwrap();
        assert_ne!(epoch, next);
        core.publish_read_hydration(state(next)).unwrap();
        core.meter_queue_drained(epoch);
        core.read_only_frame(epoch, &protocol, &raw);
        assert_eq!(core.snapshot().afx_0x83_frames, 0);
        assert!(core.snapshot().afx_meters.is_none());
        core.meter_queue_drained(next);
        core.read_only_frame(next, &protocol, &raw);
        assert_eq!(
            core.snapshot().afx_meters.unwrap()["epoch"],
            next.to_string()
        );
    }
}
