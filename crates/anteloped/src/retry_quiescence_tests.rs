use super::*;
use ac_ipc::retry_quiescence::{Operation, Phase, Reply, Token};
use std::sync::atomic::{AtomicUsize, Ordering};

fn core() -> DaemonCore {
    DaemonCore::new(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../devices/discrete4/report_format.json"),
    )
    .unwrap()
}
fn request(core: &DaemonCore, operation: Operation) -> Result<Reply, String> {
    let result = core.handle_request(RpcRequest {
        id: 42,
        method: RpcMethod::RetryQuiescence { operation },
    });
    if let Some(error) = result.error {
        return Err(error);
    }
    match result.result {
        Some(RpcResult::RetryQuiescence(reply)) => {
            reply.validate()?;
            Ok(reply)
        }
        _ => panic!("expected software retry proof"),
    }
}
fn begin(core: &DaemonCore, id: char) -> Token {
    request(
        core,
        Operation::Begin {
            request_id: id.to_string().repeat(32),
            expected_device_epoch: 0,
        },
    )
    .unwrap()
    .token
    .unwrap()
}
fn device() -> ac_device::DeviceInfo {
    ac_device::DeviceInfo {
        path: "fake://retry-software-proof".into(),
        vid: 0x21b1,
        pid: 0xa270,
        manufacturer: None,
        product: Some("offline data".into()),
        serial: Some("FAKE0001".into()),
        usage_page: 0xffa0,
        usage: 1,
        interface_number: 3,
    }
}

#[test]
fn software_handshake_preserves_the_complete_device_observation() {
    let core = core();
    let before = core.snapshot();
    let token = begin(&core, 'a');
    assert_eq!(
        request(
            &core,
            Operation::Status {
                request_id: token.request_id.clone()
            }
        )
        .unwrap()
        .phase,
        Phase::Prepared
    );
    assert_eq!(
        request(
            &core,
            Operation::Commit {
                token: token.clone()
            }
        )
        .unwrap()
        .phase,
        Phase::Committed
    );
    assert!(request(&core, Operation::Abort { token }).is_err());
    assert_eq!(core.snapshot(), before);
}

#[test]
fn prepared_and_committed_barriers_stop_publication_control_and_host_start_before_side_effects() {
    for committed in [false, true] {
        let core = core();
        let before = core.snapshot();
        let token = begin(&core, 'a');
        if committed {
            request(
                &core,
                Operation::Commit {
                    token: token.clone(),
                },
            )
            .unwrap();
        }
        core.set_connected_device(&device());
        core.enable_fake_transport();
        core.reconnect_fake_device();
        assert!(core.begin_read_only_session(&device()).is_err());
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        assert!(core.begin_control_session(&device(), tx).is_err());
        assert!(core
            .publish_read_hydration(ac_ipc::ReadHydration::default())
            .is_err());
        for method in [
            RpcMethod::Control(ControlIntent::SetPanningLaw { panning: 1 }),
            RpcMethod::RefreshReads { device_epoch: 1 },
            RpcMethod::Afx2dawHost {
                operation: ac_ipc::afx2daw::HostOperation::StartPrivate {
                    device_epoch: 1,
                    directory: PathBuf::from("/definitely-not-created-by-retry"),
                    auto_recover: false,
                },
            },
        ] {
            let result = core.handle_request(RpcRequest { id: 1, method });
            assert!(result.error.as_deref().unwrap().contains("replacement"));
        }
        core.disconnect("must not overwrite the frozen observation");
        assert_eq!(core.snapshot(), before);
        let status = core.handle_request(RpcRequest {
            id: 1,
            method: RpcMethod::Afx2dawHost {
                operation: ac_ipc::afx2daw::HostOperation::Status,
            },
        });
        assert!(status.error.is_none());
        if !committed {
            request(&core, Operation::Abort { token }).unwrap();
            assert!(core.begin_read_only_session(&device()).is_ok());
        }
    }
}

#[test]
fn unavailable_core_locks_are_unknown_and_release_the_checking_barrier() {
    let core = core();
    let held = core.snapshot.write();
    let error = request(
        &core,
        Operation::Begin {
            request_id: "a".repeat(32),
            expected_device_epoch: 0,
        },
    )
    .unwrap_err();
    assert!(error.contains("locked"));
    drop(held);
    assert!(core
        .retry_admission
        .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
        .is_ok());
    assert_eq!(
        request(
            &core,
            Operation::Status {
                request_id: "a".repeat(32)
            }
        )
        .unwrap()
        .phase,
        Phase::Aborted
    );
    assert!(request(
        &core,
        Operation::Begin {
            request_id: "b".repeat(32),
            expected_device_epoch: 0
        }
    )
    .is_ok());
}

#[test]
fn connected_generations_are_preserved_and_disconnect_clears_the_installed_sender_and_epoch() {
    let core = core();
    let (tx, _rx) = std::sync::mpsc::sync_channel(1);
    let epoch = core.begin_control_session(&device(), tx).unwrap();
    assert_ne!(epoch, 0);
    assert!(request(
        &core,
        Operation::Begin {
            request_id: "a".repeat(32),
            expected_device_epoch: 0
        }
    )
    .is_err());
    assert_eq!(core.snapshot().device_epoch, epoch);
    core.disconnect("offline disconnect");
    assert!(core.control_owner.lock().is_none());
    assert_eq!(core.snapshot.read().device_epoch, 0);
    let token = begin(&core, 'b');
    assert!(token.owner_connection_revision > 0);
    request(&core, Operation::Abort { token }).unwrap();
}

#[test]
fn untracked_simulated_owners_are_not_reported_as_idle_production_owners() {
    let core = core();
    core.enable_fake_transport();
    assert!(request(
        &core,
        Operation::Begin {
            request_id: "a".repeat(32),
            expected_device_epoch: 0
        }
    )
    .is_err());
    assert_eq!(core.snapshot().transport_mode, "fake_transport");
}

#[test]
fn real_private_ipc_roundtrip_commits_the_gate_and_retains_cached_read_access_without_hardware() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let socket = std::env::temp_dir().join(format!(
        "ac-retry-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let core = Arc::new(core());
    let server = Arc::clone(&core);
    let worker = std::thread::spawn(move || {
        for _ in 0..7 {
            let (stream, _) = listener.accept().unwrap();
            serve_connection(&server, stream).unwrap();
        }
    });
    let call = |id, method| {
        ac_ipc::call(&socket, &RpcRequest { id, method }, Duration::from_secs(1)).unwrap()
    };
    let response = call(
        1,
        RpcMethod::RetryQuiescence {
            operation: Operation::Begin {
                request_id: "a".repeat(32),
                expected_device_epoch: 0,
            },
        },
    );
    let Some(RpcResult::RetryQuiescence(reply)) = response.result else {
        panic!("no prepared proof")
    };
    reply.validate().unwrap();
    let token = reply.token.unwrap();
    assert!(call(
        2,
        RpcMethod::RetryQuiescence {
            operation: Operation::Status {
                request_id: token.request_id.clone()
            }
        }
    )
    .error
    .is_none());
    let response = call(
        3,
        RpcMethod::RetryQuiescence {
            operation: Operation::Commit {
                token: token.clone(),
            },
        },
    );
    assert!(matches!(
        response.result,
        Some(RpcResult::RetryQuiescence(Reply {
            phase: Phase::Committed,
            ..
        }))
    ));
    assert!(call(
        4,
        RpcMethod::Control(ControlIntent::SetPanningLaw { panning: 1 })
    )
    .error
    .is_some());
    assert!(call(
        5,
        RpcMethod::RetryQuiescence {
            operation: Operation::Abort { token }
        }
    )
    .error
    .is_some());
    assert!(matches!(
        call(6, RpcMethod::Ping).result,
        Some(RpcResult::Pong)
    ));
    assert!(matches!(
        call(7, RpcMethod::GetSnapshot).result,
        Some(RpcResult::Snapshot(_))
    ));
    worker.join().unwrap();
    std::fs::remove_file(socket).unwrap();
    assert!(core
        .retry_admission
        .try_admit(retry_quiescence::AdmissionKind::OwnerJob)
        .is_err());
}
