#![cfg(unix)]

use ac_ipc::{
    call, response_limit,
    session_activity::{Observation, Summary},
    DaemonSnapshot, IpcError, RpcMethod, RpcRequest, RpcResponse, RpcResult, MAX_MESSAGE_BYTES,
    MAX_SNAPSHOT_RESPONSE_BYTES,
};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

fn observation() -> Observation {
    Observation {
        snapshot: DaemonSnapshot::default(),
        activity: Summary {
            daemon_instance_id: "b".repeat(32),
            mutation_revision: 9_007_199_254_740_993,
            unsettled_mutations: 0,
            uncertain_since_revision: None,
        },
    }
}

fn frame(observation: Observation, id: u64) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&RpcResponse::success(
        id,
        RpcResult::SessionObservation(observation),
    ))
    .unwrap();
    bytes.push(b'\n');
    bytes
}

fn sized_frame(size: usize) -> Vec<u8> {
    let mut value = observation();
    value.snapshot.last_error = Some(String::new());
    let base = frame(value.clone(), 1).len();
    value.snapshot.last_error = Some("x".repeat(size - base));
    let bytes = frame(value, 1);
    assert_eq!(bytes.len(), size);
    bytes
}

fn exchange(method: RpcMethod, bytes: Vec<u8>) -> Result<RpcResponse, IpcError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ac-session-observation-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let listener = UnixListener::bind(&path).unwrap();
    let request = RpcRequest { id: 1, method };
    let expected = request.clone();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.len() <= MAX_MESSAGE_BYTES);
        assert_eq!(serde_json::from_str::<RpcRequest>(&line).unwrap(), expected);
        let _ = stream.write_all(&bytes);
    });
    let response = call(&path, &request, Duration::from_secs(1));
    peer.join().unwrap();
    std::fs::remove_file(path).unwrap();
    response
}

#[test]
fn existing_snapshot_response_allowances_and_retry_cap_remain_unchanged() {
    assert_eq!(MAX_MESSAGE_BYTES, 65_536);
    assert_eq!(MAX_SNAPSHOT_RESPONSE_BYTES, 1_048_576);
    for method in [RpcMethod::GetSnapshot, RpcMethod::SessionObservation] {
        assert_eq!(response_limit(&method), MAX_SNAPSHOT_RESPONSE_BYTES);
    }
    assert_eq!(response_limit(&RpcMethod::Ping), MAX_MESSAGE_BYTES);
    assert_eq!(
        response_limit(&RpcMethod::RetryQuiescence {
            operation: ac_ipc::retry_quiescence::Operation::Status {
                request_id: "c".repeat(32),
            },
        }),
        MAX_MESSAGE_BYTES
    );
    assert!(matches!(
        exchange(RpcMethod::Ping, sized_frame(MAX_MESSAGE_BYTES + 1)),
        Err(IpcError::MessageTooLarge)
    ));
}

fn close_frame(observation: Observation, id: u64) -> Vec<u8> {
    let token = ac_ipc::close_quiescence::Token {
        request_id: "c".repeat(32),
        reservation_id: "d".repeat(32),
        owner_connection_revision: u64::MAX,
        scope: ac_ipc::close_quiescence::Scope::from_observation(&observation),
    };
    let reply = ac_ipc::close_quiescence::Reply {
        phase: ac_ipc::close_quiescence::Phase::Prepared,
        token: Some(token),
        process_id: 123,
        observation: Some(observation),
    };
    reply.validate().unwrap();
    let mut bytes =
        serde_json::to_vec(&RpcResponse::success(id, RpcResult::CloseQuiescence(reply))).unwrap();
    bytes.push(b'\n');
    bytes
}

fn close_method() -> RpcMethod {
    RpcMethod::CloseQuiescence {
        operation: ac_ipc::close_quiescence::Operation::Status {
            request_id: "c".repeat(32),
        },
    }
}

#[test]
fn close_reservation_response_accepts_one_mib_only_for_its_new_method() {
    assert_eq!(response_limit(&close_method()), MAX_SNAPSHOT_RESPONSE_BYTES);
    for size in [MAX_SNAPSHOT_RESPONSE_BYTES, MAX_SNAPSHOT_RESPONSE_BYTES + 1] {
        let mut observation = observation();
        observation.snapshot.last_error = Some(String::new());
        let base = close_frame(observation.clone(), 1).len();
        observation.snapshot.last_error = Some("x".repeat(size - base));
        let bytes = close_frame(observation, 1);
        assert_eq!(bytes.len(), size);
        let response = exchange(close_method(), bytes);
        if size == MAX_SNAPSHOT_RESPONSE_BYTES {
            let Some(RpcResult::CloseQuiescence(reply)) = response.unwrap().result else {
                panic!("expected close reservation");
            };
            reply.validate().unwrap();
        } else {
            assert!(matches!(response, Err(IpcError::MessageTooLarge)));
        }
    }
}

#[test]
fn close_response_contains_the_full_long_session_without_a_hardware_request() {
    let capture: serde_json::Value = serde_json::from_str(include_str!("../../../devices/discrete4/captures/stereo-workflows-completion-20261024T031547Z/hardware/verification.json")).unwrap();
    let mut observation = observation();
    observation.snapshot = serde_json::from_value(capture["final_snapshot"].clone()).unwrap();
    let bytes = close_frame(observation.clone(), 1);
    assert!(bytes.len() > MAX_MESSAGE_BYTES);
    let Some(RpcResult::CloseQuiescence(reply)) = exchange(close_method(), bytes).unwrap().result
    else {
        panic!("expected close reservation");
    };
    reply.validate().unwrap();
    assert_eq!(reply.observation, Some(observation));
}

#[test]
fn close_replies_cannot_expand_other_method_limits_or_bypass_request_identity() {
    let mut observation = observation();
    observation.snapshot.last_error = Some("x".repeat(MAX_MESSAGE_BYTES));
    for method in [
        RpcMethod::Ping,
        RpcMethod::RetryQuiescence {
            operation: ac_ipc::retry_quiescence::Operation::Status {
                request_id: "c".repeat(32),
            },
        },
    ] {
        assert_eq!(response_limit(&method), MAX_MESSAGE_BYTES);
        assert!(matches!(
            exchange(method, close_frame(observation.clone(), 1)),
            Err(IpcError::MessageTooLarge)
        ));
    }
    assert!(matches!(
        exchange(close_method(), close_frame(observation, 2)),
        Err(IpcError::MismatchedId {
            expected: 1,
            actual: 2
        })
    ));
}

#[test]
fn paired_observation_accepts_exactly_one_mib_and_refuses_one_more_byte() {
    let response = exchange(
        RpcMethod::SessionObservation,
        sized_frame(MAX_SNAPSHOT_RESPONSE_BYTES),
    )
    .unwrap();
    let Some(RpcResult::SessionObservation(observation)) = response.result else {
        panic!("expected the paired observation");
    };
    observation.validate().unwrap();
    assert!(matches!(
        exchange(
            RpcMethod::SessionObservation,
            sized_frame(MAX_SNAPSHOT_RESPONSE_BYTES + 1),
        ),
        Err(IpcError::MessageTooLarge)
    ));
}

#[test]
fn paired_observation_preserves_the_captured_long_session_without_requesting_gets() {
    let capture: serde_json::Value = serde_json::from_str(include_str!("../../../devices/discrete4/captures/stereo-workflows-completion-20261024T031547Z/hardware/verification.json")).unwrap();
    let mut value = observation();
    value.snapshot = serde_json::from_value(capture["final_snapshot"].clone()).unwrap();
    value.validate().unwrap();
    assert_eq!(value.snapshot.control_readbacks.len(), 150);
    let bytes = frame(value.clone(), 1);
    assert!(bytes.len() > MAX_MESSAGE_BYTES);
    assert_eq!(
        exchange(RpcMethod::SessionObservation, bytes)
            .unwrap()
            .result,
        Some(RpcResult::SessionObservation(value))
    );
}

#[test]
fn paired_observation_retains_matching_id_and_malformed_response_checks() {
    assert!(matches!(
        exchange(RpcMethod::SessionObservation, frame(observation(), 2)),
        Err(IpcError::MismatchedId {
            expected: 1,
            actual: 2
        })
    ));
    for invalid in [Vec::new(), b"{\"id\":1,\"result\":".to_vec()] {
        assert!(exchange(RpcMethod::SessionObservation, invalid).is_err());
    }
}
