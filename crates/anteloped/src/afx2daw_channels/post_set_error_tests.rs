use super::*;
use std::sync::atomic::AtomicUsize;

const NOOP_ERRORS: [&str; 2] = [
    "control already has this value; no SET transmitted",
    "AFX link already has this value; no SET transmitted",
];

struct VerificationFailure {
    inner: Io,
    message: &'static str,
    fail_once: bool,
    writes_before: usize,
    writes: Arc<AtomicUsize>,
    changed_input: Arc<AtomicUsize>,
}

impl QualificationIo for VerificationFailure {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, ac_device::HidError> {
        let result = self.inner.write_report(report);
        self.writes.store(self.inner.sets.len(), Ordering::Release);
        self.changed_input
            .store(usize::from(self.inner.reels[0][1]), Ordering::Release);
        result
    }

    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        if self.fail_once
            && self.inner.sets.len() > self.writes_before
            && !self.inner.pending.is_empty()
        {
            self.fail_once = false;
            return Err(ac_device::HidError::WriteDisabled(self.message));
        }
        self.inner.read_timeout(timeout)
    }
}

fn operation(core: &DaemonCore, key: ChannelKey, restore: bool, input: u8) -> ChannelOperation {
    if restore {
        ChannelOperation::RestoreSettings {
            key,
            memento: serde_json::json!({"VERSION":"1.1.0","effects":[reel(input)],"daw_slots":[1]}),
        }
    } else {
        automate(core, key, "ReelToReel#1#input#0", f64::from(input) / 100.0)
    }
}

fn prepared() -> (Arc<DaemonCore>, Protocol, Io, ChannelJob, u64, ChannelKey) {
    let (core, mut protocol, mut io, mut job, mut revision) = setup();
    execute(&core, &mut io, &mut protocol, 7, &job, &mut revision).unwrap();
    let key = acquire(&core, &mut protocol, &mut io, &mut job, &mut revision, 1);
    run(
        &core,
        &mut protocol,
        &mut io,
        &mut job,
        &mut revision,
        operation(&core, key, true, 31),
    )
    .unwrap();
    (Arc::new(core), protocol, io, job, revision, key)
}

fn scoped_operation(
    restore: bool,
    input: u8,
    message: &'static str,
) -> (
    Result<ChannelReply, String>,
    ac_ipc::session_activity::Summary,
    ChannelStatus,
    usize,
    usize,
) {
    let (core, mut protocol, io, mut job, mut revision, key) = prepared();
    let writes_before = io.sets.len();
    let writes = Arc::new(AtomicUsize::new(writes_before));
    let changed_input = Arc::new(AtomicUsize::new(31));
    job.operation = operation(&core, key, restore, input);
    let admitted = OwnerJob::admit(&core, OwnerJobKind::Afx2daw(job)).unwrap();
    let (OwnerJobKind::Afx2daw(job), mut guards) = admitted.into_parts() else {
        panic!("wrong owner payload")
    };
    let mut owner = crate::read_only::tests::scoped_owner(
        Arc::clone(&core),
        VerificationFailure {
            inner: io,
            message,
            fail_once: true,
            writes_before,
            writes: Arc::clone(&writes),
            changed_input: Arc::clone(&changed_input),
        },
        7,
        guards.mutation_context().unwrap(),
    );
    let result = execute(&core, &mut owner, &mut protocol, 7, &job, &mut revision);
    // Use the real worker's success predicate: a swallowed error would be
    // confirmed here and incorrectly erase evidence of the actual SET.
    if result.is_ok() {
        guards.confirm_mutation();
    }
    assert_eq!(core.session_activity.summary().unsettled_mutations, 1);
    drop(owner);
    drop(job);
    drop(guards);
    let summary = core.session_activity.summary();
    let status = core.afx2daw_channels.lock().status();
    (
        result,
        summary,
        status,
        writes.load(Ordering::Acquire) - writes_before,
        changed_input.load(Ordering::Acquire),
    )
}

#[test]
fn automation_post_set_error_containing_noop_words_stays_failed_and_uncertain() {
    for message in NOOP_ERRORS {
        let (result, summary, status, writes, input) = scoped_operation(false, 72, message);
        let error = result.unwrap_err();
        assert!(error.starts_with("after SET read failed: "), "{error}");
        assert!(error.contains(message), "opaque IO context is preserved");
        assert_eq!(writes, 1);
        assert_eq!(
            input, 72,
            "the fixture really changed before verification failed"
        );
        assert_eq!(summary.unsettled_mutations, 0);
        assert!(summary.uncertain_since_revision.is_some());
        assert_eq!(status.leases[0].phase, ChannelPhase::Faulted);
    }
}

#[test]
fn restore_post_set_error_containing_noop_words_stops_before_later_verification() {
    for message in NOOP_ERRORS {
        let (result, summary, status, writes, input) = scoped_operation(true, 72, message);
        let error = result.unwrap_err();
        assert!(error.starts_with("after SET read failed: "), "{error}");
        assert_eq!(writes, 1);
        assert_eq!(input, 72);
        assert_eq!(summary.unsettled_mutations, 0);
        assert!(summary.uncertain_since_revision.is_some());
        assert_eq!(status.leases[0].phase, ChannelPhase::Faulted);
    }
}

#[test]
fn genuine_unchanged_automation_and_restore_send_no_set_and_settle_cleanly() {
    for restore in [false, true] {
        let (result, summary, _, writes, input) = scoped_operation(restore, 31, NOOP_ERRORS[0]);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(writes, 0);
        assert_eq!(input, 31);
        assert_eq!(summary.unsettled_mutations, 0);
        assert_eq!(summary.uncertain_since_revision, None);
    }
}
