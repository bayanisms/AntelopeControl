use super::*;
use ac_ipc::afx2daw::{AutomationDisposition, AutomationReceipt, ChannelPhase};
use parking_lot::Mutex;
use std::sync::atomic::AtomicU64;
use std::{fs, os::unix::fs::PermissionsExt, time::Instant};
static NEXT: AtomicU64 = AtomicU64::new(0);
#[path = "retry_admission_tests.rs"]
mod retry_admission;
struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "ac-native-host-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[path = "../../tests/support/afx2daw_host_memory.rs"]
mod memory_backend;
use memory_backend::*;

fn frame(text: &str) -> Vec<u8> {
    wire::encode_control_reply(text.as_bytes()).unwrap()
}

#[test]
fn allocation_release_and_reuse_match_510_original_stock_command_results() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/afx2daw_release_stock_1.9.22.json"
    ))
    .unwrap();
    let mut count = 0;
    for scenario in fixture["scenarios"].as_array().unwrap() {
        let (_root, b, mut c) = setup();
        for row in scenario["rows"].as_array().unwrap() {
            let command = row["command"].as_str().unwrap();
            let reply = c.control(&frame(command)).unwrap_or_else(|_| vec![255]);
            assert_eq!(
                hex::encode(reply),
                row["reply_hex"].as_str().unwrap(),
                "{}: {command}",
                scenario["name"]
            );
            drain(&mut c);
            let active: Vec<_> = c
                .channels
                .values()
                .filter(|c| c.phase != "retired")
                .map(|c| json!({"master":c.key.master,"width":c.key.width}))
                .collect();
            assert_eq!(
                json!(active),
                row["active"],
                "{}: {command}",
                scenario["name"]
            );
            assert!(b.channels().excluded_strips.is_empty());
            saved::SavedHost::parse(&serde_json::to_vec(&c.status()).unwrap()).unwrap();
            count += 1;
        }
    }
    assert_eq!(count, 510);
}

#[test]
fn confirmed_reusable_addresses_survive_saved_resume_and_width_changes() {
    let (source, b, mut c) = setup();
    let master = allocate(&mut c);
    assert_eq!(c.control(&frame("put_afx_pair 4")).unwrap(), [master]);
    drain(&mut c);
    assert!(c.channels[&master].retired_reusable);
    c.park("saved restart".into()).unwrap();
    drop(c);
    fresh_memory_daemon(&b, 8);
    let saved = saved::SavedHost::inspect(&source.0).unwrap();
    let target = Temp::new();
    let mut c = Coordinator::resume_saved(
        Arc::clone(&b),
        Journal::create(&target.0).unwrap(),
        saved,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    finish_saved_resume(&mut c);
    assert!(b.channels().excluded_strips.is_empty());
    assert_eq!(c.control(&frame("get_afx_channel posix")).unwrap()[0], 4);
    assert_eq!(c.control(&frame("get_afx_channel posix")).unwrap()[0], 5);
    for master in [4, 5] {
        assert_eq!(
            c.control(&frame(&format!("put_afx_channel {master}")))
                .unwrap(),
            [master]
        );
        drain(&mut c);
    }
    assert_eq!(allocate(&mut c), 4);
    assert_eq!(
        c.channels.len(),
        1,
        "one pair must replace both mono tombstones"
    );
    saved::SavedHost::parse(&serde_json::to_vec(&c.status()).unwrap()).unwrap();
}

#[test]
fn reusable_marker_is_never_a_substitute_for_a_completed_release() {
    let (_root, _b, mut c) = setup();
    let master = allocate(&mut c);
    let mut row = c.status();
    row["channels"][0]["retired_reusable"] = true.into();
    assert!(saved::SavedHost::parse(&serde_json::to_vec(&row).unwrap()).is_err());
    c.channels.get_mut(&master).unwrap().retired_reusable = true;
    c.channels.get_mut(&master).unwrap().release_requested = false;
    c.channels.get_mut(&master).unwrap().phase = "retired";
    assert!(saved::SavedHost::parse(&serde_json::to_vec(&c.status()).unwrap()).is_err());
}

#[test]
fn an_empty_parked_host_can_release_software_reservations_after_a_profile_change() {
    let (_root, b, mut c) = setup();
    assert!(b.channels().prepared);
    b.state.lock().profile.slots = 1;
    c.poll().unwrap();
    assert!(c.parked.is_some());
    c.close().unwrap();
    assert!(!b.channels().prepared);
    assert!(b
        .state
        .lock()
        .operations
        .iter()
        .all(|op| matches!(op, ChannelOperation::Prepare | ChannelOperation::Stop)));
}

#[test]
fn dropping_an_empty_profile_changed_host_does_not_leave_a_reservation_pool() {
    let (_root, b, c) = setup();
    b.state.lock().profile.slots = 1;
    drop(c);
    assert!(!b.channels().prepared);
}

#[test]
fn startup_profile_change_cleans_the_just_prepared_empty_pool() {
    let root = Temp::new();
    let b = Memory::new();
    b.state.lock().profile_after_prepare = Some(1);
    assert!(Coordinator::prepare(Arc::clone(&b), Journal::create(&root.0).unwrap()).is_err());
    assert!(!b.channels().prepared);
    assert!(b
        .state
        .lock()
        .operations
        .iter()
        .all(|op| matches!(op, ChannelOperation::Prepare | ChannelOperation::Stop)));
}

#[test]
fn closing_a_profile_changed_host_retains_active_and_unacknowledged_clients() {
    for unacknowledged in [false, true] {
        let (_root, b, mut c) = setup();
        if unacknowledged {
            b.state.lock().fail_allocate = true;
            assert!(c.control(&frame("get_afx_pair posix")).is_err());
            assert_eq!(c.unacknowledged.len(), 1);
        } else {
            allocate(&mut c);
        }
        b.state.lock().profile.slots = 1;
        c.poll().unwrap();
        assert!(c.close().is_err());
        drop(c);
        assert_eq!(b.channels().leases.len(), 1);
        assert!(b.channels().prepared);
    }
}

#[test]
fn old_empty_host_shutdown_cannot_stop_a_replacement_epochs_leased_pool() {
    let (_root, b, mut c) = setup();
    b.reconnect(8);
    let cancel = Arc::new(AtomicBool::new(false));
    b.execute(
        ChannelOperation::Prepare,
        Arc::clone(&cancel),
        Duration::from_secs(1),
    )
    .unwrap();
    b.execute(
        ChannelOperation::Allocate { width: 1 },
        cancel,
        Duration::from_secs(1),
    )
    .unwrap();
    let before = b.channels();
    let operations = b.state.lock().operations.len();
    c.close().unwrap();
    assert_eq!(b.channels(), before);
    assert_eq!(b.state.lock().operations.len(), operations);
}

#[test]
fn stopped_recovery_journal_retains_exact_raw_and_pending_targets_without_device_work() {
    let (root, b, mut c) = setup();
    let master = allocate(&mut c);
    restore(&mut c, master, 31);
    drain(&mut c);
    c.park("offline stopped host".into()).unwrap();
    c.control(&frame(&format!("set_settings {master} {}", reel(80))))
        .unwrap();
    let operations = b.state.lock().operations.len();
    assert!(saved::SavedHost::inspect(&root.0)
        .unwrap_err()
        .contains("live host"));
    drop(c);
    let loaded = saved::SavedHost::inspect(&root.0).unwrap();
    assert_eq!(loaded.channels.len(), 1);
    assert_eq!(
        loaded.channels[0].confirmed_raw.effects[0].config["input"],
        31
    );
    assert_eq!(
        loaded.channels[0].desired_raw.effects[0].config["input"],
        80
    );
    assert_eq!(loaded.channels[0].key.master, master);
    assert_eq!(loaded.summary()["hardware_authority"], false);
    assert_eq!(loaded.summary()["channels"][0]["desired_differs"], true);
    let mut manager = runtime::Manager::<Memory>::default();
    let inspected = manager
        .request(ac_ipc::afx2daw::HostOperation::InspectRecovery {
            directory: root.0.clone(),
        })
        .unwrap();
    assert_eq!(inspected, loaded.summary());
    assert_eq!(b.state.lock().operations.len(), operations);
}

#[test]
fn all_native_effect_families_and_unclamped_eq_values_roundtrip_saved_journals() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/afx2daw_editor_stock_1.9.22.json"
    ))
    .unwrap();
    let (_root, _b, mut c) = setup();
    let master = allocate(&mut c);
    for effect in fixture["effects"].as_array().unwrap() {
        let mut native = json!({"VERSION":"antelopecontrol.afx-chain/1",
            "effects":[effect["starting_effect"].clone()],"daw_slots":[0]});
        if effect["type_id"] == 1 {
            native["effects"][0]["config"]["biquads"][0]["freq"] = 900.into();
            native["effects"][0]["config"]["biquads"][1]["qual"] = 5000.into();
        }
        let doc = settings::decode_native(&native, 2).unwrap();
        let target = editor::Target {
            key: c.channels[&master].key,
            generation: c.channels[&master].generation,
        };
        c.editor_apply(editor::Action::Replace {
            target,
            document: doc.clone(),
        })
        .unwrap();
        drain(&mut c);
        let loaded = saved::SavedHost::parse(&serde_json::to_vec(&c.status()).unwrap()).unwrap();
        assert_eq!(loaded.channels[0].desired_raw, doc, "{}", effect["type_id"]);
        assert_eq!(
            loaded.channels[0].confirmed_raw, doc,
            "{}",
            effect["type_id"]
        );
    }
}

fn pending_saved_host() -> (Temp, Arc<Memory>) {
    let (root, b, mut c) = setup();
    let master = allocate(&mut c);
    restore(&mut c, master, 31);
    drain(&mut c);
    c.park("saved for restart".into()).unwrap();
    c.control(&frame(&format!("set_settings {master} {}", reel(80))))
        .unwrap();
    drop(c);
    (root, b)
}
fn fresh_memory_daemon(b: &Memory, epoch: u64) {
    let mut s = b.state.lock();
    s.profile.epoch = epoch;
    s.channels = ChannelStatus::default();
    s.next = 0;
    s.origins.clear();
    b.online.store(true, Ordering::Release);
}
fn finish_saved_resume(c: &mut Coordinator<Memory>) {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        c.poll().unwrap();
        if c.parked.is_none() && c.recovery.is_none() && !c.inflight && c.pending.is_empty() {
            break;
        }
        assert!(Instant::now() < until, "{}", c.status());
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn saved_resume_compares_same_epoch_or_fresh_daemon_then_replays_the_durable_target() {
    for restarted in [false, true] {
        let (source, b) = pending_saved_host();
        let output = Temp::new();
        let saved = saved::SavedHost::inspect(&source.0).unwrap();
        let digest = saved.source_sha256.clone();
        if restarted {
            fresh_memory_daemon(&b, 8);
        }
        let before = b.state.lock().operations.len();
        let mut c = Coordinator::resume_saved(
            Arc::clone(&b),
            Journal::create(&output.0).unwrap(),
            saved,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        finish_saved_resume(&mut c);
        assert_eq!(
            c.channels[&4].key.device_epoch,
            if restarted { 8 } else { 7 }
        );
        assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 80);
        let s = b.state.lock();
        assert!(matches!(
            s.operations[before],
            ChannelOperation::AdoptSaved { .. }
        ));
        assert_eq!(
            s.operations[before..]
                .iter()
                .filter(|op| matches!(op, ChannelOperation::RestoreNativeSettings { .. }))
                .count(),
            1
        );
        drop(s);
        assert_eq!(
            saved::SavedHost::inspect(&source.0).unwrap().source_sha256,
            digest
        );
        c.control(&frame("put_afx_pair 4")).unwrap();
        drain(&mut c);
        c.close().unwrap();
    }
}

#[test]
fn conflicting_saved_resume_stays_parked_and_manual_retry_compares_again_before_replay() {
    let (source, b) = pending_saved_host();
    let output = Temp::new();
    fresh_memory_daemon(&b, 8);
    b.state.lock().docs.get_mut(&4).unwrap().effects[0].config["input"] = 32.into();
    let saved = saved::SavedHost::inspect(&source.0).unwrap();
    let mut c = Coordinator::resume_saved(
        Arc::clone(&b),
        Journal::create(&output.0).unwrap(),
        saved,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while c.recovery.is_some() {
        c.poll().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(c.parked.is_some() && c.recovery_error.is_some() && c.pending.is_empty());
    assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 32);
    assert!(b.channels().leases.is_empty());
    assert_eq!(
        input(&serde_json::from_slice(&c.control(&frame("get_settings 4")).unwrap()).unwrap()),
        80
    );
    b.state.lock().docs.get_mut(&4).unwrap().effects[0].config["input"] = 31.into();
    c.start_recovery(Arc::clone(&b)).unwrap();
    finish_saved_resume(&mut c);
    assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 80);
}

#[test]
fn interrupted_initial_saved_comparison_keeps_later_accepted_settings_for_the_next_resume() {
    let (source, b) = pending_saved_host();
    let interrupted = Temp::new();
    fresh_memory_daemon(&b, 8);
    b.block.store(true, Ordering::Release);
    b.entered.store(false, Ordering::Release);
    let saved = saved::SavedHost::inspect(&source.0).unwrap();
    let mut c = Coordinator::resume_saved(
        Arc::clone(&b),
        Journal::create(&interrupted.0).unwrap(),
        saved,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(1);
    while !b.entered.load(Ordering::Acquire) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    c.control(&frame(&format!("set_settings 4 {}", reel(91))))
        .unwrap();
    drop(c);
    assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 31);
    assert!(b.channels().leases.is_empty());
    b.block.store(false, Ordering::Release);
    let retry = Temp::new();
    let saved = saved::SavedHost::inspect(&interrupted.0).unwrap();
    assert_eq!(saved.channels[0].desired_raw.effects[0].config["input"], 91);
    let mut c = Coordinator::resume_saved(
        Arc::clone(&b),
        Journal::create(&retry.0).unwrap(),
        saved,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    finish_saved_resume(&mut c);
    assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 91);
}

#[test]
fn saved_resume_preserves_daw_no_echo_and_recovers_an_unsent_confirmed_ui_change() {
    let (source, b) = pending_saved_host();
    let output = Temp::new();
    fresh_memory_daemon(&b, 8);
    let saved = saved::SavedHost::inspect(&source.0).unwrap();
    let mut c = Coordinator::resume_saved(
        Arc::clone(&b),
        Journal::create(&output.0).unwrap(),
        saved,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    finish_saved_resume(&mut c);
    assert!(
        c.feedback.is_empty(),
        "native DAW input must not echo after resume"
    );
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/afx2daw_editor_stock_1.9.22.json"
    ))
    .unwrap();
    let recipe = fixture["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type_id"] == 46)
        .unwrap();
    let mut doc = settings::decode_native(
        &json!({"VERSION":"antelopecontrol.afx-chain/1",
        "effects":[recipe["starting_effect"].clone()],"daw_slots":[0]}),
        2,
    )
    .unwrap();
    doc.effects[0].config["input"] = 90.into();
    let target = editor::Target {
        key: c.channels[&4].key,
        generation: c.channels[&4].generation,
    };
    c.editor_apply(editor::Action::Replace {
        target,
        document: doc,
    })
    .unwrap();
    drain(&mut c);
    // A process crash can occur after the confirmation is durable and before
    // the queued Change frame reaches the client. Preserve those exact bytes.
    let crash_record = fs::read(output.0.join("journal.json")).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&crash_record).unwrap()["channels"][0]["needs_change"],
        true
    );
    drop(c);
    fs::write(output.0.join("journal.json"), crash_record).unwrap();
    fresh_memory_daemon(&b, 9);
    let resumed = Temp::new();
    let saved = saved::SavedHost::inspect(&output.0).unwrap();
    let before = b.state.lock().operations.len();
    let mut c = Coordinator::resume_saved(
        Arc::clone(&b),
        Journal::create(&resumed.0).unwrap(),
        saved,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    finish_saved_resume(&mut c);
    assert!(c.feedback.contains_key(&(4, "Change".into())));
    assert!(
        !b.state.lock().operations[before..]
            .iter()
            .any(|o| matches!(o, ChannelOperation::RestoreNativeSettings { .. })),
        "already-confirmed state needs feedback, not another device write"
    );
}

#[test]
fn legacy_saved_retired_addresses_stay_quarantined_through_restart_and_another_reconnect() {
    let (source, b, mut c) = setup();
    let master = allocate(&mut c);
    restore(&mut c, master, 31);
    drain(&mut c);
    let retired = c.control(&frame("get_afx_channel posix")).unwrap()[0];
    c.control(&frame(&format!("put_afx_channel {retired}")))
        .unwrap();
    drain(&mut c);
    c.park("saved restart".into()).unwrap();
    drop(c);
    // Journals made before confirmed reusable releases carried no such proof.
    let file = source.0.join("journal.json");
    let mut legacy: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    for row in legacy["channels"].as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("retired_reusable");
    }
    fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
    fresh_memory_daemon(&b, 8);
    let target = Temp::new();
    let saved = saved::SavedHost::inspect(&source.0).unwrap();
    let mut c = Coordinator::resume_saved(
        Arc::clone(&b),
        Journal::create(&target.0).unwrap(),
        saved,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    finish_saved_resume(&mut c);
    assert!(b.channels().excluded_strips.contains(&retired));
    assert!(
        saved::SavedHost::parse(&serde_json::to_vec(&c.status()).unwrap()).is_ok(),
        "retired rows may retain their historical epoch"
    );
    let next = c.control(&frame("get_afx_channel posix")).unwrap()[0];
    assert_ne!(next, retired);
    b.reconnect(9);
    b.state.lock().channels.excluded_strips.clear();
    c.poll().unwrap();
    c.start_recovery(Arc::clone(&b)).unwrap();
    finish_saved_resume(&mut c);
    assert!(b.channels().excluded_strips.contains(&retired));
    assert_ne!(
        c.control(&frame("get_afx_channel posix")).unwrap()[0],
        retired
    );
}

#[test]
fn saved_resume_refuses_wrong_identity_profile_and_exhausted_generations_before_adoption() {
    let (source, b) = pending_saved_host();
    let original: Value =
        serde_json::from_slice(&fs::read(source.0.join("journal.json")).unwrap()).unwrap();
    let before = b.state.lock().operations.len();
    let mut identity = original.clone();
    identity["device_identity"] = serde_json::to_string(&ac_ipc::DeviceIdentity {
        serial: "different".into(),
        product: "Discrete4".into(),
        usage_page: 1,
        usage: 1,
        interface_number: 3,
    })
    .unwrap()
    .into();
    assert!(
        saved::SavedHost::parse(&serde_json::to_vec(&identity).unwrap())
            .unwrap()
            .validate_for(b.as_ref())
            .is_err()
    );
    let saved = saved::SavedHost::parse(&serde_json::to_vec(&original).unwrap()).unwrap();
    b.state.lock().profile.slots = 1;
    assert!(saved.validate_for(b.as_ref()).is_err());
    b.state.lock().profile.slots = 2;
    let mut exhausted = original;
    exhausted["channels"][0]["generation"] = u64::MAX.to_string().into();
    assert!(
        saved::SavedHost::parse(&serde_json::to_vec(&exhausted).unwrap())
            .unwrap()
            .validate_for(b.as_ref())
            .is_err()
    );
    assert_eq!(b.state.lock().operations.len(), before);
}

#[test]
#[cfg(target_os = "macos")]
fn private_runtime_resumes_saved_channels_after_restart_with_original_file_unchanged() {
    use ac_ipc::afx2daw::HostOperation;
    let (source, b) = pending_saved_host();
    let output = Temp::new();
    fresh_memory_daemon(&b, 8);
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let mut manager = runtime::Manager::fixture(Arc::clone(&b), renderer);
    let inspected = manager
        .request(HostOperation::InspectRecovery {
            directory: source.0.clone(),
        })
        .unwrap();
    let digest = inspected["source_sha256"].as_str().unwrap().to_owned();
    let directory = output.0.join("resumed");
    assert!(manager
        .request(HostOperation::ResumePrivate {
            device_epoch: 8,
            directory: directory.clone(),
            recovery_directory: source.0.clone(),
            expected_source_sha256: "changed".into(),
            auto_recover: true
        })
        .is_err());
    assert!(!directory.exists());
    manager
        .request(HostOperation::ResumePrivate {
            device_epoch: 8,
            directory: directory.clone(),
            recovery_directory: source.0.clone(),
            expected_source_sha256: digest.clone(),
            auto_recover: true,
        })
        .unwrap();
    wait_runtime(&mut manager, |s| {
        s["phase"] == "running" && s["channels"][0]["phase"] == "ready"
    });
    assert_eq!(runtime_exchange(&directory, &frame("ping")), [1]);
    let settings: Value =
        serde_json::from_slice(&runtime_exchange(&directory, &frame("get_settings 4"))).unwrap();
    assert_eq!(input(&settings), 80);
    let mut tunnel = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(directory.join("pipes/ANTELOPE_EVENT_IN_PIPE4"))
        .unwrap();
    tunnel
        .write_all(&parameter("ReelToReel#1#input#0", 0.81))
        .unwrap();
    wait_runtime(&mut manager, |_| {
        b.state.lock().docs[&4].effects[0].config["input"] == 81
    });

    assert_eq!(
        saved::SavedHost::inspect(&source.0).unwrap().source_sha256,
        digest
    );
    runtime_exchange(&directory, &frame("put_afx_pair 4"));
    wait_runtime(&mut manager, |s| s["channels"][0]["phase"] == "retired");
    manager
        .request(HostOperation::Stop { preserve: false })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "stopped");
    assert!(b.channels().leases.is_empty());
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
}

#[test]
fn saved_journal_inspection_rejects_bad_owners_topology_documents_and_revision_numbers() {
    let (_root, b, mut c) = setup();
    let master = allocate(&mut c);
    restore(&mut c, master, 31);
    drain(&mut c);
    let original = c.status();
    let bytes = serde_json::to_vec(&original).unwrap();
    assert!(saved::SavedHost::parse(&bytes).is_ok());
    let variants = [
        ("/device_epoch", json!(7)),
        ("/channels/0/generation", json!("01")),
        ("/channels/0/key/master", json!(0)),
        ("/channels/0/origin/width", json!(1)),
        ("/channels/0/binding_revision", json!("0")),
        ("/channels/0/desired_raw/effects/0/config/input", json!(44)),
        ("/channels/0/confirmed_bindings/0/instance", json!(15)),
        ("/channels/0/confirmed_orders/0/0/type_id", json!(45)),
        ("/closed", json!(true)),
        ("/device_identity", json!("{\"serial\":\"\"}")),
    ];
    for (path, value) in variants {
        let mut changed = original.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(
            saved::SavedHost::parse(&serde_json::to_vec(&changed).unwrap()).is_err(),
            "{path}"
        );
    }
    let mut duplicate = original.clone();
    duplicate["channels"]
        .as_array_mut()
        .unwrap()
        .push(original["channels"][0].clone());
    assert!(saved::SavedHost::parse(&serde_json::to_vec(&duplicate).unwrap()).is_err());
    let mut extra = original;
    extra["unknown_field"] = true.into();
    assert!(saved::SavedHost::parse(&serde_json::to_vec(&extra).unwrap()).is_err());
    assert!(saved::SavedHost::parse(&[]).is_err());
    assert!(saved::SavedHost::parse(&vec![b' '; 2 * 1024 * 1024 + 1]).is_err());
    assert_eq!(b.channels().leases.len(), 1);
}

#[test]
fn saved_journal_file_guards_preserve_symlinks_hardlinks_and_insecure_files() {
    use std::os::unix::fs::symlink;
    let (root, _b, c) = setup();
    let original = c.status();
    drop(c);
    let path = root.0.join("journal.json");
    // Save the complete valid initialized record, independently of Drop's final phase.
    fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
    assert!(saved::SavedHost::inspect(&root.0).is_ok());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(saved::SavedHost::inspect(&root.0).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let link = root.0.join("other");
    fs::hard_link(&path, &link).unwrap();
    assert!(saved::SavedHost::inspect(&root.0).is_err());
    fs::remove_file(&link).unwrap();
    fs::rename(&path, &link).unwrap();
    symlink(&link, &path).unwrap();
    assert!(saved::SavedHost::inspect(&root.0).is_err());
    assert_eq!(
        fs::read(&link).unwrap(),
        serde_json::to_vec(&original).unwrap()
    );
}

#[test]
#[cfg(target_os = "macos")]
fn runtime_gracefully_stops_an_empty_parked_host_after_profile_change() {
    use ac_ipc::afx2daw::HostOperation;
    let root = Temp::new();
    let directory = root.0.join("session");
    let b = Memory::new();
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let mut manager = runtime::Manager::fixture(Arc::clone(&b), renderer);
    manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: directory.clone(),
            auto_recover: true,
        })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "running");
    b.state.lock().profile.slots = 1;
    wait_runtime(&mut manager, |s| s["phase"] == "parked");
    manager
        .request(HostOperation::Stop { preserve: false })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "stopped");
    assert!(!b.channels().prepared);
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    assert!(b
        .state
        .lock()
        .operations
        .iter()
        .all(|op| matches!(op, ChannelOperation::Prepare | ChannelOperation::Stop)));
}
fn parameter(name: &str, value: f64) -> Vec<u8> {
    let b =
        serde_json::to_vec(&json!({"type":"value_from_daw","name":name,"value":value})).unwrap();
    let mut f = (b.len() as u32).to_le_bytes().to_vec();
    f.push(32);
    f.extend(b);
    f
}
fn reel(value: i32) -> Value {
    json!({"VERSION":"1.1.0","effects":[{"name":"Reel To Reel","state":{"bp":0,"state":{"input":value,"speed":1,"eq":1,"bias":0,"tape_type":0,"modulation":0,"hiss":0,"output":50,"meter_select":1,"effect_linked":false}}}],"daw_slots":[1]})
}
fn setup() -> (Temp, Arc<Memory>, Coordinator<Memory>) {
    let t = Temp::new();
    let b = Memory::new();
    let c = Coordinator::prepare(Arc::clone(&b), Journal::create(&t.0).unwrap()).unwrap();
    (t, b, c)
}
fn allocate<B: Backend>(c: &mut Coordinator<B>) -> u8 {
    let r = c.control(&frame("get_afx_pair posix")).unwrap();
    assert_eq!(&r[1..], b"\0posix\0");
    r[0]
}
fn restore<B: Backend>(c: &mut Coordinator<B>, master: u8, value: i32) {
    assert_eq!(
        c.control(&frame(&format!("set_settings {master} {}", reel(value))))
            .unwrap(),
        [0]
    );
}
fn drain<B: Backend>(c: &mut Coordinator<B>) {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        c.poll().unwrap();
        if !c.inflight && c.pending.is_empty() {
            break;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
}
fn input(m: &Value) -> i64 {
    m["effects"][0]["state"]["state"]["input"].as_i64().unwrap()
}
#[test]
fn desired_state_is_durable_before_acceptance_and_metadata_never_waits_for_hardware() {
    let (t, b, mut c) = setup();
    let m = allocate(&mut c);
    b.block.store(true, Ordering::Release);
    restore(&mut c, m, 31);
    let saved: Value =
        serde_json::from_slice(&fs::read(t.0.join("journal.json")).unwrap()).unwrap();
    assert_eq!(input(&saved["channels"][0]["desired"]), 31);
    assert_eq!(saved["channels"][0]["confirmed"]["effects"], json!([]));
    let until = Instant::now() + Duration::from_secs(1);
    while !b.entered.load(Ordering::Acquire) {
        c.poll().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    let start = Instant::now();
    assert_eq!(c.control(&frame("ping")).unwrap(), [1]);
    assert_eq!(
        input(
            &serde_json::from_slice(&c.control(&frame(&format!("get_settings {m}"))).unwrap())
                .unwrap()
        ),
        31
    );
    assert!(start.elapsed() < Duration::from_millis(100));
    assert_eq!(c.status()["channels"][0]["phase"], "restoring");
    b.block.store(false, Ordering::Release);
    drain(&mut c);
    assert_eq!(
        c.status()["channels"][0]["desired"],
        c.status()["channels"][0]["confirmed"]
    );
}
#[test]
fn repeated_values_coalesce_and_distinct_controls_keep_order_without_echo() {
    let (_t, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    for (n, v) in [("input#0", 0.1), ("output#7", 0.3), ("input#0", 0.8)] {
        c.parameter(m, &parameter(&format!("ReelToReel#1#{n}"), v))
            .unwrap();
    }
    assert_eq!(c.pending.len(), 2);
    let desired = c.channels[&m].desired.clone();
    assert_eq!(input(&desired), 80);
    assert_eq!(desired["effects"][0]["state"]["state"]["output"], 30);
    drain(&mut c);
    let s = b.state.lock();
    let names: Vec<_> = s
        .operations
        .iter()
        .filter_map(|op| {
            if let ChannelOperation::Automate { frame_hex, .. } = op {
                Some(
                    serde_json::from_slice::<Value>(&hex::decode(frame_hex).unwrap()[5..]).unwrap()
                        ["name"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                )
            } else {
                None
            }
        })
        .collect();
    assert_eq!(names, ["ReelToReel#1#output#7", "ReelToReel#1#input#0"]);
    assert_eq!(c.channels[&m].confirmed, desired);
    assert!(!s
        .operations
        .iter()
        .any(|op| matches!(op, ChannelOperation::ReadSettings { .. })));
}
#[test]
fn replacement_discards_old_automation_and_confirmed_release_reuses_addresses() {
    let (_t, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    c.parameter(m, &parameter("ReelToReel#1#input#0", 0.8))
        .unwrap();
    restore(&mut c, m, 42);
    assert_eq!(c.pending.len(), 1);
    drain(&mut c);
    assert_eq!(input(&c.channels[&m].confirmed), 42);
    let old = editor::Target {
        key: c.channels[&m].key,
        generation: c.channels[&m].generation,
    };
    assert!(c.close().is_err());
    assert_eq!(
        c.control(&frame(&format!("put_afx_pair {m}"))).unwrap(),
        [m]
    );
    assert!(c
        .parameter(m, &parameter("ReelToReel#1#input#0", 0.1))
        .is_err());
    drain(&mut c);
    assert!(c.control(&frame("put_afx_pair 4")).is_err());
    let next = allocate(&mut c);
    assert_eq!((m, next), (4, 4));
    assert!(b.channels().excluded_strips.is_empty());
    assert_ne!(c.channels[&next].key, old.key);
    assert!(c
        .editor_apply(editor::Action::Parameter {
            target: old,
            frame: parameter("ReelToReel#1#input#0", 0.1)
        })
        .is_err());
}
#[test]
fn invalid_requests_and_journal_failure_do_not_dispatch_or_change_desired_state() {
    let (t, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    let state = c.status();
    let journal = fs::read(t.0.join("journal.json")).unwrap();
    let before = b.state.lock().operations.len();
    for frame in [
        frame("set_settings 4 {}"),
        frame("put_afx_channel 4"),
        frame("set_settings 5 {}"),
    ] {
        assert!(c.control(&frame).is_err());
    }
    assert!(c
        .parameter(m, &parameter("ReelToReel#1#wrong#0", 0.1))
        .is_err());
    assert_eq!(c.status(), state);
    assert_eq!(fs::read(t.0.join("journal.json")).unwrap(), journal);
    fs::write(t.0.join(".journal-next"), "belongs to someone else").unwrap();
    assert!(c
        .control(&frame(&format!("set_settings {m} {}", reel(41))))
        .is_err());
    assert_eq!(c.status(), state);
    assert_eq!(b.state.lock().operations.len(), before);
    assert_eq!(
        fs::read_to_string(t.0.join(".journal-next")).unwrap(),
        "belongs to someone else"
    );
    fs::remove_file(t.0.join(".journal-next")).unwrap();
}
#[test]
fn partial_restore_faults_without_retry_and_retains_recovery_target() {
    let (t, b, mut c) = setup();
    let m = allocate(&mut c);
    b.state.lock().fail_restore = true;
    restore(&mut c, m, 42);
    drain(&mut c);
    assert_eq!(c.channels[&m].phase, "faulted");
    assert_eq!(input(&c.channels[&m].desired), 42);
    let saved: Value =
        serde_json::from_slice(&c.control(&frame(&format!("get_settings {m}"))).unwrap()).unwrap();
    assert_eq!(input(&saved), 42);
    assert!(c.channels[&m].confirmed["effects"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(c
        .parameter(m, &parameter("ReelToReel#1#input#0", 0.8))
        .is_err());
    assert_eq!(
        b.state
            .lock()
            .operations
            .iter()
            .filter(|o| matches!(o, ChannelOperation::RestoreSettings { .. }))
            .count(),
        1
    );
    drop(c);
    assert!(Journal::create(&t.0).is_err());
}
#[test]
fn disconnect_and_shutdown_cancel_inflight_work_without_cleanup_writes() {
    let (t, b, mut c) = setup();
    let m = allocate(&mut c);
    b.block.store(true, Ordering::Release);
    restore(&mut c, m, 42);
    let until = Instant::now() + Duration::from_secs(1);
    while !b.entered.load(Ordering::Acquire) {
        c.poll().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    b.state.lock().profile.epoch = 8;
    assert!(c.poll().is_ok());
    assert!(c.parked.is_some());
    let start = Instant::now();
    drop(c);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(b.channels().leases.len(), 1);
    assert!(!b.state.lock().operations.iter().any(|o| matches!(
        o,
        ChannelOperation::Release { .. }
            | ChannelOperation::ReleaseRetired { .. }
            | ChannelOperation::Abandon { .. }
    )));
    let v: Value = serde_json::from_slice(&fs::read(t.0.join("journal.json")).unwrap()).unwrap();
    assert_eq!(v["channels"][0]["phase"], "faulted");
    assert_eq!(input(&v["channels"][0]["desired"]), 42);
}
#[test]
fn raw_eq_fields_survive_pending_projection_and_recovery() {
    let (_t, _b, mut c) = setup();
    let m = allocate(&mut c);
    let raw = settings::Document {
        effects: vec![settings::Effect {
            type_id: 1,
            enabled: true,
            config: json!({"biquads":[{"freq":500,"gain":113,"qual":4000,"ftype":4},{"freq":900,"gain":-100,"qual":5000,"ftype":2},{"freq":1000,"gain":200,"qual":6000,"ftype":2},{"freq":1500,"gain":300,"qual":7000,"ftype":2},{"freq":8000,"gain":400,"qual":8000,"ftype":1}]}),
        }],
        slots: vec![0],
    };
    let ch = c.channels.get_mut(&m).unwrap();
    ch.desired = settings::encode_document(&raw).unwrap();
    ch.desired_raw = raw.clone();
    c.parameter(m, &parameter("ClearQ#0#freq#6", 0.5)).unwrap();
    let after = &c.channels[&m].desired_raw;
    assert_eq!(
        after.effects[0].config["biquads"][0],
        raw.effects[0].config["biquads"][0]
    );
    assert_eq!(
        after.effects[0].config["biquads"][1],
        raw.effects[0].config["biquads"][1]
    );
    assert_eq!(after.effects[0].config["biquads"][2]["qual"], 6000);
}
#[test]
fn real_backend_refuses_encode_only_and_fake_connections() {
    let core = Arc::new(DaemonCore::new(ac_device::default_report_format_path()).unwrap());
    assert!(DeviceBackend::new(Arc::clone(&core)).is_err());
    core.enable_fake_transport();
    assert!(DeviceBackend::new(core).is_err());
}

fn client_files(t: &Temp) -> (File, File) {
    let input = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(t.0.join("ANTELOPE_CONTROL_PIPE_IN"))
        .unwrap();
    let output = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(t.0.join("ANTELOPE_CONTROL_PIPE_OUT"))
        .unwrap();
    (input, output)
}
fn exchange(
    server: &mut service::ControlServer<Memory>,
    input: &mut File,
    output: &File,
    request: &[u8],
) -> Vec<u8> {
    use std::io::Read;
    let mut reader = output.try_clone().unwrap();
    let task = thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(2);
        let mut all = Vec::new();
        loop {
            let mut bytes = [0; 4096];
            match reader.read(&mut bytes) {
                Ok(n) => all.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                v => panic!("native reply read: {v:?}"),
            }
            if all.len() >= 5 {
                let size = u32::from_le_bytes(all[..4].try_into().unwrap()) as usize;
                if all.len() == size + 5 {
                    assert_eq!(all[4], 4);
                    return all[5..].to_vec();
                }
            }
            assert!(Instant::now() < until, "native reply deadline");
            thread::sleep(Duration::from_millis(1));
        }
    });
    input.write_all(request).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while !task.is_finished() {
        server.step().unwrap();
        assert!(Instant::now() < until, "service reply deadline");
        thread::sleep(Duration::from_millis(1));
    }
    task.join().unwrap()
}

#[test]
fn queued_reopen_has_one_absolute_deadline_and_does_not_allocate_after_expiry() {
    use std::io::Read;
    let (_journal, b, c) = setup();
    let pipes = Temp::new();
    let mut server = service::ControlServer::bind_private(c, &pipes.0).unwrap();
    let (mut input, mut output) = client_files(&pipes);
    assert_eq!(
        exchange(
            &mut server,
            &mut input,
            &output,
            &frame("get_afx_pair posix")
        )[0],
        4
    );
    b.block.store(true, Ordering::Release);
    b.entered.store(false, Ordering::Release);
    assert_eq!(
        exchange(&mut server, &mut input, &output, &frame("put_afx_pair 4")),
        [4]
    );
    input.write_all(&frame("get_afx_pair posix")).unwrap();
    server.step().unwrap();
    assert!(server.pending_allocation.is_some());
    assert!(!server.can_close());
    let allocations = b
        .state
        .lock()
        .operations
        .iter()
        .filter(|o| matches!(o, ChannelOperation::Allocate { .. }))
        .count();
    // Advance only the held request's clock; no multi-second sleep or driver
    // retry is needed to exercise the actual event loop's timeout transition.
    server.pending_allocation.as_mut().unwrap().1 = Instant::now();
    server.step().unwrap();
    let mut reply = [0; 6];
    output.read_exact(&mut reply).unwrap();
    assert_eq!(reply, [1, 0, 0, 0, 4, 255]);
    assert!(server.pending_allocation.is_none());
    assert_eq!(
        b.state
            .lock()
            .operations
            .iter()
            .filter(|o| matches!(o, ChannelOperation::Allocate { .. }))
            .count(),
        allocations
    );
    b.block.store(false, Ordering::Release);
    let until = Instant::now() + Duration::from_secs(2);
    while !server.can_close() {
        server.step().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        exchange(
            &mut server,
            &mut input,
            &output,
            &frame("get_afx_pair posix")
        )[0],
        4
    );
}

#[test]
fn private_service_reopens_40_times_and_old_tunnels_cannot_write_new_owners() {
    use std::io::Read;
    let (_journal, b, c) = setup();
    let pipes = Temp::new();
    let mut server = service::ControlServer::bind_private(c, &pipes.0).unwrap();
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let namespace = format!(
        "r{:x}{:x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    server.enable_private_editor(&renderer, &namespace).unwrap();
    let (mut input, output) = client_files(&pipes);
    assert_eq!(
        exchange(
            &mut server,
            &mut input,
            &output,
            &frame("get_afx_pair posix")
        )[0],
        4
    );
    let until = Instant::now() + Duration::from_secs(30);
    let mut old_inputs = Vec::new();
    let mut previous = server.coordinator.channels[&4].key;
    for cycle in 0..40 {
        let mut old_input = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pipes.0.join("ANTELOPE_EVENT_IN_PIPE4"))
            .unwrap();
        let mut old_output = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pipes.0.join("ANTELOPE_EVENT_OUT_PIPE4"))
            .unwrap();
        let old_inode = old_input.metadata().unwrap().ino();
        assert_eq!(
            exchange(&mut server, &mut input, &output, &frame("put_afx_pair 4")),
            [4]
        );
        // No caller-side drain: the real event loop must defer this request
        // while release runs, retire old endpoints, and reuse master4 itself.
        assert_eq!(
            exchange(
                &mut server,
                &mut input,
                &output,
                &frame("get_afx_pair posix")
            ),
            b"\x04\0posix\0"
        );
        let current = server.coordinator.channels[&4].key;
        assert_ne!(current, previous);
        previous = current;
        assert_ne!(
            fs::metadata(pipes.0.join("ANTELOPE_EVENT_IN_PIPE4"))
                .unwrap()
                .ino(),
            old_inode
        );
        let mut close = [0; 6];
        old_output.read_exact(&mut close).unwrap();
        assert_eq!(close, [1, 0, 0, 0, 64, b'2']);
        assert_eq!(
            exchange(
                &mut server,
                &mut input,
                &output,
                &frame(&format!("set_settings 4 {}", reel(31)))
            ),
            [0]
        );
        while server.coordinator.channels[&4].phase != "ready" {
            server.step().unwrap();
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(1));
        }
        old_input
            .write_all(&parameter("ReelToReel#1#input#0", 0.8))
            .unwrap();
        old_inputs.push(old_input);
        for _ in 0..3 {
            server.step().unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            b.state.lock().docs[&4].effects[0].config["input"],
            31,
            "old owner wrote cycle {cycle}"
        );
        assert_eq!(server.coordinator.channels.len(), 1);
        assert!(b.channels().excluded_strips.is_empty());
        assert!(Instant::now() < until);
    }
    for old in &mut old_inputs {
        old.write_all(&parameter("ReelToReel#1#input#0", 0.9))
            .unwrap();
    }
    for _ in 0..3 {
        server.step().unwrap();
    }
    assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 31);
    assert_eq!(
        exchange(&mut server, &mut input, &output, &frame("put_afx_pair 4")),
        [4]
    );
    while !server.can_close() {
        server.step().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(1));
    }
    server.close().unwrap();
}
#[test]
fn actual_private_pipes_handle_fragmented_handshake_large_catalog_and_saved_state() {
    use std::io::Read;
    let (_journal, b, c) = setup();
    let pipes = Temp::new();
    let mut server = service::ControlServer::bind_private(c, &pipes.0).unwrap();
    let (mut input, output) = client_files(&pipes);
    let ping = frame("ping");
    input.write_all(&ping[..2]).unwrap();
    server.step().unwrap();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(exchange(&mut server, &mut input, &output, &ping[2..]), [1]);
    let metadata: Value = serde_json::from_slice(&exchange(
        &mut server,
        &mut input,
        &output,
        &frame("get_all_parameters"),
    ))
    .unwrap();
    assert_eq!(metadata.as_array().unwrap().len(), 979);
    let allocated = exchange(
        &mut server,
        &mut input,
        &output,
        &frame("get_afx_pair posix"),
    );
    assert_eq!(allocated, b"\x04\0posix\0");
    let mut tunnel_in = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipes.0.join("ANTELOPE_EVENT_IN_PIPE4"))
        .unwrap();
    let mut tunnel_out = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipes.0.join("ANTELOPE_EVENT_OUT_PIPE4"))
        .unwrap();
    assert_eq!(
        exchange(
            &mut server,
            &mut input,
            &output,
            &frame(&format!("set_settings 4 {}", reel(31)))
        ),
        [0]
    );
    let until = Instant::now() + Duration::from_secs(2);
    while server.coordinator.channels[&4].phase != "ready" {
        server.step().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    tunnel_in
        .write_all(&parameter("ReelToReel#1#input#0", 0.8))
        .unwrap();
    server.step().unwrap();
    let saved: Value = serde_json::from_slice(&exchange(
        &mut server,
        &mut input,
        &output,
        &frame("get_settings 4"),
    ))
    .unwrap();
    assert_eq!(saved["effects"][0]["state"]["state"]["input"], 80);
    while server.coordinator.inflight || !server.coordinator.pending.is_empty() {
        server.step().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    let mut byte = [0; 1];
    assert_eq!(
        tunnel_out.read(&mut byte).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(
        exchange(&mut server, &mut input, &output, &frame("put_afx_pair 4")),
        [4]
    );
    while !server.can_close() {
        server.step().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    server.step().unwrap();
    assert!(!pipes.0.join("ANTELOPE_EVENT_IN_PIPE4").exists());
    assert_eq!(
        exchange(&mut server, &mut input, &output, &frame("close")),
        [1]
    );
    server.close().unwrap();
    drop(server);
    assert!(!pipes.0.join("ANTELOPE_CONTROL_PIPE_IN").exists());
    assert!(b.channels().excluded_strips.is_empty());
}
#[test]
fn existing_tunnel_is_preserved_and_failed_open_never_acknowledges_or_releases_a_lease() {
    let (_journal, b, c) = setup();
    let pipes = Temp::new();
    let marker = pipes.0.join("ANTELOPE_EVENT_IN_PIPE4");
    fs::write(&marker, "preexisting owner").unwrap();
    let mut server = service::ControlServer::bind_private(c, &pipes.0).unwrap();
    let (mut input, _) = client_files(&pipes);
    input.write_all(&frame("get_afx_pair posix")).unwrap();
    assert!(server.step().is_err());
    assert_eq!(b.channels().leases.len(), 1);
    assert_eq!(server.coordinator.channels[&4].phase, "faulted");
    drop(server);
    assert_eq!(fs::read_to_string(marker).unwrap(), "preexisting owner");
    assert!(!b
        .state
        .lock()
        .operations
        .iter()
        .any(|o| matches!(o, ChannelOperation::ReleaseRetired { .. })));
}

#[test]
fn queued_values_cannot_adopt_an_external_assignment_revision() {
    let (_t, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    c.parameter(m, &parameter("ReelToReel#1#input#0", 0.8))
        .unwrap();
    b.state.lock().channels.leases[0].binding_revision += 1;
    drain(&mut c);
    assert_eq!(c.channels[&m].phase, "faulted");
    assert_eq!(b.state.lock().docs[&m].effects[0].config["input"], 31);
    assert_eq!(input(&c.channels[&m].desired), 80);
    // Explicit release remains available after a failed parameter operation.
    assert_eq!(c.control(&frame("put_afx_pair 4")).unwrap(), [4]);
    drain(&mut c);
    assert_eq!(c.channels[&m].phase, "retired");
}
#[test]
fn automation_received_during_restore_waits_for_that_generations_confirmed_binding() {
    let (_t, b, mut c) = setup();
    let m = allocate(&mut c);
    b.block.store(true, Ordering::Release);
    restore(&mut c, m, 31);
    let until = Instant::now() + Duration::from_secs(1);
    while !b.entered.load(Ordering::Acquire) {
        c.poll().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    c.parameter(m, &parameter("ReelToReel#1#input#0", 0.8))
        .unwrap();
    assert!(c.pending[0].expected_revision.is_none());
    b.block.store(false, Ordering::Release);
    drain(&mut c);
    assert_eq!(input(&c.channels[&m].confirmed), 80);
    assert!(
        matches!(&b.state.lock().operations.iter().find(|o|matches!(o,ChannelOperation::Automate{..})).unwrap(),ChannelOperation::Automate{binding_revision,..} if binding_revision=="2")
    );
}

#[test]
fn a_replaced_journal_is_preserved_and_prevents_any_new_acceptance() {
    let (t, b, mut c) = setup();
    let m = allocate(&mut c);
    let original = t.0.join("journal.json");
    let retained = t.0.join("original-journal.json");
    fs::rename(&original, &retained).unwrap();
    fs::write(&original, "new owner").unwrap();
    let before = b.state.lock().operations.len();
    assert!(c
        .control(&frame(&format!("set_settings {m} {}", reel(42))))
        .is_err());
    assert_eq!(b.state.lock().operations.len(), before);
    drop(c);
    assert_eq!(fs::read_to_string(original).unwrap(), "new owner");
    assert!(retained.exists());
}

#[test]
fn ui_queued_parameter_survives_topology_edits_and_uses_the_new_assignment_revision() {
    for moving in [false, true] {
        let (_t, b, mut c) = setup();
        let m = allocate(&mut c);
        let mut doc = settings::decode(&reel(31), 2).unwrap();
        doc.effects.push(doc.effects[0].clone());
        doc.slots.push(0);
        let target = editor::Target {
            key: c.channels[&m].key,
            generation: 1,
        };
        c.editor_apply(editor::Action::Replace {
            target,
            document: doc,
        })
        .unwrap();
        drain(&mut c);
        let target = editor::Target {
            key: c.channels[&m].key,
            generation: c.channels[&m].generation,
        };
        c.editor_apply(editor::Action::Parameter {
            target,
            frame: parameter("ReelToReel#1#input#0", 0.8),
        })
        .unwrap();
        let mut wanted = c.channels[&m].desired_raw.clone();
        let edit = if moving {
            let e = wanted.effects.remove(0);
            let slot = wanted.slots.remove(0);
            wanted.effects.insert(1, e);
            wanted.slots.insert(1, slot);
            ac_ipc::AfxRackEdit::Move { from: 0, to: 1 }
        } else {
            wanted.effects.remove(1);
            wanted.slots.remove(1);
            ac_ipc::AfxRackEdit::Remove { slot: 1 }
        };
        c.editor_apply(editor::Action::Rack {
            target,
            edit,
            document: wanted,
        })
        .unwrap();
        assert_eq!(c.pending.len(), 2);
        assert!(matches!(c.pending[0].kind, Work::Rack(_)));
        assert!(c.pending[1].expected_revision.is_none());
        drain(&mut c);
        let channel = &c.channels[&m];
        let pos = usize::from(moving);
        assert_eq!(channel.confirmed_raw.effects[pos].config["input"], 80);
        assert_eq!(channel.confirmed_raw, channel.desired_raw);
        let state = b.state.lock();
        let l = state
            .channels
            .leases
            .iter()
            .find(|l| l.key.master == m)
            .unwrap();
        assert_eq!(
            l.bindings[pos].instance, 0,
            "moving must preserve the real instance identity"
        );
        assert_eq!(l.bindings[pos].automation_slot, 1);
        assert!(state.operations.iter().any(|op|matches!(op,ChannelOperation::Automate {binding_revision,..} if binding_revision=="3")));
    }
}
#[test]
fn feedback_waits_for_confirmed_queue_and_new_daw_input_cancels_pending_ui_echo() {
    let (_t, _b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    let target = editor::Target {
        key: c.channels[&m].key,
        generation: c.channels[&m].generation,
    };
    c.editor_apply(editor::Action::Parameter {
        target,
        frame: parameter("ReelToReel#1#input#0", 0.8),
    })
    .unwrap();
    c.parameter(m, &parameter("ReelToReel#1#output#7", 0.2))
        .unwrap();
    assert!(c.take_feedback(64).is_empty());
    drain(&mut c);
    let queued: Vec<_> = c
        .feedback
        .values()
        .map(|f| serde_json::from_slice::<Value>(&f[5..]).unwrap())
        .collect();
    assert!(queued
        .iter()
        .any(|v| v["data"]["name"].as_str().unwrap().ends_with("#input#0")));
    assert!(
        !queued
            .iter()
            .any(|v| v["data"]["name"].as_str().unwrap().ends_with("#output#7")),
        "incoming DAW field must not echo through an unrelated UI edit"
    );
    c.editor_apply(editor::Action::Parameter {
        target,
        frame: parameter("ReelToReel#1#input#0", 0.6),
    })
    .unwrap();
    assert!(
        !c.feedback
            .keys()
            .any(|(_, name)| name.ends_with("#input#0")),
        "a newer editor value must also cancel unsent older feedback"
    );
    c.parameter(m, &parameter("ReelToReel#1#input#0", 0.4))
        .unwrap();
    assert!(
        !c.feedback
            .keys()
            .any(|(_, name)| name.ends_with("#input#0")),
        "unsent feedback cannot overwrite newer automation"
    );
    drain(&mut c);
    assert_eq!(c.channels[&m].confirmed_raw.effects[0].config["input"], 40);
}
#[test]
fn raw_native_restore_and_field_validation_keep_unrelated_wire_values() {
    let source: Value = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/afx2daw_editor_stock_1.9.22.json"
    ))
    .unwrap();
    let eq = source["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type_id"] == 1)
        .unwrap();
    let mut raw = json!({"VERSION":"antelopecontrol.afx-chain/1","effects":[eq["starting_effect"].clone()],"daw_slots":[1]});
    raw["effects"][0]["config"]["biquads"][0]["freq"] = 900.into();
    let doc = settings::decode_native(&raw, 2).unwrap();
    assert_eq!(settings::encode_native(&doc), raw);
    assert_ne!(
        settings::decode(&settings::encode_document(&doc).unwrap(), 2).unwrap(),
        doc,
        "native must not take the clamped preset path"
    );
    let edited = settings::apply_native_edit(
        &doc.effects[0],
        &ac_ipc::afx2daw::NativeParameterEdit::EqFilter { band: 4, filter: 3 },
    )
    .unwrap();
    assert_eq!(edited.config["biquads"][0]["freq"], 900);
    assert_eq!(edited.config["biquads"][4]["gain"], 0);
    assert!(settings::apply_native_edit(
        &edited,
        &ac_ipc::afx2daw::NativeParameterEdit::EqFilter { band: 2, filter: 3 }
    )
    .is_err());
    raw["effects"][0]["config"]["ignored"] = 1.into();
    assert!(settings::decode_native(&raw, 2).is_err());
    raw["effects"][0]["config"]
        .as_object_mut()
        .unwrap()
        .remove("ignored");
    raw["effects"][0]["config"]["biquads"][0]["ignored"] = 1.into();
    assert!(settings::decode_native(&raw, 2).is_err());
}

#[test]
#[cfg(target_os = "macos")]
fn private_native_editor_roundtrip_publishes_pixels_and_confirms_mouse_changes_without_hardware() {
    use std::{
        ffi::CString,
        io::Read,
        os::fd::{AsRawFd, FromRawFd},
    };
    let (_journal, _b, c) = setup();
    let pipes = Temp::new();
    let namespace = format!(
        "n{}{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let mut server = service::ControlServer::bind_private(c, &pipes.0).unwrap();
    server.enable_private_editor(&renderer, &namespace).unwrap();
    let (mut input, output) = client_files(&pipes);
    let allocated = exchange(
        &mut server,
        &mut input,
        &output,
        &frame("get_afx_pair posix"),
    );
    assert_eq!(allocated, b"\x04\0posix\0");
    exchange(
        &mut server,
        &mut input,
        &output,
        &frame(&format!("set_settings 4 {}", reel(31))),
    );
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        server.step().unwrap();
        if server.status()["editor_images"][0]["interactive"] == true
            && server.coordinator.channels[&4].phase == "ready"
        {
            break;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    // Wait for the ready Reel image to replace the empty allocation image.
    let target = server.coordinator.editor_snapshot(4).unwrap();
    let displayed = editor::Editor::default().draw(&target).unwrap();
    let raw = serde_json::to_vec(&displayed.display).unwrap();
    assert!(raw.windows(5).any(|v| v == b"Input"));
    for _ in 0..20 {
        server.step().unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    let status = server.status();
    let name = CString::new(status["editor_images"][0]["memory"].as_str().unwrap()).unwrap();
    let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
    assert!(fd >= 0);
    let memory = unsafe { File::from_raw_fd(fd) };
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ac_device::afx2daw_image::IMAGE_MEMORY_BYTES,
            libc::PROT_READ,
            libc::MAP_SHARED,
            memory.as_raw_fd(),
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), 1000 * 680 * 4 + 8) };
    let pixels = ac_device::afx2daw_image::decode_image(bytes).unwrap();
    assert_eq!((pixels.width, pixels.height), (1000, 680));
    assert!(pixels
        .pixels
        .chunks_exact(4)
        .any(|p| p[0] > 150 && p[1] > 150 && p[2] > 150));
    unsafe {
        libc::munmap(ptr, ac_device::afx2daw_image::IMAGE_MEMORY_BYTES);
    }
    let mut tunnel = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipes.0.join("ANTELOPE_EVENT_IN_PIPE4"))
        .unwrap();
    let mut feedback = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipes.0.join("ANTELOPE_EVENT_OUT_PIPE4"))
        .unwrap();
    let mut down = 24u32.to_le_bytes().to_vec();
    down.push(1);
    for n in [260_f32, 272., 0., 0.] {
        down.extend_from_slice(&n.to_le_bytes());
    }
    down.extend_from_slice(&16u32.to_le_bytes());
    down.extend_from_slice(&16u32.to_le_bytes());
    tunnel.write_all(&down).unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    let mut replies = Vec::new();
    loop {
        server.step().unwrap();
        let mut b = [0; 4096];
        match feedback.read(&mut b) {
            Ok(n) => replies.extend_from_slice(&b[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            v => panic!("feedback {v:?}"),
        };
        if server.coordinator.channels[&4].confirmed_raw.effects[0].config["input"] == 80
            && !replies.is_empty()
        {
            break;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    let n = u32::from_le_bytes(replies[..4].try_into().unwrap()) as usize;
    assert_eq!(replies[4], 32);
    let reply: Value = serde_json::from_slice(&replies[5..5 + n]).unwrap();
    assert_eq!(reply["type"], "set_value");
    exchange(&mut server, &mut input, &output, &frame("put_afx_pair 4"));
    let until = Instant::now() + Duration::from_secs(3);
    while !server.can_close() {
        server.step().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    server.step().unwrap();
    assert_eq!(server.status()["editor_images"], json!([]));
    assert!(unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) } < 0);
    server.close().unwrap();
}

#[test]
fn confirmed_editor_changes_mark_the_project_dirty_without_reviving_daw_field_alias_feedback() {
    let (_t, _b, mut c) = setup();
    let m = allocate(&mut c);
    let source: Value = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/afx2daw_editor_stock_1.9.22.json"
    ))
    .unwrap();
    let mut effect = source["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type_id"] == 3)
        .unwrap()["starting_effect"]
        .clone();
    effect["config"]["model"] = 0.into();
    let doc = settings::decode_native(
        &json!({"VERSION":"antelopecontrol.afx-chain/1","effects":[effect],"daw_slots":[0]}),
        2,
    )
    .unwrap();
    let target = editor::Target {
        key: c.channels[&m].key,
        generation: c.channels[&m].generation,
    };
    c.editor_apply(editor::Action::Replace {
        target,
        document: doc,
    })
    .unwrap();
    assert!(c.feedback.is_empty());
    drain(&mut c);
    let change = c.feedback.get(&(m, "Change".into())).unwrap();
    let payload: Value = serde_json::from_slice(&change[5..]).unwrap();
    assert_eq!(payload["data"]["index"], 978);
    assert_eq!(payload["data"]["value"], 0.002);
    c.feedback.clear();
    let bass = c.channels[&m].desired_raw.effects[0].config["bass"]
        .as_f64()
        .unwrap()
        / 100.;
    c.parameter(m, &parameter("GuitarAmp#0#bass#2", bass))
        .unwrap();
    assert!(c.pending.is_empty());
    let target = editor::Target {
        key: c.channels[&m].key,
        generation: c.channels[&m].generation,
    };
    c.editor_apply(editor::Action::Field {
        target,
        slot: 0,
        type_id: 3,
        edit: ac_ipc::afx2daw::NativeParameterEdit::AmpModel { model: 6 },
    })
    .unwrap();
    drain(&mut c);
    assert!(
        !c.feedback
            .keys()
            .any(|(_, name)| name.split('#').nth(2) == Some("bass")),
        "a model change must retain physical-field echo suppression for every alias"
    );
    let change = c.feedback.get(&(m, "Change".into())).unwrap();
    let payload: Value = serde_json::from_slice(&change[5..]).unwrap();
    assert_eq!(payload["data"]["value"], 0.003);
}
#[test]
fn inconsistent_editor_topology_target_is_rejected_before_acceptance() {
    let (_t, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    let before = c.status();
    let operations = b.state.lock().operations.len();
    let ch = &c.channels[&m];
    let action = editor::Action::Rack {
        target: editor::Target {
            key: ch.key,
            generation: ch.generation,
        },
        edit: ac_ipc::AfxRackEdit::Remove { slot: 0 },
        document: ch.desired_raw.clone(),
    };
    assert!(c
        .editor_apply(action)
        .unwrap_err()
        .contains("target differs"));
    assert_eq!(c.status(), before);
    assert!(c.pending.is_empty());
    assert_eq!(b.state.lock().operations.len(), operations);
}

#[test]
fn disconnect_parks_the_native_service_and_keeps_durable_plugin_replies_responsive() {
    let (journal, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    let before = b.state.lock().operations.len();
    b.reconnect(8);
    c.poll().unwrap();
    assert_eq!(c.channels[&m].phase, "parked");
    assert_eq!(c.control(&frame("ping")).unwrap(), [1]);
    assert!(
        serde_json::from_slice::<Value>(&c.control(&frame("get_all_parameters")).unwrap())
            .unwrap()
            .is_array()
    );
    assert_eq!(c.control(&frame("get_afx_pair posix")).unwrap(), [255]);
    c.parameter(m, &parameter("ReelToReel#1#input#0", 0.8))
        .unwrap();
    assert_eq!(
        input(
            &serde_json::from_slice(&c.control(&frame(&format!("get_settings {m}"))).unwrap())
                .unwrap()
        ),
        80
    );
    assert_eq!(input(&c.channels[&m].confirmed), 31);
    assert!(c.pending.is_empty());
    assert!(c.take_feedback(64).is_empty());
    assert_eq!(
        b.state.lock().operations.len(),
        before,
        "parked wire requests must never dispatch hardware work"
    );
    let saved: Value =
        serde_json::from_slice(&fs::read(journal.0.join("journal.json")).unwrap()).unwrap();
    assert_eq!(input(&saved["channels"][0]["desired"]), 80);
}
#[test]
fn reconnect_adopts_confirmed_scope_then_applies_the_latest_parked_target_on_fresh_keys() {
    let (_journal, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    let original = c.channels[&m].key;
    b.reconnect(8);
    c.poll().unwrap();
    c.parameter(m, &parameter("ReelToReel#1#input#0", 0.8))
        .unwrap();
    c.start_recovery(Arc::clone(&b)).unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    while c.parked.is_some() || c.inflight || !c.pending.is_empty() {
        c.poll().unwrap();
        assert!(Instant::now() < until, "{}", c.status());
        thread::sleep(Duration::from_millis(2));
    }
    let channel = &c.channels[&m];
    assert_ne!(channel.key, original);
    assert_eq!(channel.origin, original);
    assert_eq!(channel.key.device_epoch, 8);
    assert_eq!(channel.key.master, m);
    assert_eq!(input(&channel.confirmed), 80);
    assert_eq!(channel.phase, "ready");
    let state = b.state.lock();
    let reclaimed = state
        .operations
        .iter()
        .position(|o| matches!(o, ChannelOperation::ReclaimAll { .. }))
        .unwrap();
    assert!(
        matches!(state.operations[reclaimed+1],ChannelOperation::RestoreNativeSettings {key,..} if key==channel.key)
    );
}
#[test]
fn conflicting_reconnect_does_not_retry_or_overwrite_hardware_and_retains_saved_state() {
    let (_journal, b, mut c) = setup();
    let m = allocate(&mut c);
    restore(&mut c, m, 31);
    drain(&mut c);
    b.reconnect(8);
    c.poll().unwrap();
    b.state.lock().docs.get_mut(&m).unwrap().effects[0].config["input"] = 55.into();
    c.start_recovery(Arc::clone(&b)).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while c.recovery.is_some() {
        c.poll().unwrap();
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(c.recovery_error.as_ref().unwrap().contains("conflict"));
    let before = b.state.lock().operations.len();
    for _ in 0..30 {
        c.poll().unwrap();
    }
    assert_eq!(b.state.lock().operations.len(), before);
    assert_eq!(b.state.lock().docs[&m].effects[0].config["input"], 55);
    assert_eq!(
        input(
            &serde_json::from_slice(&c.control(&frame(&format!("get_settings {m}"))).unwrap())
                .unwrap()
        ),
        31
    );
    assert!(c.parked.is_some());
}

fn runtime_exchange(directory: &Path, request: &[u8]) -> Vec<u8> {
    runtime_exchange_pipes(&directory.join("pipes"), request)
}
fn runtime_exchange_pipes(directory: &Path, request: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut input = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(directory.join("ANTELOPE_CONTROL_PIPE_IN"))
        .unwrap();
    let mut output = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(directory.join("ANTELOPE_CONTROL_PIPE_OUT"))
        .unwrap();
    input.write_all(request).unwrap();
    let mut all = Vec::new();
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let mut buf = [0; 4096];
        match output.read(&mut buf) {
            Ok(n) => all.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            v => panic!("native reply {v:?}"),
        };
        if all.len() >= 5 {
            let length = u32::from_le_bytes(all[..4].try_into().unwrap()) as usize;
            if all.len() == length + 5 {
                assert_eq!(all[4], 4);
                return all[5..].to_vec();
            }
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
}
fn wait_runtime(
    manager: &mut runtime::Manager<Memory>,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        let status = manager.status();
        if predicate(&status) {
            return status;
        }
        assert!(Instant::now() < until, "{status}");
        thread::sleep(Duration::from_millis(5));
    }
}
#[test]
#[cfg(target_os = "macos")]
fn supervised_transport_auto_recovers_without_blocking_status_and_stops_after_release() {
    use ac_ipc::afx2daw::HostOperation;
    let root = Temp::new();
    let directory = root.0.join("session");
    let b = Memory::new();
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let mut manager = runtime::Manager::fixture(Arc::clone(&b), renderer);
    let started = manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: directory.clone(),
            auto_recover: true,
        })
        .unwrap();
    assert_eq!(started["phase"], "starting");
    wait_runtime(&mut manager, |s| s["phase"] == "running");
    assert_eq!(
        runtime_exchange(&directory, &frame("get_afx_pair posix")),
        b"\x04\0posix\0"
    );
    runtime_exchange(&directory, &frame(&format!("set_settings 4 {}", reel(31))));
    wait_runtime(&mut manager, |s| {
        s["channels"][0]["phase"] == "ready"
            && s["channels"][0]["generation"] == "2"
            && s["inflight"] == false
    });
    b.online.store(false, Ordering::Release);
    wait_runtime(&mut manager, |s| s["phase"] == "parked");
    let operations = b.state.lock().operations.len();
    runtime_exchange(&directory, &frame(&format!("set_settings 4 {}", reel(80))));
    let now = Instant::now();
    assert_eq!(runtime_exchange(&directory, &frame("ping")), [1]);
    assert!(now.elapsed() < Duration::from_millis(300));
    assert_eq!(b.state.lock().operations.len(), operations);
    b.reconnect(8);
    let status = wait_runtime(&mut manager, |s| {
        s["phase"] == "running" && s["device_epoch"] == "8" && s["channels"][0]["phase"] == "ready"
    });
    assert_eq!(status["channels"][0]["origin"]["device_epoch"], "7");
    assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 80);
    manager
        .request(HostOperation::Stop { preserve: false })
        .unwrap();
    wait_runtime(&mut manager, |s| {
        s["error"]
            .as_str()
            .is_some_and(|e| e.contains("release plugin"))
    });
    assert_eq!(runtime_exchange(&directory, &frame("ping")), [1]);
    runtime_exchange(&directory, &frame("put_afx_pair 4"));
    wait_runtime(&mut manager, |s| s["channels"][0]["phase"] == "retired");
    manager
        .request(HostOperation::Stop { preserve: false })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "stopped");
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    assert!(directory.join("journal/journal.json").exists());
    assert!(b.channels().leases.is_empty());
}
#[test]
#[cfg(target_os = "macos")]
fn supervisor_preserving_stop_cancels_work_without_clearing_loaded_scope() {
    use ac_ipc::afx2daw::HostOperation;
    let root = Temp::new();
    let directory = root.0.join("session");
    let b = Memory::new();
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let mut manager = runtime::Manager::fixture(Arc::clone(&b), renderer);
    manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: directory.clone(),
            auto_recover: false,
        })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "running");
    runtime_exchange(&directory, &frame("get_afx_pair posix"));
    runtime_exchange(&directory, &frame(&format!("set_settings 4 {}", reel(31))));
    wait_runtime(&mut manager, |s| {
        s["channels"][0]["phase"] == "ready" && s["channels"][0]["generation"] == "2"
    });
    b.entered.store(false, Ordering::Release);
    b.block.store(true, Ordering::Release);
    runtime_exchange(&directory, &frame(&format!("set_settings 4 {}", reel(80))));
    wait_runtime(&mut manager, |s| s["inflight"] == true);
    assert!(b.entered.load(Ordering::Acquire));
    let before = b.state.lock().operations.len();
    let stop_at = Instant::now();
    manager
        .request(HostOperation::Stop { preserve: true })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "stopped");
    assert!(stop_at.elapsed() < Duration::from_secs(1));
    assert_eq!(b.state.lock().operations.len(), before);
    assert_eq!(b.state.lock().docs[&4].effects[0].config["input"], 31);
    assert_eq!(b.channels().leases.len(), 1);
    let saved: Value =
        serde_json::from_slice(&fs::read(directory.join("journal/journal.json")).unwrap()).unwrap();
    assert_eq!(input(&saved["channels"][0]["desired"]), 80);
    assert!(
        manager
            .request(HostOperation::StartPrivate {
                device_epoch: 7,
                directory,
                auto_recover: false
            })
            .is_err(),
        "an earlier journal is never overwritten on startup"
    );
}

#[test]
#[cfg(target_os = "macos")]
fn startup_can_be_canceled_and_existing_recovery_directories_are_preserved() {
    use ac_ipc::afx2daw::HostOperation;
    let root = Temp::new();
    let directory = root.0.join("session");
    let b = Memory::new();
    b.block.store(true, Ordering::Release);
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let mut manager = runtime::Manager::fixture(Arc::clone(&b), renderer);
    manager
        .request(HostOperation::StartPrivate {
            device_epoch: 7,
            directory: directory.clone(),
            auto_recover: true,
        })
        .unwrap();
    let until = Instant::now() + Duration::from_secs(1);
    while !b.entered.load(Ordering::Acquire) {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
    let stop = Instant::now();
    manager
        .request(HostOperation::Stop { preserve: true })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "stopped");
    assert!(stop.elapsed() < Duration::from_secs(1));
    assert!(b.state.lock().operations.is_empty());
    assert!(!directory.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
}
#[test]
fn native_runtime_does_not_keep_the_daemon_alive_or_enable_fake_device_writes() {
    let core = Arc::new(DaemonCore::new(ac_device::default_report_format_path()).unwrap());
    let weak = Arc::downgrade(&core);
    core.attach_native_host_runtime(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer"),
    )
    .unwrap();
    let status = core.handle_request(ac_ipc::RpcRequest {
        id: 1,
        method: ac_ipc::RpcMethod::Afx2dawHost {
            operation: ac_ipc::afx2daw::HostOperation::Status,
        },
    });
    assert!(status.error.is_none());
    let root = Temp::new();
    let start = core.handle_request(ac_ipc::RpcRequest {
        id: 2,
        method: ac_ipc::RpcMethod::Afx2dawHost {
            operation: ac_ipc::afx2daw::HostOperation::StartPrivate {
                device_epoch: 1,
                directory: root.0.join("session"),
                auto_recover: true,
            },
        },
    });
    assert!(start.error.is_some());
    assert!(!root.0.join("session").exists());
    drop(core);
    assert!(weak.upgrade().is_none());
}

#[test]
fn recovery_cannot_move_a_plugin_to_a_different_physical_device() {
    struct Identified {
        inner: Arc<Memory>,
        identity: &'static str,
    }
    impl Backend for Identified {
        fn profile(&self) -> Result<Profile, String> {
            self.inner.profile()
        }
        fn channels(&self) -> ChannelStatus {
            self.inner.channels()
        }
        fn observed(&self, key: ChannelKey) -> Result<Observation, String> {
            self.inner.observed(key)
        }
        fn execute(
            &self,
            op: ChannelOperation,
            cancel: Arc<AtomicBool>,
            timeout: Duration,
        ) -> Result<ChannelReply, String> {
            self.inner.execute(op, cancel, timeout)
        }
        fn device_identity(&self) -> Option<String> {
            Some(self.identity.into())
        }
    }
    let root = Temp::new();
    let memory = Memory::new();
    let first = Arc::new(Identified {
        inner: Arc::clone(&memory),
        identity: "first physical device",
    });
    let mut c = Coordinator::prepare(first, Journal::create(&root.0).unwrap()).unwrap();
    allocate(&mut c);
    memory.reconnect(8);
    c.poll().unwrap();
    let before = memory.state.lock().operations.len();
    let other = Arc::new(Identified {
        inner: Arc::clone(&memory),
        identity: "different physical device",
    });
    assert!(c
        .start_recovery(other)
        .unwrap_err()
        .contains("identity changed"));
    assert_eq!(memory.state.lock().operations.len(), before);
    assert!(c.parked.is_some());
}

#[test]
fn failed_allocation_keeps_the_unacknowledged_lease_in_the_durable_recovery_record() {
    let (root, b, mut c) = setup();
    b.state.lock().fail_allocate = true;
    assert!(c.control(&frame("get_afx_pair posix")).is_err());
    assert!(c.channels.is_empty());
    assert_eq!(c.unacknowledged.len(), 1);
    let saved: Value =
        serde_json::from_slice(&fs::read(root.0.join("journal.json")).unwrap()).unwrap();
    assert_eq!(saved["unacknowledged_allocations"][0]["key"]["master"], 4);
    assert_eq!(c.control(&frame("ping")).unwrap(), [1]);
    drop(c);
    assert_eq!(b.channels().leases.len(), 1);
    assert!(!b.state.lock().operations.iter().any(|op| matches!(
        op,
        ChannelOperation::Release { .. }
            | ChannelOperation::ReleaseRetired { .. }
            | ChannelOperation::Stop
    )));
}

#[test]
fn empty_allocation_preserves_observed_instance_tail_for_reconnect_matching() {
    let (_root, b, mut c) = setup();
    b.state.lock().empty_instance_tail = 77;
    let master = allocate(&mut c);
    assert!(c.channels[&master]
        .confirmed_orders
        .iter()
        .flatten()
        .all(|slot| slot.type_id == 0 && slot.inst == 77));
    b.reconnect(8);
    c.poll().unwrap();
    c.start_recovery(Arc::clone(&b)).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while c.parked.is_some() {
        c.poll().unwrap();
        assert!(Instant::now() < until, "{}", c.status());
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(c.channels[&master].phase, "ready");
    assert!(c.channels[&master]
        .confirmed_orders
        .iter()
        .flatten()
        .all(|slot| slot.inst == 77));
}

// Explicit qualification only: ordinary cargo test never publishes stock names.
#[test]
#[ignore = "requires exclusive stock IPC namespace and explicit CLI opt-in"]
#[cfg(target_os = "macos")]
fn stock_endpoint_runtime_allocation_images_resume_automation_release_and_replaced_path() {
    use ac_ipc::afx2daw::HostOperation;
    assert_eq!(
        std::env::var("AC_QUALIFY_STOCK_ENDPOINTS").as_deref(),
        Ok("I_ACCEPT_LOCAL_STOCK_NAMES")
    );
    assert!(std::env::var_os(ac_device::LIVE_HID_ENV).is_none());
    let pipes = Path::new("/tmp");
    for name in [
        "ANTELOPE_CONTROL_PIPE_IN",
        "ANTELOPE_CONTROL_PIPE_OUT",
        "ANTELOPE_EVENT_IN_PIPE4",
        "ANTELOPE_EVENT_OUT_PIPE4",
    ] {
        assert!(
            !pipes.join(name).try_exists().unwrap(),
            "stock endpoint already exists: {name}"
        );
    }
    let memory_name = std::ffi::CString::new("/psm_AntImgM_4").unwrap();
    let semaphore_name = std::ffi::CString::new("ANTELOPE_IMAGE_SEMAPHORE4").unwrap();
    unsafe {
        let fd = libc::shm_open(memory_name.as_ptr(), libc::O_RDONLY, 0);
        if fd >= 0 {
            libc::close(fd);
            panic!("stock image already exists");
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOENT)
        );
        let sem = libc::sem_open(semaphore_name.as_ptr(), 0);
        if sem != libc::SEM_FAILED {
            libc::sem_close(sem);
            panic!("stock semaphore already exists");
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOENT)
        );
    }
    struct Marker {
        path: std::path::PathBuf,
        inode: u64,
    }
    impl Marker {
        fn new(path: std::path::PathBuf) -> Self {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap();
            f.write_all(b"retain competing object").unwrap();
            let inode = f.metadata().unwrap().ino();
            Self { path, inode }
        }
    }
    impl Drop for Marker {
        fn drop(&mut self) {
            if fs::symlink_metadata(&self.path).is_ok_and(|m| m.ino() == self.inode) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
    let root = Temp::new();
    let renderer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
    let b = Memory::new();
    let mut manager = runtime::Manager::fixture(Arc::clone(&b), renderer.clone());
    {
        let marker = Marker::new(pipes.join("ANTELOPE_CONTROL_PIPE_IN"));
        manager
            .request(HostOperation::StartStock {
                device_epoch: 7,
                directory: root.0.join("refused"),
                auto_recover: true,
            })
            .unwrap();
        let state = wait_runtime(&mut manager, |s| s["phase"] == "faulted");
        assert_eq!(state["global_stock_endpoint_enabled"], false);
        assert_eq!(fs::read(&marker.path).unwrap(), b"retain competing object");
        assert!(!pipes.join("ANTELOPE_CONTROL_PIPE_OUT").exists());
        assert!(!b.channels().prepared);
    }
    // Native setupPipe creates0666 FIFOs and opens O_RDWR|O_NONBLOCK even if
    // the control app has not started. Keep those client descriptors alive and
    // queue its first ping before starting the actual stock service runtime.
    fn native_pipe(path: &Path) -> File {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o666) }, 0);
        fs::set_permissions(path, fs::Permissions::from_mode(0o666)).unwrap();
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap()
    }
    let mut native_input = native_pipe(&pipes.join("ANTELOPE_CONTROL_PIPE_IN"));
    let mut native_output = native_pipe(&pipes.join("ANTELOPE_CONTROL_PIPE_OUT"));
    let native_in_inode = native_input.metadata().unwrap().ino();
    native_input.write_all(&frame("ping")).unwrap();
    let session = root.0.join("first");
    manager
        .request(HostOperation::StartStock {
            device_epoch: 7,
            directory: session.clone(),
            auto_recover: true,
        })
        .unwrap();
    let ready = wait_runtime(&mut manager, |s| s["phase"] == "running");
    assert_eq!(ready["transport_scope"], "stock");
    assert_eq!(ready["global_stock_endpoint_enabled"], true);
    assert_eq!(ready["audio_driver"]["state"], "not_probed");
    assert_eq!(ready["audio_transport_verified"], false);
    assert_eq!(ready["control_pipes_adopted"], 2);
    assert_eq!(
        fs::metadata(pipes.join("ANTELOPE_CONTROL_PIPE_IN"))
            .unwrap()
            .ino(),
        native_in_inode
    );
    {
        use std::io::Read;
        let until = Instant::now() + Duration::from_secs(2);
        let mut reply = Vec::new();
        while reply.len() < 6 {
            let mut bytes = [0; 6];
            match native_output.read(&mut bytes) {
                Ok(n) if n > 0 => reply.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                other => panic!("queued startup ping: {other:?}"),
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(reply, [1, 0, 0, 0, 4, 1]);
    }
    drop(native_input);
    drop(native_output);
    assert!(!session.join("pipes/ANTELOPE_CONTROL_PIPE_IN").exists());
    assert_eq!(runtime_exchange_pipes(pipes, &frame("ping")), [1]);
    let metadata: Value =
        serde_json::from_slice(&runtime_exchange_pipes(pipes, &frame("get_all_parameters")))
            .unwrap();
    assert_eq!(metadata.as_array().unwrap().len(), 979);
    // A second service cannot replace the first service's names.
    let other = Memory::new();
    let mut competing = runtime::Manager::fixture(Arc::clone(&other), renderer);
    competing
        .request(HostOperation::StartStock {
            device_epoch: 7,
            directory: root.0.join("competing"),
            auto_recover: true,
        })
        .unwrap();
    wait_runtime(&mut competing, |s| s["phase"] == "faulted");
    assert!(!other.channels().prepared);
    assert_eq!(
        runtime_exchange_pipes(pipes, &frame("get_afx_pair posix")),
        b"\x04\0posix\0"
    );
    assert_eq!(
        runtime_exchange_pipes(pipes, &frame(&format!("set_settings 4 {}", reel(31)))),
        [0]
    );
    wait_runtime(&mut manager, |s| {
        s["channels"][0]["phase"] == "ready"
            && b.state.lock().docs[&4].effects[0].config["input"] == 31
    });
    // Independent POSIX client consumes a notification and reads the stock image.
    unsafe {
        let fd = libc::shm_open(memory_name.as_ptr(), libc::O_RDONLY, 0);
        assert!(fd >= 0);
        let p = libc::mmap(
            std::ptr::null_mut(),
            4 * 1024 * 1024,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        let sem = libc::sem_open(semaphore_name.as_ptr(), 0);
        assert_ne!(sem, libc::SEM_FAILED);
        let until = Instant::now() + Duration::from_secs(2);
        while libc::sem_trywait(sem) != 0 {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EAGAIN)
            );
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(2));
        }
        let bytes = std::slice::from_raw_parts(p.cast::<u8>(), 4 * 1024 * 1024);
        let image = ac_device::afx2daw_image::decode_image(bytes).unwrap();
        assert_eq!((image.width, image.height), (1000, 680));
        libc::sem_close(sem);
        libc::munmap(p, 4 * 1024 * 1024);
        libc::close(fd);
    }
    manager
        .request(HostOperation::Stop { preserve: true })
        .unwrap();
    let stopped = wait_runtime(&mut manager, |s| s["phase"] == "stopped");
    assert_eq!(stopped["global_stock_endpoint_enabled"], false);
    assert!(!pipes.join("ANTELOPE_CONTROL_PIPE_IN").exists());
    let source = session.join("journal");
    let saved = saved::SavedHost::inspect(&source).unwrap();
    let digest = saved.source_sha256.clone();
    manager
        .request(HostOperation::ResumeStock {
            device_epoch: 7,
            directory: root.0.join("resumed"),
            recovery_directory: source.clone(),
            expected_source_sha256: digest.clone(),
            auto_recover: true,
        })
        .unwrap();
    wait_runtime(&mut manager, |s| {
        s["phase"] == "running" && s["channels"][0]["phase"] == "ready"
    });
    let mut tunnel = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipes.join("ANTELOPE_EVENT_IN_PIPE4"))
        .unwrap();
    tunnel
        .write_all(&parameter("ReelToReel#1#input#0", 0.81))
        .unwrap();
    wait_runtime(&mut manager, |_| {
        b.state.lock().docs[&4].effects[0].config["input"] == 81
    });
    assert_eq!(
        saved::SavedHost::inspect(&source).unwrap().source_sha256,
        digest
    );
    assert_eq!(runtime_exchange_pipes(pipes, &frame("put_afx_pair 4")), [4]);
    wait_runtime(&mut manager, |s| s["channels"][0]["phase"] == "retired");
    manager
        .request(HostOperation::Stop { preserve: false })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "stopped");
    assert!(!b.channels().prepared && b.channels().leases.is_empty());
    unsafe {
        let fd = libc::shm_open(memory_name.as_ptr(), libc::O_RDONLY, 0);
        assert!(fd < 0);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOENT)
        );
    }
    manager
        .request(HostOperation::StartStock {
            device_epoch: 7,
            directory: root.0.join("replaced"),
            auto_recover: true,
        })
        .unwrap();
    wait_runtime(&mut manager, |s| s["phase"] == "running");
    fs::remove_file(pipes.join("ANTELOPE_CONTROL_PIPE_IN")).unwrap();
    let replacement = Marker::new(pipes.join("ANTELOPE_CONTROL_PIPE_IN"));
    let fault = wait_runtime(&mut manager, |s| s["phase"] == "faulted");
    assert_eq!(fault["global_stock_endpoint_enabled"], false);
    assert!(!b.channels().prepared);
    assert_eq!(
        fs::read(&replacement.path).unwrap(),
        b"retain competing object"
    );
    assert!(!pipes.join("ANTELOPE_CONTROL_PIPE_OUT").exists());
}
