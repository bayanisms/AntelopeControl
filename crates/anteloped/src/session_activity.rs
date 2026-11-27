//! Process-local mutation accounting. This ledger issues no device requests.
use ac_ipc::session_activity::Summary;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;

#[derive(Default)]
struct Scope {
    epoch: u64,
    first_attempt: Option<u64>,
    last_attempt: Option<u64>,
    failed_write: bool,
}
#[derive(Default)]
struct State {
    revision: u64,
    pending: BTreeMap<u64, Scope>,
    uncertain: Option<u64>,
}
/// Its identity and uncertainty survive every device disconnect in this process.
pub(crate) struct Ledger {
    identity: String,
    state: Mutex<State>,
}
impl Ledger {
    pub(crate) fn new() -> Arc<Self> {
        let mut random = [0; 16];
        // An invalid identity makes observation validation and admission fail
        // closed if entropy is unavailable; it cannot resemble a known daemon.
        let identity = getrandom::fill(&mut random)
            .map(|()| hex::encode(random))
            .unwrap_or_default();
        Arc::new(Self {
            identity,
            state: Mutex::new(State::default()),
        })
    }
    pub(crate) fn begin(self: &Arc<Self>, epoch: u64) -> Result<MutationPermit, String> {
        if self.identity.is_empty() {
            return Err("session mutation identity is unavailable".into());
        }
        let mut state = self.state.lock();
        let id = advance(&mut state)?;
        state.pending.insert(
            id,
            Scope {
                epoch,
                ..Scope::default()
            },
        );
        Ok(MutationPermit {
            ledger: Arc::clone(self),
            id,
            confirmed: None,
            cancellation: None,
            view_only: false,
        })
    }
    pub(crate) fn summary(&self) -> Summary {
        let state = self.state.lock();
        Summary {
            daemon_instance_id: self.identity.clone(),
            mutation_revision: state.revision,
            unsettled_mutations: state.pending.len() as u64,
            uncertain_since_revision: state.uncertain,
        }
    }
}
fn uncertain(state: &mut State, revision: u64) {
    state.uncertain = Some(state.uncertain.map_or(revision, |old| old.min(revision)));
}
fn advance(state: &mut State) -> Result<u64, String> {
    match state.revision.checked_add(1) {
        Some(next) => {
            state.revision = next;
            Ok(next)
        }
        None => {
            uncertain(state, u64::MAX);
            Err("session mutation revision exhausted".into())
        }
    }
}

/// The non-clone permit belongs to queued/in-flight work, never its waiting RPC.
#[must_use = "retain mutation accounting until actual work and cleanup finish"]
pub(crate) struct MutationPermit {
    ledger: Arc<Ledger>,
    id: u64,
    confirmed: Option<Option<u64>>,
    cancellation: Option<(Arc<AtomicBool>, Instant)>,
    view_only: bool,
}
impl MutationPermit {
    pub(crate) fn with_cancellation(mut self, flag: Arc<AtomicBool>, deadline: Instant) -> Self {
        self.cancellation = Some((flag, deadline));
        self
    }
    /// For a write that only changes what the console displays. It is still
    /// counted, but an unconfirmed attempt leaves no session state in doubt.
    pub(crate) fn view_only(mut self) -> Self {
        self.view_only = true;
        self
    }
    pub(crate) fn context(&self) -> MutationContext {
        MutationContext {
            ledger: Arc::clone(&self.ledger),
            id: self.id,
        }
    }
    /// Call only after the whole owning operation publishes verified readback
    /// and ownership. This confirms this scope, never earlier uncertainty.
    pub(crate) fn confirm(&mut self) {
        let state = self.ledger.state.lock();
        if let Some(scope) = state.pending.get(&self.id) {
            if !scope.failed_write {
                self.confirmed = Some(scope.last_attempt);
            }
        }
    }
}
impl Drop for MutationPermit {
    fn drop(&mut self) {
        let mut state = self.ledger.state.lock();
        let Some(scope) = state.pending.remove(&self.id) else {
            return;
        };
        let cancelled = self.cancellation.as_ref().is_some_and(|(flag, deadline)| {
            flag.load(Ordering::Acquire) || Instant::now() >= *deadline
        });
        if let Some(first) = scope.first_attempt.filter(|_| !self.view_only) {
            if scope.failed_write || cancelled || self.confirmed != Some(scope.last_attempt) {
                uncertain(&mut state, first);
            }
        }
        // Even rejected/no-op settlement changes the stable activity token;
        // it creates no hardware uncertainty without an actual SET attempt.
        let _ = advance(&mut state);
    }
}

/// IO-only capability. Clones do not keep the mutation unsettled after its
/// permit drops; using a retired capability refuses before hardware access.
#[derive(Clone)]
pub(crate) struct MutationContext {
    ledger: Arc<Ledger>,
    id: u64,
}
impl MutationContext {
    pub(crate) fn before_set(&self, epoch: u64) -> Result<(), String> {
        let mut state = self.ledger.state.lock();
        let scope = state
            .pending
            .get(&self.id)
            .ok_or("session mutation scope already settled")?;
        if epoch == 0 || scope.epoch != epoch {
            return Err("session mutation epoch mismatch".into());
        }
        let revision = advance(&mut state)?;
        let scope = state
            .pending
            .get_mut(&self.id)
            .expect("scope checked under same lock");
        scope.first_attempt.get_or_insert(revision);
        scope.last_attempt = Some(revision);
        Ok(())
    }
    pub(crate) fn after_set(&self, complete_write: bool) {
        if !complete_write {
            if let Some(scope) = self.ledger.state.lock().pending.get_mut(&self.id) {
                scope.failed_write = true;
            }
        }
    }
}

#[cfg(test)]
mod tests;
