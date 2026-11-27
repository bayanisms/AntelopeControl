use super::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct Fixture {
    base: PathBuf,
    runtime: Arc<LifecycleRuntime>,
}
impl Fixture {
    fn new(attached: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let base = std::env::temp_dir().join(format!(
            "ac-close-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&base).unwrap();
        let mut snapshot = ac_ipc::DaemonSnapshot {
            connected: true,
            device_epoch: 7,
            device: Some(ac_ipc::DeviceIdentity {
                serial: "OFFLINE_CLOSURE".into(),
                product: "Scripted peer".into(),
                usage_page: 1,
                usage: 1,
                interface_number: 3,
            }),
            decoded_0x73: Some(
                json!({"sync_source":0,"base_index":0,"brightness":50,"preamp_gains":[10,20,30,40]}),
            ),
            ..Default::default()
        };
        snapshot.read_hydration.device_epoch = 7;
        let observation = SessionObservation {
            snapshot,
            activity: ac_ipc::session_activity::Summary {
                daemon_instance_id: "a".repeat(32),
                mutation_revision: 0,
                unsettled_mutations: 0,
                uncertain_since_revision: None,
            },
        };
        std::fs::write(
            base.join("observation.json"),
            serde_json::to_vec(&observation).unwrap(),
        )
        .unwrap();
        let script = r#"#!/usr/bin/python3
import socket, os, json, time, copy
from pathlib import Path
base=Path(@BASE@)
sock=base/'peer.sock'
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
s.bind(str(sock));s.listen(10)
phase='absent';token=None;frozen=None;prepared=0;reservations=0
while True:
    conn,_=s.accept()
    try:
        data=b''
        while b'\n' not in data:
            b=conn.recv(65536)
            if not b: break
            data+=b
        request=json.loads(data)
        method=request['method'];kind=method['method']
        behavior=json.loads((base/'behavior.json').read_text()) if (base/'behavior.json').exists() else {}
        observation=json.loads((base/'observation.json').read_text())
        error=None;result=None
        with (base/'calls.jsonl').open('a') as out: out.write(json.dumps(method)+'\n')
        if kind=='get_snapshot':result={'type':'snapshot','value':observation['snapshot']}
        elif kind=='session_observation':
            if behavior.get('observation')=='unsupported':error='Unsupported session observation'
            else:result={'type':'session_observation','value':observation}
        elif kind=='close_quiescence':
            operation=method['params']['operation'];op=operation['operation']
            if phase=='prepared' and time.monotonic()-prepared>=5:phase='expired'
            if op=='begin':
                if behavior.get('begin')=='busy' or observation['activity']['unsettled_mutations']!='0':error='Close busy: active jobs, host or lease'
                else:
                    reservations+=1
                    token={'request_id':operation['request_id'],'reservation_id':format(reservations,'032x'),'owner_connection_revision':'19','scope':operation['expected']}
                    frozen=copy.deepcopy(observation);phase='prepared';prepared=time.monotonic()
            elif op=='commit':
                if behavior.get('commit')=='busy':error='Close busy during commit'
                elif operation['token']!=token:error='Token changed'
                elif phase not in ['prepared','committed']:error='Reservation no longer prepared'
                else:phase='committed'
            elif op=='abort':
                if phase=='committed':error='Committed close cannot reopen'
                elif operation['token']!=token:error='Token changed'
                else:phase='aborted'
            shown_phase=phase;shown_token=token;shown_observation=frozen
            if op=='status' and (token is None or operation['request_id']!=token['request_id']):shown_phase='absent';shown_token=None;shown_observation=None
            value={'phase':shown_phase,'token':shown_token,'process_id':os.getpid(),'observation':shown_observation}
            action=behavior.get(op)
            if action=='drop_after_commit':action='drop' if phase=='committed' else 'ready'
            if action=='expired':phase='expired';value['phase']='expired'
            if action=='wrong_pid':value['process_id']+=1
            if action=='wrong_token':value['token']=copy.deepcopy(token);value['token']['reservation_id']='c'*32
            if action=='replace':
                os.unlink(sock)
                replacement=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM);replacement.bind(str(sock));replacement.close()
            if action in ['drop','drop_once']:
                if action=='drop_once':behavior[op]='ready';(base/'behavior.json').write_text(json.dumps(behavior))
                conn.close();continue
            if action=='wait':
                (base/'waiting').write_text(op)
                while not (base/'release').exists():time.sleep(.002)
            if action=='malformed':conn.sendall(b'invalid\n');conn.close();continue
            result={'type':'close_quiescence','value':value}
        else:error='Unsupported method'
        conn.sendall((json.dumps({'id':request['id'],'result':None if error else result,'error':error})+'\n').encode())
    except (OSError,ValueError):pass
    finally:conn.close()
"#.replace("@BASE@", &serde_json::to_string(&base).unwrap());
        let bin = base.join("peer");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = DaemonConfig {
            socket_path: base.join("peer.sock"),
            daemon_bin: bin,
            schema_path: base.join("unused"),
            log_dir: Some(base.join("logs")),
            readiness_timeout: Duration::from_secs(3),
            probe_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        let runtime = Arc::new(LifecycleRuntime::new(config.clone()));
        let mut supervisor = DaemonSupervisor::connect(&config).unwrap();
        if attached {
            // Retain the actual child in a separate fixture-only owner. The
            // runtime gets no Child handle and cannot stop this external peer.
            let child = supervisor.child.take().unwrap();
            std::fs::write(base.join("external.pid"), child.id().to_string()).unwrap();
            EXTERNAL.with(|slot| slot.borrow_mut().push((base.clone(), child)));
            supervisor.ownership = Ownership::Attached;
            supervisor.owned_socket = None;
        }
        runtime.install_supervisor(supervisor);
        Self { base, runtime }
    }
    fn behavior(&self, value: Value) {
        std::fs::write(
            self.base.join("behavior.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }
    fn mutate(&self, action: impl FnOnce(&mut Value)) {
        let path = self.base.join("observation.json");
        let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        action(&mut value);
        std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }
    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.base.join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
    fn close_calls(&self, op: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| {
                call["method"] == "close_quiescence"
                    && call["params"]["operation"]["operation"] == op
            })
            .count()
    }
    fn alive(&self) -> bool {
        self.runtime
            .supervisor
            .lock()
            .unwrap()
            .as_mut()
            .is_some_and(|s| {
                s.child
                    .as_mut()
                    .is_some_and(|c| c.try_wait().unwrap().is_none())
            })
    }
    fn prepare(&self, id: &str) -> CloseScope {
        let capture = self.runtime.prepare_session_checkpoint(id).unwrap();
        assert_eq!(capture.ownership, SessionCloseOwnership::Owned);
        CloseScope::from_observation(capture.observation.as_ref().unwrap())
    }
}
thread_local! { static EXTERNAL: std::cell::RefCell<Vec<(PathBuf,Child)>>=const {std::cell::RefCell::new(Vec::new())}; }
impl Drop for Fixture {
    fn drop(&mut self) {
        super::tests::activation_cleanup(&self.runtime);
        EXTERNAL.with(|slot| {
            let mut children = slot.borrow_mut();
            let mut index = 0;
            while index < children.len() {
                if children[index].0 == self.base {
                    let (_, mut child) = children.remove(index);
                    let _ = child.kill();
                    let _ = child.wait();
                } else {
                    index += 1;
                }
            }
        });
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
fn owned_clean_prepare_commit_stops_exact_child_before_completion() {
    let f = Fixture::new(false);
    let mut guard = crate::session_close::Guard::default();
    guard
        .publish(crate::session_close::Activity {
            serial: "OFFLINE_CLOSURE".into(),
            device_epoch: "7".into(),
            revision: "1".into(),
            write_revision: "0".into(),
            dirty: false,
            comparable: true,
        })
        .unwrap();
    let request = guard.request().unwrap();
    let capture = f
        .runtime
        .prepare_session_checkpoint(&request.request_id)
        .unwrap();
    let scope = CloseScope::from_observation(capture.observation.as_ref().unwrap());
    guard
        .prepared_close(&request.request_id, Some(&scope))
        .unwrap();
    guard
        .bind_close_capture(&request.request_id, capture.capture_id.as_deref())
        .unwrap();
    let expected = guard
        .expected_close_scope(&request.request_id, false)
        .unwrap();
    assert_eq!(expected.as_ref(), Some(&scope));
    assert!(f.alive());
    f.runtime
        .complete_session_close(&request.request_id, expected.as_ref(), false)
        .unwrap();
    guard.complete(&request.request_id, false).unwrap();
    assert!(guard.exit_authorized());
    assert!(!f.alive());
    assert_eq!(f.close_calls("begin"), 1);
    assert_eq!(f.close_calls("commit"), 1);
    assert_eq!(f.runtime.status().phase, LifecyclePhase::Stopped);
}

#[test]
fn durable_checkpoint_aborts_remote_freeze_but_keeps_local_fence_and_cancel_tombstone() {
    let f = Fixture::new(false);
    let scope = f.prepare("save");
    f.runtime
        .with_session_checkpoint("save", &scope, || {
            std::fs::write(f.base.join("durable"), b"saved").map_err(|e| e.to_string())
        })
        .unwrap();
    assert!(f.base.join("durable").exists());
    assert_eq!(f.close_calls("abort"), 1);
    assert!(f.runtime.retry_connection().is_err());
    f.runtime.cancel_session_close("save").unwrap();
    assert!(f
        .runtime
        .complete_session_close("save", Some(&scope), false)
        .is_err());
    assert!(f.runtime.prepare_session_checkpoint("save").is_err());
    assert!(f.alive());
}

#[test]
fn physical_setting_change_after_save_or_during_prepare_refuses_clean_exit() {
    for saved in [false, true] {
        let f = Fixture::new(false);
        let scope = f.prepare("knob");
        if saved {
            f.runtime
                .with_session_checkpoint("knob", &scope, || Ok(()))
                .unwrap();
        }
        f.mutate(|v| v["snapshot"]["decoded_0x73"]["preamp_gains"][0] = json!(42));
        assert!(f
            .runtime
            .complete_session_close("knob", saved.then_some(&scope), false)
            .unwrap_err()
            .contains("settings changed"));
        assert!(f.alive());
        assert_eq!(f.close_calls("commit"), 0);
        f.runtime.release_session_checkpoint("knob").unwrap();
        f.runtime
            .complete_session_close("knob", None, true)
            .unwrap();
        assert!(!f.alive());
    }
}

#[test]
fn discard_does_not_bypass_actual_busy_refusal_or_stop_a_child() {
    let f = Fixture::new(false);
    f.behavior(json!({"begin":"busy"}));
    assert!(f.runtime.prepare_session_checkpoint("busy").is_err());
    assert!(f
        .runtime
        .complete_session_close("busy", None, true)
        .is_err());
    assert!(f.alive());
    assert_eq!(f.close_calls("commit"), 0);
    f.runtime.cancel_session_close("busy").unwrap();
}

#[test]
fn lost_begin_ack_is_resolved_by_same_attempt_status() {
    let f = Fixture::new(false);
    f.behavior(json!({"begin":"drop_once"}));
    f.prepare("lost-begin");
    assert_eq!(f.close_calls("begin"), 1);
    assert_eq!(f.close_calls("status"), 1);
    f.runtime.cancel_session_close("lost-begin").unwrap();
    assert!(f.alive());
}

#[test]
fn lost_commit_and_status_preserve_child_and_exact_correlation_for_later_completion() {
    let f = Fixture::new(false);
    f.prepare("lost-commit");
    f.behavior(json!({"commit":"drop","status":"drop_after_commit"}));
    assert!(f
        .runtime
        .complete_session_close("lost-commit", None, true)
        .is_err());
    assert!(f.alive());
    assert!(f.runtime.cancel_session_close("lost-commit").is_err());
    assert!(f.runtime.release_session_checkpoint("lost-commit").is_err());
    f.behavior(json!({}));
    f.runtime
        .complete_session_close("lost-commit", None, true)
        .unwrap();
    assert!(!f.alive());
    assert_eq!(f.close_calls("begin"), 1);
    assert_eq!(f.close_calls("commit"), 1);
}

#[test]
fn malformed_phase_identity_and_replaced_endpoints_never_authorize_stop() {
    for fault in ["wrong_pid", "wrong_token", "replace", "malformed"] {
        let f = Fixture::new(false);
        f.prepare("identity");
        f.behavior(json!({"commit":fault}));
        let inode = socket_identity(&f.runtime.socket_path()).unwrap();
        assert!(f
            .runtime
            .complete_session_close("identity", None, true)
            .is_err());
        assert!(f.alive());
        if fault == "replace" {
            assert_ne!(socket_identity(&f.runtime.socket_path()).unwrap(), inode);
            assert!(f.runtime.socket_path().exists());
        }
    }
}

#[test]
fn cancelled_before_worker_start_cannot_prepare_and_starting_lifecycle_refuses_close() {
    let f = Fixture::new(false);
    f.runtime.cancel_session_close("late").unwrap();
    assert!(f.runtime.prepare_session_checkpoint("late").is_err());
    assert_eq!(f.close_calls("begin"), 0);
    f.runtime.set_status(LifecyclePhase::Starting, None);
    assert!(f.runtime.prepare_session_checkpoint("starting").is_err());
    assert!(f.alive());
}

#[test]
fn filesystem_failure_releases_preparation_without_claiming_a_saved_checkpoint() {
    let f = Fixture::new(false);
    let scope = f.prepare("disk");
    let result: Result<(), String> = f
        .runtime
        .with_session_checkpoint("disk", &scope, || Err("disk full".into()));
    assert_eq!(result.unwrap_err(), "disk full");
    assert_eq!(f.close_calls("abort"), 1);
    assert!(f
        .runtime
        .close_attempt("disk")
        .unwrap()
        .checkpoint_scope
        .is_none());
    assert!(f.alive());
    f.runtime.cancel_session_close("disk").unwrap();
}

#[test]
fn exact_preparation_is_held_across_save_and_concurrent_cancel_cannot_replace_it() {
    let f = Fixture::new(false);
    let scope = f.prepare("serialize");
    let runtime = Arc::clone(&f.runtime);
    let expected = scope.clone();
    let (entered, wait) = std::sync::mpsc::channel();
    let (release, go) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        runtime.with_session_checkpoint("serialize", &expected, || {
            entered.send(()).unwrap();
            go.recv().unwrap();
            Ok(())
        })
    });
    wait.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(f.runtime.cancel_session_close("serialize").is_err());
    assert!(f.runtime.prepare_session_checkpoint("serialize").is_err());
    assert!(f
        .runtime
        .complete_session_close("serialize", None, true)
        .is_err());
    release.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert!(f.alive());
    f.runtime.cancel_session_close("serialize").unwrap();
}

#[test]
fn attached_unsupported_peer_survives_ui_discard_without_any_close_rpc() {
    let f = Fixture::new(true);
    f.behavior(json!({"observation":"unsupported"}));
    let capture = f.runtime.prepare_session_checkpoint("external").unwrap();
    assert_eq!(capture.ownership, SessionCloseOwnership::Attached);
    assert!(capture.observation.is_none());
    f.runtime
        .complete_session_close("external", None, true)
        .unwrap();
    assert!(matches!(
        probe(&f.runtime.socket_path(), Duration::from_millis(100)),
        ProbeOutcome::Ready
    ));
    assert_eq!(
        f.calls()
            .iter()
            .filter(|c| c["method"] == "close_quiescence")
            .count(),
        0
    );
}

#[test]
fn absent_and_already_dead_owned_children_need_no_live_close_proof() {
    let base = std::env::temp_dir().join(format!("ac-close-absent-{}", std::process::id()));
    let runtime = LifecycleRuntime::new(DaemonConfig {
        socket_path: base,
        ..Default::default()
    });
    runtime.set_status(LifecyclePhase::Failed, None);
    assert_eq!(
        runtime
            .prepare_session_checkpoint("absent")
            .unwrap()
            .ownership,
        SessionCloseOwnership::Absent
    );
    runtime
        .complete_session_close("absent", None, true)
        .unwrap();
    let f = Fixture::new(false);
    {
        let mut guard = f.runtime.supervisor.lock().unwrap();
        let child = guard.as_mut().unwrap().child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let capture = f.runtime.prepare_session_checkpoint("dead").unwrap();
    assert_eq!(capture.ownership, SessionCloseOwnership::Absent);
    f.runtime
        .complete_session_close("dead", None, true)
        .unwrap();
    assert_eq!(f.close_calls("begin"), 0);
}

#[test]
fn expiry_cannot_turn_a_late_save_into_a_checkpoint_and_can_be_cancelled() {
    let f = Fixture::new(false);
    let scope = f.prepare("expired");
    std::thread::sleep(Duration::from_millis(
        ac_ipc::close_quiescence::PREPARED_TTL_MS + 50,
    ));
    assert!(f
        .runtime
        .finish_session_checkpoint("expired", &scope)
        .is_err());
    assert!(f
        .runtime
        .close_attempt("expired")
        .unwrap()
        .checkpoint_scope
        .is_none());
    assert!(f.alive());
    assert_eq!(f.close_calls("commit"), 0);
    f.runtime.cancel_session_close("expired").unwrap();
}

#[test]
fn unfinished_startup_and_late_install_cannot_replace_a_close_peer() {
    let f = Fixture::new(false);
    let (release, wait) = std::sync::mpsc::channel();
    f.runtime
        .set_setup_thread(std::thread::spawn(move || wait.recv().unwrap()));
    assert!(f.runtime.prepare_session_checkpoint("setup").is_err());
    assert!(f.alive());
    release.send(()).unwrap();
    f.runtime
        .setup_thread
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap();
    f.prepare("installed");
    f.runtime
        .install_supervisor(DaemonSupervisor::attached(&f.runtime.socket_path()));
    assert!(f
        .runtime
        .complete_session_close("installed", None, true)
        .is_err());
    assert!(f.alive());
    assert_eq!(f.close_calls("commit"), 0);
}

#[test]
fn close_snapshot_rpc_remains_bounded_by_the_one_mebibyte_response_limit() {
    let f = Fixture::new(false);
    f.mutate(|v| {
        v["snapshot"]["decoded_0x73"]["telemetry_blob"] =
            Value::String("x".repeat(ac_ipc::MAX_SNAPSHOT_RESPONSE_BYTES))
    });
    let start = Instant::now();
    assert!(f.runtime.prepare_session_checkpoint("large").is_err());
    assert!(start.elapsed() < Duration::from_secs(4));
    assert!(f.alive());
    assert_eq!(f.close_calls("begin"), 0);
    f.runtime.cancel_session_close("large").unwrap();
}

#[test]
fn missing_owned_child_handle_does_not_misclassify_a_live_endpoint_as_absent() {
    let f = Fixture::new(false);
    let mut child = f
        .runtime
        .supervisor
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .child
        .take()
        .unwrap();
    assert!(f
        .runtime
        .prepare_session_checkpoint("unknown-child")
        .unwrap_err()
        .contains("Child identity"));
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(f.close_calls("begin"), 0);
    f.runtime.supervisor.lock().unwrap().as_mut().unwrap().child = Some(child);
}

#[test]
fn old_save_and_release_cannot_use_a_new_same_scope_capture_after_physical_change() {
    let f = Fixture::new(false);
    let first = f.runtime.prepare_session_checkpoint("captures").unwrap();
    let scope = CloseScope::from_observation(first.observation.as_ref().unwrap());
    let first_id = first.capture_id.unwrap();
    f.runtime
        .release_session_checkpoint_capture("captures", &first_id)
        .unwrap();
    f.mutate(|v| v["snapshot"]["decoded_0x73"]["preamp_gains"][0] = json!(42));
    let second = f.runtime.prepare_session_checkpoint("captures").unwrap();
    let second_id = second.capture_id.unwrap();
    assert_ne!(first_id, second_id);
    assert_eq!(
        scope,
        CloseScope::from_observation(second.observation.as_ref().unwrap())
    );
    let mut saved = false;
    assert!(f
        .runtime
        .with_session_checkpoint_capture("captures", &scope, &first_id, || {
            saved = true;
            Ok(())
        })
        .is_err());
    assert!(
        !saved,
        "old document cannot enter the new token's durable save"
    );
    assert!(f
        .runtime
        .release_session_checkpoint_capture("captures", &first_id)
        .is_err());
    assert_eq!(
        f.close_calls("abort"),
        1,
        "stale cleanup must not release current T2"
    );
    assert_eq!(
        f.runtime.close_attempt("captures").unwrap().capture_id,
        Some(second_id.clone())
    );
    f.runtime
        .with_session_checkpoint_capture("captures", &scope, &second_id, || Ok(()))
        .unwrap();
    f.runtime
        .complete_session_close("captures", Some(&scope), false)
        .unwrap();
    assert!(!f.alive());
}
