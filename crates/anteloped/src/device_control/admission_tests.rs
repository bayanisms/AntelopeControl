//! Queue admission belongs to the queued work, even after its caller goes away.
use super::*;
use ac_ipc::retry_quiescence::{Operation, Phase, Token};
use ac_ipc::{RpcMethod, RpcRequest, RpcResult};
use std::sync::atomic::AtomicUsize;

static REQUEST: AtomicUsize = AtomicUsize::new(1);

fn core() -> DaemonCore {
    DaemonCore::new(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../devices/discrete4/report_format.json"),
    )
    .unwrap()
}

fn begin(core: &DaemonCore) -> ac_ipc::RpcResponse {
    core.handle_request(RpcRequest {
        id: 1,
        method: RpcMethod::RetryQuiescence {
            operation: Operation::Begin {
                request_id: format!("{:032x}", REQUEST.fetch_add(1, Ordering::Relaxed)),
                expected_device_epoch: 0,
            },
        },
    })
}

fn prepared(core: &DaemonCore) -> Token {
    let response = begin(core);
    assert!(response.error.is_none(), "{:?}", response.error);
    let Some(RpcResult::RetryQuiescence(reply)) = response.result else {
        panic!("missing preparation result")
    };
    assert_eq!(reply.phase, Phase::Prepared);
    reply.token.unwrap()
}

fn busy(core: &DaemonCore) {
    let response = begin(core);
    assert!(
        response.error.is_some(),
        "queued work must prevent preparation"
    );
    assert!(response.result.is_none());
}

fn ready(core: &DaemonCore, sender: mpsc::SyncSender<OwnerJob>) {
    // These tests inject a ready in-memory owner without opening a transport.
    *core.transport_mode.lock() = TransportMode::DeviceControl;
    *core.read_only_epoch.lock() = 7;
    *core.control_owner.lock() = Some(sender);
    let mut snapshot = core.snapshot.write();
    snapshot.connected = true;
    snapshot.device_epoch = 7;
    snapshot.read_hydration.device_epoch = 7;
    snapshot.read_hydration.progress.phase = ac_ipc::HydrationPhase::Ready;
}

fn dummy(kind: u8) -> OwnerJobKind {
    let cancelled = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + Duration::from_secs(1);
    match kind {
        0 => {
            let (reply, caller) = mpsc::channel();
            drop(caller);
            OwnerJobKind::Control(Job {
                afx2daw_owner: None,
                epoch: 0,
                intent: ControlIntent::SetPower { enabled: true },
                deadline,
                cancelled,
                reply,
            })
        }
        1 => {
            let (reply, caller) = mpsc::channel();
            drop(caller);
            OwnerJobKind::ReadAfx(AfxReadJob {
                epoch: 0,
                type_id: 0,
                instance: 0,
                deadline,
                cancelled,
                reply,
            })
        }
        _ => {
            let (reply, caller) = mpsc::channel();
            drop(caller);
            OwnerJobKind::Afx2daw(crate::afx2daw_channels::ChannelJob {
                epoch: 0,
                operation: ac_ipc::afx2daw::ChannelOperation::Prepare,
                deadline,
                cancelled,
                reply,
            })
        }
    }
}

#[test]
fn every_queue_payload_retains_admission_after_caller_drop_and_dequeue() {
    for kind in 0..3 {
        let core = core();
        let (queue, receiver) = mpsc::sync_channel(1);
        let job = OwnerJob::admit(&core, dummy(kind)).unwrap();
        assert!(queue.try_send(job).is_ok());
        busy(&core);
        let (payload, admission) = receiver.recv().unwrap().into_parts();
        busy(&core);
        drop(payload);
        // Payload cleanup completes while the worker still owns exclusion.
        busy(&core);
        drop(admission);
        prepared(&core);
    }
}

#[test]
fn rejected_queue_send_drops_the_admitted_payload_without_leaking_exclusion() {
    for kind in 0..3 {
        let core = core();
        let (queue, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        let result = queue
            .try_send(OwnerJob::admit(&core, dummy(kind)).unwrap())
            .map_err(|_| "owner queue closed");
        assert!(result.is_err());
        prepared(&core);
    }
}

#[test]
fn actual_timed_out_afx_rpc_leaves_its_queued_job_admitted_until_worker_cleanup() {
    let core = Arc::new(core());
    let (queue, receiver) = mpsc::sync_channel(1);
    ready(&core, queue);
    let client = Arc::clone(&core);
    let caller = std::thread::spawn(move || {
        client.route_afx2daw_interruptible(
            7,
            ac_ipc::afx2daw::ChannelOperation::Prepare,
            Arc::new(AtomicBool::new(false)),
            Duration::from_millis(20),
        )
    });
    assert!(caller.join().unwrap().unwrap_err().contains("timed out"));
    core.end_read_only_session(7, "offline scripted disconnect");
    busy(&core);
    let (payload, admission) = receiver.recv().unwrap().into_parts();
    let OwnerJobKind::Afx2daw(job) = &payload else {
        panic!("wrong queued request")
    };
    assert!(job.cancelled.load(Ordering::Acquire));
    busy(&core);
    drop(payload);
    drop(admission);
    prepared(&core);
}

#[test]
fn all_live_queue_routes_drop_permits_when_the_receiver_has_stopped() {
    for kind in 0..3 {
        let core = core();
        let (queue, receiver) = mpsc::sync_channel(1);
        ready(&core, queue);
        drop(receiver);
        let result = match kind {
            0 => core
                .route_device_control(7, ControlIntent::SetPower { enabled: true })
                .map(|_| ()),
            1 => core.route_afx_rack(7).map(|_| ()),
            _ => core
                .route_afx2daw_interruptible(
                    7,
                    ac_ipc::afx2daw::ChannelOperation::Prepare,
                    Arc::new(AtomicBool::new(false)),
                    Duration::from_secs(1),
                )
                .map(|_| ()),
        };
        assert!(result.is_err());
        core.end_read_only_session(7, "offline stopped queue");
        prepared(&core);
    }
}

#[test]
fn prepared_and_committed_gates_refuse_every_queue_route_before_enqueue() {
    for commit in [false, true] {
        let core = core();
        let token = prepared(&core);
        if commit {
            let response = core.handle_request(RpcRequest {
                id: 2,
                method: RpcMethod::RetryQuiescence {
                    operation: Operation::Commit { token },
                },
            });
            assert!(response.error.is_none(), "{:?}", response.error);
        }
        let (queue, receiver) = mpsc::sync_channel(4);
        // A fabricated ready cache cannot bypass the actual admission gate.
        ready(&core, queue);
        assert!(core
            .route_device_control(7, ControlIntent::SetPower { enabled: true })
            .is_err());
        assert!(core.route_afx_rack(7).is_err());
        assert!(core
            .route_afx2daw_interruptible(
                7,
                ac_ipc::afx2daw::ChannelOperation::Prepare,
                Arc::new(AtomicBool::new(false)),
                Duration::from_secs(1),
            )
            .is_err());
        assert!(receiver.try_recv().is_err());
        assert!(core.snapshot().control_readbacks.is_empty());
        assert!(core.afx2daw_channels.lock().status().leases.is_empty());
    }
}
