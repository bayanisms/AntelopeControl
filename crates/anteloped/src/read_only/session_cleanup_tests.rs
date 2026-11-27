use super::*;
use ac_ipc::{ControlIntent, ReadRefreshPhase};
use std::sync::{atomic::AtomicUsize, Mutex};

#[derive(Debug)]
struct CleanupAtIoDrop {
    disconnected: bool,
    mode: String,
    epoch: u64,
    refresh: ReadRefreshPhase,
    sender_absent: bool,
    unsettled: u64,
    uncertain: Option<u64>,
    orphan_count: usize,
    connection_still_admitted: bool,
}

struct PanicIo<I> {
    inner: I,
    core: Arc<DaemonCore>,
    set_calls: Arc<AtomicUsize>,
    cleanup_at_drop: Arc<Mutex<Option<CleanupAtIoDrop>>>,
    panic_on_startup: bool,
}

impl<I: QualificationIo> QualificationIo for PanicIo<I> {
    fn write_report(&mut self, report: &[u8]) -> Result<usize, HidError> {
        if self.panic_on_startup {
            panic!("scripted startup GET panic");
        }
        if report.first() == Some(&ac_proto::CMD_SET) {
            self.set_calls.fetch_add(1, Ordering::Relaxed);
            let summary = self.core.session_activity.summary();
            assert_eq!(summary.unsettled_mutations, 1);
            assert!(summary.mutation_revision >= 2);
            let epoch = self.core.snapshot().device_epoch;
            // A queued refresh must not survive the actual owner unwinding.
            self.core
                .read_refresh
                .lock()
                .request(epoch, Instant::now())
                .unwrap();
            panic!("scripted actual owner SET panic");
        }
        self.inner.write_report(report)
    }

    fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, HidError> {
        loop {
            let frame = self.inner.read_timeout(timeout)?;
            // The GET fixture's all-zero status body means standby. No cyclic
            // status is needed for this unrelated panning-law transaction.
            if frame.as_ref().is_some_and(|raw| raw.first() == Some(&0x73)) {
                continue;
            }
            return Ok(frame);
        }
    }
}

impl<I> Drop for PanicIo<I> {
    fn drop(&mut self) {
        let snapshot = self.core.snapshot();
        let activity = self.core.session_activity.summary();
        let connection_still_admitted = self
            .core
            .retry_admission
            .begin(&"7".repeat(32), 0, || Ok(()))
            .is_err();
        *self.cleanup_at_drop.lock().unwrap() = Some(CleanupAtIoDrop {
            disconnected: !snapshot.connected,
            mode: snapshot.transport_mode,
            epoch: snapshot.device_epoch,
            refresh: self.core.read_refresh.lock().status(Instant::now()).phase,
            sender_absent: self.core.control_owner.lock().is_none(),
            unsettled: activity.unsettled_mutations,
            uncertain: activity.uncertain_since_revision,
            orphan_count: self
                .core
                .afx2daw_channels
                .lock()
                .status()
                .orphaned_leases
                .len(),
            connection_still_admitted,
        });
    }
}

#[test]
fn actual_owner_unwind_cleans_generation_before_io_drop_and_retains_set_uncertainty() {
    for panic_on_startup in [false, true] {
        let schema = ac_device::default_report_format_path();
        let core = Arc::new(DaemonCore::new(&schema).unwrap());
        crate::afx2daw_channels::tests::install_close_test_owner(&core, true);
        let set_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_at_drop = Arc::new(Mutex::new(None));
        let io = PanicIo {
            inner: super::tests::close_batch_fixture(),
            core: Arc::clone(&core),
            set_calls: Arc::clone(&set_calls),
            cleanup_at_drop: Arc::clone(&cleanup_at_drop),
            panic_on_startup,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker_core = Arc::clone(&core);
        let worker = std::thread::spawn(move || {
            let info = DeviceInfo {
                path: "inert://panic-cleanup".into(),
                vid: 0x23e5,
                pid: 0xa270,
                manufacturer: None,
                product: Some("Discrete4".into()),
                serial: Some("0000000000000".into()),
                usage_page: 0xffa0,
                usage: 1,
                interface_number: 3,
            };
            run_connection_mode(worker_core, io, &info, &schema, &worker_stop, true)
        });
        if !panic_on_startup {
            let deadline = Instant::now() + Duration::from_secs(5);
            let ready = loop {
                let snapshot = core.snapshot();
                if snapshot.read_hydration.progress.phase == HydrationPhase::Ready {
                    break Some(snapshot);
                }
                if worker.is_finished() || Instant::now() >= deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            let result = ready.as_ref().map(|snapshot| {
                core.route_device_control(
                    snapshot.device_epoch,
                    ControlIntent::SetPanningLaw {
                        panning: (snapshot.read_hydration.panning_law.unwrap() + 1) % 4,
                    },
                )
            });
            stop.store(true, Ordering::Release);
            assert!(worker.join().is_err(), "actual SET boundary must unwind");
            assert!(ready.is_some(), "inert startup must complete");
            assert!(result.unwrap().is_err(), "panicked job cannot confirm");
        } else {
            assert!(worker.join().is_err(), "startup IO must unwind");
        }
        assert_eq!(
            set_calls.load(Ordering::Relaxed),
            usize::from(!panic_on_startup)
        );
        let cleanup = cleanup_at_drop.lock().unwrap().take().unwrap();
        assert!(cleanup.disconnected, "{cleanup:?}");
        assert_eq!(cleanup.mode, "encode_only");
        assert_eq!(cleanup.epoch, 0);
        assert_eq!(cleanup.refresh, ReadRefreshPhase::Unavailable);
        assert!(cleanup.sender_absent);
        assert_eq!(cleanup.unsettled, 0);
        assert_eq!(cleanup.uncertain.is_some(), !panic_on_startup);
        assert_eq!(cleanup.orphan_count, 1);
        assert!(cleanup.connection_still_admitted);
        assert!(!core.snapshot().connected);
        assert_eq!(core.snapshot().device_epoch, 0);
        // The connection guard also drops after actual IO cleanup.
        assert!(core
            .retry_admission
            .begin(&"8".repeat(32), 0, || Ok(()))
            .is_ok());
    }
}
