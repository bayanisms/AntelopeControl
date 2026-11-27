//! Read-only reconnect adoption. Every scope is verified before any lease is
//! renewed; a lost reply is idempotent through the original logical owner key.
use super::*;
use ac_ipc::afx2daw::{RecoveryClaim, RecoveryResult};

fn source(channels: &Channels, lease: &ChannelLease) -> ChannelKey {
    channels
        .origins
        .get(&lease.key.lease_id)
        .copied()
        .unwrap_or(lease.key)
}
fn previous(channels: &Channels, claim: &RecoveryClaim) -> Result<Option<ChannelLease>, String> {
    let found: Vec<_> = channels
        .leases
        .values()
        .chain(channels.orphaned.iter())
        .filter(|lease| source(channels, lease) == claim.origin)
        .collect();
    if found.is_empty() && claim.release_requested && channels.released.contains(&claim.origin) {
        return Ok(None);
    }
    if found.len() != 1 {
        return Err(refuse("recovery has no unique retained logical owner"));
    }
    let lease = found[0];
    if lease.key.master != claim.origin.master
        || lease.key.width != claim.origin.width
        || lease.bindings != claim.bindings
    {
        return Err(refuse(
            "recovery identity or assignment differs from its retained lease",
        ));
    }
    Ok(Some(lease.clone()))
}
fn validate(
    channels: &Channels,
    claims: &[RecoveryClaim],
    epoch: u64,
    slots: u8,
    allow_current_epoch: bool,
) -> Result<Vec<settings::Document>, String> {
    if claims.len() > 32 {
        return Err(refuse("too many recovery scopes"));
    }
    let mut used = BTreeSet::new();
    let mut origins = BTreeSet::new();
    claims
        .iter()
        .map(|claim| {
            let key = claim.origin;
            if key.device_epoch == 0
                || (!allow_current_epoch && key.device_epoch == epoch)
                || key.lease_id == 0
                || !origins.insert((key.device_epoch, key.lease_id))
                || !(4..=35).contains(&key.master)
                || !matches!(key.width, 1 | 2)
                || key.master + key.width > 36
                || (key.width == 2 && key.master % 2 != 0)
                || claim.orders.len() != usize::from(key.width)
                || claim.orders.iter().any(|r| r.len() != 4)
                || !(key.master..key.master + key.width).all(|n| used.insert(n))
            {
                return Err(refuse(
                    "invalid, overlapping or current-epoch recovery scope",
                ));
            }
            let document =
                settings::decode_native(&claim.document, slots).map_err(|e| refuse(&e))?;
            if document.effects.len() != claim.bindings.len() {
                return Err(refuse("recovery binding count differs"));
            }
            for (position, binding) in claim.bindings.iter().enumerate() {
                if usize::from(binding.physical_slot) != position
                    || binding.type_id != document.effects[position].type_id
                    || binding.automation_slot != document.slots[position]
                    || claim.orders[0][position]
                        != (ac_ipc::AfxSlotIdentity {
                            type_id: binding.type_id,
                            inst: binding.instance,
                        })
                {
                    return Err(refuse(
                        "recovery bindings do not describe its confirmed chain",
                    ));
                }
            }
            if claim
                .orders
                .iter()
                .any(|r| r.iter().filter(|s| s.type_id != 0).count() != document.effects.len())
            {
                return Err(refuse("recovery order length differs"));
            }
            previous(channels, claim)?;
            Ok(document)
        })
        .collect()
}
pub(super) fn execute<I: QualificationIo>(
    core: &DaemonCore,
    io: &mut I,
    p: &mut Protocol,
    job: &ChannelJob,
    claims: &[RecoveryClaim],
    allow_saved: bool,
    retired: &[ChannelKey],
) -> Result<ChannelReply, String> {
    check(core, job.epoch, job)?;
    let slots = core
        .snapshot()
        .read_hydration
        .afx_limits
        .ok_or_else(|| refuse("recovery profile unavailable"))?
        .slots_per_strip;
    let mut source = core.afx2daw_channels.lock().clone();
    let virgin = |c: &Channels| {
        c.epoch == 0
            && c.next_id == 0
            && !c.prepared
            && c.leases.is_empty()
            && c.orphaned.is_empty()
            && c.origins.is_empty()
            && c.released.is_empty()
    };
    let importing = allow_saved && claims.iter().any(|claim| previous(&source, claim).is_err());
    if importing {
        if !virgin(&source) {
            return Err(refuse(
                "unrecognized saved ownership requires a fresh daemon",
            ));
        }
        source.orphaned = claims
            .iter()
            .map(|claim| ChannelLease {
                key: claim.origin,
                phase: ChannelPhase::Faulted,
                error: None,
                bindings: claim.bindings.clone(),
                binding_revision: 1,
            })
            .collect();
    }
    let documents = validate(&source, claims, job.epoch, slots, allow_saved && !importing)?;
    let mut addresses: BTreeSet<_> = claims
        .iter()
        .flat_map(|c| c.origin.master..c.origin.master + c.origin.width)
        .collect();
    if retired.len() > 32
        || retired.iter().any(|k| {
            k.device_epoch == 0
                || k.lease_id == 0
                || !(4..=35).contains(&k.master)
                || !matches!(k.width, 1 | 2)
                || k.master + k.width > 36
                || (k.width == 2 && k.master % 2 != 0)
                || !(k.master..k.master + k.width).all(|s| addresses.insert(s))
        })
    {
        return Err(refuse("invalid or overlapping retired saved address"));
    }
    let mut retained_before: Vec<_> = {
        claims
            .iter()
            .map(|c| previous(&source, c))
            .collect::<Result<_, _>>()?
    };
    let mut state = read(core, io, p, job.epoch, job)?;
    if importing {
        for (claim, retained) in claims.iter().zip(&mut retained_before) {
            if claim.release_requested
                && !linked(&state, claim.origin.master)?
                && (claim.origin.master..claim.origin.master + claim.origin.width)
                    .all(|s| empty(&state, s))
            {
                source.orphaned.retain(|l| l.key != claim.origin);
                source.released.push(claim.origin);
                *retained = None;
            }
        }
    }
    let topology = |s: &ReadHydration| -> Result<(), String> {
        for (claim, retained) in claims.iter().zip(&retained_before) {
            if retained.is_none() {
                if !(claim.origin.master..claim.origin.master + claim.origin.width)
                    .all(|strip| empty(s, strip))
                    || linked(s, claim.origin.master)?
                {
                    return Err(refuse(
                        "released recovery scope is no longer empty and unlinked",
                    ));
                }
                continue;
            }
            for (offset, order) in claim.orders.iter().enumerate() {
                if s.afx_strips.get(&(claim.origin.master + offset as u8)) != Some(order) {
                    return Err(refuse(
                        "recovery hardware order differs; saved settings retained",
                    ));
                }
            }
            if linked(s, claim.origin.master)? != (claim.origin.width == 2) {
                return Err(refuse(
                    "recovery stereo link differs; saved settings retained",
                ));
            }
        }
        Ok(())
    };
    topology(&state)?;
    for (claim, retained) in claims.iter().zip(&retained_before) {
        if retained.is_none() {
            continue;
        }
        let key = ChannelKey {
            device_epoch: job.epoch,
            ..claim.origin
        };
        state = settings::load_scope_parameters(core, io, p, job, key, &state)?;
    }
    // The final rack/link observation must still describe the parameter reads.
    state = read(core, io, p, job.epoch, job)?;
    topology(&state)?;
    for ((claim, expected), retained) in claims.iter().zip(&documents).zip(&retained_before) {
        if retained.is_none() {
            continue;
        }
        let key = ChannelKey {
            device_epoch: job.epoch,
            ..claim.origin
        };
        if settings::observed_owned(&state, key, &claim.bindings)? != *expected {
            return Err(refuse(
                "recovery hardware parameters differ; saved settings retained",
            ));
        }
    }
    check(core, job.epoch, job)?;
    // Match disconnect's lock order so lease publication cannot cross epochs.
    let mode = core.transport_mode.lock();
    let active = core.read_only_epoch.lock();
    if *mode != TransportMode::DeviceControl || *active != job.epoch {
        return Err(refuse("connection changed before saved ownership commit"));
    }
    let mut actual = core.afx2daw_channels.lock();
    {
        let snapshot = core.snapshot.read();
        if !snapshot.connected
            || snapshot.read_hydration.device_epoch != job.epoch
            || snapshot.read_hydration.progress.phase != ac_ipc::HydrationPhase::Ready
            || snapshot
                .read_hydration
                .afx_limits
                .map(|p| p.slots_per_strip)
                != Some(slots)
        {
            return Err(refuse(
                "processing profile changed during saved-state comparison",
            ));
        }
    }
    if importing && !virgin(&actual) {
        return Err(refuse(
            "another owner appeared during saved-state comparison",
        ));
    }
    // Commit software ownership as one change after every scope is verified.
    let mut channels = if importing { source } else { actual.clone() };
    if retired.iter().any(|k| {
        channels.orphaned.iter().any(|l| {
            (k.master..k.master + k.width)
                .any(|s| (l.key.master..l.key.master + l.key.width).contains(&s))
        })
    }) {
        return Err(refuse("retired address overlaps retained ownership"));
    }
    let retained: Vec<_> = claims
        .iter()
        .map(|c| previous(&channels, c))
        .collect::<Result<_, _>>()?;
    let existing: BTreeSet<_> = retained
        .iter()
        .flatten()
        .filter(|l| l.key.device_epoch == job.epoch)
        .map(|l| l.key.lease_id)
        .collect();
    if channels.leases.keys().any(|id| !existing.contains(id)) {
        return Err(refuse("another active owner prevents recovery"));
    }
    let needed = retained
        .iter()
        .flatten()
        .filter(|l| l.key.device_epoch != job.epoch)
        .count() as u64;
    channels
        .next_id
        .checked_add(needed)
        .ok_or_else(|| refuse("recovery lease sequence exhausted"))?;
    for old in retained.iter().flatten() {
        old.binding_revision
            .checked_add(1)
            .ok_or_else(|| refuse("recovery binding sequence exhausted"))?;
    }
    if !channels.prepared || channels.epoch != job.epoch {
        channels.prepare(&state)?;
    }
    for old in retained
        .iter()
        .flatten()
        .filter(|old| old.key.device_epoch != job.epoch)
    {
        channels.origins.remove(&old.key.lease_id);
    }
    let mut recovered = Vec::new();
    for (claim, old) in claims.iter().zip(retained) {
        let Some(old) = old else {
            for strip in claim.origin.master..claim.origin.master + claim.origin.width {
                channels.reserved.remove(&strip);
                channels.excluded.insert(strip);
            }
            recovered.push(RecoveryResult {
                origin: claim.origin,
                lease: None,
            });
            continue;
        };
        if old.key.device_epoch == job.epoch {
            recovered.push(RecoveryResult {
                origin: claim.origin,
                lease: Some(old),
            });
            continue;
        }
        channels.next_id += 1;
        let key = ChannelKey {
            device_epoch: job.epoch,
            lease_id: channels.next_id,
            ..claim.origin
        };
        let revision = old
            .binding_revision
            .checked_add(1)
            .ok_or_else(|| refuse("recovery binding sequence exhausted"))?;
        let lease = ChannelLease {
            key,
            phase: ChannelPhase::Active,
            error: None,
            bindings: claim.bindings.clone(),
            binding_revision: revision,
        };
        channels.orphaned.retain(|l| l.key != old.key);
        channels.origins.insert(key.lease_id, claim.origin);
        for strip in key.master..key.master + key.width {
            channels.reserved.insert(strip);
            channels.excluded.remove(&strip);
        }
        channels.leases.insert(key.lease_id, lease.clone());
        recovered.push(RecoveryResult {
            origin: claim.origin,
            lease: Some(lease),
        });
    }
    channels.error = None;
    for key in retired {
        for strip in key.master..key.master + key.width {
            channels.reserved.remove(&strip);
            channels.excluded.insert(strip);
        }
        if !channels.released.contains(key) {
            channels.released.push(*key);
        }
    }
    if channels.released.len() > 128 {
        let excess = channels.released.len() - 128;
        channels.released.drain(..excess);
    }
    *actual = channels;
    Ok(ChannelReply::Recovered(recovered))
}
