use super::*;
use ac_ipc::{AfxSlotIdentity, HydrationPhase};
use ac_proto::{decode_packet, Packet};
use std::collections::VecDeque;

#[path = "post_set_error_tests.rs"]
mod post_set_error_tests;

fn state() -> ReadHydration {
    let mut s = ReadHydration {
        device_epoch: 7,
        afx_limits: Some(ac_schema::AfxLimits {
            input_channels: 4,
            slots_per_strip: 4,
            daw_channels: 32,
        }),
        ..Default::default()
    };
    s.progress.phase = HydrationPhase::Ready;
    s.afx_addressed = (0..36).collect();
    s.stereo_links.insert("afx".into(), vec![false; 18]);
    for strip in 0..36 {
        s.afx_strips.insert(
            strip,
            vec![
                AfxSlotIdentity {
                    type_id: 0,
                    inst: 0
                };
                4
            ],
        );
    }
    s
}
struct Io {
    state: ReadHydration,
    reels: [[u8; 11]; 16],
    pending: VecDeque<Vec<u8>>,
    gets: Vec<(u8, u8)>,
    sets: Vec<Vec<u8>>,
    short: bool,
    corrupt_link: bool,
    owned_drift_before_link: bool,
    unrelated_drift_after_link: bool,
    unrelated_drift_after_clear: bool,
    short_at_set: Option<usize>,
}
impl QualificationIo for Io {
    fn write_report(&mut self, p: &[u8]) -> Result<usize, ac_device::HidError> {
        match decode_packet(p).unwrap() {
            Packet::Get {
                seq, ext2, ext3, ..
            } => {
                self.gets.push((ext2, ext3));
                if self.owned_drift_before_link
                    && (ext2, ext3) == (25, 4)
                    && self.gets.iter().filter(|v| **v == (25, 4)).count() == 2
                {
                    self.state.afx_strips.get_mut(&4).unwrap()[0] = AfxSlotIdentity {
                        type_id: 46,
                        inst: 7,
                    };
                }
                let body: Vec<u8> = match (ext2, ext3) {
                    (25, strip @ 0..=35) => self.state.afx_strips[&strip]
                        .iter()
                        .flat_map(|v| [v.type_id, v.inst])
                        .collect(),
                    (7, 46) => self.reels.iter().flatten().copied().collect(),
                    (11, 4) => self.state.stereo_links["afx"]
                        .iter()
                        .map(|v| u8::from(*v))
                        .collect(),
                    (12, 0) => (1..=90).flat_map(|v| [v, 16]).collect(),
                    (21, 0) => (0..=90).flat_map(|v| [v, 4]).collect(),
                    _ => panic!("unexpected channel GET {seq}/{ext2}/{ext3}"),
                };
                let mut r: Vec<u8> = [0x75u32, u32::from(seq), u32::from(ext2), u32::from(ext3)]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect();
                r.extend(body);
                r.resize(320, 0);
                self.pending.push_back(r);
            }
            Packet::Set {
                payload_id, body, ..
            } => {
                self.sets.push(p.to_vec());
                if self.short || self.short_at_set == Some(self.sets.len()) {
                    return Ok(p.len() - 1);
                }
                match payload_id {
                    21 => {
                        assert_eq!(body[0], 46);
                        let id = usize::from(body[1]);
                        self.reels[id][1..].copy_from_slice(&body[2..]);
                    }
                    24 => {
                        assert_eq!(body[1], 46);
                        self.reels[usize::from(body[0])][0] = body[2];
                    }
                    34 => {
                        assert_eq!(body[0], 4);
                        assert_eq!(body.len(), 3);
                        if !self.corrupt_link {
                            self.state.stereo_links.get_mut("afx").unwrap()[usize::from(body[1])] =
                                body[2] != 0;
                        }
                        if self.unrelated_drift_after_link {
                            self.state.afx_strips.get_mut(&20).unwrap()[0] = AfxSlotIdentity {
                                type_id: 46,
                                inst: 7,
                            };
                        }
                    }
                    23 => {
                        assert_eq!(body.len(), 73);
                        assert!(body[9..].iter().all(|b| *b == 0));
                        self.state.afx_strips.insert(
                            body[0],
                            body[1..9]
                                .chunks_exact(2)
                                .map(|v| AfxSlotIdentity {
                                    type_id: v[0],
                                    inst: v[1],
                                })
                                .collect(),
                        );
                        if self.unrelated_drift_after_clear {
                            self.state.afx_strips.get_mut(&20).unwrap()[0] = AfxSlotIdentity {
                                type_id: 46,
                                inst: 15,
                            };
                        }
                    }
                    _ => panic!("unexpected channel SET {payload_id}"),
                }
            }
            _ => panic!("not a bounded APP request"),
        }
        Ok(p.len())
    }
    fn read_timeout(&mut self, _: Duration) -> Result<Option<Vec<u8>>, ac_device::HidError> {
        Ok(self.pending.pop_front())
    }
    fn drain_pending(&mut self) -> Result<(), ac_device::HidError> {
        assert!(self.pending.is_empty());
        Ok(())
    }
}
fn setup() -> (DaemonCore, Protocol, Io, ChannelJob, u64) {
    let path = ac_device::default_report_format_path();
    let c = DaemonCore::new(&path).unwrap();
    *c.transport_mode.lock() = TransportMode::DeviceControl;
    *c.read_only_epoch.lock() = 7;
    {
        let mut s = c.snapshot.write();
        s.connected = true;
        s.device_epoch = 7;
        s.decoded_0x73 = Some(serde_json::json!({"power_on":1}));
        *s.read_hydration = state();
    }
    let (tx, _) = mpsc::channel();
    let j = ChannelJob {
        epoch: 7,
        operation: ChannelOperation::Prepare,
        deadline: Instant::now() + Duration::from_secs(30),
        cancelled: Arc::new(AtomicBool::new(false)),
        reply: tx,
    };
    (
        c,
        Protocol::load(path).unwrap(),
        Io {
            state: state(),
            reels: [[1, 50, 0, 0, 0, 0, 0, 0, 60, 0, 0]; 16],
            pending: VecDeque::new(),
            gets: vec![],
            sets: vec![],
            short: false,
            corrupt_link: false,
            owned_drift_before_link: false,
            unrelated_drift_after_link: false,
            unrelated_drift_after_clear: false,
            short_at_set: None,
        },
        j,
        0,
    )
}

fn assert_idle_channel_owner_blocks_retry_without_changes(core: &DaemonCore, io: &Io) {
    let before = serde_json::to_value(core.afx2daw_channels.lock().status()).unwrap();
    let reads_before = core.snapshot().read_hydration;
    let packets_before = (io.gets.len(), io.sets.len());
    let response = core.handle_request(ac_ipc::RpcRequest {
        id: 91,
        method: ac_ipc::RpcMethod::RetryQuiescence {
            operation: ac_ipc::retry_quiescence::Operation::Begin {
                request_id: "abcdeffedcba1234abcdeffedcba1234".into(),
                expected_device_epoch: 0,
            },
        },
    });
    assert!(
        response.error.is_some(),
        "channel owners require a busy refusal"
    );
    assert!(response.result.is_none());
    assert_eq!(
        serde_json::to_value(core.afx2daw_channels.lock().status()).unwrap(),
        before
    );
    assert_eq!(core.snapshot().read_hydration, reads_before);
    assert_eq!((io.gets.len(), io.sets.len()), packets_before);
    // A busy refusal rolls back only its admission check; it does not retain a
    // barrier, cancel a channel, or create a release/clear transaction.
    assert!(core
        .retry_admission
        .try_admit(crate::retry_quiescence::AdmissionKind::OwnerJob)
        .is_ok());
}

#[test]
fn retry_refuses_a_real_active_lease_even_when_other_connection_metadata_is_idle() {
    let (core, mut protocol, mut io, mut job, mut revision) = setup();
    execute(&core, &mut io, &mut protocol, 7, &job, &mut revision).unwrap();
    let key = acquire(&core, &mut protocol, &mut io, &mut job, &mut revision, 1);
    assert_eq!(core.afx2daw_channels.lock().status().leases[0].key, key);
    // Model an idle metadata view without losing the actual allocated owner.
    // The reservation must inspect the channel table, not infer no owners from
    // a disconnected cache or from zero queued jobs.
    *core.transport_mode.lock() = TransportMode::EncodeOnly;
    *core.read_only_epoch.lock() = 0;
    {
        let mut snapshot = core.snapshot.write();
        snapshot.connected = false;
        snapshot.device_epoch = 0;
    }
    assert_idle_channel_owner_blocks_retry_without_changes(&core, &io);
}

#[test]
fn retry_preserves_real_orphaned_leases_after_a_scripted_disconnect() {
    let (core, mut protocol, mut io, mut job, mut revision) = setup();
    execute(&core, &mut io, &mut protocol, 7, &job, &mut revision).unwrap();
    let key = acquire(&core, &mut protocol, &mut io, &mut job, &mut revision, 1);
    core.end_read_only_session(7, "offline cable removal");
    let status = core.afx2daw_channels.lock().status();
    assert!(status.leases.is_empty());
    assert_eq!(status.orphaned_leases.len(), 1);
    assert_eq!(status.orphaned_leases[0].key, key);
    assert_eq!(status.orphaned_leases[0].phase, ChannelPhase::Faulted);
    assert!(!core.snapshot().connected);
    assert_eq!(core.snapshot().device_epoch, 0);
    assert_idle_channel_owner_blocks_retry_without_changes(&core, &io);
}
fn run(
    c: &DaemonCore,
    p: &mut Protocol,
    io: &mut Io,
    j: &mut ChannelJob,
    rev: &mut u64,
    op: ChannelOperation,
) -> Result<ChannelReply, String> {
    j.operation = op;
    execute(c, io, p, j.epoch, j, rev)
}
fn acquire(
    c: &DaemonCore,
    p: &mut Protocol,
    io: &mut Io,
    j: &mut ChannelJob,
    rev: &mut u64,
    width: u8,
) -> ChannelKey {
    let ChannelReply::Lease(l) =
        run(c, p, io, j, rev, ChannelOperation::Allocate { width }).unwrap()
    else {
        panic!("not a lease")
    };
    l.key
}
fn load(_key: ChannelKey, s: &ReadHydration, strip: u8) -> ControlIntent {
    ControlIntent::EditAfxRack {
        strip,
        expected: s.afx_strips[&strip].clone(),
        edit: AfxRackEdit::Load { type_id: 46 },
    }
}

#[test]
fn prepare_reads_the_full_rack_and_links_without_mutations_or_implicit_clearing() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    io.state.afx_strips.get_mut(&4).unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    io.state.stereo_links.get_mut("afx").unwrap()[4] = true;
    let ChannelReply::Status(s) = execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap() else {
        panic!()
    };
    assert!(s.prepared);
    assert_eq!(s.excluded_strips, vec![4, 8, 9]);
    assert_eq!(s.reserved_strips.len(), 29);
    assert!(s.leases.is_empty());
    assert!(!s.plugin_listener_active);
    assert_eq!(io.gets.len(), 37);
    assert!(io.sets.is_empty());
    assert_eq!(io.state.afx_strips[&4][0].type_id, 46);
    let k = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    assert_eq!(k.master, 6);
    assert_eq!(k.width, 2);
    let k2 = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    assert_eq!(k2.master, 5);
}
#[test]
fn fixed_pairs_and_all_32_channels_exhaust_without_overlapping_or_crossing_epoch() {
    for width in [1, 2] {
        let s = state();
        let mut c = Channels::default();
        c.prepare(&s).unwrap();
        let mut keys = vec![];
        for master in (4..36).step_by(usize::from(width)) {
            let k = c.allocate(&s, width).unwrap();
            assert_eq!(k.master, master);
            keys.push(k);
        }
        assert_eq!(keys.len(), 32 / usize::from(width));
        assert!(c.allocate(&s, width).is_err());
        for mut key in keys {
            key.lease_id += 100;
            assert!(c.lease(key).is_err());
        }
        let old = c.status().leases[0].key;
        c.invalidate(6, "old disconnect");
        assert!(c.prepared);
        c.invalidate(7, "unplug");
        assert!(!c.prepared);
        assert_eq!(c.orphaned.len(), 32 / usize::from(width));
        assert!(c.lease(old).is_err());
        let mut next = s.clone();
        next.device_epoch = 8;
        c.prepare(&next).unwrap();
        assert!(
            c.allocate(&next, width).is_err(),
            "unrecovered client addresses remain protected across epochs"
        );
        assert!(c.lease(old).is_err());
    }
}

#[test]
fn empty_owned_pair_uses_bounded_fresh_scope_and_full_post_link_rack() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    // This flag describes the unqualified bulk codec; individually addressed
    // records remain authoritative even though the bulk codec stays unknown.
    c.snapshot.write().read_hydration.afx_bulk_unverified = true;
    io.gets.clear();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    assert_eq!(
        io.gets.len(),
        77,
        "full allocation read, fresh pair/link checks and full post-link read"
    );
    assert_eq!(
        io.gets.iter().filter(|v| v.0 == 25 && v.1 == 20).count(),
        2,
        "unrelated strip must be freshly checked before allocation and after SET"
    );
    io.gets.clear();
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap();
    assert_eq!(
        io.gets.len(),
        43,
        "no duplicate global pre/post scans during an empty pair release"
    );
    assert_eq!(
        io.gets.iter().filter(|v| v.0 == 25 && v.1 == 20).count(),
        1,
        "full global post-unlink read retained"
    );
    assert!(c.afx2daw_channels.lock().leases.is_empty());
    assert!(!io.state.stereo_links["afx"][2]);
}

#[test]
fn empty_owned_pair_still_refuses_fresh_owned_drift_before_set() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    io.gets.clear();
    io.owned_drift_before_link = true;
    let error = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Allocate { width: 2 },
    )
    .unwrap_err();
    assert!(error.contains("freshly empty"), "{error}");
    assert!(io.sets.is_empty());
    assert_eq!(
        c.afx2daw_channels.lock().leases.len(),
        1,
        "ambiguous selected scope retains its owner"
    );
}

#[test]
fn empty_owned_pair_still_detects_unrelated_rack_drift_after_link() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    io.unrelated_drift_after_link = true;
    let error = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Allocate { width: 2 },
    )
    .unwrap_err();
    assert!(error.contains("rack changed"), "{error}");
    assert_eq!(io.sets.len(), 1);
    assert_eq!(c.afx2daw_channels.lock().leases.len(), 1);
    assert_eq!(
        c.afx2daw_channels
            .lock()
            .leases
            .values()
            .next()
            .unwrap()
            .phase,
        ChannelPhase::Faulted
    );
}
#[test]
fn stereo_acquire_and_release_verify_the_exact_link_without_touching_input_racks() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    let initial = io.state.afx_strips.clone();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    assert_eq!(key.master, 4);
    assert!(io.state.stereo_links["afx"][2]);
    assert_eq!(io.sets.len(), 1);
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Stop
    )
    .unwrap_err()
    .contains("still leased"));
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap();
    assert_eq!(io.sets.len(), 2);
    assert!(!io.state.stereo_links["afx"][2]);
    assert_eq!(io.state.afx_strips, initial);
    assert!(c.afx2daw_channels.lock().leases.is_empty());
    let next = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    assert_eq!(next.master, key.master);
    assert_ne!(next.lease_id, key.lease_id);
    let before = io.sets.len();
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key }
    )
    .is_err());
    assert_eq!(io.sets.len(), before);
}
#[test]
fn owned_load_and_release_use_the_existing_verified_rack_executor() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    let intent = load(key, &io.state, key.master);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Control {
            key,
            intent,
            binding_revision: None,
        },
    )
    .unwrap();
    assert_eq!(
        io.state.afx_strips[&4][0],
        AfxSlotIdentity {
            type_id: 46,
            inst: 0
        }
    );
    assert_eq!(
        io.state.afx_strips[&5][0],
        AfxSlotIdentity {
            type_id: 46,
            inst: 1
        }
    );
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap();
    assert!(empty(&io.state, 4) && empty(&io.state, 5));
    assert!(c.afx2daw_channels.lock().leases.is_empty());
    assert!(!io.state.stereo_links["afx"][2]);
    assert_eq!(io.sets.len(), 6);
}

fn fill_owned_chain(c: &DaemonCore, io: &mut Io, key: ChannelKey) {
    for offset in 0..key.width {
        let strip = key.master + offset;
        io.state.afx_strips.insert(
            strip,
            (0..4)
                .map(|slot| AfxSlotIdentity {
                    type_id: 46,
                    inst: offset * 4 + slot,
                })
                .collect(),
        );
    }
    c.snapshot.write().read_hydration.afx_strips = io.state.afx_strips.clone();
    io.gets.clear();
    io.sets.clear();
}

#[test]
fn complete_owned_release_clears_maximum_chains_with_one_set_per_strip() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    fill_owned_chain(&c, &mut io, key);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap();
    assert_eq!(io.sets.len(), 3, "two complete clears and one unlink");
    for (packet, strip) in io.sets.iter().take(2).zip([4, 5]) {
        let Packet::Set {
            payload_id: 23,
            body,
            ..
        } = decode_packet(packet).unwrap()
        else {
            panic!("not an owned chain clear")
        };
        assert_eq!(body[0], strip);
        assert_eq!(body.len(), 73);
        assert!(body[1..].iter().all(|byte| *byte == 0));
    }
    assert_eq!(io.gets.len(), 82, "bounded independently of chain length");
    assert_eq!(
        io.gets.iter().filter(|v| **v == (25, 20)).count(),
        2,
        "complete rack checked after clear and after unlink"
    );
    assert!(empty(&io.state, 4) && empty(&io.state, 5));
    assert!(!io.state.stereo_links["afx"][2]);
    assert!(c.snapshot().read_hydration.afx_available.is_some());
    assert!(c.snapshot().read_hydration.afx_remaining_featured.is_some());
    assert!(c.afx2daw_channels.lock().leases.is_empty());
}

#[test]
fn complete_owned_release_detects_unrelated_drift_and_retains_faulted_scope() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    fill_owned_chain(&c, &mut io, key);
    io.unrelated_drift_after_clear = true;
    let error = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap_err();
    assert!(error.contains("sibling mismatch"), "{error}");
    assert_eq!(io.sets.len(), 2, "no unlink after ambiguous clear");
    assert!(io.state.stereo_links["afx"][2]);
    assert_eq!(
        c.afx2daw_channels.lock().lease(key).unwrap().phase,
        ChannelPhase::Faulted
    );
}

#[test]
fn partial_owned_clear_invalidates_both_observations_and_allows_explicit_release_retry() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    fill_owned_chain(&c, &mut io, key);
    io.short_at_set = Some(2);
    let error = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap_err();
    assert!(error.contains("short owned"), "{error}");
    assert!(empty(&io.state, 4) && !empty(&io.state, 5));
    for strip in [4, 5] {
        assert!(!c.snapshot().read_hydration.afx_strips.contains_key(&strip));
        assert!(!c.snapshot().read_hydration.afx_addressed.contains(&strip));
    }
    assert_eq!(
        c.afx2daw_channels.lock().lease(key).unwrap().phase,
        ChannelPhase::Faulted
    );
    io.short_at_set = None;
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap();
    assert!(empty(&io.state, 4) && empty(&io.state, 5));
    assert!(!io.state.stereo_links["afx"][2]);
    assert!(c.afx2daw_channels.lock().leases.is_empty());
}
#[test]
fn app_mutations_are_fenced_but_unrelated_inputs_and_controls_remain_available() {
    let s = state();
    let mut c = Channels::default();
    c.prepare(&s).unwrap();
    let k = c.allocate(&s, 1).unwrap();
    assert!(c.authorize(None, 7, &load(k, &s, 4), &s).is_err());
    assert!(c.authorize(None, 7, &load(k, &s, 0), &s).is_ok());
    assert!(c
        .authorize(None, 7, &ControlIntent::SetBrightness { value: 50 }, &s)
        .is_ok());
    assert!(c
        .authorize(None, 7, &ControlIntent::SetSampleRate { index: 2 }, &s)
        .is_err());
    assert!(c
        .authorize(Some(k), 7, &ControlIntent::SetBrightness { value: 50 }, &s)
        .is_err());
    let mut fresh = s.clone();
    fresh.afx_strips.get_mut(&4).unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    let intent = ControlIntent::SetAfxBypass {
        type_id: 46,
        inst_id: 0,
        bypassed: true,
    };
    assert!(c.authorize(Some(k), 7, &intent, &fresh).is_ok());
    assert!(c.authorize(None, 7, &intent, &fresh).is_err());
    fresh.stereo_links.get_mut("afx").unwrap()[2] = true;
    assert!(c.authorize(Some(k), 7, &intent, &fresh).is_err());
    assert!(c
        .authorize(Some(k), 7, &load(k, &fresh, 4), &fresh)
        .is_err());
}
#[test]
fn reconnect_orphans_fence_app_mutations_before_pool_preparation_or_recovery() {
    let (c, mut p, mut io, mut j, mut rev, claim) = loaded_recovery();
    next_connection(&c, &mut io, &mut j, 8);
    assert!(!c.afx2daw_channels.lock().prepared);
    let sets = io.sets.len();
    let owner = c.snapshot().afx2daw_ownership.unwrap();
    assert_eq!(owner.orphaned_leases.len(), 1);
    assert_eq!(owner.orphaned_leases[0].key, claim.origin);
    let type_id = io.state.afx_strips[&4][0].type_id;
    let inst_id = io.state.afx_strips[&4][0].inst;
    for intent in [
        load(claim.origin, &io.state, 4),
        ControlIntent::SetAfxBypass {
            type_id,
            inst_id,
            bypassed: true,
        },
        ControlIntent::SetStereoLink {
            family: "afx".into(),
            record: 2,
            linked: false,
        },
        ControlIntent::SetPower { enabled: false },
        ControlIntent::SetSampleRate { index: 2 },
        ControlIntent::SetSyncSource { index: 0 },
    ] {
        let (tx, _) = mpsc::channel();
        let job = Job {
            afx2daw_owner: None,
            epoch: 8,
            intent,
            deadline: j.deadline,
            cancelled: Arc::clone(&j.cancelled),
            reply: tx,
        };
        let error = device_control::execute(&c, &mut io, &mut p, 8, &job, rev + 1).unwrap_err();
        assert!(error.contains("AFX2DAW"), "{error}");
        assert_eq!(io.sets.len(), sets);
    }
    assert!(c
        .afx2daw_channels
        .lock()
        .authorize(
            None,
            8,
            &ControlIntent::SetBrightness { value: 50 },
            &io.state
        )
        .is_ok());
    assert!(c
        .afx2daw_channels
        .lock()
        .authorize(None, 8, &load(claim.origin, &io.state, 0), &io.state)
        .is_ok());
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Prepare,
    )
    .unwrap();
    assert!(!c.afx2daw_channels.lock().reserved.contains(&4));
    assert!(c
        .afx2daw_channels
        .lock()
        .authorize(None, 8, &load(claim.origin, &io.state, 4), &io.state)
        .is_err());
    assert_eq!(io.sets.len(), sets);
}
#[test]
fn snapshot_reports_busy_ownership_without_waiting_or_inventing_empty_leases() {
    let (c, _, _, _, _) = setup();
    let c = Arc::new(c);
    let owner = c.afx2daw_channels.lock();
    let host = c.native_host.lock();
    let other = Arc::clone(&c);
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || tx.send(other.snapshot()).unwrap());
    let snapshot = rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(snapshot.afx2daw_ownership.is_none());
    assert!(snapshot.afx2daw_host.is_none());
    drop(owner);
    drop(host);
    worker.join().unwrap();
    assert!(c.snapshot().afx2daw_ownership.is_some());
    assert_eq!(c.snapshot().afx2daw_host.unwrap()["phase"], "stopped");
}

#[test]
fn production_empty_pool_cleanup_is_serialized_and_needs_no_awake_or_profile_reads() {
    use crate::afx2daw_host::{Backend, DeviceBackend};
    let (c, mut p, mut io, j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let c = Arc::new(c);
    c.snapshot.write().device = Some(ac_ipc::DeviceIdentity {
        serial: "offline-device".into(),
        product: "Discrete4".into(),
        usage_page: 1,
        usage: 1,
        interface_number: 3,
    });
    let backend = DeviceBackend::new(Arc::clone(&c)).unwrap();
    {
        let mut s = c.snapshot.write();
        s.decoded_0x73 = Some(serde_json::json!({"power_on":0}));
        s.read_hydration.progress.phase = HydrationPhase::NotStarted;
        s.read_hydration
            .afx_limits
            .as_mut()
            .unwrap()
            .slots_per_strip = 1;
    }
    assert!(backend.profile().is_err());
    let (tx, rx) = mpsc::sync_channel(1);
    *c.control_owner.lock() = Some(tx);
    let worker = std::thread::spawn(move || backend.stop_empty_pool(7));
    let (owner_job, _admission) = rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .into_parts();
    let OwnerJobKind::Afx2daw(job) = owner_job else {
        panic!("cleanup must use the sole worker")
    };
    assert!(matches!(job.operation, ChannelOperation::Stop));
    let gets = io.gets.len();
    let sets = io.sets.len();
    let result = execute(&c, &mut io, &mut p, 7, &job, &mut rev);
    job.reply.send(result).unwrap();
    worker.join().unwrap().unwrap();
    assert!(!c.afx2daw_channels.lock().prepared);
    assert_eq!((io.gets.len(), io.sets.len()), (gets, sets));
}

#[test]
fn standby_software_stop_cannot_drop_an_existing_lease_or_grant_mutation_authority() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    {
        let mut s = c.snapshot.write();
        s.decoded_0x73 = Some(serde_json::json!({"power_on":0}));
        s.read_hydration.progress.phase = HydrationPhase::NotStarted;
    }
    let before = (io.gets.len(), io.sets.len());
    let error = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Stop,
    )
    .unwrap_err();
    assert!(error.contains("still leased"), "{error}");
    assert_eq!(c.afx2daw_channels.lock().leases[&key.lease_id].key, key);
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Allocate { width: 1 }
    )
    .is_err());
    assert_eq!((io.gets.len(), io.sets.len()), before);
}
#[test]
fn fresh_instance_placement_must_still_belong_to_the_queued_owner() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    c.snapshot
        .write()
        .read_hydration
        .afx_strips
        .get_mut(&4)
        .unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    io.state.afx_strips.get_mut(&6).unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    let intent = ControlIntent::SetAfxBypass {
        type_id: 46,
        inst_id: 0,
        bypassed: true,
    };
    let (tx, _) = mpsc::channel();
    let job = Job {
        afx2daw_owner: Some(key),
        epoch: 7,
        intent,
        deadline: j.deadline,
        cancelled: Arc::clone(&j.cancelled),
        reply: tx,
    };
    let e = device_control::execute(&c, &mut io, &mut p, 7, &job, 1).unwrap_err();
    assert!(e.contains("outside its active channel ownership"), "{e}");
    assert!(io.sets.is_empty());
}
#[test]
fn a_failed_or_ambiguous_link_keeps_the_identity_reserved_until_cleanup() {
    for short in [true, false] {
        let (c, mut p, mut io, mut j, mut rev) = setup();
        execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
        io.short = short;
        io.corrupt_link = !short;
        assert!(run(
            &c,
            &mut p,
            &mut io,
            &mut j,
            &mut rev,
            ChannelOperation::Allocate { width: 2 }
        )
        .is_err());
        let status = c.afx2daw_channels.lock().status();
        assert_eq!(status.leases.len(), 1);
        assert_eq!(status.leases[0].phase, ChannelPhase::Faulted);
        let key = status.leases[0].key;
        assert_eq!(key.master, 4);
        io.short = false;
        io.corrupt_link = false;
        run(
            &c,
            &mut p,
            &mut io,
            &mut j,
            &mut rev,
            ChannelOperation::Release { key },
        )
        .unwrap();
        assert!(c.afx2daw_channels.lock().leases.is_empty());
    }
}
#[test]
fn feature_stale_epoch_cancellation_and_malformed_racks_refuse_before_set() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    j.cancelled.store(true, Ordering::Release);
    assert!(execute(&c, &mut io, &mut p, 7, &j, &mut rev).is_err());
    assert!(io.gets.is_empty());
    j.cancelled.store(false, Ordering::Release);
    j.epoch = 6;
    assert!(execute(&c, &mut io, &mut p, 7, &j, &mut rev).is_err());
    j.epoch = 7;
    let mut states = vec![];
    let mut s = state();
    s.afx_limits.as_mut().unwrap().daw_channels = 0;
    states.push(s);
    let mut s = state();
    s.errors
        .insert("get_feature_mask".into(), "bad mask".into());
    states.push(s);
    let mut s = state();
    s.afx_strips.get_mut(&4).unwrap()[1] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    states.push(s);
    let mut s = state();
    s.afx_strips.get_mut(&4).unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    s.afx_strips.get_mut(&5).unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    states.push(s);
    for s in states {
        assert!(Channels::default().prepare(&s).is_err());
    }
    assert!(io.sets.is_empty());
    assert!(c.route_afx2daw(6, ChannelOperation::Prepare).is_err());
    let c = DaemonCore::new(ac_device::default_report_format_path()).unwrap();
    assert!(c.route_afx2daw(0, ChannelOperation::Prepare).is_err());
}
#[test]
fn releasing_clock_and_owner_fences_are_checked_on_the_actual_worker_not_only_rpc_admission() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    let (tx, _) = mpsc::channel();
    let queued = Job {
        afx2daw_owner: None,
        epoch: 7,
        intent: load(key, &io.state, 4),
        deadline: j.deadline,
        cancelled: Arc::clone(&j.cancelled),
        reply: tx,
    };
    assert!(device_control::execute(&c, &mut io, &mut p, 7, &queued, 1)
        .unwrap_err()
        .contains("reserved"));
    assert!(io.sets.is_empty());
    c.end_read_only_session(7, "scripted removal");
    let s = c.afx2daw_channels.lock().status();
    assert!(!s.prepared);
    assert!(s.leases.is_empty());
    assert_eq!(s.orphaned_leases.len(), 1);
    assert_eq!(s.orphaned_leases[0].key, key);
    assert!(execute(&c, &mut io, &mut p, 7, &j, &mut rev).is_err());
}

fn reel(input: u8) -> JsonValue {
    serde_json::json!({"name":"Reel To Reel","state":{"bp":0,"state":{"input":input,"output":65,"speed":0,"eq":0,"bias":0,"tape_type":0,"modulation":0,"hiss":0,"meter_select":0,"effect_linked":false}}})
}

fn automate(c: &DaemonCore, key: ChannelKey, name: &str, value: f64) -> ChannelOperation {
    let payload =
        serde_json::to_vec(&serde_json::json!({"type":"value_from_daw","name":name,"value":value}))
            .unwrap();
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.push(32);
    frame.extend(payload);
    ChannelOperation::Automate {
        key,
        binding_revision: c
            .afx2daw_channels
            .lock()
            .lease(key)
            .unwrap()
            .binding_revision
            .to_string(),
        frame_hex: hex::encode(frame),
    }
}

#[test]
fn native_automation_uses_owned_stereo_instances_and_does_not_echo_or_touch_siblings() {
    use ac_ipc::afx2daw::AutomationDisposition;
    let (c, mut p, mut io, mut j, mut rev) = setup();
    io.state.afx_strips.get_mut(&0).unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 2,
    };
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings {
            key,
            memento: serde_json::json!({"VERSION":"1.1.0","effects":[reel(31)],"daw_slots":[1]}),
        },
    )
    .unwrap();
    let before = io.reels;
    let writes = io.sets.len();
    let op = automate(&c, key, "ReelToReel#1#input#0", 0.72);
    let ChannelReply::Automation(result) =
        run(&c, &mut p, &mut io, &mut j, &mut rev, op.clone()).unwrap()
    else {
        panic!()
    };
    assert_eq!(result.disposition, AutomationDisposition::Applied);
    assert!(result.suppress_immediate_feedback);
    let receipt = result.control.unwrap();
    assert!(receipt.transmitted && receipt.state_committed);
    assert_eq!(io.sets.len() - writes, 2);
    assert_eq!(io.reels[0][1], 72);
    assert_eq!(io.reels[1][1], 72);
    for (id, row) in before.iter().enumerate() {
        for (field, value) in row.iter().enumerate() {
            if id < 2 && field == 1 {
                continue;
            }
            assert_eq!(io.reels[id][field], *value);
        }
    }
    let writes = io.sets.len();
    let ChannelReply::Automation(result) = run(&c, &mut p, &mut io, &mut j, &mut rev, op).unwrap()
    else {
        panic!()
    };
    assert_eq!(result.disposition, AutomationDisposition::Unchanged);
    assert!(result.suppress_immediate_feedback);
    assert!(result.control.is_none());
    assert_eq!(io.sets.len(), writes);
}

#[test]
fn ignored_unassigned_malformed_and_stale_automation_do_not_even_read_hardware() {
    use ac_ipc::afx2daw::AutomationDisposition;
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    let old = automate(&c, key, "ReelToReel#0#input#0", 0.5);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings {
            key,
            memento: serde_json::json!({"VERSION":"1.1.0","effects":[reel(31)],"daw_slots":[1]}),
        },
    )
    .unwrap();
    let before = (io.gets.len(), io.sets.len());
    for name in ["Change", "ReelToReel#0#input#0"] {
        let op = automate(&c, key, name, 0.5);
        let ChannelReply::Automation(result) =
            run(&c, &mut p, &mut io, &mut j, &mut rev, op).unwrap()
        else {
            panic!()
        };
        assert_eq!(result.disposition, AutomationDisposition::Ignored);
        assert!(result.control.is_none() && result.suppress_immediate_feedback);
    }
    for op in [
        old,
        automate(&c, key, "ReelToReel#1#wrong#0", 0.5),
        automate(&c, key, "ReelToReel#1#input#0", 2.),
    ] {
        assert!(run(&c, &mut p, &mut io, &mut j, &mut rev, op)
            .unwrap_err()
            .contains("no SET transmitted"));
    }
    assert_eq!((io.gets.len(), io.sets.len()), before);
    assert_eq!(
        c.afx2daw_channels.lock().lease(key).unwrap().phase,
        ChannelPhase::Active
    );
}

#[test]
fn queued_automation_cannot_follow_an_instance_moved_outside_its_lease() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings {
            key,
            memento: serde_json::json!({"VERSION":"1.1.0","effects":[reel(31)]}),
        },
    )
    .unwrap();
    let op = automate(&c, key, "ReelToReel#0#input#0", 0.75);
    let writes = io.sets.len();
    io.state.afx_strips.get_mut(&0).unwrap()[0] = io.state.afx_strips[&4][0].clone();
    io.state.afx_strips.get_mut(&4).unwrap()[0] = AfxSlotIdentity {
        type_id: 0,
        inst: 0,
    };
    assert!(run(&c, &mut p, &mut io, &mut j, &mut rev, op)
        .unwrap_err()
        .contains("assignment changed"));
    assert_eq!(io.sets.len(), writes);
    assert_eq!(io.reels[0][1], 31);
}

#[test]
fn partial_native_automation_write_faults_the_lease_without_retry() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings {
            key,
            memento: serde_json::json!({"VERSION":"1.1.0","effects":[reel(31)]}),
        },
    )
    .unwrap();
    let op = automate(&c, key, "ReelToReel#0#input#0", 0.75);
    io.short = true;
    let writes = io.sets.len();
    assert!(run(&c, &mut p, &mut io, &mut j, &mut rev, op.clone()).is_err());
    assert_eq!(io.sets.len(), writes + 1);
    assert_eq!(
        c.afx2daw_channels.lock().lease(key).unwrap().phase,
        ChannelPhase::Faulted
    );
    assert!(run(&c, &mut p, &mut io, &mut j, &mut rev, op).is_err());
    assert_eq!(io.sets.len(), writes + 1);
}
#[test]
fn settings_restore_reads_back_both_distinct_effects_and_preserves_named_automation_slots() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    let stale = c
        .afx2daw_channels
        .lock()
        .lease(key)
        .unwrap()
        .binding_revision
        .to_string();
    let m =
        serde_json::json!({"VERSION":"1.1.0","effects":[reel(31),reel(52)],"daw_slots":["1",0]});
    let ChannelReply::Settings(result) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings {
            key,
            memento: m.clone(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(
        settings::decode(&result, 4).unwrap().effects,
        settings::decode(&m, 4).unwrap().effects
    );
    assert_eq!(result["daw_slots"], serde_json::json!([1, 0]));
    assert_eq!(io.reels[0][1], 31);
    assert_eq!(io.reels[1][1], 52);
    let before = io.sets.len();
    let e = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Control {
            key,
            intent: ControlIntent::SetAfxBypass {
                type_id: 46,
                inst_id: 0,
                bypassed: true,
            },
            binding_revision: Some(stale),
        },
    )
    .unwrap_err();
    assert!(e.contains("assignment changed"));
    assert_eq!(io.sets.len(), before);
    assert_eq!(
        c.afx2daw_channels.lock().lease(key).unwrap().phase,
        ChannelPhase::Active
    );
    let after = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReadSettings { key },
    )
    .unwrap();
    assert_eq!(after, ChannelReply::Settings(result));
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap();
    assert!(empty(&io.state, 4));
}
#[test]
fn malformed_settings_refuse_before_io_and_partial_restore_keeps_the_lease_for_recovery() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    let gets = io.gets.len();
    let bad = serde_json::json!({"VERSION":"1.1.0","effects":[reel(1),reel(2)],"daw_slots":[0,0]});
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings { key, memento: bad }
    )
    .unwrap_err()
    .contains("duplicate automation"));
    assert_eq!(io.gets.len(), gets);
    assert!(io.sets.is_empty());
    io.short = true;
    let m = serde_json::json!({"VERSION":"1.1.0","effects":[reel(25)]});
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings { key, memento: m }
    )
    .is_err());
    assert_eq!(
        c.afx2daw_channels.lock().lease(key).unwrap().phase,
        ChannelPhase::Faulted
    );
    io.short = false;
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key },
    )
    .unwrap();
    assert!(c.afx2daw_channels.lock().leases.is_empty());
}
#[test]
fn no_op_settings_restore_confirms_existing_state_without_disabling_the_owner() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    let m = serde_json::json!({"VERSION":"1.1.0","effects":[reel(50)]});
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings {
            key,
            memento: m.clone(),
        },
    )
    .unwrap();
    let before = io.sets.len();
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreSettings { key, memento: m },
    )
    .unwrap();
    assert_eq!(io.sets.len(), before);
    assert_eq!(
        c.afx2daw_channels.lock().lease(key).unwrap().phase,
        ChannelPhase::Active
    );
}
#[test]
fn explicit_abandon_excludes_the_scope_without_reclaiming_or_clearing_hardware() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    io.state.stereo_links.get_mut("afx").unwrap()[2] = true;
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Release { key }
    )
    .is_err());
    assert!(io.sets.is_empty());
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Abandon { key },
    )
    .unwrap();
    assert!(io.sets.is_empty());
    assert!(!c.afx2daw_channels.lock().reserved.contains(&4));
    assert!(c.afx2daw_channels.lock().excluded.contains(&4));
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReadSettings { key }
    )
    .is_err());
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Stop,
    )
    .unwrap();
}
#[test]
fn typed_rpc_reaches_the_same_worker_and_app_admission_cannot_bypass_reservations() {
    let (c, mut p, mut io, _, mut rev) = setup();
    let c = Arc::new(c);
    let (tx, rx) = mpsc::sync_channel(1);
    *c.control_owner.lock() = Some(tx);
    let client = Arc::clone(&c);
    let task = std::thread::spawn(move || {
        client.handle_request(ac_ipc::RpcRequest {
            id: 99,
            method: ac_ipc::RpcMethod::Afx2dawAtEpoch {
                device_epoch: 7,
                operation: ChannelOperation::Prepare,
            },
        })
    });
    let (owner_job, _admission) = rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .into_parts();
    let OwnerJobKind::Afx2daw(job) = owner_job else {
        panic!()
    };
    let result = execute(&c, &mut io, &mut p, 7, &job, &mut rev);
    job.reply.send(result).unwrap();
    let response = task.join().unwrap();
    assert!(response.error.is_none());
    assert_eq!(response.id, 99);
    let snapshot = *c.snapshot().read_hydration;
    let key = ChannelKey {
        device_epoch: 7,
        lease_id: 1,
        master: 4,
        width: 1,
    };
    assert!(c
        .route_device_control(7, load(key, &snapshot, 4))
        .unwrap_err()
        .contains("reserved"));
    assert!(rx.try_recv().is_err());
    assert!(io.sets.is_empty());
    let response = c.handle_request(ac_ipc::RpcRequest {
        id: 100,
        method: ac_ipc::RpcMethod::Afx2dawStatus,
    });
    assert!(
        matches!(response.result,Some(ac_ipc::RpcResult::Afx2dawStatus(s)) if s.prepared&&s.reserved_strips.len()==32)
    );
}
#[test]
fn original_factory_presets_and_all_44_generic_families_encode_decode_with_real_metadata() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../phase1-decomp/discrete4/resources");
    let mut count = 0;
    fn visit(root: &std::path::Path, count: &mut usize) {
        for file in std::fs::read_dir(root).unwrap() {
            let p = file.unwrap().path();
            if p.is_dir() {
                visit(&p, count);
            } else if p.extension().is_some_and(|x| x == "afx") {
                let v: JsonValue = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
                settings::decode(&v, 4).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
                *count += 1;
            }
        }
    }
    visit(&root, &mut count);
    assert_eq!(count, 24);
    let plan: JsonValue = serde_json::from_str(include_str!(
        "../../../../devices/discrete4/fixtures/bulk_afx_links_plan_1.9.22.json"
    ))
    .unwrap();
    for row in plan["families"].as_array().unwrap() {
        let type_id = row["type_id"].as_u64().unwrap() as u8;
        let mut s = state();
        s.afx_strips.get_mut(&4).unwrap()[0] = AfxSlotIdentity { type_id, inst: 0 };
        let mut raw = row["defaults"].as_object().unwrap().clone();
        raw.insert("enabled".into(), 1.into());
        s.afx_configs
            .insert(format!("{type_id}#0"), raw.into_iter().collect());
        let bindings = [ChannelBinding {
            type_id,
            instance: 0,
            physical_slot: 0,
            automation_slot: 2,
        }];
        let doc = settings::encode(&s, 4, &bindings).unwrap();
        let decoded = settings::decode(&doc, 4).unwrap();
        assert_eq!(decoded.effects[0].type_id, type_id);
        assert!(decoded.effects[0].enabled);
        assert_eq!(decoded.slots, [2]);
    }
}

#[test]
fn native_release_retires_addresses_atomically_until_the_pool_is_prepared_again() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let first = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReleaseRetired { key: first },
    )
    .unwrap();
    let status = c.afx2daw_channels.lock().status();
    assert_eq!(status.excluded_strips, [4, 5]);
    assert!(!status.reserved_strips.contains(&4));
    let next = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    assert_eq!((first.master, next.master), (4, 6));
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReleaseRetired { key: first }
    )
    .unwrap_err()
    .contains("stale or different"));
}
#[test]
fn stereo_raw_eq_differences_cannot_hide_behind_stock_widget_clamping() {
    let mut s = state();
    let mut config = serde_json::json!({"enabled":1,"biquads":[{"freq":900,"gain":0,"qual":71,"ftype":0},{"freq":200,"gain":0,"qual":71,"ftype":2},{"freq":1000,"gain":0,"qual":71,"ftype":2},{"freq":5000,"gain":0,"qual":71,"ftype":2},{"freq":8000,"gain":0,"qual":71,"ftype":1}]});
    for (strip, inst) in [(4, 0), (5, 1)] {
        s.afx_strips.get_mut(&strip).unwrap()[0] = AfxSlotIdentity { type_id: 1, inst };
        s.afx_configs.insert(
            format!("1#{inst}"),
            serde_json::from_value(config.clone()).unwrap(),
        );
        config["biquads"][0]["freq"] = 1000.into();
    }
    let a = [ChannelBinding {
        type_id: 1,
        instance: 0,
        physical_slot: 0,
        automation_slot: 0,
    }];
    let b = [ChannelBinding {
        instance: 1,
        ..a[0]
    }];
    assert_eq!(
        settings::encode(&s, 4, &a).unwrap(),
        settings::encode(&s, 5, &b).unwrap()
    );
    let key = ChannelKey {
        device_epoch: 7,
        lease_id: 1,
        master: 4,
        width: 2,
    };
    assert!(settings::observed_owned(&s, key, &a)
        .unwrap_err()
        .contains("stereo parameter states differ"));
}

#[test]
fn native_chain_append_preserves_prefix_instance_ids_and_refuses_stale_assignment_before_sets() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 2);
    let intent = load(key, &io.state, key.master);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Control {
            key,
            intent,
            binding_revision: None,
        },
    )
    .unwrap();
    let before = io.state.afx_strips.clone();
    let ChannelReply::Settings(raw) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReadNativeSettings { key },
    )
    .unwrap() else {
        panic!("no raw settings")
    };
    let mut doc = settings::decode_native(&raw, 4).unwrap();
    doc.effects.push(doc.effects[0].clone());
    doc.slots.push(1);
    let binding = c
        .afx2daw_channels
        .lock()
        .lease(key)
        .unwrap()
        .binding_revision;
    let sets = io.sets.len();
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreNativeSettings {
            key,
            document: settings::encode_native(&doc),
            binding_revision: Some((binding - 1).to_string())
        }
    )
    .unwrap_err()
    .contains("assignment changed"));
    assert_eq!(io.sets.len(), sets);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::RestoreNativeSettings {
            key,
            document: settings::encode_native(&doc),
            binding_revision: Some(binding.to_string()),
        },
    )
    .unwrap();
    for strip in [4, 5] {
        assert_eq!(io.state.afx_strips[&strip][0], before[&strip][0]);
        assert_eq!(io.state.afx_strips[&strip][1].type_id, 46);
    }
    // The only rack SETs append; no intermediate removal/reload of slot zero.
    for report in &io.sets[sets..] {
        if let Packet::Set {
            payload_id: 23,
            body,
            ..
        } = decode_packet(report).unwrap()
        {
            assert_eq!(body[1], 46);
            assert_eq!(body[3], 46);
        }
    }
}

fn recovery_claim(
    c: &DaemonCore,
    io: &Io,
    key: ChannelKey,
    document: serde_json::Value,
) -> ac_ipc::afx2daw::RecoveryClaim {
    ac_ipc::afx2daw::RecoveryClaim {
        origin: key,
        release_requested: false,
        orders: (key.master..key.master + key.width)
            .map(|n| io.state.afx_strips[&n].clone())
            .collect(),
        bindings: c
            .afx2daw_channels
            .lock()
            .lease(key)
            .unwrap()
            .bindings
            .clone(),
        document,
    }
}
fn next_connection(c: &DaemonCore, io: &mut Io, j: &mut ChannelJob, epoch: u64) {
    let old = c.snapshot().device_epoch;
    c.end_read_only_session(old, "offline reconnect fixture");
    *c.transport_mode.lock() = TransportMode::DeviceControl;
    *c.read_only_epoch.lock() = epoch;
    io.state.device_epoch = epoch;
    j.epoch = epoch;
    let mut s = c.snapshot.write();
    s.connected = true;
    s.device_epoch = epoch;
    s.decoded_0x73 = Some(serde_json::json!({"power_on":1}));
    *s.read_hydration = io.state.clone();
}
fn loaded_recovery() -> (
    DaemonCore,
    Protocol,
    Io,
    ChannelJob,
    u64,
    ac_ipc::afx2daw::RecoveryClaim,
) {
    let (c, mut p, mut io, mut j, mut revision) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut revision).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut revision, 2);
    let intent = load(key, &io.state, key.master);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut revision,
        ChannelOperation::Control {
            key,
            intent,
            binding_revision: None,
        },
    )
    .unwrap();
    let ChannelReply::Settings(document) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut revision,
        ChannelOperation::ReadNativeSettings { key },
    )
    .unwrap() else {
        panic!("missing native settings")
    };
    let claim = recovery_claim(&c, &io, key, document);
    (c, p, io, j, revision, claim)
}

fn restarted_owner(original: &Io) -> (DaemonCore, Protocol, Io, ChannelJob, u64) {
    let (c, p, mut io, mut j, rev) = setup();
    *c.read_only_epoch.lock() = 8;
    io.state = original.state.clone();
    io.state.device_epoch = 8;
    io.reels = original.reels;
    j.epoch = 8;
    {
        let mut s = c.snapshot.write();
        s.device_epoch = 8;
        *s.read_hydration = io.state.clone();
    }
    (c, p, io, j, rev)
}

#[test]
fn fresh_daemon_adopts_all_exact_saved_scopes_without_sets_and_retries_idempotently() {
    let (_old, _, old_io, _, _, claim) = loaded_recovery();
    let (c, mut p, mut io, mut j, mut rev) = restarted_owner(&old_io);
    let retired = ac_ipc::afx2daw::ChannelKey {
        master: 6,
        width: 1,
        lease_id: 99,
        ..claim.origin
    };
    let operation = ChannelOperation::AdoptSaved {
        claims: vec![claim.clone()],
        retired: vec![retired],
    };
    let ChannelReply::Recovered(first) =
        run(&c, &mut p, &mut io, &mut j, &mut rev, operation.clone()).unwrap()
    else {
        panic!()
    };
    let key = first[0].lease.as_ref().unwrap().key;
    assert_eq!(key.device_epoch, 8);
    assert_eq!(key.master, 4);
    assert!(c.afx2daw_channels.lock().excluded.contains(&6));
    let ChannelReply::Recovered(second) =
        run(&c, &mut p, &mut io, &mut j, &mut rev, operation).unwrap()
    else {
        panic!()
    };
    assert_eq!(first, second);
    assert!(io.sets.is_empty());
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReadNativeSettings { key: claim.origin }
    )
    .is_err());
}

#[test]
fn saved_scope_conflict_or_unrecognized_owner_never_publishes_partial_leases() {
    let (_old, _, old_io, _, _, claim) = loaded_recovery();
    let (c, mut p, mut io, mut j, mut rev) = restarted_owner(&old_io);
    io.reels[0][1] = io.reels[0][1].saturating_add(1);
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::AdoptSaved {
            claims: vec![claim.clone()],
            retired: vec![]
        }
    )
    .is_err());
    {
        let s = c.afx2daw_channels.lock();
        assert_eq!(s.epoch, 0);
        assert_eq!(s.next_id, 0);
        assert!(!s.prepared && s.leases.is_empty() && s.orphaned.is_empty());
    }
    assert!(io.sets.is_empty());
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    let before = c.afx2daw_channels.lock().status();
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::AdoptSaved {
            claims: vec![claim],
            retired: vec![]
        }
    )
    .is_err());
    assert_eq!(c.afx2daw_channels.lock().status(), before);
    assert_eq!(c.afx2daw_channels.lock().leases[&key.lease_id].key, key);
    assert!(io.sets.is_empty());
}

#[test]
fn explicit_saved_resume_can_observe_a_retained_same_epoch_lease_without_renewing_it() {
    let (c, mut p, mut io, mut j, mut rev, claim) = loaded_recovery();
    let before = io.sets.len();
    let ChannelReply::Recovered(result) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::AdoptSaved {
            claims: vec![claim.clone()],
            retired: vec![],
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(result[0].lease.as_ref().unwrap().key, claim.origin);
    assert_eq!(io.sets.len(), before);
}

#[test]
fn fresh_saved_import_recognizes_an_already_completed_release_without_hardware_cleanup() {
    let (_old, _, old_io, _, _, mut claim) = loaded_recovery();
    let (c, mut p, mut io, mut j, mut rev) = restarted_owner(&old_io);
    claim.release_requested = true;
    for strip in 4..6 {
        for slot in io.state.afx_strips.get_mut(&strip).unwrap() {
            slot.type_id = 0;
        }
    }
    io.state.stereo_links.get_mut("afx").unwrap()[2] = false;
    let operation = ChannelOperation::AdoptSaved {
        claims: vec![claim.clone()],
        retired: vec![],
    };
    let ChannelReply::Recovered(result) =
        run(&c, &mut p, &mut io, &mut j, &mut rev, operation.clone()).unwrap()
    else {
        panic!()
    };
    assert!(result[0].lease.is_none());
    assert!(io.sets.is_empty());
    assert!(c.afx2daw_channels.lock().excluded.contains(&4));
    assert!(run(&c, &mut p, &mut io, &mut j, &mut rev, operation).is_ok());
}

#[test]
fn saved_cohort_is_atomic_and_old_ids_from_different_epochs_cannot_erase_new_origins() {
    let (_old, _, old_io, _, _, first) = loaded_recovery();
    for conflict in [true, false] {
        let (c, mut p, mut io, mut j, mut rev) = restarted_owner(&old_io);
        let mut second = first.clone();
        second.origin.device_epoch = 6;
        second.origin.master = 6;
        second.origin.width = 1;
        second.bindings[0].instance = 2;
        io.state.afx_strips.get_mut(&6).unwrap()[0] = AfxSlotIdentity {
            type_id: 46,
            inst: 2,
        };
        second.orders = vec![io.state.afx_strips[&6].clone()];
        io.reels[2] = io.reels[0];
        if conflict {
            io.reels[2][1] = io.reels[2][1].saturating_add(1);
        }
        let operation = ChannelOperation::AdoptSaved {
            claims: vec![first.clone(), second.clone()],
            retired: vec![],
        };
        let result = run(&c, &mut p, &mut io, &mut j, &mut rev, operation.clone());
        if conflict {
            assert!(result.is_err());
            let s = c.afx2daw_channels.lock();
            assert!(!s.prepared && s.leases.is_empty() && s.origins.is_empty());
            assert_eq!(s.next_id, 0);
        } else {
            assert!(result.is_ok());
            let s = c.afx2daw_channels.lock();
            assert_eq!(s.leases.len(), 2);
            assert_eq!(s.origins[&1], first.origin);
            assert_eq!(s.origins[&2], second.origin);
            drop(s);
            assert_eq!(
                run(&c, &mut p, &mut io, &mut j, &mut rev, operation).unwrap(),
                result.unwrap()
            );
        }
        assert!(io.sets.is_empty());
    }
}

#[test]
fn reconnect_keeps_retired_native_addresses_out_of_the_new_allocation_pool() {
    let (c, mut p, mut io, mut j, mut rev, claim) = loaded_recovery();
    let retired = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReleaseRetired { key: retired },
    )
    .unwrap();
    next_connection(&c, &mut io, &mut j, 8);
    let sets = io.sets.len();
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReclaimAll {
            claims: vec![claim],
            retired: vec![retired],
        },
    )
    .unwrap();
    assert!(c.afx2daw_channels.lock().excluded.contains(&retired.master));
    let next = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    assert_ne!(next.master, retired.master);
    assert_eq!(io.sets.len(), sets);
}
#[test]
fn reconnect_reclaims_exact_raw_scope_without_sets_and_rejects_old_keys() {
    let (c, mut p, mut io, mut j, mut rev, claim) = loaded_recovery();
    let old = claim.origin;
    next_connection(&c, &mut io, &mut j, 8);
    let sets = io.sets.len();
    let ChannelReply::Recovered(results) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReclaimAll {
            retired: vec![],
            claims: vec![claim],
        },
    )
    .unwrap() else {
        panic!("not recovered")
    };
    let lease = results[0].lease.as_ref().unwrap();
    assert_eq!(lease.key.device_epoch, 8);
    assert_eq!(lease.key.master, old.master);
    assert_ne!(lease.key.lease_id, old.lease_id);
    assert_eq!(io.sets.len(), sets);
    assert!(c.afx2daw_channels.lock().orphaned.is_empty());
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReadNativeSettings { key: old }
    )
    .unwrap_err()
    .contains("stale"));
    assert_eq!(io.sets.len(), sets);
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReadNativeSettings { key: lease.key }
    )
    .is_ok());
}
#[test]
fn changed_parameters_links_or_orders_cannot_be_reclaimed_or_written() {
    for drift in 0..3 {
        let (c, mut p, mut io, mut j, mut rev, claim) = loaded_recovery();
        next_connection(&c, &mut io, &mut j, 8);
        match drift {
            0 => io.reels[0][1] += 1,
            1 => io.state.stereo_links.get_mut("afx").unwrap()[2] = false,
            _ => io.state.afx_strips.get_mut(&4).unwrap()[0].inst = 9,
        };
        let sets = io.sets.len();
        assert!(run(
            &c,
            &mut p,
            &mut io,
            &mut j,
            &mut rev,
            ChannelOperation::ReclaimAll {
                retired: vec![],
                claims: vec![claim]
            }
        )
        .is_err());
        assert_eq!(io.sets.len(), sets);
        let channels = c.afx2daw_channels.lock();
        assert!(channels.leases.is_empty());
        assert_eq!(channels.orphaned.len(), 1);
    }
}
#[test]
fn recovery_reply_loss_and_a_second_disconnect_preserve_the_logical_origin() {
    let (c, mut p, mut io, mut j, mut rev, claim) = loaded_recovery();
    next_connection(&c, &mut io, &mut j, 8);
    let sets = io.sets.len();
    let ChannelReply::Recovered(first) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReclaimAll {
            retired: vec![],
            claims: vec![claim.clone()],
        },
    )
    .unwrap() else {
        panic!()
    };
    let ChannelReply::Recovered(again) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReclaimAll {
            retired: vec![],
            claims: vec![claim.clone()],
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(first, again);
    next_connection(&c, &mut io, &mut j, 9);
    let ChannelReply::Recovered(second) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReclaimAll {
            retired: vec![],
            claims: vec![claim.clone()],
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(second[0].origin, claim.origin);
    assert_eq!(second[0].lease.as_ref().unwrap().key.device_epoch, 9);
    assert_eq!(io.sets.len(), sets);
    assert_eq!(c.afx2daw_channels.lock().origins.len(), 1);
}
#[test]
fn orphaned_empty_client_scopes_are_not_given_to_new_allocations() {
    let (c, mut p, mut io, mut j, mut rev) = setup();
    execute(&c, &mut io, &mut p, 7, &j, &mut rev).unwrap();
    let key = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    next_connection(&c, &mut io, &mut j, 8);
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::Prepare,
    )
    .unwrap();
    let another = acquire(&c, &mut p, &mut io, &mut j, &mut rev, 1);
    assert_ne!(key.master, another.master);
    assert!(c.afx2daw_channels.lock().excluded.contains(&key.master));
    next_connection(&c, &mut io, &mut j, 9);
    assert_eq!(
        c.afx2daw_channels.lock().orphaned.len(),
        2,
        "another disconnect cannot discard older recovery scopes"
    );
}
#[test]
fn an_acknowledged_release_can_be_recovered_after_its_reply_is_lost_without_more_sets() {
    let (c, mut p, mut io, mut j, mut rev, mut claim) = loaded_recovery();
    claim.release_requested = true;
    run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReleaseRetired { key: claim.origin },
    )
    .unwrap();
    next_connection(&c, &mut io, &mut j, 8);
    let sets = io.sets.len();
    let ChannelReply::Recovered(result) = run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReclaimAll {
            retired: vec![],
            claims: vec![claim.clone()],
        },
    )
    .unwrap() else {
        panic!()
    };
    assert!(result[0].lease.is_none());
    assert_eq!(io.sets.len(), sets);
    assert!(c.afx2daw_channels.lock().excluded.contains(&4));
    io.state.afx_strips.get_mut(&4).unwrap()[0] = AfxSlotIdentity {
        type_id: 46,
        inst: 0,
    };
    assert!(run(
        &c,
        &mut p,
        &mut io,
        &mut j,
        &mut rev,
        ChannelOperation::ReclaimAll {
            retired: vec![],
            claims: vec![claim]
        }
    )
    .is_err());
    assert_eq!(io.sets.len(), sets);
}

// Close-purpose tests inspect actual private ownership without a transport.
pub(crate) fn install_close_test_owner(core: &DaemonCore, orphan: bool) {
    let lease = ac_ipc::afx2daw::ChannelLease {
        key: ac_ipc::afx2daw::ChannelKey {
            device_epoch: 7,
            lease_id: 91,
            master: 0,
            width: 1,
        },
        phase: ac_ipc::afx2daw::ChannelPhase::Active,
        error: None,
        bindings: vec![],
        binding_revision: 1,
    };
    let mut channels = core.afx2daw_channels.lock();
    if orphan {
        channels.orphaned.push(lease);
    } else {
        channels.leases.insert(91, lease);
    }
}
