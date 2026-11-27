//! Actual queue envelopes retain mutation accounting after their RPC goes away.
use super::*;
use ac_ipc::afx2daw::{ChannelKey, ChannelOperation};
fn core() -> DaemonCore {
    DaemonCore::new(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../devices/discrete4/report_format.json"),
    )
    .unwrap()
}
fn control(cancelled: Arc<AtomicBool>) -> OwnerJobKind {
    let (reply, caller) = mpsc::channel();
    drop(caller);
    OwnerJobKind::Control(Job {
        afx2daw_owner: None,
        epoch: 7,
        intent: ControlIntent::SetPower { enabled: true },
        deadline: Instant::now() + Duration::from_secs(10),
        cancelled,
        reply,
    })
}
fn afx(operation: ChannelOperation) -> OwnerJobKind {
    let (reply, caller) = mpsc::channel();
    drop(caller);
    OwnerJobKind::Afx2daw(crate::afx2daw_channels::ChannelJob {
        epoch: 7,
        operation,
        deadline: Instant::now() + Duration::from_secs(10),
        cancelled: Arc::new(AtomicBool::new(false)),
        reply,
    })
}
#[test]
fn cancelled_rpc_does_not_release_queued_or_inflight_mutation() {
    let core = core();
    let cancelled = Arc::new(AtomicBool::new(false));
    let (queue, receiver) = mpsc::sync_channel(1);
    queue
        .try_send(OwnerJob::admit(&core, control(Arc::clone(&cancelled))).unwrap())
        .unwrap_or_else(|_| panic!("queue"));
    cancelled.store(true, Ordering::Release);
    assert_eq!(core.session_activity.summary().unsettled_mutations, 1);
    let (payload, guards) = receiver.recv().unwrap().into_parts();
    drop(payload);
    assert_eq!(core.session_activity.summary().unsettled_mutations, 1);
    drop(guards);
    assert_eq!(core.session_activity.summary().unsettled_mutations, 0);
    assert_eq!(
        core.session_activity.summary().uncertain_since_revision,
        None
    );
}
#[test]
fn rejected_queue_send_drops_only_its_own_unattempted_scope() {
    let core = core();
    let (queue, receiver) = mpsc::sync_channel(1);
    assert!(queue
        .try_send(OwnerJob::admit(&core, control(Arc::new(AtomicBool::new(false)))).unwrap())
        .is_ok());
    let rejected =
        queue.try_send(OwnerJob::admit(&core, control(Arc::new(AtomicBool::new(false)))).unwrap());
    assert_eq!(core.session_activity.summary().unsettled_mutations, 2);
    drop(rejected);
    assert_eq!(core.session_activity.summary().unsettled_mutations, 1);
    drop(receiver);
    assert_eq!(core.session_activity.summary().unsettled_mutations, 0);
    assert_eq!(
        core.session_activity.summary().uncertain_since_revision,
        None
    );
}
#[test]
fn metadata_gets_and_mono_allocation_do_not_create_mutation_scopes() {
    let core = core();
    let key = ChannelKey {
        device_epoch: 7,
        lease_id: 1,
        master: 0,
        width: 1,
    };
    let original = core.session_activity.summary();
    for operation in [
        ChannelOperation::Prepare,
        ChannelOperation::Allocate { width: 1 },
        ChannelOperation::ReadSettings { key },
        ChannelOperation::ReadNativeSettings { key },
        ChannelOperation::ReclaimAll {
            claims: vec![],
            retired: vec![],
        },
        ChannelOperation::AdoptSaved {
            claims: vec![],
            retired: vec![],
        },
        ChannelOperation::Abandon { key },
        ChannelOperation::Stop,
    ] {
        let envelope = OwnerJob::admit(&core, afx(operation)).unwrap();
        assert_eq!(core.session_activity.summary(), original);
        drop(envelope);
    }
    let (reply, _) = mpsc::channel();
    let read = OwnerJobKind::ReadAfx(AfxReadJob {
        epoch: 7,
        type_id: 3,
        instance: 0,
        deadline: Instant::now() + Duration::from_secs(1),
        cancelled: Arc::new(AtomicBool::new(false)),
        reply,
    });
    drop(OwnerJob::admit(&core, read).unwrap());
    assert_eq!(core.session_activity.summary(), original);
}
#[test]
fn stereo_allocation_release_and_restore_retain_scopes_but_noop_is_not_uncertain() {
    let core = core();
    let key = ChannelKey {
        device_epoch: 7,
        lease_id: 1,
        master: 0,
        width: 2,
    };
    for operation in [
        ChannelOperation::Allocate { width: 2 },
        ChannelOperation::Release { key },
        ChannelOperation::ReleaseRetired { key },
        ChannelOperation::Control {
            key,
            intent: ControlIntent::SetPower { enabled: true },
            binding_revision: None,
        },
        ChannelOperation::Automate {
            key,
            binding_revision: "1".into(),
            frame_hex: String::new(),
        },
        ChannelOperation::EditNativeParameter {
            key,
            binding_revision: "1".into(),
            slot: 0,
            type_id: 3,
            edit: ac_ipc::afx2daw::NativeParameterEdit::AmpModel { model: 0 },
        },
        ChannelOperation::RestoreSettings {
            key,
            memento: JsonValue::Null,
        },
        ChannelOperation::RestoreNativeSettings {
            key,
            document: JsonValue::Null,
            binding_revision: None,
        },
    ] {
        let envelope = OwnerJob::admit(&core, afx(operation)).unwrap();
        assert_eq!(core.session_activity.summary().unsettled_mutations, 1);
        drop(envelope);
        assert_eq!(core.session_activity.summary().unsettled_mutations, 0);
        assert_eq!(
            core.session_activity.summary().uncertain_since_revision,
            None
        );
    }
}
#[test]
fn caller_cancellation_after_set_cannot_be_hidden_by_a_late_ok() {
    let core = core();
    let cancelled = Arc::new(AtomicBool::new(false));
    let envelope = OwnerJob::admit(&core, control(Arc::clone(&cancelled))).unwrap();
    let (payload, mut guards) = envelope.into_parts();
    let context = guards.mutation_context().unwrap();
    context.before_set(7).unwrap();
    context.after_set(true);
    guards.confirm_mutation();
    cancelled.store(true, Ordering::Release);
    drop(payload);
    drop(guards);
    assert_eq!(
        core.session_activity.summary().uncertain_since_revision,
        Some(2)
    );
}
