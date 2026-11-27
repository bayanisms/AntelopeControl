use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

/// Monotonic identifier assigned when an operation is accepted.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct OperationId(u64);

impl OperationId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Generation of the physical device connection used by an operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceEpoch(u64);

impl DeviceEpoch {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Observable lifecycle of one scheduled operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleStage {
    Accepted,
    Encoded,
    Transmitted,
    Acknowledged,
    ReadbackConfirmed,
    StateCommitted,
    Failed,
}

/// Stage at which an operation failure was detected.
pub type FailureStage = LifecycleStage;

/// The response class is part of response correlation; an ACK cannot satisfy readback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseKind {
    Acknowledgement,
    Readback,
}

/// Identity used to correlate a response to one operation and one device connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponseIdentity {
    pub operation_id: OperationId,
    pub device_epoch: DeviceEpoch,
    pub command: String,
    pub kind: ResponseKind,
}

impl ResponseIdentity {
    /// Creates a request identity template. The scheduler fills operation and epoch.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            operation_id: OperationId(0),
            device_epoch: DeviceEpoch(0),
            command: command.into(),
            kind: ResponseKind::Acknowledgement,
        }
    }

    fn for_operation(
        &self,
        operation_id: OperationId,
        epoch: DeviceEpoch,
        kind: ResponseKind,
    ) -> Self {
        Self {
            operation_id,
            device_epoch: epoch,
            command: self.command.clone(),
            kind,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    pub identity: ResponseIdentity,
    pub payload: Vec<u8>,
}

impl Response {
    pub fn new(identity: ResponseIdentity, payload: Vec<u8>) -> Self {
        Self { identity, payload }
    }
}

/// Operation input. It deliberately contains no device handle or transport type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationRequest {
    pub command: String,
    pub payload: Vec<u8>,
    pub expected_response: ResponseIdentity,
    expected_ack_payload: Option<Vec<u8>>,
    expected_readback_payload: Option<Vec<u8>>,
}

impl OperationRequest {
    pub fn new(
        command: impl Into<String>,
        payload: Vec<u8>,
        expected_response: ResponseIdentity,
    ) -> Self {
        Self {
            command: command.into(),
            payload,
            expected_response,
            expected_ack_payload: None,
            expected_readback_payload: None,
        }
    }

    pub fn expect_ack_payload(mut self, payload: Vec<u8>) -> Self {
        self.expected_ack_payload = Some(payload);
        self
    }

    pub fn expect_readback_payload(mut self, payload: Vec<u8>) -> Self {
        self.expected_readback_payload = Some(payload);
        self
    }
}

/// Operation as accepted by the scheduler and passed to the fake IO boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScheduledOperation {
    pub id: OperationId,
    pub device_epoch: DeviceEpoch,
    pub request: OperationRequest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IoError {
    Disconnected,
    Timeout,
    ShortWrite { expected: usize, actual: usize },
    Malformed(String),
    Other(String),
}

impl fmt::Display for IoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => formatter.write_str("disconnected"),
            Self::Timeout => formatter.write_str("timeout"),
            Self::ShortWrite { expected, actual } => {
                write!(
                    formatter,
                    "short write: expected {expected}, wrote {actual}"
                )
            }
            Self::Malformed(detail) => write!(formatter, "malformed IO response: {detail}"),
            Self::Other(detail) => formatter.write_str(detail),
        }
    }
}

/// IO is intentionally a narrow injected boundary. No production device implementation exists.
pub trait SchedulerIo {
    fn encode(&mut self, operation: &ScheduledOperation) -> Result<Vec<u8>, IoError>;
    fn transmit(&mut self, expected: &ResponseIdentity, encoded: &[u8]) -> Result<usize, IoError>;
    fn receive_ack(
        &mut self,
        expected: &ResponseIdentity,
        timeout: Duration,
    ) -> Result<Option<Response>, IoError>;
    fn readback(
        &mut self,
        expected: &ResponseIdentity,
        timeout: Duration,
    ) -> Result<Option<Response>, IoError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FailureKind {
    StaleOperation {
        operation_epoch: DeviceEpoch,
        current_epoch: DeviceEpoch,
    },
    StaleResponse {
        expected: ResponseIdentity,
        actual: ResponseIdentity,
    },
    DuplicateResponse {
        expected: ResponseIdentity,
        actual: ResponseIdentity,
    },
    MissingResponse,
    Timeout,
    ShortWrite {
        expected: usize,
        actual: usize,
    },
    Disconnected,
    MalformedResponse {
        expected: ResponseIdentity,
        actual: Option<ResponseIdentity>,
        detail: String,
    },
    Encoding(String),
    Transport(String),
    RevisionOverflow {
        previous: ReadbackRevision,
    },
}

/// Structured failure: the stage completed before the failure was detected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    pub stage: FailureStage,
    pub kind: FailureKind,
}

/// A committed-state revision: how far along the authoritative readback stream this
/// connection has converged. Distinct from [`OperationId`] (which identifies submitted
/// work/responses) — a commit is not the same fact as "was accepted in order." Revision
/// is strictly increasing within a single device-connection generation and scoped by it;
/// the authoritative identity is the composite `(DeviceEpoch, ReadbackRevision)`, so the
/// same numeric revision may legitimately recur after a reconnect.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct ReadbackRevision(u64);

impl ReadbackRevision {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationOutcome {
    pub operation_id: OperationId,
    pub device_epoch: DeviceEpoch,
    pub stages: Vec<LifecycleStage>,
    result: Result<Vec<u8>, Failure>,
    readback_revision: Option<ReadbackRevision>,
}

impl OperationOutcome {
    pub fn committed_state(&self) -> Option<&[u8]> {
        self.result.as_ref().ok().map(Vec::as_slice)
    }

    pub fn failure(&self) -> Option<&Failure> {
        self.result.as_ref().err()
    }

    /// The committed-state revision assigned when this operation converged and committed, or
    /// `None` if it failed before commit. A failed or mismatching operation consumes no
    /// revision, so it never advances the next successful one either.
    pub fn readback_revision(&self) -> Option<ReadbackRevision> {
        self.readback_revision
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubmitError {
    QueueFull { capacity: usize },
    Disconnected,
}

/// Bounded, synchronous, single-flight scheduler. It has no HID/device integration.
pub struct Scheduler<I> {
    io: I,
    capacity: usize,
    current_epoch: DeviceEpoch,
    connected: bool,
    next_operation_id: u64,
    /// Last committed readback revision for the CURRENT device-connection generation.
    /// Strictly increasing within a generation; reset on reconnect.
    last_committed_revision: u64,
    pending: VecDeque<ScheduledOperation>,
}

impl<I> Scheduler<I> {
    pub fn new(io: I, capacity: usize, device_epoch: DeviceEpoch) -> Self {
        Self {
            io,
            capacity,
            current_epoch: device_epoch,
            connected: true,
            next_operation_id: 1,
            last_committed_revision: 0,
            pending: VecDeque::new(),
        }
    }

    pub const fn device_epoch(&self) -> DeviceEpoch {
        self.current_epoch
    }

    /// Access the underlying IO backend for configuration (e.g., setting fake policies).
    pub fn io_mut(&mut self) -> &mut I {
        &mut self.io
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn submit(&mut self, request: OperationRequest) -> Result<OperationId, SubmitError> {
        if !self.connected {
            return Err(SubmitError::Disconnected);
        }
        if self.pending.len() >= self.capacity {
            return Err(SubmitError::QueueFull {
                capacity: self.capacity,
            });
        }
        let id = OperationId(self.next_operation_id);
        self.next_operation_id = self.next_operation_id.saturating_add(1);
        self.pending.push_back(ScheduledOperation {
            id,
            device_epoch: self.current_epoch,
            request,
        });
        Ok(id)
    }

    pub fn disconnect(&mut self) {
        self.connected = false;
    }

    pub fn reconnect(&mut self) {
        self.current_epoch = self.current_epoch.next();
        // A fresh device connection starts its own authoritative stream: committed revisions
        // are scoped to the epoch, so this generation's counter restarts from zero. The
        // composite (DeviceEpoch, ReadbackRevision) stays unique across generations.
        self.last_committed_revision = 0;
        self.connected = true;
    }
}

impl<I: SchedulerIo> Scheduler<I> {
    pub fn run_next(&mut self, timeout: Duration) -> Option<OperationOutcome> {
        let operation = self.pending.pop_front()?;
        let mut stages = vec![LifecycleStage::Accepted];

        if operation.device_epoch != self.current_epoch {
            let operation_epoch = operation.device_epoch;
            return Some(failed(
                operation,
                stages,
                LifecycleStage::Accepted,
                FailureKind::StaleOperation {
                    operation_epoch,
                    current_epoch: self.current_epoch,
                },
            ));
        }
        if !self.connected {
            return Some(failed(
                operation,
                stages,
                LifecycleStage::Accepted,
                FailureKind::Disconnected,
            ));
        }

        let encoded = match self.io.encode(&operation) {
            Ok(encoded) if encoded.is_empty() => {
                let expected = operation.request.expected_response.for_operation(
                    operation.id,
                    operation.device_epoch,
                    ResponseKind::Acknowledgement,
                );
                return Some(failed(
                    operation,
                    stages,
                    LifecycleStage::Accepted,
                    FailureKind::MalformedResponse {
                        expected,
                        actual: None,
                        detail: "encoder returned an empty packet".into(),
                    },
                ));
            }
            Ok(encoded) => encoded,
            Err(error) => {
                return Some(failed_io(
                    operation,
                    stages,
                    LifecycleStage::Accepted,
                    error,
                ))
            }
        };
        stages.push(LifecycleStage::Encoded);

        let expected_ack = operation.request.expected_response.for_operation(
            operation.id,
            operation.device_epoch,
            ResponseKind::Acknowledgement,
        );
        let expected_readback = operation.request.expected_response.for_operation(
            operation.id,
            operation.device_epoch,
            ResponseKind::Readback,
        );
        let written = match self.io.transmit(&expected_ack, &encoded) {
            Ok(written) => written,
            Err(error) => {
                return Some(failed_io(operation, stages, LifecycleStage::Encoded, error))
            }
        };
        if written != encoded.len() {
            return Some(failed(
                operation,
                stages,
                LifecycleStage::Encoded,
                FailureKind::ShortWrite {
                    expected: encoded.len(),
                    actual: written,
                },
            ));
        }
        stages.push(LifecycleStage::Transmitted);

        let ack = match self.io.receive_ack(&expected_ack, timeout) {
            Ok(Some(response)) => response,
            Ok(None) => {
                return Some(failed(
                    operation,
                    stages,
                    LifecycleStage::Transmitted,
                    FailureKind::MissingResponse,
                ))
            }
            Err(error) => {
                return Some(failed_io(
                    operation,
                    stages,
                    LifecycleStage::Transmitted,
                    error,
                ))
            }
        };
        if let Some(failure) = validate_response(
            &expected_ack,
            &ack,
            operation.request.expected_ack_payload.as_deref(),
        ) {
            return Some(failed(
                operation,
                stages,
                LifecycleStage::Transmitted,
                failure,
            ));
        }
        stages.push(LifecycleStage::Acknowledged);

        let readback = match self.io.readback(&expected_readback, timeout) {
            Ok(Some(response)) => response,
            Ok(None) => {
                return Some(failed(
                    operation,
                    stages,
                    LifecycleStage::Acknowledged,
                    FailureKind::MissingResponse,
                ))
            }
            Err(error) => {
                return Some(failed_io(
                    operation,
                    stages,
                    LifecycleStage::Acknowledged,
                    error,
                ))
            }
        };
        if let Some(failure) = validate_response(
            &expected_readback,
            &readback,
            operation.request.expected_readback_payload.as_deref(),
        ) {
            return Some(failed(
                operation,
                stages,
                LifecycleStage::Acknowledged,
                failure,
            ));
        }
        stages.push(LifecycleStage::ReadbackConfirmed);

        // Allocate the committed-state revision only now that transmission, ACK validation, and
        // readback identity+payload have all passed. Failed or mismatching operations return
        // earlier via `failed`, so they consume no revision and never advance the next one.
        let revision = match self.last_committed_revision.checked_add(1) {
            Some(value) => ReadbackRevision(value),
            None => {
                return Some(failed(
                    operation,
                    stages,
                    LifecycleStage::ReadbackConfirmed,
                    FailureKind::RevisionOverflow {
                        previous: ReadbackRevision(self.last_committed_revision),
                    },
                ))
            }
        };
        self.last_committed_revision = revision.get();

        stages.push(LifecycleStage::StateCommitted);
        Some(OperationOutcome {
            operation_id: operation.id,
            device_epoch: operation.device_epoch,
            stages,
            result: Ok(readback.payload),
            readback_revision: Some(revision),
        })
    }
}

fn failed(
    operation: ScheduledOperation,
    mut stages: Vec<LifecycleStage>,
    stage: LifecycleStage,
    kind: FailureKind,
) -> OperationOutcome {
    stages.push(LifecycleStage::Failed);
    OperationOutcome {
        operation_id: operation.id,
        device_epoch: operation.device_epoch,
        stages,
        result: Err(Failure { stage, kind }),
        readback_revision: None,
    }
}

fn failed_io(
    operation: ScheduledOperation,
    stages: Vec<LifecycleStage>,
    stage: LifecycleStage,
    error: IoError,
) -> OperationOutcome {
    let kind = match error {
        IoError::Disconnected => FailureKind::Disconnected,
        IoError::Timeout => FailureKind::Timeout,
        IoError::ShortWrite { expected, actual } => FailureKind::ShortWrite { expected, actual },
        IoError::Malformed(detail) => FailureKind::MalformedResponse {
            expected: operation.request.expected_response.for_operation(
                operation.id,
                operation.device_epoch,
                ResponseKind::Acknowledgement,
            ),
            actual: None,
            detail,
        },
        IoError::Other(detail) => FailureKind::Transport(detail),
    };
    failed(operation, stages, stage, kind)
}

fn validate_response(
    expected: &ResponseIdentity,
    response: &Response,
    expected_payload: Option<&[u8]>,
) -> Option<FailureKind> {
    let actual = &response.identity;
    if actual == expected {
        if let Some(payload) = expected_payload {
            if response.payload != payload {
                return Some(FailureKind::MalformedResponse {
                    expected: expected.clone(),
                    actual: Some(actual.clone()),
                    detail: "response payload does not match the expected shape".into(),
                });
            }
        }
        return None;
    }
    if actual.device_epoch != expected.device_epoch {
        return Some(FailureKind::StaleResponse {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    if actual.operation_id < expected.operation_id || actual.kind != expected.kind {
        return Some(FailureKind::DuplicateResponse {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Some(FailureKind::MalformedResponse {
        expected: expected.clone(),
        actual: Some(actual.clone()),
        detail: "unexpected response identity".into(),
    })
}

/// A deterministic fake transport for scheduler tests. It never opens or writes a device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScriptedReply {
    ForExpected(Vec<u8>),
    Explicit(Response),
    Missing,
    Error(IoError),
}

pub struct ScriptedIo {
    encoded: Result<Vec<u8>, IoError>,
    transmit: Result<Option<usize>, IoError>,
    ack: ScriptedReply,
    readback: ScriptedReply,
}

impl ScriptedIo {
    pub fn successful(_identity: ResponseIdentity, encoded: Vec<u8>, readback: Vec<u8>) -> Self {
        Self {
            encoded: Ok(encoded),
            transmit: Ok(None),
            ack: ScriptedReply::ForExpected(Vec::new()),
            readback: ScriptedReply::ForExpected(readback),
        }
    }

    pub fn with_encoded_result(mut self, result: Result<Vec<u8>, IoError>) -> Self {
        self.encoded = result;
        self
    }

    pub fn with_transmit_result(mut self, result: Result<usize, IoError>) -> Self {
        self.transmit = result.map(Some);
        self
    }

    pub fn with_ack(mut self, reply: ScriptedReply) -> Self {
        self.ack = reply;
        self
    }

    pub fn with_readback(mut self, reply: ScriptedReply) -> Self {
        self.readback = reply;
        self
    }
}

impl SchedulerIo for ScriptedIo {
    fn encode(&mut self, _operation: &ScheduledOperation) -> Result<Vec<u8>, IoError> {
        self.encoded.clone()
    }

    fn transmit(&mut self, _expected: &ResponseIdentity, encoded: &[u8]) -> Result<usize, IoError> {
        match self.transmit {
            Ok(Some(written)) => Ok(written),
            Ok(None) => Ok(encoded.len()),
            Err(ref error) => Err(error.clone()),
        }
    }

    fn receive_ack(
        &mut self,
        expected: &ResponseIdentity,
        _timeout: Duration,
    ) -> Result<Option<Response>, IoError> {
        scripted_reply(&self.ack, expected)
    }

    fn readback(
        &mut self,
        expected: &ResponseIdentity,
        _timeout: Duration,
    ) -> Result<Option<Response>, IoError> {
        scripted_reply(&self.readback, expected)
    }
}

fn scripted_reply(
    reply: &ScriptedReply,
    expected: &ResponseIdentity,
) -> Result<Option<Response>, IoError> {
    match reply {
        ScriptedReply::ForExpected(payload) => {
            Ok(Some(Response::new(expected.clone(), payload.clone())))
        }
        ScriptedReply::Explicit(response) => Ok(Some(response.clone())),
        ScriptedReply::Missing => Ok(None),
        ScriptedReply::Error(error) => Err(error.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn accepts_transmits_acknowledges_readback_and_commits_one_operation() {
        let identity = ResponseIdentity::new("set_pre_gain");
        let io = ScriptedIo::successful(identity.clone(), vec![0x70, 0x01], vec![0x42]);
        let mut scheduler = Scheduler::new(io, 1, DeviceEpoch::new(7));
        let operation = scheduler
            .submit(OperationRequest::new("set_pre_gain", vec![0x01], identity))
            .expect("operation should be accepted");

        let outcome = scheduler
            .run_next(Duration::from_millis(10))
            .expect("accepted operation should run");

        assert_eq!(outcome.operation_id, operation);
        assert_eq!(
            outcome.stages,
            vec![
                LifecycleStage::Accepted,
                LifecycleStage::Encoded,
                LifecycleStage::Transmitted,
                LifecycleStage::Acknowledged,
                LifecycleStage::ReadbackConfirmed,
                LifecycleStage::StateCommitted,
            ]
        );
        assert_eq!(outcome.committed_state(), Some(&[0x42][..]));
    }

    // ── Committed readback revision (rows 7/8: state-commit distinct from readback) ──
    // A commit must be assigned a strongly-typed revision, strictly increasing within an
    // epoch and scoped by the device-connection generation. Reusing OperationId would
    // conflate "accepted order" with "committed state version"; this type does not.

    #[test]
    fn successful_commits_have_strictly_increasing_readback_revisions() {
        let identity = ResponseIdentity::new("set_pre_gain");
        let io = ScriptedIo::successful(identity.clone(), vec![0x70], vec![0x42]);
        let mut scheduler = Scheduler::new(io, 4, DeviceEpoch::new(7));
        for _ in 0..3 {
            scheduler
                .submit(OperationRequest::new(
                    "set_pre_gain",
                    vec![1],
                    identity.clone(),
                ))
                .unwrap();
        }
        let mut last: Option<ReadbackRevision> = None;
        for _ in 0..3 {
            let outcome = scheduler.run_next(Duration::from_millis(10)).unwrap();
            assert!(
                outcome.stages.contains(&LifecycleStage::StateCommitted),
                "stages={:?}",
                outcome.stages
            );
            let rev = outcome
                .readback_revision()
                .expect("a committed operation carries a revision");
            if let Some(prev) = last {
                assert!(
                    prev < rev,
                    "revision must strictly increase: {prev:?} !< {rev:?}"
                );
            }
            last = Some(rev);
        }
    }

    #[test]
    fn readback_mismatch_does_not_commit_or_advance_revision() {
        let identity = ResponseIdentity::new("set_pre_gain");
        // The fake returns readback payload 0x42, but the request demands 0x99.
        let io = ScriptedIo::successful(identity.clone(), vec![0x70], vec![0x42]);
        let mut scheduler = Scheduler::new(io, 4, DeviceEpoch::new(7));
        scheduler
            .submit(
                OperationRequest::new("set_pre_gain", vec![1], identity.clone())
                    .expect_readback_payload(vec![0x99]),
            )
            .unwrap();
        let outcome = scheduler.run_next(Duration::from_millis(10)).unwrap();
        assert!(
            !outcome.stages.contains(&LifecycleStage::StateCommitted),
            "a mismatching readback must not commit; stages={:?}",
            outcome.stages
        );
        assert!(outcome.committed_state().is_none());
        assert!(
            outcome.readback_revision().is_none(),
            "a non-committed operation must not consume a revision"
        );
    }

    #[test]
    fn ack_failure_does_not_commit_or_advance_revision() {
        let identity = ResponseIdentity::new("set_pre_gain");
        let io = ScriptedIo::successful(identity.clone(), vec![0x70], vec![0x42])
            .with_ack(ScriptedReply::Missing);
        let mut scheduler = Scheduler::new(io, 4, DeviceEpoch::new(7));
        scheduler
            .submit(OperationRequest::new("set_pre_gain", vec![1], identity))
            .unwrap();
        let outcome = scheduler.run_next(Duration::from_millis(10)).unwrap();
        assert!(!outcome.stages.contains(&LifecycleStage::StateCommitted));
        assert!(outcome.readback_revision().is_none());
    }

    #[test]
    fn reconnect_advances_epoch_and_scopes_revision() {
        let identity = ResponseIdentity::new("set_pre_gain");
        let io = ScriptedIo::successful(identity.clone(), vec![0x70], vec![0x42]);
        let mut scheduler = Scheduler::new(io, 4, DeviceEpoch::new(7));

        // Commit once in epoch 7 -> first revision of that scope.
        scheduler
            .submit(OperationRequest::new(
                "set_pre_gain",
                vec![1],
                identity.clone(),
            ))
            .unwrap();
        let first = scheduler.run_next(Duration::from_millis(10)).unwrap();
        let rev_before = first.readback_revision().expect("committed has a revision");

        // Reconnect: new device-connection generation; the revision scope resets.
        scheduler.disconnect();
        scheduler.reconnect();

        scheduler
            .submit(OperationRequest::new(
                "set_pre_gain",
                vec![1],
                identity.clone(),
            ))
            .unwrap();
        let second = scheduler.run_next(Duration::from_millis(10)).unwrap();
        let rev_after = second
            .readback_revision()
            .expect("committed has a revision");

        assert_eq!(scheduler.device_epoch(), DeviceEpoch::new(8));
        assert_ne!(second.device_epoch, first.device_epoch);
        // The same numeric revision is legitimate because the composite (epoch, revision) differs.
        assert!(
            rev_before.get() >= 1 && rev_after.get() >= 1,
            "each epoch's revisions start at its own floor (got {rev_before:?}, {rev_after:?})"
        );
    }

    #[test]
    fn stale_pre_reconnect_operation_cannot_consume_a_revision() {
        let identity = ResponseIdentity::new("set_pre_gain");
        let io = ScriptedIo::successful(identity.clone(), vec![0x70], vec![0x42]);
        let mut scheduler = Scheduler::new(io, 4, DeviceEpoch::new(7));

        // Submit in epoch 7, then reconnect before running it -> stale work.
        scheduler
            .submit(OperationRequest::new(
                "set_pre_gain",
                vec![1],
                identity.clone(),
            ))
            .unwrap();
        scheduler.disconnect();
        scheduler.reconnect();
        let stale = scheduler.run_next(Duration::from_millis(10)).unwrap();
        assert!(
            stale.stages.contains(&LifecycleStage::Failed),
            "old-epoch work must be rejected; stages={:?}",
            stale.stages
        );
        assert!(
            stale.readback_revision().is_none(),
            "a stale operation must not consume a revision"
        );

        // A fresh epoch-8 commit still gets the first revision of its scope.
        scheduler
            .submit(OperationRequest::new(
                "set_pre_gain",
                vec![1],
                identity.clone(),
            ))
            .unwrap();
        let fresh = scheduler.run_next(Duration::from_millis(10)).unwrap();
        assert!(fresh.stages.contains(&LifecycleStage::StateCommitted));
        assert_eq!(
            fresh
                .readback_revision()
                .expect("committed has a revision")
                .get(),
            1
        );
    }

    #[test]
    fn revision_overflow_fails_commit_without_advancing_the_revision() {
        // A connection whose committed-revision counter is already at u64::MAX cannot allocate
        // the next one. The operation must fail at commit allocation — after readback has been
        // confirmed but before StateCommitted — expose no revision, and leave the stored value
        // unchanged. Characterizes the checked-increment path using the fake transport only.
        let identity = ResponseIdentity::new("set_pre_gain");
        let io = ScriptedIo::successful(identity.clone(), vec![0x70], vec![0x42]);
        let mut scheduler = Scheduler::new(io, 4, DeviceEpoch::new(7));
        scheduler.last_committed_revision = u64::MAX;
        scheduler
            .submit(OperationRequest::new("set_pre_gain", vec![0x70], identity))
            .unwrap();

        let outcome = scheduler.run_next(Duration::from_millis(10)).unwrap();

        assert!(matches!(
            outcome.failure().map(|failure| &failure.kind),
            Some(FailureKind::RevisionOverflow { .. })
        ));
        assert_eq!(
            outcome.failure().unwrap().stage,
            LifecycleStage::ReadbackConfirmed,
            "overflow happens after readback is confirmed, before state is committed"
        );
        assert!(
            outcome.stages.contains(&LifecycleStage::ReadbackConfirmed),
            "readback was reached before commit allocation failed"
        );
        assert!(
            !outcome.stages.contains(&LifecycleStage::StateCommitted),
            "an overflowing commit must not reach StateCommitted"
        );
        assert!(
            outcome.readback_revision().is_none(),
            "an overflowing commit must not expose a revision"
        );
        assert_eq!(
            scheduler.last_committed_revision,
            u64::MAX,
            "a failed allocation must leave the stored revision unchanged"
        );
    }

    fn request() -> OperationRequest {
        OperationRequest::new(
            "set_pre_gain",
            vec![0x70, 0x01],
            ResponseIdentity::new("set_pre_gain"),
        )
    }

    fn run_with(io: ScriptedIo, request: OperationRequest) -> OperationOutcome {
        let mut scheduler = Scheduler::new(io, 4, DeviceEpoch::new(7));
        scheduler.submit(request).unwrap();
        scheduler.run_next(Duration::from_millis(10)).unwrap()
    }

    #[test]
    fn bounds_pending_operations_before_accepting_more() {
        let identity = ResponseIdentity::new("set_pre_gain");
        let io = ScriptedIo::successful(identity.clone(), vec![0x70], vec![0x42]);
        let mut scheduler = Scheduler::new(io, 1, DeviceEpoch::new(7));
        scheduler
            .submit(OperationRequest::new(
                "set_pre_gain",
                vec![1],
                identity.clone(),
            ))
            .unwrap();

        assert_eq!(
            scheduler.submit(OperationRequest::new("set_pre_gain", vec![2], identity)),
            Err(SubmitError::QueueFull { capacity: 1 })
        );
    }

    #[test]
    fn rejects_stale_response_identity() {
        let stale = ResponseIdentity {
            operation_id: OperationId(1),
            device_epoch: DeviceEpoch::new(6),
            command: "set_pre_gain".into(),
            kind: ResponseKind::Acknowledgement,
        };
        let outcome = run_with(
            ScriptedIo::successful(
                ResponseIdentity::new("set_pre_gain"),
                vec![0x70],
                vec![0x42],
            )
            .with_ack(ScriptedReply::Explicit(Response::new(stale, vec![]))),
            request(),
        );

        assert!(matches!(
            outcome.failure().map(|failure| &failure.kind),
            Some(FailureKind::StaleResponse { .. })
        ));
        assert_eq!(
            outcome.failure().unwrap().stage,
            LifecycleStage::Transmitted
        );
    }

    #[test]
    fn rejects_duplicate_response_identity() {
        let duplicate = ResponseIdentity {
            operation_id: OperationId(0),
            device_epoch: DeviceEpoch::new(7),
            command: "set_pre_gain".into(),
            kind: ResponseKind::Acknowledgement,
        };
        let outcome = run_with(
            ScriptedIo::successful(
                ResponseIdentity::new("set_pre_gain"),
                vec![0x70],
                vec![0x42],
            )
            .with_ack(ScriptedReply::Explicit(Response::new(duplicate, vec![]))),
            request(),
        );

        assert!(matches!(
            outcome.failure().map(|failure| &failure.kind),
            Some(FailureKind::DuplicateResponse { .. })
        ));
    }

    #[test]
    fn distinguishes_missing_response_from_timeout() {
        let missing = run_with(
            ScriptedIo::successful(
                ResponseIdentity::new("set_pre_gain"),
                vec![0x70],
                vec![0x42],
            )
            .with_ack(ScriptedReply::Missing),
            request(),
        );
        assert_eq!(
            missing.failure().unwrap().kind,
            FailureKind::MissingResponse
        );

        let timeout = run_with(
            ScriptedIo::successful(
                ResponseIdentity::new("set_pre_gain"),
                vec![0x70],
                vec![0x42],
            )
            .with_ack(ScriptedReply::Error(IoError::Timeout)),
            request(),
        );
        assert_eq!(timeout.failure().unwrap().kind, FailureKind::Timeout);
    }

    #[test]
    fn rejects_malformed_ack_payload() {
        let outcome = run_with(
            ScriptedIo::successful(
                ResponseIdentity::new("set_pre_gain"),
                vec![0x70],
                vec![0x42],
            )
            .with_ack(ScriptedReply::ForExpected(vec![0xff])),
            request().expect_ack_payload(vec![0x00]),
        );

        assert!(matches!(
            outcome.failure().map(|failure| &failure.kind),
            Some(FailureKind::MalformedResponse { .. })
        ));
    }

    #[test]
    fn rejects_short_write_before_ack_stage() {
        let outcome = run_with(
            ScriptedIo::successful(
                ResponseIdentity::new("set_pre_gain"),
                vec![0x70, 0x01],
                vec![0x42],
            )
            .with_transmit_result(Ok(1)),
            request(),
        );

        assert_eq!(
            outcome.failure().unwrap().kind,
            FailureKind::ShortWrite {
                expected: 2,
                actual: 1
            }
        );
        assert_eq!(outcome.failure().unwrap().stage, LifecycleStage::Encoded);
    }

    #[test]
    fn disconnect_fails_queued_work_and_blocks_new_acceptance() {
        let io = ScriptedIo::successful(
            ResponseIdentity::new("set_pre_gain"),
            vec![0x70],
            vec![0x42],
        );
        let mut scheduler = Scheduler::new(io, 2, DeviceEpoch::new(7));
        scheduler.submit(request()).unwrap();
        scheduler.disconnect();

        assert_eq!(scheduler.submit(request()), Err(SubmitError::Disconnected));
        let outcome = scheduler.run_next(Duration::from_millis(10)).unwrap();
        assert_eq!(outcome.failure().unwrap().kind, FailureKind::Disconnected);
        assert_eq!(outcome.failure().unwrap().stage, LifecycleStage::Accepted);
    }

    #[test]
    fn reconnect_advances_epoch_rejects_old_work_and_allows_new_work() {
        let io = ScriptedIo::successful(
            ResponseIdentity::new("set_pre_gain"),
            vec![0x70],
            vec![0x42],
        );
        let mut scheduler = Scheduler::new(io, 2, DeviceEpoch::new(7));
        scheduler.submit(request()).unwrap();
        scheduler.disconnect();
        scheduler.reconnect();

        let stale = scheduler.run_next(Duration::from_millis(10)).unwrap();
        assert!(matches!(
            stale.failure().map(|failure| &failure.kind),
            Some(FailureKind::StaleOperation { .. })
        ));
        assert_eq!(scheduler.device_epoch(), DeviceEpoch::new(8));

        scheduler.submit(request()).unwrap();
        let fresh = scheduler.run_next(Duration::from_millis(10)).unwrap();
        assert!(fresh.failure().is_none());
        assert_eq!(fresh.device_epoch, DeviceEpoch::new(8));
    }
}
