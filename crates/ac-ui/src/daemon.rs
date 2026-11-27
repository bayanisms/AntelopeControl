use ac_ipc::{ControlIntent, ControlReceipt, DaemonSnapshot, RpcMethod, RpcRequest, RpcResult};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub struct DaemonClient {
    socket: PathBuf,
    next_id: AtomicU64,
    // The daemon refuses a device transaction while another is queued, and
    // commands run off the main thread, so they take turns here.
    transactions: Mutex<()>,
}

impl DaemonClient {
    pub fn new(socket: impl AsRef<Path>) -> Self {
        Self {
            socket: socket.as_ref().to_path_buf(),
            next_id: AtomicU64::new(1),
            transactions: Mutex::new(()),
        }
    }

    pub fn snapshot(&self) -> Result<DaemonSnapshot, String> {
        match self.call(RpcMethod::GetSnapshot)? {
            RpcResult::Snapshot(snapshot) => Ok(snapshot),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }

    pub fn meters(&self) -> Result<ac_ipc::MeterSnapshot, String> {
        match self.call(RpcMethod::GetMeters)? {
            RpcResult::Meters(meters) => Ok(meters),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }

    pub fn session_observation(&self) -> Result<ac_ipc::session_activity::Observation, String> {
        match self.call(RpcMethod::SessionObservation)? {
            RpcResult::SessionObservation(observation) => {
                observation
                    .validate()
                    .map_err(|error| format!("Invalid session observation: {error}"))?;
                Ok(observation)
            }
            _ => Err("Unexpected daemon result for session observation".into()),
        }
    }

    pub fn afx2daw_status(&self) -> Result<ac_ipc::afx2daw::ChannelStatus, String> {
        match self.call(RpcMethod::Afx2dawStatus)? {
            RpcResult::Afx2dawStatus(status) => Ok(status),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }
    pub fn afx2daw_host(
        &self,
        operation: ac_ipc::afx2daw::HostOperation,
    ) -> Result<serde_json::Value, String> {
        match self.call(RpcMethod::Afx2dawHost { operation })? {
            RpcResult::Afx2dawHost(value) => Ok(value),
            other => Err(format!("unexpected native host result: {other:?}")),
        }
    }
    pub fn afx2daw_channels(
        &self,
        device_epoch: u64,
        operation: ac_ipc::afx2daw::ChannelOperation,
    ) -> Result<ac_ipc::afx2daw::ChannelReply, String> {
        match self.call(RpcMethod::Afx2dawAtEpoch {
            device_epoch,
            operation,
        })? {
            RpcResult::Afx2daw(reply) => Ok(reply),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }

    pub fn refresh_reads(&self, device_epoch: u64) -> Result<ac_ipc::ReadRefreshStatus, String> {
        match self.call(RpcMethod::RefreshReads { device_epoch })? {
            RpcResult::ReadRefresh(status) => Ok(status),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }

    pub fn control(&self, intent: ControlIntent) -> Result<ControlReceipt, String> {
        match self.call(RpcMethod::Control(intent))? {
            RpcResult::Control(receipt) => Ok(receipt),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }

    pub fn control_at_epoch(
        &self,
        device_epoch: u64,
        intent: ControlIntent,
    ) -> Result<ControlReceipt, String> {
        match self.call(RpcMethod::ControlAtEpoch {
            device_epoch,
            intent,
        })? {
            RpcResult::Control(receipt) => Ok(receipt),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }

    pub fn read_afx_parameters(
        &self,
        device_epoch: u64,
        type_id: u8,
        inst_id: u8,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, String> {
        match self.call(RpcMethod::ReadAfxParameters {
            device_epoch,
            type_id,
            inst_id,
        })? {
            RpcResult::AfxParameters(values) => Ok(values),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }
    pub fn read_afx_rack(
        &self,
        device_epoch: u64,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, String> {
        match self.call(RpcMethod::ReadAfxRack { device_epoch })? {
            RpcResult::AfxRack(values) => Ok(values),
            other => Err(format!("unexpected daemon result: {other:?}")),
        }
    }

    fn call(&self, method: RpcMethod) -> Result<RpcResult, String> {
        let request = RpcRequest {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            method,
        };
        let timeout = if matches!(request.method, RpcMethod::Afx2dawAtEpoch { .. }) {
            Duration::from_secs(42)
        } else if matches!(
            request.method,
            RpcMethod::ControlAtEpoch { .. }
                | RpcMethod::ReadAfxParameters { .. }
                | RpcMethod::ReadAfxRack { .. }
        ) {
            Duration::from_secs(15)
        } else {
            Duration::from_millis(500)
        };
        let _turn = matches!(
            request.method,
            RpcMethod::Control(_)
                | RpcMethod::ControlAtEpoch { .. }
                | RpcMethod::ReadAfxParameters { .. }
                | RpcMethod::ReadAfxRack { .. }
                | RpcMethod::RefreshReads { .. }
                | RpcMethod::Afx2dawAtEpoch { .. }
        )
        .then(|| self.transactions.lock());
        let response = ac_ipc::call(&self.socket, &request, timeout)
            .map_err(|error| format!("anteloped IPC failed: {error}"))?;
        if let Some(error) = response.error {
            return Err(format!("anteloped rejected request: {error}"));
        }
        response
            .result
            .ok_or_else(|| "anteloped returned neither a result nor an error".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ac_ipc::{ControlIntent, ControlReceipt, RpcMethod, RpcRequest, RpcResponse, RpcResult};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn observation() -> ac_ipc::session_activity::Observation {
        ac_ipc::session_activity::Observation {
            snapshot: DaemonSnapshot::default(),
            activity: ac_ipc::session_activity::Summary {
                daemon_instance_id: "a".repeat(32),
                mutation_revision: u64::MAX,
                unsettled_mutations: 1,
                uncertain_since_revision: Some(9_007_199_254_740_993),
            },
        }
    }

    fn session_exchange(
        response: serde_json::Value,
    ) -> Result<ac_ipc::session_activity::Observation, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let socket = std::env::temp_dir().join(format!(
            "ac-ui-session-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&socket).unwrap();
        let worker = thread::spawn(move || {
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
            let request: RpcRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(request.method, RpcMethod::SessionObservation);
            assert_eq!(request.id, 1);
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            // A bounded client may close before an oversized reply finishes.
            let _ = stream.write_all(&bytes);
        });
        let result = DaemonClient::new(&socket).session_observation();
        worker.join().unwrap();
        std::fs::remove_file(socket).unwrap();
        result
    }

    fn session_response() -> serde_json::Value {
        serde_json::to_value(RpcResponse::success(
            1,
            RpcResult::SessionObservation(observation()),
        ))
        .unwrap()
    }

    #[test]
    fn daemon_client_reads_only_the_paired_cached_observation_with_exact_revisions() {
        let expected = observation();
        assert_eq!(session_exchange(session_response()).unwrap(), expected);
        let mut large = session_response();
        large["result"]["value"]["snapshot"]["last_error"] =
            "x".repeat(ac_ipc::MAX_MESSAGE_BYTES).into();
        assert!(
            session_exchange(large)
                .unwrap()
                .snapshot
                .last_error
                .unwrap()
                .len()
                > ac_ipc::MAX_MESSAGE_BYTES - 1
        );
    }

    #[test]
    fn daemon_client_rejects_invalid_or_foreign_session_activity() {
        for (field, value) in [
            ("daemon_instance_id", serde_json::json!("A".repeat(32))),
            ("mutation_revision", serde_json::json!("0")),
            ("unsettled_mutations", serde_json::Value::Null),
            ("uncertain_since_revision", serde_json::json!("01")),
            ("idle", serde_json::json!(true)),
        ] {
            let mut response = session_response();
            response["result"]["value"]["activity"][field] = value;
            assert!(session_exchange(response).is_err());
        }
        let mut response = session_response();
        response["result"]["value"]["snapshot"]["read_hydration"]["device_epoch"] = "1".into();
        assert!(session_exchange(response)
            .unwrap_err()
            .contains("another device epoch"));
    }

    #[test]
    fn daemon_client_rejects_wrong_results_ids_errors_and_oversized_session_replies() {
        let mut wrong_id = session_response();
        wrong_id["id"] = 2.into();
        assert!(session_exchange(wrong_id)
            .unwrap_err()
            .contains("mismatched response id"));
        assert!(session_exchange(
            serde_json::to_value(RpcResponse::success(
                1,
                RpcResult::Snapshot(DaemonSnapshot::default()),
            ))
            .unwrap()
        )
        .unwrap_err()
        .contains("Unexpected daemon result"));
        assert!(session_exchange(
            serde_json::to_value(RpcResponse::error(
                1,
                "Session activity changed while observing; retry",
            ))
            .unwrap()
        )
        .unwrap_err()
        .contains("rejected request"));
        let mut oversized = session_response();
        oversized["result"]["value"]["snapshot"]["last_error"] =
            "x".repeat(ac_ipc::MAX_SNAPSHOT_RESPONSE_BYTES).into();
        assert!(session_exchange(oversized)
            .unwrap_err()
            .contains("exceeded the limit"));
    }

    #[test]
    fn daemon_client_sends_typed_intent_and_preserves_locked_receipt() {
        let socket = std::env::temp_dir().join(format!(
            "ac-ui-daemon-client-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: RpcRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(
                request.method,
                RpcMethod::Control(ControlIntent::SetPreGain {
                    channel: 2,
                    gain_raw: 18,
                })
            );
            let response = RpcResponse::success(
                request.id,
                RpcResult::Control(ControlReceipt::encoded_only("set_pre_gain", "70aa")),
            );
            serde_json::to_writer(&mut stream, &response).unwrap();
            stream.write_all(b"\n").unwrap();
        });

        let client = DaemonClient::new(&socket);
        let receipt = client
            .control(ControlIntent::SetPreGain {
                channel: 2,
                gain_raw: 18,
            })
            .unwrap();

        assert_eq!(receipt.encoded_hex, "70aa");
        assert!(!receipt.transmitted);
        assert!(!receipt.state_committed);
        worker.join().unwrap();
        let _ = std::fs::remove_file(socket);
    }

    #[test]
    fn device_transactions_take_turns_while_snapshots_pass_them() {
        let socket = std::env::temp_dir().join(format!(
            "ac-ui-daemon-client-turns-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let active = std::sync::Arc::new(AtomicU64::new(0));
        let overlaps = std::sync::Arc::new(AtomicU64::new(0));
        let snapshots = std::sync::Arc::new(AtomicU64::new(0));
        let server = {
            let (active, overlaps, snapshots) =
                (active.clone(), overlaps.clone(), snapshots.clone());
            thread::spawn(move || {
                // Each connection is one request, served side by side as the daemon does.
                let workers: Vec<_> = (0..5)
                    .map(|_| {
                        let (mut stream, _) = listener.accept().unwrap();
                        let (active, overlaps, snapshots) =
                            (active.clone(), overlaps.clone(), snapshots.clone());
                        thread::spawn(move || {
                            let mut line = String::new();
                            BufReader::new(stream.try_clone().unwrap())
                                .read_line(&mut line)
                                .unwrap();
                            let request: RpcRequest = serde_json::from_str(&line).unwrap();
                            let result = if matches!(request.method, RpcMethod::GetSnapshot) {
                                snapshots.fetch_add(1, Ordering::SeqCst);
                                RpcResult::Snapshot(DaemonSnapshot::default())
                            } else {
                                if active.fetch_add(1, Ordering::SeqCst) != 0 {
                                    overlaps.fetch_add(1, Ordering::SeqCst);
                                }
                                thread::sleep(Duration::from_millis(40));
                                active.fetch_sub(1, Ordering::SeqCst);
                                RpcResult::Control(ControlReceipt::encoded_only("set", "00"))
                            };
                            let response = RpcResponse::success(request.id, result);
                            serde_json::to_writer(&mut stream, &response).unwrap();
                            stream.write_all(b"\n").unwrap();
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .for_each(|worker| worker.join().unwrap());
            })
        };

        let client = std::sync::Arc::new(DaemonClient::new(&socket));
        let writers: Vec<_> = (0..4)
            .map(|channel| {
                let client = client.clone();
                thread::spawn(move || {
                    client
                        .control(ControlIntent::SetPreGain {
                            channel,
                            gain_raw: 18,
                        })
                        .unwrap();
                })
            })
            .collect();
        // A snapshot arriving while writes queue must answer before they all drain.
        thread::sleep(Duration::from_millis(20));
        let started = std::time::Instant::now();
        client.snapshot().unwrap();
        assert!(started.elapsed() < Duration::from_millis(100));
        writers
            .into_iter()
            .for_each(|writer| writer.join().unwrap());
        server.join().unwrap();

        assert_eq!(overlaps.load(Ordering::SeqCst), 0);
        assert_eq!(snapshots.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(socket);
    }
}
