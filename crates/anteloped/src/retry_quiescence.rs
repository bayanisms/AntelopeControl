//! Admission barrier for an explicit, idle-only process replacement.
//! A committed barrier never reopens in this process. It sends no device I/O.
use ac_ipc::retry_quiescence::{validate_nonce, Phase, Reply, Token, PREPARED_TTL_MS};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub enum AdmissionKind {
    OwnerJob,
    HostLifetime,
    ConnectionAttempt,
}
impl AdmissionKind {
    fn index(self) -> usize {
        match self {
            Self::OwnerJob => 0,
            Self::HostLifetime => 1,
            Self::ConnectionAttempt => 2,
        }
    }
}

#[derive(Clone)]
struct Entry {
    token: Token,
    deadline: Instant,
}
enum Reservation {
    Open,
    Checking(Token),
    Prepared(Entry),
    Committed(Entry),
}
#[derive(Clone)]
struct CloseEntry {
    token: ac_ipc::close_quiescence::Token,
    observation: ac_ipc::session_activity::Observation,
    connection_count: usize,
    deadline: Instant,
}
enum CloseReservation {
    Open,
    Checking(ac_ipc::close_quiescence::Token),
    Prepared(CloseEntry),
    Committed(CloseEntry),
}
struct State {
    close: CloseReservation,
    close_last: Option<(
        ac_ipc::close_quiescence::Token,
        Phase,
        Option<ac_ipc::session_activity::Observation>,
    )>,
    reservation: Reservation,
    counters: [usize; 3],
    connection_revision: u64,
    last: Option<(Token, Phase)>,
}
pub struct AdmissionGate {
    state: Mutex<State>,
    instance: Option<String>,
    process_id: u32,
}
impl std::fmt::Debug for AdmissionGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionGate")
            .field("process_id", &self.process_id)
            .finish_non_exhaustive()
    }
}

/// Non-clone ownership follows the actual queued job or autonomous worker.
#[derive(Debug)]
#[must_use = "keep admission until the actual work and cleanup have finished"]
pub struct AdmissionPermit {
    gate: Arc<AdmissionGate>,
    kind: AdmissionKind,
}
impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock();
        let count = &mut state.counters[self.kind.index()];
        debug_assert!(*count > 0);
        *count = count.saturating_sub(1);
    }
}

struct Rollback {
    gate: Arc<AdmissionGate>,
    token: Token,
    armed: bool,
}
impl Drop for Rollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.gate.state.lock();
        let same = match &state.reservation {
            Reservation::Checking(token) => token == &self.token,
            Reservation::Prepared(entry) => entry.token == self.token,
            _ => false,
        };
        if same {
            state.last = Some((self.token.clone(), Phase::Aborted));
            state.reservation = Reservation::Open;
        }
    }
}

fn nonce() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| format!("Retry-quiescence randomness unavailable: {e}"))?;
    Ok(hex::encode(bytes))
}

impl AdmissionGate {
    pub fn new() -> Arc<Self> {
        Self::with_identity(nonce().ok(), std::process::id())
    }
    fn with_identity(instance: Option<String>, process_id: u32) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                reservation: Reservation::Open,
                close: CloseReservation::Open,
                close_last: None,
                counters: [0; 3],
                connection_revision: 0,
                last: None,
            }),
            instance,
            process_id,
        })
    }
    fn expire(state: &mut State, now: Instant) {
        if let Reservation::Prepared(entry) = &state.reservation {
            if now >= entry.deadline {
                state.last = Some((entry.token.clone(), Phase::Expired));
                state.reservation = Reservation::Open;
            }
        }
        if let CloseReservation::Prepared(entry) = &state.close {
            if now >= entry.deadline {
                state.close_last = Some((
                    entry.token.clone(),
                    Phase::Expired,
                    Some(entry.observation.clone()),
                ));
                state.close = CloseReservation::Open;
            }
        }
    }
    fn reply(&self, phase: Phase, token: Option<Token>) -> Reply {
        Reply {
            phase,
            token,
            process_id: self.process_id,
            device_epoch: 0,
            connected: false,
        }
    }
    /// Live permits of one kind, so tests can wait for a racing worker's admission.
    #[cfg(test)]
    pub(crate) fn admitted(&self, kind: AdmissionKind) -> usize {
        self.state.lock().counters[kind.index()]
    }
    pub fn try_admit(self: &Arc<Self>, kind: AdmissionKind) -> Result<AdmissionPermit, String> {
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        if !matches!(state.reservation, Reservation::Open)
            || !matches!(state.close, CloseReservation::Open)
        {
            return Err(
                "Connection replacement is reserved; no new device or AFX2DAW work admitted".into(),
            );
        }
        let index = kind.index();
        let count = state.counters[index]
            .checked_add(1)
            .ok_or("Device admission count exhausted")?;
        if matches!(kind, AdmissionKind::ConnectionAttempt) {
            state.connection_revision = state
                .connection_revision
                .checked_add(1)
                .ok_or("Connection admission revision exhausted")?;
        }
        state.counters[index] = count;
        Ok(AdmissionPermit {
            gate: Arc::clone(self),
            kind,
        })
    }
    /// Caller already validated an actual current disconnect under its core
    /// generation locks. Abort a nonterminal close proof and acquire cleanup
    /// exclusion atomically; there is no reopened gap for another Begin.
    pub(crate) fn admit_connection_cleanup(
        self: &Arc<Self>,
    ) -> Result<Option<AdmissionPermit>, String> {
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        if !matches!(state.reservation, Reservation::Open)
            || matches!(state.close, CloseReservation::Committed(_))
        {
            return Ok(None);
        }
        let count = state.counters[0]
            .checked_add(1)
            .ok_or("Device admission count exhausted")?;
        let aborted = match &state.close {
            CloseReservation::Checking(token) => Some((token.clone(), Phase::Aborted, None)),
            CloseReservation::Prepared(entry) => Some((
                entry.token.clone(),
                Phase::Aborted,
                Some(entry.observation.clone()),
            )),
            CloseReservation::Open => None,
            CloseReservation::Committed(_) => unreachable!(),
        };
        if let Some(aborted) = aborted {
            state.close_last = Some(aborted);
            state.close = CloseReservation::Open;
        }
        state.counters[0] = count;
        Ok(Some(AdmissionPermit {
            gate: Arc::clone(self),
            kind: AdmissionKind::OwnerJob,
        }))
    }
    pub(crate) fn try_admit_read_batch(
        self: &Arc<Self>,
    ) -> Result<Option<AdmissionPermit>, String> {
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        if !matches!(state.reservation, Reservation::Open)
            || !matches!(state.close, CloseReservation::Open)
        {
            return Ok(None);
        }
        state.counters[AdmissionKind::OwnerJob.index()] = state.counters
            [AdmissionKind::OwnerJob.index()]
        .checked_add(1)
        .ok_or("Device admission count exhausted")?;
        Ok(Some(AdmissionPermit {
            gate: Arc::clone(self),
            kind: AdmissionKind::OwnerJob,
        }))
    }
    pub fn begin(
        self: &Arc<Self>,
        request_id: &str,
        expected_epoch: u64,
        inspect_idle: impl FnOnce() -> Result<(), String>,
    ) -> Result<Reply, String> {
        validate_nonce(request_id)?;
        if expected_epoch != 0 {
            return Err("Retry quiescence requires a disconnected zero epoch".into());
        }
        let instance = self
            .instance
            .clone()
            .ok_or("Daemon boot identity is unavailable; existing process preserved")?;
        let reservation_id = nonce()?;
        let token = {
            let mut state = self.state.lock();
            Self::expire(&mut state, Instant::now());
            if !matches!(state.close, CloseReservation::Open) {
                return Err("A close-purpose reservation already owns admission".into());
            }
            match &state.reservation {
                Reservation::Prepared(entry) if entry.token.request_id == request_id => {
                    return Ok(self.reply(Phase::Prepared, Some(entry.token.clone())))
                }
                Reservation::Committed(entry) if entry.token.request_id == request_id => {
                    return Ok(self.reply(Phase::Committed, Some(entry.token.clone())))
                }
                Reservation::Open => {}
                _ => {
                    return Err(
                        "Retry quiescence is already reserved by another active check".into(),
                    )
                }
            }
            if let Some((token, phase)) = &state.last {
                if token.request_id == request_id {
                    return Ok(self.reply(*phase, Some(token.clone())));
                }
            }
            if state.counters.iter().any(|n| *n != 0) {
                return Err("Retry quiescence busy: device jobs, host work or a connection attempt remain active".into());
            }
            let token = Token {
                daemon_instance_id: instance,
                request_id: request_id.into(),
                reservation_id,
                owner_connection_revision: state.connection_revision,
            };
            state.reservation = Reservation::Checking(token.clone());
            token
        };
        // No gate mutex is held while inspecting core/channel/host locks.
        let mut rollback = Rollback {
            gate: Arc::clone(self),
            token: token.clone(),
            armed: true,
        };
        inspect_idle()?;
        let mut state = self.state.lock();
        if !matches!(&state.reservation, Reservation::Checking(current) if current == &token)
            || state.counters.iter().any(|n| *n != 0)
            || state.connection_revision != token.owner_connection_revision
        {
            return Err("Retry quiescence changed during idle inspection".into());
        }
        state.reservation = Reservation::Prepared(Entry {
            token: token.clone(),
            deadline: Instant::now() + Duration::from_millis(PREPARED_TTL_MS),
        });
        rollback.armed = false;
        Ok(self.reply(Phase::Prepared, Some(token)))
    }
    pub fn status(&self, request_id: &str) -> Result<Reply, String> {
        validate_nonce(request_id)?;
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        match &state.reservation {
            Reservation::Prepared(entry) if entry.token.request_id == request_id => {
                return Ok(self.reply(Phase::Prepared, Some(entry.token.clone())))
            }
            Reservation::Committed(entry) if entry.token.request_id == request_id => {
                return Ok(self.reply(Phase::Committed, Some(entry.token.clone())))
            }
            Reservation::Checking(token) if token.request_id == request_id => {
                return Err("Retry quiescence inspection is still running".into())
            }
            _ => {}
        }
        if let Some((token, phase)) = &state.last {
            if token.request_id == request_id {
                return Ok(self.reply(*phase, Some(token.clone())));
            }
        }
        Ok(self.reply(Phase::Absent, None))
    }
    pub fn abort(&self, token: &Token) -> Result<Reply, String> {
        token.validate()?;
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        match &state.reservation {
            Reservation::Prepared(entry) if entry.token == *token => {
                state.last = Some((token.clone(), Phase::Aborted));
                state.reservation = Reservation::Open;
                Ok(self.reply(Phase::Aborted, Some(token.clone())))
            }
            Reservation::Committed(entry) if entry.token == *token => {
                Err("Committed retry quiescence cannot be reopened".into())
            }
            _ if state.last.as_ref().is_some_and(|(last, _)| last == token) => {
                Ok(self.reply(state.last.as_ref().unwrap().1, Some(token.clone())))
            }
            _ => Err("Stale or different retry-quiescence token".into()),
        }
    }
    pub fn commit(
        self: &Arc<Self>,
        token: &Token,
        inspect_idle: impl FnOnce() -> Result<(), String>,
    ) -> Result<Reply, String> {
        token.validate()?;
        {
            let mut state = self.state.lock();
            Self::expire(&mut state, Instant::now());
            match &state.reservation {
                Reservation::Committed(entry) if entry.token == *token => {
                    return Ok(self.reply(Phase::Committed, Some(token.clone())))
                }
                Reservation::Prepared(entry) if entry.token == *token => {}
                _ => {
                    return Err(
                        "Retry-quiescence token expired, changed or was never prepared".into(),
                    )
                }
            }
        }
        let mut rollback = Rollback {
            gate: Arc::clone(self),
            token: token.clone(),
            armed: true,
        };
        inspect_idle()?;
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        match &state.reservation {
            Reservation::Committed(entry) if entry.token == *token => {}
            Reservation::Prepared(entry)
                if entry.token == *token
                    && state.counters.iter().all(|n| *n == 0)
                    && state.connection_revision == token.owner_connection_revision =>
            {
                state.reservation = Reservation::Committed(entry.clone());
            }
            _ => return Err("Retry quiescence expired or changed before commit".into()),
        }
        rollback.armed = false;
        Ok(self.reply(Phase::Committed, Some(token.clone())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn gate() -> Arc<AdmissionGate> {
        AdmissionGate::with_identity(Some("1".repeat(32)), 123)
    }
    fn prepare(gate: &Arc<AdmissionGate>) -> Token {
        gate.begin(&"2".repeat(32), 0, || Ok(()))
            .unwrap()
            .token
            .unwrap()
    }
    fn expire(gate: &AdmissionGate) {
        if let Reservation::Prepared(entry) = &mut gate.state.lock().reservation {
            entry.deadline = Instant::now();
        }
    }
    #[test]
    fn committed_proof_is_idempotent_terminal_and_cannot_expire_or_abort() {
        let gate = gate();
        let token = prepare(&gate);
        assert_eq!(
            gate.begin(&token.request_id, 0, || panic!("idempotent"))
                .unwrap()
                .token,
            Some(token.clone())
        );
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_err());
        let reply = gate.commit(&token, || Ok(())).unwrap();
        reply.validate().unwrap();
        assert_eq!(reply.phase, Phase::Committed);
        assert_eq!(gate.commit(&token, || panic!("idempotent")).unwrap(), reply);
        expire(&gate);
        assert!(gate.abort(&token).is_err());
        assert_eq!(gate.status(&token.request_id).unwrap(), reply);
        for kind in [
            AdmissionKind::OwnerJob,
            AdmissionKind::HostLifetime,
            AdmissionKind::ConnectionAttempt,
        ] {
            assert!(gate.try_admit(kind).is_err());
        }
    }
    #[test]
    fn prepared_expiry_reopens_admission_but_invalidates_old_commit() {
        let gate = gate();
        let token = prepare(&gate);
        expire(&gate);
        let permit = gate.try_admit(AdmissionKind::ConnectionAttempt).unwrap();
        assert_eq!(
            gate.status(&token.request_id).unwrap().phase,
            Phase::Expired
        );
        assert!(gate.commit(&token, || Ok(())).is_err());
        drop(permit);
        assert_eq!(
            gate.begin(&token.request_id, 0, || panic!("expired request reused"))
                .unwrap()
                .phase,
            Phase::Expired
        );
        let next = gate
            .begin(&"3".repeat(32), 0, || Ok(()))
            .unwrap()
            .token
            .unwrap();
        assert_eq!(
            next.owner_connection_revision,
            token.owner_connection_revision + 1
        );
    }
    #[test]
    fn busy_work_is_preserved_and_each_nonclone_permit_blocks_begin_until_drop() {
        let gate = gate();
        for kind in [
            AdmissionKind::OwnerJob,
            AdmissionKind::HostLifetime,
            AdmissionKind::ConnectionAttempt,
        ] {
            let permit = gate.try_admit(kind).unwrap();
            assert!(gate
                .begin(&"2".repeat(32), 0, || panic!("must not inspect busy work"))
                .is_err());
            drop(permit);
        }
        let token = prepare(&gate);
        assert_eq!(gate.abort(&token).unwrap().phase, Phase::Aborted);
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
    }
    #[test]
    fn inspection_error_and_unwind_roll_back_without_a_leaked_barrier() {
        let gate = gate();
        assert!(gate
            .begin(&"2".repeat(32), 0, || Err("busy lease".into()))
            .is_err());
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            gate.begin(&"3".repeat(32), 0, || panic!("inspection failed"))
        }));
        assert!(result.is_err());
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
        let token = gate
            .begin(&"4".repeat(32), 0, || Ok(()))
            .unwrap()
            .token
            .unwrap();
        assert!(gate.commit(&token, || Err("scope changed".into())).is_err());
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
    }
    #[test]
    fn stale_foreign_boot_and_changed_scope_tokens_never_commit_or_release_another_attempt() {
        let gate = gate();
        let token = prepare(&gate);
        let mut wrong = token.clone();
        wrong.daemon_instance_id = "f".repeat(32);
        assert!(gate.commit(&wrong, || Ok(())).is_err());
        assert!(gate.abort(&wrong).is_err());
        assert!(gate.begin(&"a".repeat(32), 0, || Ok(())).is_err());
        assert_eq!(
            gate.status(&token.request_id).unwrap().phase,
            Phase::Prepared
        );
        assert!(gate.begin(&"a".repeat(32), 1, || Ok(())).is_err());
    }
    #[test]
    fn missing_boot_entropy_fails_closed_without_disabling_normal_admission() {
        let gate = AdmissionGate::with_identity(None, 123);
        assert!(gate.begin(&"2".repeat(32), 0, || Ok(())).is_err());
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
    }
    #[test]
    fn admission_and_prepare_have_one_winner_under_contention() {
        for _ in 0..20 {
            let gate = gate();
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let first = Arc::clone(&gate);
            let start = Arc::clone(&barrier);
            let job = std::thread::spawn(move || {
                start.wait();
                first.try_admit(AdmissionKind::OwnerJob)
            });
            let second = Arc::clone(&gate);
            let start = Arc::clone(&barrier);
            let begin = std::thread::spawn(move || {
                start.wait();
                second.begin(&"2".repeat(32), 0, || Ok(()))
            });
            barrier.wait();
            let permit = job.join().unwrap();
            let result = begin.join().unwrap();
            assert_ne!(permit.is_ok(), result.is_ok());
        }
    }
    #[test]
    fn commit_rechecks_expiry_after_the_unlocked_idle_callback() {
        let gate = gate();
        let token = prepare(&gate);
        assert!(gate
            .commit(&token, || {
                expire(&gate);
                Ok(())
            })
            .is_err());
        assert!(gate.try_admit(AdmissionKind::OwnerJob).is_ok());
    }
}

struct CloseRollback {
    gate: Arc<AdmissionGate>,
    token: ac_ipc::close_quiescence::Token,
    armed: bool,
}
impl Drop for CloseRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.gate.state.lock();
        let observation = match &state.close {
            CloseReservation::Checking(token) if token == &self.token => None,
            CloseReservation::Prepared(entry) if entry.token == self.token => {
                Some(entry.observation.clone())
            }
            _ => return,
        };
        state.close_last = Some((self.token.clone(), Phase::Aborted, observation));
        state.close = CloseReservation::Open;
    }
}
impl AdmissionGate {
    fn close_reply(
        &self,
        phase: Phase,
        token: Option<ac_ipc::close_quiescence::Token>,
        observation: Option<ac_ipc::session_activity::Observation>,
    ) -> ac_ipc::close_quiescence::Reply {
        ac_ipc::close_quiescence::Reply {
            phase,
            token,
            observation,
            process_id: self.process_id,
        }
    }
    fn close_entry_reply(
        &self,
        phase: Phase,
        entry: &CloseEntry,
    ) -> ac_ipc::close_quiescence::Reply {
        self.close_reply(
            phase,
            Some(entry.token.clone()),
            Some(entry.observation.clone()),
        )
    }
    pub(crate) fn close_begin(
        self: &Arc<Self>,
        request_id: &str,
        expected: &ac_ipc::close_quiescence::Scope,
        inspect: impl FnOnce() -> Result<ac_ipc::session_activity::Observation, String>,
    ) -> Result<ac_ipc::close_quiescence::Reply, String> {
        use ac_ipc::close_quiescence::Token as CloseToken;
        validate_nonce(request_id)?;
        expected.validate()?;
        if expected.activity.unsettled_mutations != 0 {
            return Err("Close quiescence busy: mutations remain unsettled".into());
        }
        let reservation_id = nonce()?;
        let (token, connection_count) = {
            let mut state = self.state.lock();
            Self::expire(&mut state, Instant::now());
            if !matches!(state.reservation, Reservation::Open) {
                return Err("Retry-purpose reservation already owns admission".into());
            }
            match &state.close {
                CloseReservation::Prepared(entry)
                    if entry.token.request_id == request_id && entry.token.scope == *expected =>
                {
                    return Ok(self.close_entry_reply(Phase::Prepared, entry))
                }
                CloseReservation::Committed(entry)
                    if entry.token.request_id == request_id && entry.token.scope == *expected =>
                {
                    return Ok(self.close_entry_reply(Phase::Committed, entry))
                }
                CloseReservation::Open => {}
                _ => {
                    return Err("Close quiescence already reserved or request scope changed".into())
                }
            }
            if let Some((token, phase, observation)) = &state.close_last {
                if token.request_id == request_id {
                    if token.scope != *expected {
                        return Err("Close request correlation scope changed".into());
                    }
                    return Ok(self.close_reply(*phase, Some(token.clone()), observation.clone()));
                }
            }
            if state.counters[0] != 0 || state.counters[1] != 0 {
                return Err(
                    "Close quiescence busy: owner jobs or host lifetime remain active".into(),
                );
            }
            if !expected.connected && state.counters[2] != 0 {
                return Err(
                    "Close quiescence busy: offline connection opening or cleanup remains active"
                        .into(),
                );
            }
            let token = CloseToken {
                request_id: request_id.into(),
                reservation_id,
                owner_connection_revision: state.connection_revision,
                scope: expected.clone(),
            };
            token.validate()?;
            let count = state.counters[2];
            state.close = CloseReservation::Checking(token.clone());
            (token, count)
        };
        let mut rollback = CloseRollback {
            gate: Arc::clone(self),
            token: token.clone(),
            armed: true,
        };
        let observation = inspect()?;
        if !expected.matches(&observation) {
            return Err("Close scope changed during frozen observation".into());
        }
        let mut state = self.state.lock();
        if !matches!(&state.close, CloseReservation::Checking(current) if current == &token)
            || state.counters[0] != 0
            || state.counters[1] != 0
            || state.counters[2] != connection_count
            || state.connection_revision != token.owner_connection_revision
        {
            return Err("Close ownership or connection changed during inspection".into());
        }
        let entry = CloseEntry {
            token,
            observation,
            connection_count,
            deadline: Instant::now() + Duration::from_millis(PREPARED_TTL_MS),
        };
        let reply = self.close_entry_reply(Phase::Prepared, &entry);
        state.close = CloseReservation::Prepared(entry);
        rollback.armed = false;
        Ok(reply)
    }
    pub(crate) fn close_status(
        &self,
        request_id: &str,
    ) -> Result<ac_ipc::close_quiescence::Reply, String> {
        validate_nonce(request_id)?;
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        match &state.close {
            CloseReservation::Prepared(entry) if entry.token.request_id == request_id => {
                return Ok(self.close_entry_reply(Phase::Prepared, entry))
            }
            CloseReservation::Committed(entry) if entry.token.request_id == request_id => {
                return Ok(self.close_entry_reply(Phase::Committed, entry))
            }
            CloseReservation::Checking(token) if token.request_id == request_id => {
                return Err("Close inspection is still running".into())
            }
            _ => {}
        }
        if let Some((token, phase, observation)) = &state.close_last {
            if token.request_id == request_id {
                return Ok(self.close_reply(*phase, Some(token.clone()), observation.clone()));
            }
        }
        Ok(self.close_reply(Phase::Absent, None, None))
    }
    pub(crate) fn close_abort(
        &self,
        token: &ac_ipc::close_quiescence::Token,
    ) -> Result<ac_ipc::close_quiescence::Reply, String> {
        token.validate()?;
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        match &state.close {
            CloseReservation::Prepared(entry) if entry.token == *token => {
                let reply = self.close_entry_reply(Phase::Aborted, entry);
                state.close_last = Some((token.clone(), Phase::Aborted, reply.observation.clone()));
                state.close = CloseReservation::Open;
                Ok(reply)
            }
            CloseReservation::Committed(entry) if entry.token == *token => {
                Err("Committed close reservation cannot be reopened".into())
            }
            _ => {
                if let Some((last, phase, observation)) = &state.close_last {
                    if last == token {
                        return Ok(self.close_reply(
                            *phase,
                            Some(token.clone()),
                            observation.clone(),
                        ));
                    }
                }
                Err("Stale or foreign close reservation token".into())
            }
        }
    }
    pub(crate) fn close_commit(
        self: &Arc<Self>,
        token: &ac_ipc::close_quiescence::Token,
        inspect: impl FnOnce() -> Result<ac_ipc::session_activity::Observation, String>,
    ) -> Result<ac_ipc::close_quiescence::Reply, String> {
        token.validate()?;
        {
            let mut state = self.state.lock();
            Self::expire(&mut state, Instant::now());
            match &state.close {
                CloseReservation::Committed(entry) if entry.token == *token => {
                    return Ok(self.close_entry_reply(Phase::Committed, entry))
                }
                CloseReservation::Prepared(entry) if entry.token == *token => {}
                _ => return Err("Close token expired, changed or was never prepared".into()),
            }
        }
        let mut rollback = CloseRollback {
            gate: Arc::clone(self),
            token: token.clone(),
            armed: true,
        };
        let observation = inspect()?;
        if !token.scope.matches(&observation) {
            return Err("Close scope changed before commit".into());
        }
        let mut state = self.state.lock();
        Self::expire(&mut state, Instant::now());
        let entry = match &state.close {
            CloseReservation::Committed(entry) if entry.token == *token => entry.clone(),
            CloseReservation::Prepared(entry)
                if entry.token == *token
                    && state.counters[0] == 0
                    && state.counters[1] == 0
                    && state.counters[2] == entry.connection_count
                    && state.connection_revision == token.owner_connection_revision =>
            {
                entry.clone()
            }
            _ => return Err("Close expired or ownership/connection changed before commit".into()),
        };
        let reply = self.close_entry_reply(Phase::Committed, &entry);
        state.close = CloseReservation::Committed(entry);
        rollback.armed = false;
        Ok(reply)
    }
}

#[cfg(test)]
mod close_tests;
