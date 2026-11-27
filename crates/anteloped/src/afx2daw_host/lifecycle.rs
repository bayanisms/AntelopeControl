//! A disconnected native client retains its logical owner and durable target.
//! Recovery first adopts all exact confirmed scopes without hardware writes;
//! only then can the serial dispatcher apply a newer saved target or release.
use super::*;
use ac_ipc::afx2daw::{RecoveryClaim, RecoveryResult};
type Dispatch = (
    mpsc::SyncSender<Job>,
    mpsc::Receiver<Completion>,
    thread::JoinHandle<()>,
);
pub(super) struct PreparingPool<B: Backend> {
    pub(super) backend: Arc<B>,
    pub(super) epoch: u64,
    pub(super) armed: bool,
}
impl<B: Backend> Drop for PreparingPool<B> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.backend.stop_empty_pool(self.epoch);
        }
    }
}
pub(super) fn dispatch<B: Backend>(
    backend: Arc<B>,
    cancel: Arc<AtomicBool>,
) -> Result<Dispatch, String> {
    let (tx, rx) = mpsc::sync_channel::<Job>(0);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("afx2daw-dispatch".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let result = execute(backend.as_ref(), &job, Arc::clone(&cancel));
                if done_tx.send(Completion { job, result }).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok((tx, done_rx, worker))
}
struct Recovered {
    result: RecoveryResult,
    observation: Option<Observation>,
}
pub(super) struct RecoveryTask<B: Backend> {
    backend: Arc<B>,
    profile: Profile,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Result<Vec<Recovered>, String>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl<B: Backend> Drop for RecoveryTask<B> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl<B: Backend> Coordinator<B> {
    pub(super) fn cache(&mut self, channel: Channel) -> Result<(), String> {
        let master = channel.key.master;
        let previous = self.channels.insert(master, channel);
        if let Err(error) = self.persist() {
            if let Some(previous) = previous {
                self.channels.insert(master, previous);
            } else {
                self.channels.remove(&master);
            }
            return Err(error);
        }
        Ok(())
    }
    /// Park once, leaving the control transport and cached mementos available.
    pub fn park(&mut self, reason: String) -> Result<(), String> {
        if self.closed || self.error.is_some() {
            return Err("native host stopped or faulted".into());
        }
        if self.parked.is_some() {
            return Ok(());
        }
        self.cancelled.store(true, Ordering::Release);
        self.sender.take();
        self.pending.clear();
        self.feedback.clear();
        self.parked = Some(reason.clone());
        self.recovery_error = None;
        for channel in self.channels.values_mut().filter(|c| c.phase != "retired") {
            channel.generation = channel
                .generation
                .checked_add(1)
                .ok_or("native generation exhausted")?;
            channel.phase = if channel.release_requested {
                "release_pending"
            } else {
                "parked"
            };
            channel.binding_revision = None;
            channel.error = Some(reason.clone());
        }
        if let Err(error) = self.persist() {
            self.fail(error.clone());
            return Err(error);
        }
        Ok(())
    }
    /// Explicit recovery request. The transport remains responsive throughout
    /// its bounded read-only adoption; conflicting state is never overwritten.
    pub fn start_recovery(&mut self, backend: Arc<B>) -> Result<(), String> {
        if self.closed
            || self.error.is_some()
            || self.parked.is_none()
            || self.inflight
            || self.recovery.is_some()
        {
            return Err("native host is not ready to recover".into());
        }
        let profile = backend.profile()?;
        if backend.device_identity() != self.backend.device_identity() {
            return Err("native device identity changed; saved settings retained".into());
        }
        if (!self.saved_resume_pending && profile.epoch == self.profile.epoch)
            || profile.slots != self.profile.slots
        {
            return Err(
                "recovery requires a fresh connection with the same processing profile".into(),
            );
        }
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| "native dispatcher panicked")?;
        }
        let claims: Vec<_> = self
            .channels
            .values()
            .filter(|c| c.phase != "retired")
            .map(|c| RecoveryClaim {
                origin: c.origin,
                release_requested: c.release_requested,
                orders: c.confirmed_orders.clone(),
                bindings: c.confirmed_bindings.clone(),
                document: settings::encode_native(&c.confirmed_raw),
            })
            .collect();
        let cancel = Arc::new(AtomicBool::new(false));
        let retired = self
            .channels
            .values()
            .filter(|c| c.phase == "retired" && !c.retired_reusable)
            .map(|c| c.origin)
            .collect();
        let operation = if self.saved_resume_pending {
            ChannelOperation::AdoptSaved { claims, retired }
        } else {
            ChannelOperation::ReclaimAll { claims, retired }
        };
        let worker_cancel = Arc::clone(&cancel);
        let worker_backend = Arc::clone(&backend);
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("afx2daw-recovery".into())
            .spawn(move || {
                let result = (|| {
                    let ChannelReply::Recovered(results) = worker_backend.execute(
                        operation,
                        Arc::clone(&worker_cancel),
                        Duration::from_secs(40),
                    )?
                    else {
                        return Err("recovery returned no scope results".into());
                    };
                    results
                        .into_iter()
                        .map(|result| {
                            let observation = result
                                .lease
                                .as_ref()
                                .map(|lease| worker_backend.observed(lease.key))
                                .transpose()?;
                            Ok(Recovered {
                                result,
                                observation,
                            })
                        })
                        .collect::<Result<Vec<_>, String>>()
                })();
                let _ = tx.send(result);
            })
            .map_err(|e| e.to_string())?;
        self.recovery_error = None;
        self.recovery = Some(RecoveryTask {
            backend,
            profile,
            cancel,
            receiver: rx,
            worker: Some(worker),
        });
        if let Err(error) = self.persist() {
            self.recovery.take();
            self.fail(error.clone());
            return Err(error);
        }
        Ok(())
    }
    pub(super) fn poll_parked(&mut self) -> Result<(), String> {
        // A canceled operation may have transmitted before disconnect. Its late
        // completion never advances the cached confirmed state across epochs.
        if self.receiver.try_recv().is_ok() {
            self.inflight = false;
        }
        let result = match self.recovery.as_ref().map(|r| r.receiver.try_recv()) {
            Some(Ok(result)) => result,
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                Err("native recovery worker stopped".into())
            }
            _ => return Ok(()),
        };
        let mut task = self.recovery.take().expect("observed recovery");
        if let Some(worker) = task.worker.take() {
            let _ = worker.join();
        }
        let result = result.and_then(|results| {
            if task.backend.profile()? != task.profile {
                return Err("connection changed again during recovery".into());
            }
            let active = self
                .channels
                .values()
                .filter(|c| c.phase != "retired")
                .count();
            if results.len() != active {
                return Err("recovery scope count differs".into());
            }
            let mut seen = BTreeSet::new();
            for recovered in &results {
                let c = self
                    .channels
                    .get(&recovered.result.origin.master)
                    .ok_or("recovered owner missing")?;
                if c.origin != recovered.result.origin || !seen.insert(c.origin.master) {
                    return Err("recovery logical owner differs".into());
                }
                match (&recovered.result.lease, &recovered.observation) {
                    (None, None) if c.release_requested => {}
                    (Some(lease), Some(observed))
                        if lease.key.device_epoch == task.profile.epoch
                            && lease.key.master == c.key.master
                            && lease.key.width == c.key.width
                            && observed.document == c.confirmed_raw
                            && observed.bindings == c.confirmed_bindings
                            && observed.orders == c.confirmed_orders
                            && observed.binding_revision == lease.binding_revision => {}
                    _ => return Err("recovery observation differs from the retained scope".into()),
                }
            }
            Ok(results)
        });
        let results = match result {
            Ok(results) => results,
            Err(error) => {
                self.recovery_error = Some(error);
                return self.persist();
            }
        };
        self.backend = Arc::clone(&task.backend);
        self.profile = task.profile;
        self.saved_resume_pending = false;
        self.cancelled = Arc::new(AtomicBool::new(false));
        if let Some(control) = &self.stop_control {
            control.register(Arc::clone(&self.cancelled));
        }
        let mut jobs = VecDeque::new();
        for recovered in results {
            let c = self
                .channels
                .get_mut(&recovered.result.origin.master)
                .expect("validated owner");
            c.generation = c
                .generation
                .checked_add(1)
                .ok_or("native generation exhausted")?;
            c.error = None;
            let Some(lease) = recovered.result.lease else {
                c.phase = "retired";
                continue;
            };
            let observed = recovered.observation.expect("validated observation");
            c.key = lease.key;
            c.binding_revision = Some(lease.binding_revision);
            c.confirmed_bindings = observed.bindings;
            c.confirmed_orders = observed.orders;
            let kind = if c.release_requested {
                c.phase = "releasing";
                Some(Work::Release)
            } else if c.desired_raw != c.confirmed_raw {
                c.phase = "restoring";
                Some(Work::NativeRestore(settings::encode_native(&c.desired_raw)))
            } else {
                c.phase = "ready";
                None
            };
            if let Some(kind) = kind {
                jobs.push_back(Job {
                    key: c.key,
                    generation: c.generation,
                    kind,
                    name: None,
                    expected_revision: Some(lease.binding_revision),
                });
            }
        }
        // Publish renewed keys durably before a replay/release can be scheduled.
        self.parked = None;
        self.recovery_error = None;
        if let Err(error) = self.persist() {
            self.fail(error.clone());
            return Err(error);
        }
        let (sender, receiver, worker) =
            dispatch(Arc::clone(&self.backend), Arc::clone(&self.cancelled))?;
        self.sender = Some(sender);
        self.receiver = receiver;
        self.worker = Some(worker);
        self.pending = jobs;
        let ready: Vec<_> = self
            .channels
            .values()
            .filter(|c| c.phase == "ready")
            .map(|c| c.key.master)
            .collect();
        for master in ready {
            self.flush_ready_feedback(master)?;
        }
        Ok(())
    }
}
