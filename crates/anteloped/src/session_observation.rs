//! Coherent cached session data. This adds no hardware requests or authority.
use crate::DaemonCore;
use ac_ipc::session_activity::{Observation, Summary};
use ac_ipc::DaemonSnapshot;

/// Mutation admission, SET attempts and actual settlement all change the
/// ledger revision. A stable pair can therefore describe either an idle
/// snapshot or an explicitly unsettled one, without calling an in-flight
/// snapshot confirmed. Generation fences also reject a snapshot enhanced
/// with an epoch from a different connection than its cached values.
fn collect(
    mut activity: impl FnMut() -> Summary,
    mut epoch: impl FnMut() -> u64,
    mut snapshot: impl FnMut() -> DaemonSnapshot,
) -> Result<Observation, String> {
    for _ in 0..3 {
        let before = activity();
        before.validate()?;
        let before_epoch = epoch();
        let snapshot = snapshot();
        let after_epoch = epoch();
        let after = activity();
        after.validate()?;
        if before != after || before_epoch != after_epoch {
            continue;
        }
        if !matches!(
            snapshot.transport_mode.as_str(),
            "encode_only" | "read_only" | "device_control"
        ) {
            return Err("Session activity is unavailable for the legacy transport; no confirmed observation was created".into());
        }
        if snapshot.device_epoch != before_epoch
            || (snapshot.connected && snapshot.device_epoch == 0)
        {
            continue;
        }
        let observation = Observation {
            snapshot,
            activity: after,
        };
        observation.validate()?;
        return Ok(observation);
    }
    Err("Device work or connection generation changed during the cached session observation; retry after it settles".into())
}

impl DaemonCore {
    pub fn session_observation(&self) -> Result<Observation, String> {
        collect(
            || self.session_activity.summary(),
            || self.snapshot.read().device_epoch,
            || self.snapshot(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve_connection;
    use ac_device::default_report_format_path;
    use ac_ipc::{RpcMethod, RpcRequest, RpcResult};
    use std::cell::Cell;
    use std::os::unix::net::UnixStream;

    fn summary(revision: u64) -> Summary {
        Summary {
            daemon_instance_id: "1".repeat(32),
            mutation_revision: revision,
            unsettled_mutations: 0,
            uncertain_since_revision: None,
        }
    }
    #[test]
    fn changing_revision_never_pairs_old_values_with_a_new_clean_summary() {
        let calls = Cell::new(0);
        assert!(collect(
            || {
                calls.set(calls.get() + 1);
                summary(calls.get())
            },
            || 0,
            DaemonSnapshot::default,
        )
        .is_err());
        assert_eq!(calls.get(), 6);
    }
    #[test]
    fn generation_change_or_enhanced_epoch_mismatch_is_not_comparable() {
        let calls = Cell::new(0);
        assert!(collect(
            || summary(0),
            || {
                calls.set(calls.get() + 1);
                calls.get()
            },
            DaemonSnapshot::default,
        )
        .is_err());
        assert!(collect(|| summary(0), || 1, DaemonSnapshot::default).is_err());
    }
    #[test]
    fn pending_and_uncertain_activity_survives_disconnected_cached_state() {
        let activity = Summary {
            unsettled_mutations: 1,
            uncertain_since_revision: Some(1),
            ..summary(2)
        };
        let observation = collect(|| activity.clone(), || 0, DaemonSnapshot::default).unwrap();
        assert_eq!(observation.activity, activity);
        assert!(!observation.snapshot.connected);
    }
    #[test]
    fn legacy_transport_is_explicitly_unavailable_instead_of_known_idle() {
        for mode in ["live_write", "fake_transport", "unknown"] {
            assert!(collect(
                || summary(0),
                || 0,
                || DaemonSnapshot {
                    transport_mode: mode.into(),
                    ..Default::default()
                }
            )
            .is_err());
        }
    }
    #[test]
    fn actual_daemon_rpc_returns_valid_cached_activity_without_device_access() {
        let core = DaemonCore::new(default_report_format_path()).unwrap();
        let request = RpcRequest {
            id: 17,
            method: RpcMethod::SessionObservation,
        };
        let (mut caller, server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || serve_connection(&core, server).unwrap());
        use std::io::{BufRead, BufReader, Write};
        serde_json::to_writer(&mut caller, &request).unwrap();
        caller.write_all(b"\n").unwrap();
        let mut line = String::new();
        BufReader::new(caller).read_line(&mut line).unwrap();
        let response: ac_ipc::RpcResponse = serde_json::from_str(&line).unwrap();
        worker.join().unwrap();
        assert_eq!(response.id, 17);
        let Some(RpcResult::SessionObservation(observation)) = response.result else {
            panic!("wrong RPC result")
        };
        observation.validate().unwrap();
        assert_eq!(observation.activity.mutation_revision, 0);
        assert_eq!(observation.activity.unsettled_mutations, 0);
        assert!(observation.activity.uncertain_since_revision.is_none());
        assert!(!observation.snapshot.connected);
    }
}
