use super::*;
use ac_ipc::{close_quiescence::Scope, session_activity::Summary};

fn scope(connected: bool, revision: u64, uncertainty: Option<u64>) -> Scope {
    Scope {
        activity: Summary {
            daemon_instance_id: "a".repeat(32),
            mutation_revision: revision,
            unsettled_mutations: 0,
            uncertain_since_revision: uncertainty,
        },
        device_epoch: if connected { 7 } else { 0 },
        device_serial: connected.then(|| "serial7".into()),
        connected,
    }
}
fn activity(dirty: bool) -> Activity {
    Activity {
        serial: "serial7".into(),
        device_epoch: "7".into(),
        revision: "1".into(),
        write_revision: "0".into(),
        dirty,
        comparable: true,
    }
}
fn guard(dirty: bool) -> Guard {
    let mut guard = Guard::default();
    guard
        .record_daemon_observation(&scope(true, 0, None).activity)
        .unwrap();
    guard.publish(activity(dirty)).unwrap();
    guard
}

#[test]
fn clean_and_unregistered_close_requests_replay_until_explicit_completion() {
    for dirty in [None, Some(false)] {
        let mut guard = dirty.map_or_else(Guard::default, super::close_flow_tests::guard);
        let request = guard.request().unwrap();
        assert_eq!(guard.pending_request(), Some(request.clone()));
        assert_eq!(guard.request(), Some(request.clone()));
        assert!(!guard.exit_authorized());
        assert!(guard.can_complete(&request.request_id, false).is_err());
        guard.prepared_close(&request.request_id, None).unwrap();
        assert_eq!(
            guard
                .expected_close_scope(&request.request_id, false)
                .unwrap(),
            None
        );
        guard.complete(&request.request_id, false).unwrap();
        assert!(guard.exit_authorized());
        assert!(guard.pending_request().is_none());
    }
}

#[test]
fn dirty_checkpoint_requires_a_matching_private_prepared_scope() {
    let mut guard = guard(true);
    let request = guard.request().unwrap();
    assert!(guard
        .checkpointed(&request.request_id, &activity(true))
        .is_err());
    let mut foreign = scope(true, 0, None);
    foreign.device_serial = Some("other".into());
    assert!(guard
        .prepared_close(&request.request_id, Some(&foreign))
        .is_err());
    foreign = scope(true, 0, None);
    foreign.device_epoch = 8;
    assert!(guard
        .prepared_close(&request.request_id, Some(&foreign))
        .is_err());
    let expected = scope(true, 0, None);
    guard
        .prepared_close(&request.request_id, Some(&expected))
        .unwrap();
    guard
        .checkpointed(&request.request_id, &activity(true))
        .unwrap();
    assert_eq!(
        guard
            .expected_close_scope(&request.request_id, false)
            .unwrap(),
        Some(expected)
    );
    assert!(!guard.exit_authorized());
}

#[test]
fn unavailable_capture_does_not_invent_a_summary_or_save_known_dirty_recovery() {
    let mut guard = guard(true);
    let request = guard.request().unwrap();
    let known = guard.daemon_observation.clone();
    guard.prepared_close(&request.request_id, None).unwrap();
    assert_eq!(guard.daemon_observation, known);
    assert!(!guard.activity().unwrap().comparable);
    assert!(guard
        .can_checkpoint(&request.request_id, &guard.activity().unwrap())
        .is_err());
    assert!(guard.can_complete(&request.request_id, false).is_err());
    assert_eq!(
        guard
            .expected_close_scope(&request.request_id, true)
            .unwrap(),
        None
    );
}

#[test]
fn disconnected_scope_preserves_only_noncomparable_last_observed_recovery() {
    let mut guard = guard(true);
    let request = guard.request().unwrap();
    let offline = scope(false, 0, None);
    guard
        .prepared_close(&request.request_id, Some(&offline))
        .unwrap();
    let old = guard.activity().unwrap();
    assert!(old.dirty && !old.comparable);
    assert!(guard
        .can_checkpoint(&request.request_id, &activity(true))
        .is_err());
    guard.checkpointed(&request.request_id, &old).unwrap();
    assert_eq!(
        guard
            .expected_close_scope(&request.request_id, false)
            .unwrap(),
        Some(offline)
    );
}

#[test]
fn fresh_daemon_revision_revokes_checkpoint_and_never_authorizes_exit_itself() {
    let mut guard = guard(true);
    let request = guard.request().unwrap();
    guard
        .prepared_close(&request.request_id, Some(&scope(true, 0, None)))
        .unwrap();
    guard
        .checkpointed(&request.request_id, &activity(true))
        .unwrap();
    guard
        .record_daemon_observation(&scope(true, 2, None).activity)
        .unwrap();
    assert!(guard.can_complete(&request.request_id, false).is_err());
    assert_eq!(
        guard
            .expected_close_scope(&request.request_id, true)
            .unwrap(),
        None
    );
    assert!(!guard.exit_authorized());
}

#[test]
fn pending_close_blocks_new_writes_names_and_retry_but_not_existing_settlement() {
    let mut guard = guard(false);
    guard.begin_write("7").unwrap();
    let request = guard.request().unwrap();
    assert!(guard.can_prepare(&request.request_id).is_err());
    assert!(guard.can_complete(&request.request_id, true).is_err());
    assert!(guard.begin_write("7").is_err());
    assert!(guard.local_change("serial7").is_err());
    assert!(guard.reserve_retry_connection().is_err());
    guard.finish_write("7", true);
    guard.can_prepare(&request.request_id).unwrap();
    guard.cancel(&request.request_id).unwrap();
    assert!(!guard.is_closing());
    assert!(guard.reserve_retry_connection().is_ok());
}

#[test]
fn settled_uncertainty_blocks_new_recovery_but_discard_still_needs_lifecycle_proof() {
    let mut guard = guard(false);
    let request = guard.request().unwrap();
    let uncertain = scope(true, 4, Some(2));
    guard
        .prepared_close(&request.request_id, Some(&uncertain))
        .unwrap();
    assert!(guard
        .can_checkpoint(&request.request_id, &guard.activity().unwrap())
        .is_err());
    assert!(guard.can_complete(&request.request_id, false).is_err());
    assert_eq!(
        guard
            .expected_close_scope(&request.request_id, true)
            .unwrap(),
        Some(uncertain)
    );
    assert!(!guard.exit_authorized());
    assert!(guard.is_closing());
}

#[test]
fn failed_cancel_or_request_id_exhaustion_never_becomes_exit_authorization() {
    let mut guard = guard(false);
    let request = guard.request().unwrap();
    guard
        .prepared_close(&request.request_id, Some(&scope(true, 0, None)))
        .unwrap();
    assert!(guard.cancel("foreign").is_err());
    assert!(guard.is_active(&request.request_id));
    assert!(guard.pending_request().is_some());
    assert!(!guard.exit_authorized());
    guard.cancel(&request.request_id).unwrap();
    guard.sequence = u64::MAX;
    assert!(guard.request().is_none());
    assert!(!guard.exit_authorized());
}

#[test]
fn exact_single_rpc_rejection_envelope_only_recognizes_known_prewrite_exits() {
    let sentinels = [
        "control already has this value; no SET transmitted",
        "AFX link already has this value; no SET transmitted",
        "cancelled before SET",
        "cancelled before hardware upload; no SET transmitted",
    ];
    for sentinel in sentinels {
        assert!(definitely_unwritten(sentinel));
        assert!(definitely_unwritten(&format!(
            "anteloped rejected request: {sentinel}"
        )));
        for error in [
            format!("anteloped rejected request: anteloped rejected request: {sentinel}"),
            format!("anteloped rejected request: after SET: {sentinel}"),
            format!("anteloped rejected request: {sentinel}; partial upload"),
            format!("IPC failed: {sentinel}"),
        ] {
            assert!(!definitely_unwritten(&error));
        }
    }
    let mut guard = guard(false);
    guard.begin_write("7").unwrap();
    guard.finish_write("7", false);
    guard.begin_write("7").unwrap();
    guard.finish_write(
        "7",
        definitely_unwritten(&format!("anteloped rejected request: {}", sentinels[0])),
    );
    assert!(guard.unconfirmed_control());
}

#[test]
fn same_summary_cannot_launder_delayed_clean_publication_after_epoch_or_serial_change() {
    for change in ["epoch", "serial"] {
        let mut guard = Guard::default();
        let old = scope(true, 0, None);
        guard.record_daemon_scope(&old).unwrap();
        guard
            .publish_with_daemon_scope(activity(false), &old)
            .unwrap();
        let mut fresh = old.clone();
        let mut latest = activity(false);
        if change == "epoch" {
            fresh.device_epoch = 8;
            latest.device_epoch = "8".into();
        } else {
            fresh.device_serial = Some("new-device".into());
            latest.serial = "new-device".into();
        }
        assert_eq!(fresh.activity, old.activity);
        assert!(guard
            .publish_with_daemon_scope(latest.clone(), &fresh)
            .is_err());
        assert!(guard.activity().unwrap().dirty);
        assert_eq!(guard.daemon_scope, Some(old));
        guard.record_daemon_scope(&fresh).unwrap();
        assert!(guard
            .publish_with_daemon_scope(activity(false), &fresh)
            .is_err());
        assert!(!guard.activity().unwrap().comparable);
        guard.record_daemon_scope(&fresh).unwrap();
        guard.publish_with_daemon_scope(latest, &fresh).unwrap();
        assert!(!guard.activity().unwrap().dirty);
        assert!(guard.activity().unwrap().comparable);
    }
}

#[test]
fn full_paired_scope_accepts_pending_activity_without_creating_a_close_token() {
    let mut guard = Guard::default();
    let mut pending = scope(true, 2, None);
    pending.activity.unsettled_mutations = 1;
    guard.record_daemon_scope(&pending).unwrap();
    guard
        .publish_with_daemon_scope(activity(false), &pending)
        .unwrap();
    assert!(guard.activity().unwrap().dirty && !guard.activity().unwrap().comparable);
    let request = guard.request().unwrap();
    assert!(guard
        .prepared_close(&request.request_id, Some(&pending))
        .is_err());
    assert!(!guard.exit_authorized());
}

#[test]
fn an_unpaired_frontend_epoch_cannot_clear_a_local_failure_before_actual_reconnect_read() {
    let mut guard = Guard::default();
    let old = scope(true, 0, None);
    guard.record_daemon_scope(&old).unwrap();
    guard
        .publish_with_daemon_scope(activity(false), &old)
        .unwrap();
    guard.begin_write("7").unwrap();
    guard.finish_write("7", false);
    assert!(guard.unconfirmed_control());
    let mut next = old.clone();
    next.device_epoch = 8;
    let mut future = activity(false);
    future.device_epoch = "8".into();
    future.write_revision = guard.write_revision();
    assert!(guard
        .publish_with_daemon_scope(future.clone(), &next)
        .is_err());
    assert!(guard.unconfirmed_control());
    assert_eq!(guard.activity().unwrap().device_epoch, "7");
    guard.record_daemon_scope(&next).unwrap();
    guard.publish_with_daemon_scope(future, &next).unwrap();
    assert!(!guard.unconfirmed_control());
}

#[test]
fn same_scope_replacement_capture_rejects_delayed_save_and_invalidates_checkpoint() {
    let mut guard = guard(true);
    let id = guard.request().unwrap().request_id;
    let scope = scope(true, 0, None);
    guard.prepared_close(&id, Some(&scope)).unwrap();
    let first = "1".repeat(32);
    let next = "2".repeat(32);
    guard.bind_close_capture(&id, Some(&first)).unwrap();
    guard
        .checkpointed_capture(&id, &activity(true), &first)
        .unwrap();
    assert!(guard.can_complete(&id, false).is_ok());
    // An expired/aborted reservation can be replaced without any device or
    // activity revision change. The old save must not checkpoint the new one.
    guard.prepared_close(&id, Some(&scope)).unwrap();
    guard.bind_close_capture(&id, Some(&next)).unwrap();
    assert!(guard
        .can_checkpoint_capture(&id, &activity(true), &first)
        .is_err());
    assert!(guard
        .checkpointed_capture(&id, &activity(true), &first)
        .is_err());
    assert!(guard.can_complete(&id, false).is_err());
    guard
        .checkpointed_capture(&id, &activity(true), &next)
        .unwrap();
    assert_eq!(guard.checkpoint_capture_id.as_deref(), Some(next.as_str()));
    assert!(guard.can_complete(&id, false).is_ok());
    assert!(guard.bind_close_capture(&id, Some("uppercaseBAD")).is_err());
}

#[test]
fn lost_cancel_ack_can_only_replay_the_last_exact_cancel_without_newer_request() {
    let mut guard = guard(true);
    let id = guard.request().unwrap().request_id;
    guard.cancel(&id).unwrap();
    assert!(guard.can_cancel(&id).is_ok());
    guard.cancel(&id).unwrap();
    assert!(!guard.exit_authorized());
    assert!(guard.can_cancel("other").is_err());
    let next = guard.request().unwrap().request_id;
    assert_ne!(id, next);
    assert!(guard.can_cancel(&id).is_err());
    assert!(guard.cancel(&id).is_err());
    assert_eq!(guard.pending_request().unwrap().request_id, next);
    guard.prepared_close(&next, None).unwrap();
    guard.complete(&next, true).unwrap();
    assert!(guard.can_cancel(&id).is_err());
    assert!(guard.can_cancel(&next).is_err());
}

#[test]
fn legacy_writes_pin_to_the_observed_epoch_and_respect_close() {
    assert_eq!(Guard::default().begin_legacy_write().unwrap(), None);
    let mut guard = guard(false);
    assert_eq!(guard.begin_legacy_write().unwrap().as_deref(), Some("7"));
    let request = guard.request().unwrap();
    // The pinned legacy write is in flight, so close must wait for it.
    assert!(guard.can_prepare(&request.request_id).is_err());
    assert!(guard.begin_legacy_write().is_err());
    guard.finish_write("7", true);
    guard.can_prepare(&request.request_id).unwrap();
}
