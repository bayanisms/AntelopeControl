use super::*;
use std::sync::atomic::AtomicUsize;

fn core() -> Arc<DaemonCore> {
    Arc::new(
        DaemonCore::new(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../devices/discrete4/report_format.json"),
        )
        .unwrap(),
    )
}
enum Outcome {
    Full,
    Short,
    Error,
    Panic,
}
struct Probe {
    core: Arc<DaemonCore>,
    calls: Arc<AtomicUsize>,
    outcome: Outcome,
}
impl QualificationIo for Probe {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if report.first() == Some(&ac_proto::CMD_SET) {
            let summary = self.core.session_activity.summary();
            assert_eq!(summary.unsettled_mutations, 1);
            assert!(
                summary.mutation_revision >= 2,
                "attempt is recorded before inner IO"
            );
        }
        match self.outcome {
            Outcome::Full => Ok(report.len()),
            Outcome::Short => Ok(report.len() - 1),
            Outcome::Error => Err(HidError::Write),
            Outcome::Panic => panic!("scripted SET panic"),
        }
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, HidError> {
        Ok(None)
    }
}
fn owner(
    core: &Arc<DaemonCore>,
    context: Option<crate::session_activity::MutationContext>,
    outcome: Outcome,
) -> OwnerIo<Probe> {
    OwnerIo {
        inner: Probe {
            core: Arc::clone(core),
            calls: Arc::new(AtomicUsize::new(0)),
            outcome,
        },
        core: Arc::clone(core),
        protocol: Protocol::load(&core.report_format_path).unwrap(),
        epoch: 7,
        allow_control: true,
        mutation_context: context,
        set_attempted: false,
        io_failed: false,
    }
}
fn set() -> Vec<u8> {
    [u32::from(ac_proto::CMD_SET), 16, 7, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}
#[test]
fn get_is_harmless_and_unscoped_set_refuses_before_inner_io() {
    let core = core();
    let mut owner = owner(&core, None, Outcome::Full);
    let before = core.session_activity.summary();
    let get: Vec<_> = [u32::from(ac_proto::CMD_GET), 16, 7, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    owner.write_report(&get).unwrap();
    assert_eq!(core.session_activity.summary(), before);
    assert!(owner.write_report(&set()).is_err());
    assert_eq!(owner.inner.calls.load(Ordering::Relaxed), 1);
}
#[test]
fn direct_clear_set_and_short_error_panic_all_use_the_actual_boundary() {
    for outcome in [Outcome::Short, Outcome::Error, Outcome::Panic] {
        let core = core();
        let permit = core.session_activity.begin(7).unwrap();
        let mut owner = owner(&core, Some(permit.context()), outcome);
        let _ =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| owner.write_report(&set())));
        assert_eq!(owner.inner.calls.load(Ordering::Relaxed), 1);
        drop(permit);
        assert_eq!(
            core.session_activity.summary().uncertain_since_revision,
            Some(2)
        );
    }
}
#[test]
fn successful_scoped_set_stays_unsettled_until_verified_publication_and_cleanup() {
    let core = core();
    let mut permit = core.session_activity.begin(7).unwrap();
    let mut owner = owner(&core, Some(permit.context()), Outcome::Full);
    owner.write_report(&set()).unwrap();
    assert_eq!(core.session_activity.summary().unsettled_mutations, 1);
    permit.confirm();
    owner.mutation_context = None;
    drop(permit);
    let summary = core.session_activity.summary();
    assert_eq!(summary.unsettled_mutations, 0);
    assert_eq!(summary.uncertain_since_revision, None);
}

#[test]
fn malformed_set_prefix_is_conservatively_accounted_without_counting_gets() {
    for packet in [vec![ac_proto::CMD_SET], vec![ac_proto::CMD_SET, 1, 0, 0]] {
        let core = core();
        let permit = core.session_activity.begin(7).unwrap();
        let mut owner = owner(&core, Some(permit.context()), Outcome::Full);
        owner.write_report(&packet).unwrap();
        drop(permit);
        assert_eq!(
            core.session_activity.summary().uncertain_since_revision,
            Some(2)
        );
    }
}
