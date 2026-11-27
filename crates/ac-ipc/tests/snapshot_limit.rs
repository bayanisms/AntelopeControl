#![cfg(unix)]

use ac_ipc::{
    call, response_limit, ControlIntent, DaemonSnapshot, IpcError, RpcMethod, RpcRequest,
    RpcResponse, RpcResult, MAX_MESSAGE_BYTES, MAX_SNAPSHOT_RESPONSE_BYTES,
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixListener,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const REQUEST_ID: u64 = 42;

fn exchange(method: RpcMethod, bytes: Vec<u8>, hold_open: bool) -> Result<RpcResponse, IpcError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ac-ipc-limit-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let listener = UnixListener::bind(&path).unwrap();
    let expected = RpcRequest {
        id: REQUEST_ID,
        method,
    };
    let request = expected.clone();
    let (release, wait) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut line = Vec::new();
        BufReader::new(stream.try_clone().unwrap())
            .take((MAX_MESSAGE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
            .unwrap();
        assert!(line.len() <= MAX_MESSAGE_BYTES);
        assert_eq!(
            serde_json::from_slice::<RpcRequest>(&line).unwrap(),
            expected
        );
        // Rejection may close the client while a large response is still being
        // written. That expected broken pipe is not a test-peer failure.
        let _ = stream.write_all(&bytes);
        if hold_open {
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
        }
    });
    let result = call(&path, &request, Duration::from_millis(300));
    if hold_open {
        release.send(()).unwrap();
    }
    peer.join().unwrap();
    std::fs::remove_file(path).unwrap();
    result
}

fn frame(response: &RpcResponse) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(response).unwrap();
    bytes.push(b'\n');
    bytes
}

fn captured_snapshot() -> Value {
    let record: Value = serde_json::from_str(include_str!("../../../devices/discrete4/captures/stereo-workflows-completion-20261024T031547Z/hardware/verification.json")).unwrap();
    let snapshot = record["final_snapshot"].clone();
    assert_eq!(serde_json::to_vec(&snapshot).unwrap().len(), 76_486);
    assert_eq!(
        snapshot["control_readbacks"].as_object().unwrap().len(),
        150
    );
    snapshot
}

fn captured_frame(id: u64) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&json!({
        "id":id,"result":{"type":"snapshot","value":captured_snapshot()},"error":null
    }))
    .unwrap();
    bytes.push(b'\n');
    bytes
}

fn sized_snapshot(size: usize) -> Vec<u8> {
    let mut snapshot = DaemonSnapshot {
        last_error: Some(String::new()),
        ..Default::default()
    };
    let base = frame(&RpcResponse::success(
        REQUEST_ID,
        RpcResult::Snapshot(snapshot.clone()),
    ))
    .len();
    assert!(size >= base);
    snapshot.last_error = Some("x".repeat(size - base));
    let bytes = frame(&RpcResponse::success(
        REQUEST_ID,
        RpcResult::Snapshot(snapshot),
    ));
    assert_eq!(bytes.len(), size);
    bytes
}

fn sized_error(size: usize) -> Vec<u8> {
    let base = frame(&RpcResponse::error(REQUEST_ID, "")).len();
    let bytes = frame(&RpcResponse::error(REQUEST_ID, "x".repeat(size - base)));
    assert_eq!(bytes.len(), size);
    bytes
}

#[test]
fn captured_long_session_snapshot_roundtrips_all_150_control_readbacks() {
    let bytes = captured_frame(REQUEST_ID);
    assert!(bytes.len() > MAX_MESSAGE_BYTES && bytes.len() < MAX_SNAPSHOT_RESPONSE_BYTES);
    let response = exchange(RpcMethod::GetSnapshot, bytes, false).unwrap();
    let Some(RpcResult::Snapshot(snapshot)) = response.result else {
        panic!("expected the captured snapshot");
    };
    assert_eq!(snapshot.control_readbacks.len(), 150);
    assert_eq!(
        snapshot,
        serde_json::from_value(captured_snapshot()).unwrap()
    );
}

#[test]
fn the_snapshot_response_limit_does_not_expand_requests_or_other_method_responses() {
    assert_eq!(MAX_MESSAGE_BYTES, 65_536);
    assert_eq!(MAX_SNAPSHOT_RESPONSE_BYTES, 1_048_576);
    assert_eq!(
        response_limit(&RpcMethod::GetSnapshot),
        MAX_SNAPSHOT_RESPONSE_BYTES
    );
    assert_eq!(
        response_limit(&RpcMethod::GetMeters),
        MAX_SNAPSHOT_RESPONSE_BYTES
    );
    for method in [
        RpcMethod::Ping,
        RpcMethod::Afx2dawStatus,
        RpcMethod::RefreshReads { device_epoch: 9 },
        RpcMethod::Control(ControlIntent::SetBrightness { value: 7 }),
        RpcMethod::ControlAtEpoch {
            device_epoch: 9,
            intent: ControlIntent::SetBrightness { value: 7 },
        },
        RpcMethod::ReadAfxParameters {
            device_epoch: 9,
            type_id: 3,
            inst_id: 0,
        },
        RpcMethod::ReadAfxRack { device_epoch: 9 },
    ] {
        assert_eq!(response_limit(&method), MAX_MESSAGE_BYTES);
        assert!(matches!(
            exchange(method, sized_error(MAX_MESSAGE_BYTES + 1), false),
            Err(IpcError::MessageTooLarge)
        ));
    }
}

#[test]
fn a_meter_reading_round_trips_with_its_epochs_intact() {
    let epoch = 9_007_199_254_740_993;
    let meters = ac_ipc::MeterSnapshot {
        connected: true,
        hydrated: true,
        transport_mode: "device_control".into(),
        hydrated_domains: vec!["main_status_0x73".into()],
        decoded_0x73: Some(json!({"pm_bank_src":14,"peaks_meters":[0, 60]})),
        afx_meters: Some(Box::new(json!({"epoch":epoch.to_string()}))),
        device_epoch: epoch,
        read_hydration_epoch: epoch,
        fixture_origin: false,
    };
    let bytes = frame(&RpcResponse::success(
        REQUEST_ID,
        RpcResult::Meters(meters.clone()),
    ));
    let response = exchange(RpcMethod::GetMeters, bytes, false).unwrap();
    assert!(matches!(response.result, Some(RpcResult::Meters(read)) if read == meters));
}

#[test]
fn a_snapshot_result_cannot_bypass_the_small_limit_for_another_request_method() {
    assert!(matches!(
        exchange(RpcMethod::Ping, captured_frame(REQUEST_ID), false),
        Err(IpcError::MessageTooLarge)
    ));
}

#[test]
fn non_snapshot_host_status_responses_keep_the_small_cap() {
    let method = RpcMethod::Afx2dawHost {
        operation: ac_ipc::afx2daw::HostOperation::Status,
    };
    let bytes = frame(&RpcResponse::success(
        REQUEST_ID,
        RpcResult::Afx2dawHost(json!({
            "diagnostics":"x".repeat(MAX_MESSAGE_BYTES)
        })),
    ));
    assert!(bytes.len() > MAX_MESSAGE_BYTES && bytes.len() < MAX_SNAPSHOT_RESPONSE_BYTES);
    assert!(matches!(
        exchange(method, bytes, false),
        Err(IpcError::MessageTooLarge)
    ));
}

#[test]
fn snapshot_response_accepts_exactly_one_mib_and_rejects_the_next_byte() {
    let response = exchange(
        RpcMethod::GetSnapshot,
        sized_snapshot(MAX_SNAPSHOT_RESPONSE_BYTES),
        false,
    )
    .unwrap();
    assert!(matches!(response.result, Some(RpcResult::Snapshot(_))));
    let error = exchange(
        RpcMethod::GetSnapshot,
        sized_snapshot(MAX_SNAPSHOT_RESPONSE_BYTES + 1),
        false,
    )
    .unwrap_err();
    assert!(matches!(error, IpcError::MessageTooLarge));
    assert_eq!(
        error.to_string(),
        "daemon response exceeded the limit for this request"
    );
}

#[test]
fn ordinary_responses_keep_their_exact_64_kib_boundary() {
    assert!(
        exchange(RpcMethod::Ping, sized_error(MAX_MESSAGE_BYTES), false)
            .unwrap()
            .error
            .is_some()
    );
    assert!(matches!(
        exchange(RpcMethod::Ping, sized_error(MAX_MESSAGE_BYTES + 1), false),
        Err(IpcError::MessageTooLarge)
    ));
}

#[test]
fn oversized_unterminated_responses_are_rejected_without_waiting_for_peer_close() {
    for method in [RpcMethod::Ping, RpcMethod::GetSnapshot] {
        let limit = response_limit(&method);
        assert!(matches!(
            exchange(method, vec![b' '; limit + 1], true),
            Err(IpcError::MessageTooLarge)
        ));
    }
}

#[test]
fn large_snapshot_replies_still_require_the_exact_request_id() {
    assert!(matches!(
        exchange(
            RpcMethod::GetSnapshot,
            captured_frame(REQUEST_ID - 1),
            false
        ),
        Err(IpcError::MismatchedId {
            expected: REQUEST_ID,
            actual: 41
        })
    ));
}

#[test]
fn empty_malformed_and_partial_responses_keep_their_errors() {
    for method in [RpcMethod::Ping, RpcMethod::GetSnapshot] {
        assert!(matches!(
            exchange(method.clone(), vec![], false),
            Err(IpcError::EmptyResponse)
        ));
        assert!(matches!(
            exchange(method.clone(), b"{\"id\":42,\"result\":".to_vec(), false),
            Err(IpcError::Json(_))
        ));
        assert!(matches!(
            exchange(method, b"not JSON\n".to_vec(), false),
            Err(IpcError::Json(_))
        ));
    }
}
