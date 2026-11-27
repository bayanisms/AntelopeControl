use super::*;
use ac_ipc::session_activity::Summary;

fn summary(revision: u64, pending: u64, uncertain: Option<u64>) -> Summary {
    Summary {
        daemon_instance_id: "1".repeat(32),
        mutation_revision: revision,
        unsettled_mutations: pending,
        uncertain_since_revision: uncertain,
    }
}
fn clean() -> Activity {
    Activity {
        serial: "0000000000000".into(),
        device_epoch: "9".into(),
        revision: "1".into(),
        write_revision: "0".into(),
        dirty: false,
        comparable: true,
    }
}
fn ready() -> Guard {
    let mut guard = Guard::default();
    guard
        .record_daemon_observation(&summary(0, 0, None))
        .unwrap();
    guard
        .publish_with_daemon_activity(clean(), &summary(0, 0, None))
        .unwrap();
    guard
}

#[test]
fn autonomous_pending_work_cannot_publish_clean_checkpoint_or_discard_exit() {
    let mut guard = ready();
    let pending = summary(1, 1, None);
    guard.record_daemon_observation(&pending).unwrap();
    guard
        .publish_with_daemon_activity(clean(), &pending)
        .unwrap();
    let activity = guard.activity().unwrap();
    assert!(activity.dirty);
    assert!(!activity.comparable);
    let request = guard.request().unwrap();
    assert!(guard
        .can_checkpoint(&request.request_id, &activity)
        .is_err());
    assert!(guard.complete(&request.request_id, false).is_err());
    assert!(guard
        .expected_close_scope(&request.request_id, true)
        .is_ok());
    assert!(guard.require_fresh_daemon_activity(&pending).is_err());
}

#[test]
fn verified_return_to_logical_baseline_can_be_clean_after_actual_settlement() {
    let mut guard = ready();
    guard
        .record_daemon_observation(&summary(2, 1, None))
        .unwrap();
    guard
        .record_daemon_observation(&summary(3, 0, None))
        .unwrap();
    guard
        .publish_with_daemon_activity(clean(), &summary(3, 0, None))
        .unwrap();
    assert!(!guard.activity().unwrap().dirty);
    assert!(guard.activity().unwrap().comparable);
    assert!(!guard.request().unwrap().activity.unwrap().dirty);
}

#[test]
fn stale_clean_publication_waits_for_a_new_paired_cached_observation() {
    let mut guard = ready();
    let changed = summary(3, 0, None);
    guard
        .publish_with_daemon_activity(clean(), &changed)
        .unwrap();
    assert!(guard.activity().unwrap().dirty);
    assert!(!guard.activity().unwrap().comparable);
    guard.record_daemon_observation(&changed).unwrap();
    guard
        .publish_with_daemon_activity(clean(), &changed)
        .unwrap();
    assert!(!guard.activity().unwrap().dirty);
}

#[test]
fn daemon_uncertainty_is_independent_of_local_writes_and_device_epoch_reset() {
    let mut guard = ready();
    let uncertain = summary(3, 0, Some(2));
    guard.record_daemon_observation(&uncertain).unwrap();
    let mut reconnected = clean();
    reconnected.device_epoch = "10".into();
    guard
        .publish_with_daemon_activity(reconnected, &uncertain)
        .unwrap();
    assert_eq!(guard.write_revision(), "0");
    assert!(guard.unconfirmed_control());
    let request = guard.request().unwrap();
    assert!(guard
        .can_checkpoint(&request.request_id, request.activity.as_ref().unwrap())
        .is_err());
    assert!(guard.complete(&request.request_id, false).is_err());
}

#[test]
fn revision_regression_and_uncertainty_erasure_refuse_known_activity() {
    let mut guard = ready();
    guard
        .record_daemon_observation(&summary(5, 0, Some(4)))
        .unwrap();
    for invalid in [
        summary(4, 0, Some(4)),
        summary(6, 0, None),
        summary(6, 0, Some(5)),
    ] {
        assert!(guard.record_daemon_observation(&invalid).is_err());
    }
    // An older attempt may settle after a newer one and expose earlier uncertainty.
    guard
        .record_daemon_observation(&summary(6, 0, Some(2)))
        .unwrap();
    assert!(guard.unconfirmed_control());
}

#[test]
fn fresh_check_after_durable_save_invalidates_a_changed_checkpoint() {
    let mut guard = ready();
    let mut dirty = clean();
    dirty.dirty = true;
    guard
        .publish_with_daemon_activity(dirty.clone(), &summary(0, 0, None))
        .unwrap();
    let request = guard.request().unwrap();
    guard
        .prepared_close(
            &request.request_id,
            Some(&ac_ipc::close_quiescence::Scope {
                activity: summary(0, 0, None),
                device_epoch: 9,
                device_serial: Some(dirty.serial.clone()),
                connected: true,
            }),
        )
        .unwrap();
    guard.checkpointed(&request.request_id, &dirty).unwrap();
    assert!(guard
        .require_fresh_daemon_activity(&summary(2, 0, None))
        .is_err());
    assert!(guard.complete(&request.request_id, false).is_err());
    assert_eq!(
        guard
            .expected_close_scope(&request.request_id, true)
            .unwrap(),
        None
    );
}
