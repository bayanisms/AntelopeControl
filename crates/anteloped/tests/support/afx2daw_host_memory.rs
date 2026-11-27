//! Shared simulated device for host unit and real-process tests. No device I/O.
use super::*;

pub(super) struct State {
    pub(super) profile: Profile,
    pub(super) channels: ChannelStatus,
    pub(super) docs: BTreeMap<u8, settings::Document>,
    pub(super) operations: Vec<ChannelOperation>,
    pub(super) next: u64,
    pub(super) fail_restore: bool,
    pub(super) fail_allocate: bool,
    pub(super) profile_after_prepare: Option<u8>,
    pub(super) empty_instance_tail: u8,
    pub(super) origins: BTreeMap<u64, ChannelKey>,
}
pub(super) struct Memory {
    pub(super) state: Mutex<State>,
    pub(super) block: AtomicBool,
    pub(super) entered: AtomicBool,
    pub(super) online: AtomicBool,
}
impl Memory {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                profile: Profile { epoch: 7, slots: 2 },
                channels: ChannelStatus::default(),
                docs: BTreeMap::new(),
                operations: Vec::new(),
                next: 0,
                fail_restore: false,
                fail_allocate: false,
                profile_after_prepare: None,
                empty_instance_tail: 0,
                origins: BTreeMap::new(),
            }),
            block: AtomicBool::new(false),
            entered: AtomicBool::new(false),
            online: AtomicBool::new(true),
        })
    }
}
pub(super) fn memory_orders(
    lease: &ChannelLease,
    empty_instance_tail: u8,
) -> Vec<Vec<ac_ipc::AfxSlotIdentity>> {
    (0..lease.key.width)
        .map(|offset| {
            let mut order = vec![
                ac_ipc::AfxSlotIdentity {
                    type_id: 0,
                    inst: empty_instance_tail
                };
                4
            ];
            for b in &lease.bindings {
                order[usize::from(b.physical_slot)] = ac_ipc::AfxSlotIdentity {
                    type_id: b.type_id,
                    inst: b.instance + offset,
                };
            }
            order
        })
        .collect()
}
impl Memory {
    pub(super) fn reconnect(&self, epoch: u64) {
        self.online.store(true, Ordering::Release);
        let mut s = self.state.lock();
        let lost = std::mem::take(&mut s.channels.leases);
        s.channels.orphaned_leases.extend(lost);
        s.profile.epoch = epoch;
        s.channels.device_epoch = epoch;
        s.channels.prepared = false;
    }
}
impl Backend for Memory {
    fn capacities(&self) -> Option<BTreeMap<u8, u8>> {
        Some((1..=90).map(|t| (t, 16)).collect())
    }
    fn profile(&self) -> Result<Profile, String> {
        if !self.online.load(Ordering::Acquire) {
            return Err("memory device disconnected".into());
        }
        Ok(self.state.lock().profile)
    }
    fn channels(&self) -> ChannelStatus {
        self.state.lock().channels.clone()
    }
    fn observed(&self, key: ChannelKey) -> Result<Observation, String> {
        let state = self.state.lock();
        Ok(Observation {
            document: state
                .docs
                .get(&key.master)
                .cloned()
                .ok_or("missing memory-only observation")?,
            binding_revision: state
                .channels
                .leases
                .iter()
                .find(|l| l.key == key)
                .ok_or("missing memory-only lease")?
                .binding_revision,
            bindings: state
                .channels
                .leases
                .iter()
                .find(|l| l.key == key)
                .unwrap()
                .bindings
                .clone(),
            orders: memory_orders(
                state.channels.leases.iter().find(|l| l.key == key).unwrap(),
                state.empty_instance_tail,
            ),
        })
    }
    fn execute(
        &self,
        op: ChannelOperation,
        cancel: Arc<AtomicBool>,
        _: Duration,
    ) -> Result<ChannelReply, String> {
        if matches!(
            op,
            ChannelOperation::RestoreSettings { .. }
                | ChannelOperation::Prepare
                | ChannelOperation::ReclaimAll { .. }
                | ChannelOperation::AdoptSaved { .. }
                | ChannelOperation::Release { .. }
        ) {
            self.entered.store(true, Ordering::Release);
            let until = Instant::now() + Duration::from_secs(3);
            while self.block.load(Ordering::Acquire)
                && !cancel.load(Ordering::Acquire)
                && Instant::now() < until
            {
                thread::sleep(Duration::from_millis(2));
            }
        }
        if cancel.load(Ordering::Acquire) {
            return Err("memory-only cancellation".into());
        }
        let mut s = self.state.lock();
        s.operations.push(op.clone());
        let allow_saved = matches!(op, ChannelOperation::AdoptSaved { .. });
        match op {
            ChannelOperation::ReclaimAll { claims, retired }
            | ChannelOperation::AdoptSaved { claims, retired } => {
                let mut old = Vec::new();
                for claim in &claims {
                    let lease = s
                        .channels
                        .orphaned_leases
                        .iter()
                        .chain(s.channels.leases.iter())
                        .find(|l| {
                            s.origins.get(&l.key.lease_id).copied().unwrap_or(l.key) == claim.origin
                        })
                        .cloned()
                        .or_else(|| {
                            (allow_saved
                                && !s.channels.prepared
                                && s.channels.leases.is_empty()
                                && s.channels.orphaned_leases.is_empty())
                            .then(|| ChannelLease {
                                key: claim.origin,
                                phase: ChannelPhase::Faulted,
                                error: None,
                                bindings: claim.bindings.clone(),
                                binding_revision: 1,
                            })
                        })
                        .ok_or("missing retained memory owner")?;
                    if memory_orders(&lease, s.empty_instance_tail) != claim.orders
                        || s.docs.get(&lease.key.master)
                            != Some(&settings::decode_native(&claim.document, s.profile.slots)?)
                    {
                        return Err("memory recovery conflict".into());
                    }
                    old.push(lease);
                }
                for previous in &old {
                    if previous.key.device_epoch != s.profile.epoch {
                        s.origins.remove(&previous.key.lease_id);
                    }
                }
                let mut results = Vec::new();
                for (claim, previous) in claims.iter().zip(old) {
                    if previous.key.device_epoch == s.profile.epoch {
                        results.push(ac_ipc::afx2daw::RecoveryResult {
                            origin: claim.origin,
                            lease: Some(previous),
                        });
                        continue;
                    }
                    s.next += 1;
                    let key = ChannelKey {
                        device_epoch: s.profile.epoch,
                        lease_id: s.next,
                        ..claim.origin
                    };
                    let lease = ChannelLease {
                        key,
                        binding_revision: previous.binding_revision + 1,
                        phase: ChannelPhase::Active,
                        error: None,
                        bindings: claim.bindings.clone(),
                    };
                    s.channels.orphaned_leases.retain(|l| l.key != previous.key);
                    s.origins.insert(key.lease_id, claim.origin);
                    s.channels.leases.push(lease.clone());
                    results.push(ac_ipc::afx2daw::RecoveryResult {
                        origin: claim.origin,
                        lease: Some(lease),
                    });
                }
                s.channels.prepared = true;
                s.channels.device_epoch = s.profile.epoch;
                for key in retired {
                    for strip in key.master..key.master + key.width {
                        if !s.channels.excluded_strips.contains(&strip) {
                            s.channels.excluded_strips.push(strip);
                        }
                    }
                }
                Ok(ChannelReply::Recovered(results))
            }
            ChannelOperation::Prepare => {
                s.channels.prepared = true;
                s.channels.device_epoch = s.profile.epoch;
                if let Some(slots) = s.profile_after_prepare {
                    s.profile.slots = slots;
                }
                Ok(ChannelReply::Status(s.channels.clone()))
            }
            ChannelOperation::Allocate { width } => {
                let master = (4..36)
                    .find(|n| {
                        (*n % 2 == 0 || width == 1)
                            && *n + width <= 36
                            && (0..width).all(|offset| {
                                !s.channels.excluded_strips.contains(&(*n + offset))
                                    && !s.channels.leases.iter().any(|l| {
                                        (l.key.master..l.key.master + l.key.width)
                                            .contains(&(*n + offset))
                                    })
                            })
                    })
                    .ok_or("full")?;
                s.next += 1;
                let key = ChannelKey {
                    device_epoch: s.profile.epoch,
                    lease_id: s.next,
                    master,
                    width,
                };
                let l = ChannelLease {
                    key,
                    phase: ChannelPhase::Active,
                    error: None,
                    bindings: Vec::new(),
                    binding_revision: 1,
                };
                s.channels.leases.push(l.clone());
                s.docs.insert(
                    master,
                    settings::Document {
                        effects: Vec::new(),
                        slots: Vec::new(),
                    },
                );
                if s.fail_allocate {
                    return Err("allocation failed after reserving its scope".into());
                }
                Ok(ChannelReply::Lease(l))
            }
            ChannelOperation::RestoreSettings { key, memento } => {
                s.docs.insert(key.master, settings::decode(&memento, 2)?);
                if s.fail_restore {
                    return Err("injected partial restore; no retry".into());
                }
                let slots = s.docs[&key.master].slots.clone();
                let types: Vec<_> = s.docs[&key.master]
                    .effects
                    .iter()
                    .map(|e| e.type_id)
                    .collect();
                let l = s.channels.leases.iter_mut().find(|l| l.key == key).unwrap();
                l.binding_revision += 1;
                l.bindings = types
                    .iter()
                    .enumerate()
                    .map(|(i, t)| ac_ipc::afx2daw::ChannelBinding {
                        type_id: *t,
                        instance: i as u8 * key.width,
                        physical_slot: i as u8,
                        automation_slot: slots[i],
                    })
                    .collect();
                Ok(ChannelReply::Settings(settings::encode_document(
                    &s.docs[&key.master],
                )?))
            }
            ChannelOperation::RestoreNativeSettings {
                key,
                document,
                binding_revision,
            } => {
                let current = s.channels.leases.iter().find(|l| l.key == key).unwrap();
                if binding_revision.is_some_and(|r| r != current.binding_revision.to_string()) {
                    return Err("stale native restore".into());
                }
                let doc = settings::decode_native(&document, 2)?;
                let l = s.channels.leases.iter_mut().find(|l| l.key == key).unwrap();
                l.binding_revision += 1;
                l.bindings = doc
                    .effects
                    .iter()
                    .zip(&doc.slots)
                    .enumerate()
                    .map(|(i, (e, slot))| ac_ipc::afx2daw::ChannelBinding {
                        type_id: e.type_id,
                        instance: i as u8 * key.width,
                        physical_slot: i as u8,
                        automation_slot: *slot,
                    })
                    .collect();
                s.docs.insert(key.master, doc.clone());
                Ok(ChannelReply::Settings(settings::encode_native(&doc)))
            }
            ChannelOperation::EditNativeParameter {
                key,
                binding_revision,
                slot,
                type_id,
                edit,
            } => {
                let l = s.channels.leases.iter().find(|l| l.key == key).unwrap();
                if binding_revision != l.binding_revision.to_string() {
                    return Err("stale native field".into());
                }
                let doc = s.docs.get_mut(&key.master).unwrap();
                let e = doc.effects.get_mut(usize::from(slot)).unwrap();
                assert_eq!(e.type_id, type_id);
                *e = settings::apply_native_edit(e, &edit)?;
                Ok(ChannelReply::Settings(settings::encode_native(doc)))
            }
            ChannelOperation::Control {
                key,
                intent: ac_ipc::ControlIntent::EditAfxRack { edit, .. },
                ..
            } => {
                let doc = s.docs.get_mut(&key.master).unwrap();
                match edit {
                    ac_ipc::AfxRackEdit::Remove { slot } => {
                        doc.effects.remove(usize::from(slot));
                        doc.slots.remove(usize::from(slot));
                    }
                    ac_ipc::AfxRackEdit::Move { from, to } => {
                        let e = doc.effects.remove(usize::from(from));
                        let slot = doc.slots.remove(usize::from(from));
                        doc.effects.insert(usize::from(to), e);
                        doc.slots.insert(usize::from(to), slot);
                    }
                    _ => return Err("unexpected memory rack edit".into()),
                }
                let value = settings::encode_native(doc);
                let l = s.channels.leases.iter_mut().find(|l| l.key == key).unwrap();
                match edit {
                    ac_ipc::AfxRackEdit::Remove { slot } => {
                        l.bindings.remove(usize::from(slot));
                    }
                    ac_ipc::AfxRackEdit::Move { from, to } => {
                        let b = l.bindings.remove(usize::from(from));
                        l.bindings.insert(usize::from(to), b);
                    }
                    _ => unreachable!(),
                }
                for (position, b) in l.bindings.iter_mut().enumerate() {
                    b.physical_slot = position as u8;
                }
                l.binding_revision += 1;
                Ok(ChannelReply::Settings(value))
            }
            ChannelOperation::Automate {
                key,
                frame_hex,
                binding_revision,
            } => {
                let l = s.channels.leases.iter().find(|l| l.key == key).unwrap();
                if l.binding_revision.to_string() != binding_revision {
                    return Err("stale native assignment; no SET transmitted".into());
                }
                let v: Value =
                    serde_json::from_slice(&hex::decode(frame_hex).unwrap()[5..]).unwrap();
                let n = v["name"].as_str().unwrap();
                let doc = s.docs.get_mut(&key.master).unwrap();
                let assigned = n.split('#').nth(1).unwrap().parse::<u8>().unwrap();
                let position = doc
                    .effects
                    .iter()
                    .zip(&doc.slots)
                    .position(|(e, slot)| e.type_id == 46 && *slot == assigned)
                    .unwrap();
                let config = &mut doc.effects[position].config;
                // Independent narrow fake: actual Reel field/range semantics, no device I/O.
                if n.ends_with("#input#0") {
                    config["input"] =
                        ((v["value"].as_f64().unwrap() * 100.).round_ties_even() as i64).into();
                } else if n.ends_with("#output#7") {
                    config["output"] =
                        ((v["value"].as_f64().unwrap() * 100.).round_ties_even() as i64).into();
                } else {
                    return Err("unexpected test automation".into());
                }
                Ok(ChannelReply::Automation(AutomationReceipt {
                    disposition: AutomationDisposition::Applied,
                    control: None,
                    suppress_immediate_feedback: true,
                }))
            }
            ChannelOperation::ReadNativeSettings { key } => Ok(ChannelReply::Settings(
                settings::encode_native(&s.docs[&key.master]),
            )),
            ChannelOperation::ReadSettings { key } => Ok(ChannelReply::Settings(
                settings::encode_document(&s.docs[&key.master])?,
            )),
            ChannelOperation::Release { key } | ChannelOperation::ReleaseRetired { key } => {
                s.channels.leases.retain(|l| l.key != key);
                if matches!(op, ChannelOperation::ReleaseRetired { .. }) {
                    s.channels
                        .excluded_strips
                        .extend(key.master..key.master + key.width);
                }
                s.docs.remove(&key.master);
                Ok(ChannelReply::Status(s.channels.clone()))
            }
            ChannelOperation::Stop => {
                assert!(s.channels.leases.is_empty());
                s.channels.prepared = false;
                Ok(ChannelReply::Status(s.channels.clone()))
            }
            _ => Err("unsupported memory-only operation".into()),
        }
    }
}
