use super::*;
use ac_ipc::close_quiescence::{Scope, Token as CloseToken};
use ac_ipc::session_activity::{Observation, Summary};
fn gate() -> Arc<AdmissionGate> {
    AdmissionGate::with_identity(Some("1".repeat(32)), 123)
}
fn observation() -> Observation {
    Observation {
        snapshot: ac_ipc::DaemonSnapshot::default(),
        activity: Summary {
            daemon_instance_id: "a".repeat(32),
            mutation_revision: 0,
            unsettled_mutations: 0,
            uncertain_since_revision: None,
        },
    }
}
fn connected_observation() -> Observation {
    let mut observed = observation();
    observed.snapshot.connected = true;
    observed.snapshot.device_epoch = 7;
    observed.snapshot.device = Some(ac_ipc::DeviceIdentity {
        serial: "0000000000000".into(),
        product: "Discrete4".into(),
        usage_page: 0xffa0,
        usage: 1,
        interface_number: 3,
    });
    observed
}
fn prepare(gate: &Arc<AdmissionGate>) -> CloseToken {
    gate.close_begin(
        &"2".repeat(32),
        &Scope::from_observation(&observation()),
        || Ok(observation()),
    )
    .unwrap()
    .token
    .unwrap()
}
fn expire(gate: &AdmissionGate) {
    if let CloseReservation::Prepared(entry) = &mut gate.state.lock().close {
        entry.deadline = Instant::now();
    }
}
#[test]
fn existing_connection_counts_are_captured_without_a_fixed_magic_count() {
    for count in [0, 1, 3] {
        let gate = gate();
        let permits: Vec<_> = (0..count)
            .map(|_| gate.try_admit(AdmissionKind::ConnectionAttempt).unwrap())
            .collect();
        let observed = if count == 0 {
            observation()
        } else {
            connected_observation()
        };
        let token = gate
            .close_begin(&"2".repeat(32), &Scope::from_observation(&observed), || {
                Ok(observed.clone())
            })
            .unwrap()
            .token
            .unwrap();
        assert_eq!(token.owner_connection_revision, count);
        let frozen = gate.close_status(&token.request_id).unwrap();
        assert_eq!(
            gate.close_begin(&token.request_id, &token.scope, || panic!("idempotent"))
                .unwrap(),
            frozen
        );
        let committed = gate.close_commit(&token, || Ok(observed.clone())).unwrap();
        committed.validate().unwrap();
        assert_eq!(committed.observation, frozen.observation);
        expire(&gate);
        assert_eq!(gate.close_status(&token.request_id).unwrap(), committed);
        assert!(gate.close_abort(&token).is_err());
        assert!(gate.try_admit_read_batch().unwrap().is_none());
        assert!(gate.begin(&"3".repeat(32), 0, || Ok(())).is_err());
        drop(permits);
    }
}
#[test]
fn owner_and_host_work_refuse_without_running_the_idle_callback() {
    let gate = gate();
    for kind in [AdmissionKind::OwnerJob, AdmissionKind::HostLifetime] {
        let permit = gate.try_admit(kind).unwrap();
        assert!(gate
            .close_begin(
                &"2".repeat(32),
                &Scope::from_observation(&observation()),
                || panic!("busy")
            )
            .is_err());
        drop(permit);
    }
    let token = prepare(&gate);
    for kind in [
        AdmissionKind::OwnerJob,
        AdmissionKind::HostLifetime,
        AdmissionKind::ConnectionAttempt,
    ] {
        assert!(gate.try_admit(kind).is_err());
    }
    gate.close_abort(&token).unwrap();
    assert!(gate.try_admit_read_batch().unwrap().is_some());
}
#[test]
fn connection_drop_or_revision_change_during_callbacks_never_commits() {
    for begin_phase in [true, false] {
        let gate = gate();
        let permit = gate.try_admit(AdmissionKind::ConnectionAttempt).unwrap();
        if begin_phase {
            assert!(gate
                .close_begin(
                    &"2".repeat(32),
                    &Scope::from_observation(&connected_observation()),
                    || {
                        drop(permit);
                        Ok(connected_observation())
                    }
                )
                .is_err());
        } else {
            let token = gate
                .close_begin(
                    &"2".repeat(32),
                    &Scope::from_observation(&connected_observation()),
                    || Ok(connected_observation()),
                )
                .unwrap()
                .token
                .unwrap();
            assert!(gate
                .close_commit(&token, || {
                    drop(permit);
                    Ok(connected_observation())
                })
                .is_err());
        }
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
    }
    let gate = gate();
    assert!(gate
        .close_begin(
            &"2".repeat(32),
            &Scope::from_observation(&connected_observation()),
            || {
                gate.state.lock().connection_revision += 1;
                Ok(connected_observation())
            }
        )
        .is_err());
}
#[test]
fn expiry_abort_lost_reply_and_foreign_tokens_preserve_the_other_purpose() {
    let gate = gate();
    let token = prepare(&gate);
    let mut foreign = token.clone();
    foreign.reservation_id = "f".repeat(32);
    assert!(gate.close_abort(&foreign).is_err());
    assert!(gate.close_commit(&foreign, || Ok(observation())).is_err());
    assert_eq!(
        gate.close_status(&"3".repeat(32)).unwrap().phase,
        Phase::Absent
    );
    expire(&gate);
    assert_eq!(
        gate.close_status(&token.request_id).unwrap().phase,
        Phase::Expired
    );
    assert!(gate.close_commit(&token, || Ok(observation())).is_err());
    assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
    let retry = gate
        .begin(&"4".repeat(32), 0, || Ok(()))
        .unwrap()
        .token
        .unwrap();
    assert!(gate
        .close_begin(&"5".repeat(32), &token.scope, || Ok(observation()))
        .is_err());
    gate.abort(&retry).unwrap();
}
#[test]
fn error_panic_and_commit_expiry_roll_back_without_a_leaked_barrier() {
    let gate = gate();
    let expected = Scope::from_observation(&observation());
    assert!(gate
        .close_begin(&"2".repeat(32), &expected, || Err("unknown lease".into()))
        .is_err());
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        gate.close_begin(&"3".repeat(32), &expected, || panic!("inspect"))
    }));
    assert!(panic.is_err());
    assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
    let token = gate
        .close_begin(&"4".repeat(32), &expected, || Ok(observation()))
        .unwrap()
        .token
        .unwrap();
    assert!(gate
        .close_commit(&token, || {
            expire(&gate);
            Ok(observation())
        })
        .is_err());
    assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
}
#[test]
fn scope_changes_and_pending_activity_refuse_while_settled_uncertainty_is_retained() {
    let gate = gate();
    let mut observed = observation();
    observed.activity.mutation_revision = 2;
    observed.activity.uncertain_since_revision = Some(1);
    let token = gate
        .close_begin(&"2".repeat(32), &Scope::from_observation(&observed), || {
            Ok(observed.clone())
        })
        .unwrap()
        .token
        .unwrap();
    assert!(gate.close_commit(&token, || Ok(observation())).is_err());
    let mut pending = observation();
    pending.activity.mutation_revision = 1;
    pending.activity.unsettled_mutations = 1;
    assert!(gate
        .close_begin(
            &"3".repeat(32),
            &Scope::from_observation(&pending),
            || panic!("pending")
        )
        .is_err());
}

#[test]
fn offline_opening_or_cleanup_is_not_mistaken_for_an_idle_connected_lifetime() {
    let gate = gate();
    let opening = gate.try_admit(AdmissionKind::ConnectionAttempt).unwrap();
    assert!(gate
        .close_begin(
            &"2".repeat(32),
            &Scope::from_observation(&observation()),
            || panic!("opening must refuse first")
        )
        .is_err());
    drop(opening);
    assert!(gate
        .close_begin(
            &"3".repeat(32),
            &Scope::from_observation(&observation()),
            || Ok(observation())
        )
        .is_ok());
}

#[test]
fn commit_rechecks_connection_revision_and_retains_the_original_frozen_payload() {
    let gate = gate();
    let mut first = observation();
    first.snapshot.state_source = "frozen begin".into();
    let token = gate
        .close_begin(&"1".repeat(32), &Scope::from_observation(&first), || {
            Ok(first.clone())
        })
        .unwrap()
        .token
        .unwrap();
    let mut later = first.clone();
    later.snapshot.state_source = "later cache".into();
    let reply = gate.close_commit(&token, || Ok(later)).unwrap();
    assert_eq!(reply.observation, Some(first));
    let gate = AdmissionGate::with_identity(Some("1".repeat(32)), 123);
    let token = prepare(&gate);
    assert!(gate
        .close_commit(&token, || {
            gate.state.lock().connection_revision += 1;
            Ok(observation())
        })
        .is_err());
    assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
}
#[test]
fn owner_batch_and_preparation_have_one_winner_under_contention() {
    for _ in 0..20 {
        let gate = gate();
        let start = Arc::new(std::sync::Barrier::new(3));
        let first = Arc::clone(&gate);
        let ready = Arc::clone(&start);
        let batch = std::thread::spawn(move || {
            ready.wait();
            first.try_admit_read_batch().unwrap()
        });
        let second = Arc::clone(&gate);
        let ready = Arc::clone(&start);
        let close = std::thread::spawn(move || {
            ready.wait();
            second.close_begin(
                &"2".repeat(32),
                &Scope::from_observation(&observation()),
                || Ok(observation()),
            )
        });
        start.wait();
        let permit = batch.join().unwrap();
        let result = close.join().unwrap();
        assert_ne!(permit.is_some(), result.is_ok());
    }
}

#[test]
fn disconnect_invalidates_and_admits_cleanup_atomically_without_a_new_begin_gap() {
    let gate = gate();
    let token = prepare(&gate);
    let cleanup = gate.admit_connection_cleanup().unwrap().unwrap();
    assert_eq!(
        gate.close_status(&token.request_id).unwrap().phase,
        Phase::Aborted
    );
    assert!(gate
        .close_begin(&"3".repeat(32), &token.scope, || panic!(
            "cleanup must remain active"
        ))
        .is_err());
    drop(cleanup);
    let next = gate
        .close_begin(&"4".repeat(32), &token.scope, || Ok(observation()))
        .unwrap()
        .token
        .unwrap();
    gate.close_commit(&next, || Ok(observation())).unwrap();
    assert!(gate.admit_connection_cleanup().unwrap().is_none());
    assert_eq!(
        gate.close_status(&next.request_id).unwrap().phase,
        Phase::Committed
    );
}
