use super::*;
use std::time::Duration;

#[test]
fn identity_and_exact_summary_start_clean() {
    let first = Ledger::new();
    let second = Ledger::new();
    first.summary().validate().unwrap();
    assert_ne!(
        first.summary().daemon_instance_id,
        second.summary().daemon_instance_id
    );
    assert_eq!(first.summary().mutation_revision, 0);
    assert_eq!(first.summary().unsettled_mutations, 0);
    assert_eq!(first.summary().uncertain_since_revision, None);
}
#[test]
fn queued_rejection_and_noop_drop_without_any_set_are_not_uncertain() {
    let ledger = Ledger::new();
    let permit = ledger.begin(7).unwrap();
    assert_eq!(ledger.summary().unsettled_mutations, 1);
    drop(permit);
    assert_eq!(ledger.summary().unsettled_mutations, 0);
    assert_eq!(ledger.summary().mutation_revision, 2);
    assert_eq!(ledger.summary().uncertain_since_revision, None);
}
#[test]
fn verified_success_and_verified_revert_confirm_only_their_own_scopes() {
    let ledger = Ledger::new();
    for _ in 0..2 {
        let mut permit = ledger.begin(7).unwrap();
        let io = permit.context();
        io.before_set(7).unwrap();
        io.after_set(true);
        permit.confirm();
        drop(permit);
        assert_eq!(ledger.summary().uncertain_since_revision, None);
    }
}
#[test]
fn later_unrelated_success_cannot_clear_an_earlier_ambiguous_set() {
    let ledger = Ledger::new();
    let permit = ledger.begin(7).unwrap();
    permit.context().before_set(7).unwrap();
    let first = ledger.summary().mutation_revision;
    drop(permit);
    let mut later = ledger.begin(19).unwrap();
    later.context().before_set(19).unwrap();
    later.context().after_set(true);
    later.confirm();
    drop(later);
    assert_eq!(ledger.summary().uncertain_since_revision, Some(first));
}
#[test]
fn view_only_write_is_counted_but_never_leaves_the_session_uncertain() {
    let ledger = Ledger::new();
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let permit = ledger
        .begin(7)
        .unwrap()
        .with_cancellation(cancelled, Instant::now())
        .view_only();
    let io = permit.context();
    let before = ledger.summary().mutation_revision;
    io.before_set(7).unwrap();
    io.after_set(false);
    assert!(ledger.summary().mutation_revision > before);
    assert_eq!(ledger.summary().unsettled_mutations, 1);
    drop(permit);
    assert_eq!(ledger.summary().unsettled_mutations, 0);
    assert_eq!(ledger.summary().uncertain_since_revision, None);
    assert!(io.before_set(7).is_err());
    assert!(ledger
        .begin(9)
        .unwrap()
        .view_only()
        .context()
        .before_set(7)
        .is_err());
}
#[test]
fn short_write_poison_cannot_be_confirmed_by_a_later_ok_result() {
    let ledger = Ledger::new();
    let mut permit = ledger.begin(7).unwrap();
    let io = permit.context();
    io.before_set(7).unwrap();
    io.after_set(false);
    permit.confirm();
    drop(permit);
    assert_eq!(ledger.summary().uncertain_since_revision, Some(2));
}
#[test]
fn late_set_after_confirmation_requires_its_own_confirmation() {
    let ledger = Ledger::new();
    let mut permit = ledger.begin(7).unwrap();
    let io = permit.context();
    io.before_set(7).unwrap();
    io.after_set(true);
    permit.confirm();
    io.before_set(7).unwrap();
    io.after_set(true);
    drop(permit);
    assert_eq!(ledger.summary().uncertain_since_revision, Some(2));
}
#[test]
fn cancellation_or_timeout_after_set_latches_despite_confirmation() {
    for timeout in [false, true] {
        let ledger = Ledger::new();
        let cancelled = Arc::new(AtomicBool::new(false));
        let deadline = if timeout {
            Instant::now() - Duration::from_secs(1)
        } else {
            Instant::now() + Duration::from_secs(10)
        };
        let mut permit = ledger
            .begin(7)
            .unwrap()
            .with_cancellation(Arc::clone(&cancelled), deadline);
        permit.context().before_set(7).unwrap();
        permit.context().after_set(true);
        permit.confirm();
        if !timeout {
            cancelled.store(true, Ordering::Release);
        }
        drop(permit);
        assert_eq!(ledger.summary().uncertain_since_revision, Some(2));
    }
}
#[test]
fn retained_context_cannot_write_after_permit_settlement_or_to_other_epoch() {
    let ledger = Ledger::new();
    let permit = ledger.begin(7).unwrap();
    let io = permit.context();
    assert!(io.before_set(8).is_err());
    drop(permit);
    assert!(io.before_set(7).is_err());
    assert_eq!(ledger.summary().uncertain_since_revision, None);
}
#[test]
fn revision_exhaustion_and_failed_identity_are_permanently_fail_closed() {
    let ledger = Ledger::new();
    ledger.state.lock().revision = u64::MAX;
    assert!(ledger.begin(7).is_err());
    assert_eq!(ledger.summary().mutation_revision, u64::MAX);
    assert_eq!(ledger.summary().uncertain_since_revision, Some(u64::MAX));
    let unavailable = Arc::new(Ledger {
        identity: String::new(),
        state: Mutex::new(State::default()),
    });
    assert!(unavailable.summary().validate().is_err());
    assert!(unavailable.begin(7).is_err());
}
#[test]
fn panic_after_actual_attempt_latches_without_poisoning_the_ledger_mutex() {
    let ledger = Ledger::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let permit = ledger.begin(7).unwrap();
        permit.context().before_set(7).unwrap();
        panic!("scripted worker panic");
    }));
    assert!(result.is_err());
    assert_eq!(ledger.summary().unsettled_mutations, 0);
    assert_eq!(ledger.summary().uncertain_since_revision, Some(2));
}

#[test]
fn overflow_during_set_or_settlement_never_wraps_or_claims_clean() {
    let ledger = Ledger::new();
    let mut permit = ledger.begin(7).unwrap();
    ledger.state.lock().revision = u64::MAX - 1;
    permit.context().before_set(7).unwrap();
    permit.context().after_set(true);
    permit.confirm();
    drop(permit);
    assert_eq!(ledger.summary().mutation_revision, u64::MAX);
    assert_eq!(ledger.summary().uncertain_since_revision, Some(u64::MAX));
    assert!(ledger.begin(7).is_err());
    ledger.summary().validate().unwrap();
}
