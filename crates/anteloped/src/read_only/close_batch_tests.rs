use super::*;
use ac_ipc::close_quiescence::{Operation, Scope};
struct Gets<I> {
    inner: I,
    core: Arc<DaemonCore>,
    calls: usize,
    check_batch: bool,
}
impl<I: QualificationIo> QualificationIo for Gets<I> {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        assert_eq!(report.first(), Some(&ac_proto::CMD_GET));
        self.calls += 1;
        if self.check_batch {
            let observation = self.core.session_observation().unwrap();
            assert!(self
                .core
                .retry_admission
                .close_begin(
                    &"f".repeat(32),
                    &Scope::from_observation(&observation),
                    || panic!("actual GET batch must retain owner admission")
                )
                .is_err());
        }
        self.inner.write_report(report)
    }
    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        self.inner.read_timeout(timeout)
    }
}
fn start() -> (Arc<DaemonCore>, u64, Protocol) {
    let path = ac_device::default_report_format_path();
    let core = Arc::new(DaemonCore::new(&path).unwrap());
    let info = DeviceInfo {
        path: "inert".into(),
        vid: 0x23e5,
        pid: 0xa270,
        manufacturer: None,
        product: Some("Discrete4".into()),
        serial: Some("0000000000000".into()),
        usage_page: 0xffa0,
        usage: 1,
        interface_number: 3,
    };
    let epoch = core.begin_read_only_session(&info).unwrap();
    core.snapshot.write().read_hydration.progress.phase = HydrationPhase::Ready;
    core.read_refresh
        .lock()
        .finish(epoch, false, Instant::now());
    (core, epoch, Protocol::load(path).unwrap())
}
#[test]
fn prepared_and_committed_batches_pause_without_taking_queue_or_disconnecting() {
    for commit in [false, true] {
        let (core, epoch, mut protocol) = start();
        let expected = Scope::from_observation(&core.session_observation().unwrap());
        let token = core
            .close_quiescence(Operation::Begin {
                request_id: "1".repeat(32),
                expected,
            })
            .unwrap()
            .token
            .unwrap();
        if commit {
            core.close_quiescence(Operation::Commit {
                token: token.clone(),
            })
            .unwrap();
        }
        // Stress the worker boundary directly. Real queue RPCs are gated and
        // cannot create this state while the reservation is already closed.
        core.read_refresh
            .lock()
            .request(epoch, Instant::now())
            .unwrap();
        let mut io = Gets {
            inner: super::tests::close_batch_fixture(),
            core: Arc::clone(&core),
            calls: 0,
            check_batch: false,
        };
        assert!(!refresh_pending(
            &core,
            &mut io,
            &mut protocol,
            epoch,
            &AtomicBool::new(false)
        )
        .unwrap());
        assert_eq!(io.calls, 0);
        assert!(core.read_refresh.lock().queued(epoch));
        assert!(core.snapshot().connected);
        assert_eq!(core.snapshot().device_epoch, epoch);
        if !commit {
            core.close_quiescence(Operation::Abort { token }).unwrap();
            assert!(refresh_pending(
                &core,
                &mut io,
                &mut protocol,
                epoch,
                &AtomicBool::new(false)
            )
            .unwrap());
            assert_eq!(io.calls, usize::from(STARTUP_BASE_GETS));
        }
    }
}
#[test]
fn actual_startup_batch_keeps_admission_through_all_gets_and_publication() {
    let (core, epoch, mut protocol) = start();
    let mut io = Gets {
        inner: super::tests::close_batch_fixture(),
        core: Arc::clone(&core),
        calls: 0,
        check_batch: true,
    };
    hydrate_startup(
        &core,
        &mut io,
        &mut protocol,
        epoch,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(io.calls, usize::from(STARTUP_BASE_GETS));
    assert_eq!(
        core.snapshot().read_hydration.progress.phase,
        HydrationPhase::Ready
    );
    assert!(core
        .retry_admission
        .try_admit(crate::retry_quiescence::AdmissionKind::OwnerJob)
        .is_ok());
}
