use super::*;
use crate::retry_quiescence::AdmissionKind;
use ac_ipc::close_quiescence::{Phase, Scope};
use std::sync::Arc;
fn core() -> Arc<DaemonCore> {
    Arc::new(DaemonCore::new(ac_device::default_report_format_path()).unwrap())
}
fn scope(core: &DaemonCore) -> Scope {
    Scope::from_observation(&core.session_observation().unwrap())
}
fn begin(core: &DaemonCore, id: char) -> Result<Reply, String> {
    core.close_quiescence(Operation::Begin {
        request_id: id.to_string().repeat(32),
        expected: scope(core),
    })
}
fn connected(core: &DaemonCore) -> u64 {
    let info = ac_device::DeviceInfo {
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
    let (sender, _receiver) = std::sync::mpsc::sync_channel(1);
    let epoch = core.begin_control_session(&info, sender).unwrap();
    core.snapshot.write().read_hydration.progress.phase = HydrationPhase::Ready;
    core.read_refresh
        .lock()
        .finish(epoch, false, Instant::now());
    epoch
}
#[test]
fn disconnected_cached_rpc_reservation_is_frozen_and_terminal_without_device_io() {
    let core = core();
    let reply = begin(&core, '1').unwrap();
    reply.validate().unwrap();
    let token = reply.token.unwrap();
    assert!(!reply.observation.unwrap().snapshot.connected);
    assert!(core
        .retry_admission
        .try_admit(AdmissionKind::OwnerJob)
        .is_err());
    let committed = core
        .close_quiescence(Operation::Commit {
            token: token.clone(),
        })
        .unwrap();
    assert_eq!(committed.phase, Phase::Committed);
    assert_eq!(
        core.close_quiescence(Operation::Status {
            request_id: token.request_id.clone()
        })
        .unwrap(),
        committed
    );
    assert!(core.close_quiescence(Operation::Abort { token }).is_err());
}
#[test]
fn idle_connected_owner_with_existing_connection_lifetimes_can_prepare_and_abort() {
    let core = core();
    let epoch = connected(&core);
    let permits: Vec<_> = (0..3)
        .map(|_| {
            core.retry_admission
                .try_admit(AdmissionKind::ConnectionAttempt)
                .unwrap()
        })
        .collect();
    let reply = begin(&core, '2').unwrap();
    let token = reply.token.unwrap();
    assert_eq!(token.scope.device_epoch, epoch);
    assert!(token.scope.connected);
    core.close_quiescence(Operation::Abort { token }).unwrap();
    assert!(core.snapshot().connected);
    assert!(core
        .retry_admission
        .try_admit(AdmissionKind::OwnerJob)
        .is_ok());
    drop(permits);
}
#[test]
fn pending_mutation_owner_host_and_unknown_locks_refuse_without_releasing_anything() {
    let core = core();
    for kind in [AdmissionKind::OwnerJob, AdmissionKind::HostLifetime] {
        let permit = core.retry_admission.try_admit(kind).unwrap();
        assert!(begin(&core, '3').is_err());
        drop(permit);
    }
    let mutation = core.session_activity.begin(7).unwrap();
    assert!(begin(&core, '4').is_err());
    drop(mutation);
    let held = core.transport_mode.lock();
    let expected = Scope::from_observation(&ac_ipc::session_activity::Observation {
        snapshot: ac_ipc::DaemonSnapshot::default(),
        activity: core.session_activity.summary(),
    });
    assert!(core
        .close_quiescence(Operation::Begin {
            request_id: "5".repeat(32),
            expected
        })
        .is_err());
    drop(held);
    assert!(begin(&core, '6').is_ok());
}
#[test]
fn queued_startup_and_running_refresh_refuse_and_settled_uncertainty_is_retained() {
    let core = core();
    let epoch = connected(&core);
    core.read_refresh.lock().begin(epoch);
    assert!(begin(&core, '7').is_err());
    core.read_refresh
        .lock()
        .finish(epoch, false, Instant::now());
    core.read_refresh
        .lock()
        .request(epoch, Instant::now())
        .unwrap();
    assert!(begin(&core, '8').is_err());
    assert!(core.read_refresh.lock().take(epoch));
    assert!(begin(&core, '9').is_err());
    core.read_refresh
        .lock()
        .finish(epoch, false, Instant::now());
    let mutation = core.session_activity.begin(epoch).unwrap();
    mutation.context().before_set(epoch).unwrap();
    drop(mutation);
    let reply = begin(&core, 'a').unwrap();
    assert!(reply
        .observation
        .unwrap()
        .activity
        .uncertain_since_revision
        .is_some());
}
#[test]
fn epoch_or_activity_change_between_begin_and_commit_preserves_process_and_reopens() {
    let core = core();
    let epoch = connected(&core);
    let token = begin(&core, 'b').unwrap().token.unwrap();
    core.end_read_only_session(epoch, "inert disconnect");
    assert!(core.close_quiescence(Operation::Commit { token }).is_err());
    assert!(core
        .retry_admission
        .try_admit(AdmissionKind::OwnerJob)
        .is_ok());
}
#[test]
fn real_lease_and_orphan_refusal_does_not_clear_or_release_channels() {
    for orphan in [false, true] {
        let core = core();
        crate::afx2daw_channels::tests::install_close_test_owner(&core, orphan);
        let before = core.afx2daw_channels.lock().status();
        assert!(begin(&core, 'c').is_err());
        assert_eq!(core.afx2daw_channels.lock().status(), before);
    }
}

#[test]
fn actual_rpc_roundtrip_returns_a_valid_frozen_proof_with_the_actual_pid() {
    use ac_ipc::{RpcMethod, RpcRequest, RpcResult};
    use std::io::{BufRead, BufReader, Write};
    let core = core();
    let expected = scope(&core);
    let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    let worker_core = Arc::clone(&core);
    let worker = std::thread::spawn(move || crate::serve_connection(&worker_core, server).unwrap());
    serde_json::to_writer(
        &mut client,
        &RpcRequest {
            id: 77,
            method: RpcMethod::CloseQuiescence {
                operation: Operation::Begin {
                    request_id: "e".repeat(32),
                    expected,
                },
            },
        },
    )
    .unwrap();
    client.write_all(b"\n").unwrap();
    let mut line = String::new();
    BufReader::new(client).read_line(&mut line).unwrap();
    worker.join().unwrap();
    let response: ac_ipc::RpcResponse = serde_json::from_str(&line).unwrap();
    assert_eq!(response.id, 77);
    let Some(RpcResult::CloseQuiescence(reply)) = response.result else {
        panic!("wrong close RPC result")
    };
    reply.validate().unwrap();
    assert_eq!(reply.process_id, std::process::id());
    let committed = core
        .close_quiescence(Operation::Commit {
            token: reply.token.unwrap(),
        })
        .unwrap();
    assert_eq!(committed.phase, Phase::Committed);
}

#[test]
fn preadmitted_connection_cannot_publish_after_the_close_barrier_wins() {
    let core = core();
    connected(&core);
    let preadmitted = core
        .retry_admission
        .try_admit(AdmissionKind::ConnectionAttempt)
        .unwrap();
    let before = core.snapshot();
    let token = begin(&core, '1').unwrap().token.unwrap();
    // This is the same final publication boundary every generation-changing
    // method uses after obtaining its existing connection permit.
    assert!(core.admit_generation_publication().is_err());
    assert_eq!(core.snapshot(), before);
    core.close_quiescence(Operation::Abort { token }).unwrap();
    assert!(core.admit_generation_publication().is_ok());
    drop(preadmitted);
}
#[test]
fn actual_current_disconnect_aborts_a_paused_check_and_allows_reconnect() {
    let core = core();
    let epoch = connected(&core);
    let expected = scope(&core);
    let (entered, wait) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let child = Arc::clone(&core);
    let check = std::thread::spawn(move || {
        child
            .retry_admission
            .close_begin(&"2".repeat(32), &expected, || {
                entered.send(()).unwrap();
                resume.recv().unwrap();
                child.inspect_close_idle()
            })
    });
    wait.recv().unwrap();
    core.end_read_only_session(epoch, "actual inert disconnect");
    release.send(()).unwrap();
    assert!(check.join().unwrap().is_err());
    assert!(!core.snapshot().connected);
    assert_eq!(core.snapshot().device_epoch, 0);
    assert_eq!(
        core.close_quiescence(Operation::Status {
            request_id: "2".repeat(32)
        })
        .unwrap()
        .phase,
        Phase::Aborted
    );
    let next = connected(&core);
    assert_ne!(next, epoch);
}
#[test]
fn stale_disconnect_cannot_abort_another_generation_and_commit_never_reopens() {
    let core = core();
    let epoch = connected(&core);
    let token = begin(&core, '3').unwrap().token.unwrap();
    core.end_read_only_session(epoch ^ 1, "late stale callback");
    assert_eq!(
        core.close_quiescence(Operation::Status {
            request_id: token.request_id.clone()
        })
        .unwrap()
        .phase,
        Phase::Prepared
    );
    let committed = core
        .close_quiescence(Operation::Commit {
            token: token.clone(),
        })
        .unwrap();
    core.end_read_only_session(epoch, "late terminal cleanup");
    assert_eq!(
        core.close_quiescence(Operation::Status {
            request_id: token.request_id
        })
        .unwrap(),
        committed
    );
    assert!(core
        .retry_admission
        .try_admit(AdmissionKind::OwnerJob)
        .is_err());
}

#[test]
fn actual_generation_publisher_holds_work_exclusion_while_waiting_on_cached_state() {
    let core = core();
    connected(&core);
    let expected = scope(&core);
    let blocked_snapshot = core.snapshot.write();
    let publisher = Arc::clone(&core);
    let worker = std::thread::spawn(move || {
        publisher.set_connected_device(&ac_device::DeviceInfo {
            path: "inert publication".into(),
            vid: 0x23e5,
            pid: 0xa270,
            manufacturer: None,
            product: Some("publication finished".into()),
            serial: Some("0000000000000".into()),
            usage_page: 0xffa0,
            usage: 1,
            interface_number: 3,
        })
    });
    // A Begin probe briefly closes admission; a worker arriving in that window
    // would be refused and never publish, so probe only once it holds its permit.
    let admitted = std::time::Instant::now();
    while core.retry_admission.admitted(AdmissionKind::OwnerJob) == 0 {
        assert!(
            admitted.elapsed() < std::time::Duration::from_secs(5),
            "publisher never acquired its generation permit"
        );
        std::thread::yield_now();
    }
    let mut counted_as_work = false;
    for request in 100..300u64 {
        let result = core.close_quiescence(Operation::Begin {
            request_id: format!("{request:032x}"),
            expected: expected.clone(),
        });
        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.contains("owner jobs"))
        {
            counted_as_work = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    drop(blocked_snapshot);
    worker.join().unwrap();
    assert!(
        counted_as_work,
        "preadmitted publisher must retain work exclusion until its real publication completes"
    );
    assert_eq!(
        core.snapshot().device.unwrap().product,
        "publication finished"
    );
    assert!(begin(&core, 'f').is_ok());
}
