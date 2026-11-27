use super::*;
use ac_ipc::session_activity::{Observation, Summary};

fn observation() -> Observation {
    Observation {
        snapshot: DaemonSnapshot::default(),
        activity: Summary {
            daemon_instance_id: "1".repeat(32),
            mutation_revision: 0,
            unsettled_mutations: 0,
            uncertain_since_revision: None,
        },
    }
}

#[test]
fn autonomous_uncertainty_survives_without_any_local_write() {
    let mut value = observation();
    value.activity.mutation_revision = 3;
    value.activity.uncertain_since_revision = Some(2);
    let payload = session_activity_payload(value, &mut Default::default(), |snapshot| {
        serde_json::to_value(snapshot).map_err(|e| e.to_string())
    })
    .unwrap();
    assert_eq!(payload["write_revision"], "0");
    assert_eq!(payload["unconfirmed_control"], true);
    assert_eq!(payload["daemon_activity"]["uncertain_since_revision"], "2");
    assert_eq!(payload["snapshot"]["connected"], false);
}

#[test]
fn pending_work_is_exact_and_is_not_misreported_as_a_confirmed_local_write() {
    let mut value = observation();
    value.activity.mutation_revision = 9_007_199_254_740_993;
    value.activity.unsettled_mutations = 1;
    let payload = session_activity_payload(value, &mut Default::default(), |_| {
        Ok(serde_json::json!({}))
    })
    .unwrap();
    assert_eq!(
        payload["daemon_activity"]["mutation_revision"],
        "9007199254740993"
    );
    assert_eq!(payload["daemon_activity"]["unsettled_mutations"], "1");
    assert_eq!(payload["write_revision"], "0");
    assert_eq!(payload["unconfirmed_control"], false);
}

#[test]
fn unrelated_daemon_success_cannot_clear_a_native_failed_control() {
    let mut guard = session_close::Guard::default();
    guard
        .publish(session_close::Activity {
            serial: "0000000000000".into(),
            device_epoch: "1".into(),
            revision: "1".into(),
            write_revision: "0".into(),
            dirty: false,
            comparable: true,
        })
        .unwrap();
    guard.begin_write("1").unwrap();
    guard.finish_write("1", false);
    let payload =
        session_activity_payload(observation(), &mut guard, |_| Ok(serde_json::json!({}))).unwrap();
    assert_eq!(payload["unconfirmed_control"], true);
    assert_eq!(payload["write_revision"], "1");
}

#[test]
fn invalid_or_cross_generation_observations_never_reach_session_projection() {
    let mut value = observation();
    value.activity.daemon_instance_id.clear();
    assert!(
        session_activity_payload(value, &mut Default::default(), |_| panic!(
            "invalid activity projected"
        ))
        .is_err()
    );
    let mut value = observation();
    value.snapshot.device_epoch = 1;
    value.snapshot.read_hydration.device_epoch = 2;
    assert!(
        session_activity_payload(value, &mut Default::default(), |_| panic!(
            "mixed generation projected"
        ))
        .is_err()
    );
}
