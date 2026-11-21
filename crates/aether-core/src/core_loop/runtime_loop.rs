//! P2.2.2 Core Runtime Loop.
//!
//! Single-threaded, command-driven loop with a bounded event queue. The loop
//! owns no SQLite connection of its own: it borrows the `PersistentCore` that
//! already owns the single Store, so the single-writer constraint holds.
//!
//! This stage implements loop state, bounded queueing, shutdown and failure
//! handling. Store drain / graceful close belongs to P2.2.3.

#![allow(dead_code)] // Loop is exercised by tests and wired by the P2.2.2 host entry.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::execution::{dispatch_pending, DeterministicLocalExecutor, DispatchReport};
use crate::core_loop::task_command::{
    TaskCommand, TaskCommandError, TaskCommandProcessor, TaskCommandSuccess,
};
use crate::core_query::{QueryError, QueryRequest, QueryResponse};
use crate::persistent_core::{PersistentCore, ShutdownOutcome};

/// Bounded queue capacity (commands per loop iteration batch).
pub const RUNTIME_QUEUE_CAPACITY: usize = 64;
/// Default idle wait per loop iteration.
pub const RUNTIME_WAIT_MS: u64 = 50;

/// Runtime lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeState {
    Starting,
    Running,
    ShuttingDown,
    Stopped,
    Failed,
}

impl RuntimeState {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::ShuttingDown => "ShuttingDown",
            Self::Stopped => "Stopped",
            Self::Failed => "Failed",
        }
    }

    /// Whether a transition to `next` is legal.
    #[must_use]
    const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Starting, Self::Running)
                | (Self::Running, Self::ShuttingDown)
                | (Self::ShuttingDown, Self::Stopped)
                | (Self::Running, Self::Failed)
                | (Self::Starting, Self::Failed)
        )
    }
}

/// Reason a command was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeRejection {
    NotRunning,
    ShuttingDown,
    Failed,
    QueueFull,
    CoreNotAdmitted,
}

impl fmt::Display for RuntimeRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => formatter.write_str("runtime is not running"),
            Self::ShuttingDown => formatter.write_str("runtime is shutting down"),
            Self::Failed => formatter.write_str("runtime has failed"),
            Self::QueueFull => formatter.write_str("runtime queue is full"),
            Self::CoreNotAdmitted => formatter.write_str("core business admission denied"),
        }
    }
}

/// Internal runtime events. Business commands are deliberately absent: no
/// Dispatch or Agent Runtime exists yet.
#[derive(Debug)]
pub enum RuntimeCommand {
    /// Liveness/no-op command used to prove queue processing.
    Tick { sequence: u64 },
    /// A Task business command plus its response channel.
    Task {
        command: Box<TaskCommand>,
        response: mpsc::Sender<Result<TaskCommandSuccess, TaskCommandError>>,
    },
    /// Read-only Task query executed on the loop thread.
    Query {
        request: Box<QueryRequest>,
        response: mpsc::Sender<Result<QueryResponse, QueryError>>,
    },
    /// Read back the persisted result of an already-committed command.
    Recover {
        id: CommandId,
        response: mpsc::Sender<Result<Option<TaskCommandSuccess>, TaskCommandError>>,
    },
    /// Request controlled shutdown of the loop.
    Shutdown { reason: String },
    /// Inject an unrecoverable error (test/diagnostic fault path).
    Fail { reason: String },
}

/// Outcome of submitting a business command, distinct from its execution result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskSubmitOutcome {
    /// The command committed (or was replayed) inside the Store transaction.
    Committed(Box<TaskCommandSuccess>),
    /// The command was rejected before any mutation (validation/transition/
    /// stale revision).
    Rejected(TaskCommandError),
    /// Persistence failed before commit; no Task state was written.
    PersistenceFailure(Box<TaskCommandFailure>),
    /// The SQLite COMMIT outcome could not be established. The command must not
    /// be retried blindly; recover its final result via `recover_task`.
    CommitOutcomeUnknown(Box<TaskCommandFailure>),
    /// Accepted into the queue but the caller stopped waiting. The command keeps
    /// running to completion and its result stays recoverable by command id.
    AcceptedPending(CommandId),
    /// The loop stopped before reaching the command; nothing was committed. The
    /// caller may retry with the same idempotency identity.
    NotProcessed { id: CommandId },
}

/// Outcome of submitting a read-only query, distinct from a business command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuerySubmitOutcome {
    /// The query executed on the loop thread and produced a response.
    Observed(Box<QueryResponse>),
    /// The query ran but failed (invalid parameters, not found, persistence).
    Rejected(QueryError),
    /// The query was admitted into the queue but the caller stopped waiting.
    /// It is NOT cancelled; no result is stored for it.
    AcceptedPending,
}

impl QuerySubmitOutcome {
    /// Test/diagnostic helper: unwrap an observed response, panicking otherwise.
    #[must_use]
    pub fn unwrap_observed(self) -> QueryResponse {
        match self {
            Self::Observed(response) => *response,
            other => panic!("expected an observed query response, got {other:?}"),
        }
    }

    /// Test/diagnostic helper: unwrap a rejection, panicking otherwise.
    #[must_use]
    pub fn unwrap_rejected(self) -> QueryError {
        match self {
            Self::Rejected(error) => error,
            other => panic!("expected a rejected query, got {other:?}"),
        }
    }
}

/// Entry recorded for each processed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedCommand {
    pub sequence: u64,
    pub label: &'static str,
}

/// Stable identity of an accepted Task command.
///
/// Derived from the idempotency identity (`scope` + `idempotency_key`) plus the
/// request id, so the same logical command always maps to the same id and the
/// same persisted idempotency record.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommandId {
    scope: String,
    idempotency_key: String,
    request_id: String,
}

impl CommandId {
    /// Build the stable id for a Task command.
    #[must_use]
    pub fn of(command: &TaskCommand) -> Self {
        Self {
            scope: crate::core_loop::task_command::TASK_COMMAND_SCOPE.to_owned(),
            idempotency_key: command.idempotency_key().to_owned(),
            request_id: command.request_id().to_owned(),
        }
    }

    /// Idempotency scope.
    #[must_use]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Idempotency key.
    #[must_use]
    pub fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }

    /// Request identity.
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request_id
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}#{}",
            self.scope, self.idempotency_key, self.request_id
        )
    }
}

/// Typed failure of an accepted command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCommandFailure {
    pub id: CommandId,
    pub error: TaskCommandError,
}

/// Report of a completed drain (P2.2.3). `RuntimeState::Stopped` alone does not
/// prove the queue was drained, so this is reported separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainResult {
    /// Commands that `submit` returned `Ok(())` for.
    pub accepted: u64,
    /// Accepted commands that were processed by the loop.
    pub processed: u64,
    /// Commands explicitly refused at admission.
    pub rejected: u64,
    /// Whether accepted work may have been left unfinished.
    pub incomplete: bool,
    /// Store close outcome observed during shutdown, if shutdown ran.
    pub shutdown: Option<ShutdownOutcome>,
}

impl DrainResult {
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        !self.incomplete
    }
}

/// Observable runtime status snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeStatus {
    pub state: RuntimeState,
    pub processed: u64,
    pub rejected: u64,
    pub last_error: Option<String>,
}

#[derive(Debug)]
struct LoopInner {
    state: RuntimeState,
    accepted: u64,
    processed: u64,
    rejected: u64,
    last_error: Option<String>,
    /// Set once a Shutdown (or Fail) has been accepted. Sealing this inside the
    /// same mutex as the state change gives submit/shutdown a linearization point.
    admission_closed: bool,
}

/// Handle used by the host/other components to submit runtime commands.
#[derive(Clone, Debug)]
pub struct RuntimeHandle {
    sender: Sender<RuntimeCommand>,
    state: Arc<Mutex<LoopInner>>,
    pending: Arc<AtomicU64>,
}

impl RuntimeHandle {
    /// Current observable status.
    #[must_use]
    pub fn status(&self) -> RuntimeStatus {
        let inner = self.state.lock().expect("runtime poisoned");
        RuntimeStatus {
            state: inner.state,
            processed: inner.processed,
            rejected: inner.rejected,
            last_error: inner.last_error.clone(),
        }
    }

    /// Submit a command.
    ///
    /// Admission and the actual channel send happen inside the *same* critical
    /// section (R2). The standard-library MPSC channel delivers in `send` call
    /// order, so keeping `send` under the admission mutex makes queue order
    /// identical to admission order. Without it, a command admitted just before
    /// the shutdown linearization point could be enqueued *after* `Shutdown`
    /// and never processed while still having returned `Ok(())`.
    ///
    /// The channel is unbounded, so `send` never blocks and can be called with
    /// the mutex held without deadlock risk. `shutdown` is still special-cased
    /// for the queue-capacity check so a full queue cannot silently drop it.
    pub fn submit(&self, command: RuntimeCommand) -> Result<(), RuntimeRejection> {
        let is_shutdown = matches!(command, RuntimeCommand::Shutdown { .. });
        let mut inner = self.state.lock().expect("runtime poisoned");
        if inner.state == RuntimeState::Failed {
            inner.rejected += 1;
            return Err(RuntimeRejection::Failed);
        }
        // Fail is permanent; it wins over a later shutdown request.
        if inner.admission_closed || inner.state == RuntimeState::ShuttingDown {
            inner.rejected += 1;
            return Err(RuntimeRejection::ShuttingDown);
        }
        match inner.state {
            RuntimeState::Running => {}
            RuntimeState::Failed => {
                inner.rejected += 1;
                return Err(RuntimeRejection::Failed);
            }
            RuntimeState::Starting | RuntimeState::Stopped => {
                inner.rejected += 1;
                return Err(RuntimeRejection::NotRunning);
            }
            RuntimeState::ShuttingDown => unreachable!("handled above"),
        }
        if !is_shutdown && self.pending.load(Ordering::SeqCst) as usize >= RUNTIME_QUEUE_CAPACITY {
            inner.rejected += 1;
            return Err(RuntimeRejection::QueueFull);
        }
        // Seal admission and enqueue atomically, so queue order == admission
        // order and shutdown cannot overtake an already-admitted command.
        if is_shutdown {
            inner.admission_closed = true;
            inner.state = RuntimeState::ShuttingDown;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        inner.accepted += 1;
        match self.sender.send(command) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                inner.accepted -= 1;
                inner.rejected += 1;
                Err(RuntimeRejection::NotRunning)
            }
        }
    }

    /// Submit a Task business command and wait for its typed result.
    ///
    /// Enqueue happens under the existing admission mutex (R2 ordering). The
    /// wait happens AFTER the mutex is released, so the loop can never block on
    /// a caller and a caller can never block admission.
    /// Submit a Task business command and wait for its typed result.
    ///
    /// Enqueue happens under the existing admission mutex (R1/R2 guarantees).
    /// The wait happens AFTER the mutex is released, so the loop never blocks on
    /// a caller and a caller never blocks admission.
    ///
    /// If the wait expires the command is NOT cancelled: it keeps running and the
    /// caller receives [`TaskSubmitOutcome::AcceptedPending`] carrying the stable
    /// [`CommandId`], which can be used with [`RuntimeHandle::recover_task`].
    pub fn submit_task(
        &self,
        command: TaskCommand,
        timeout: Duration,
    ) -> Result<TaskSubmitOutcome, RuntimeRejection> {
        let id = CommandId::of(&command);
        let (sender, receiver) = mpsc::channel();
        self.submit(RuntimeCommand::Task {
            command: Box::new(command),
            response: sender,
        })?;
        match receiver.recv_timeout(timeout) {
            Ok(Ok(success)) => Ok(TaskSubmitOutcome::Committed(Box::new(success))),
            Ok(Err(TaskCommandError::CommitOutcomeUnknown)) => Ok(
                TaskSubmitOutcome::CommitOutcomeUnknown(Box::new(TaskCommandFailure {
                    id,
                    error: TaskCommandError::CommitOutcomeUnknown,
                })),
            ),
            Ok(Err(error @ TaskCommandError::Persistence(_))) => Ok(
                TaskSubmitOutcome::PersistenceFailure(Box::new(TaskCommandFailure { id, error })),
            ),
            Ok(Err(error)) => Ok(TaskSubmitOutcome::Rejected(error)),
            // Timeout is not failure: the command remains owned by the loop.
            Err(_) => Ok(TaskSubmitOutcome::AcceptedPending(id)),
        }
    }

    /// Run a read-only query on the loop thread and return its typed result.
    ///
    /// Queries are admitted through the same admission mutex as business
    /// commands, so FIFO ordering guarantees that a query submitted after a
    /// committed mutation observes that mutation.
    pub fn submit_query(
        &self,
        request: QueryRequest,
        timeout: Duration,
    ) -> Result<QuerySubmitOutcome, RuntimeRejection> {
        let (sender, receiver) = mpsc::channel();
        self.submit(RuntimeCommand::Query {
            request: Box::new(request),
            response: sender,
        })?;
        match receiver.recv_timeout(timeout) {
            Ok(Ok(response)) => Ok(QuerySubmitOutcome::Observed(Box::new(response))),
            Ok(Err(error)) => Ok(QuerySubmitOutcome::Rejected(error)),
            // The query was admitted and is still owned by the loop; it was not
            // cancelled. Nothing is stored, and a later query observes current
            // state.
            Err(_) => Ok(QuerySubmitOutcome::AcceptedPending),
        }
    }

    /// Recover the persisted final result of an accepted command.
    ///
    /// The lookup is routed through the runtime queue so the running loop serves
    /// it with its own Store: no second SQLite connection and no shared
    /// connection across threads. Returns `Ok(None)` while the command has not
    /// committed (still pending, rejected, or failed before commit).
    ///
    /// Note: when the loop has already terminated this returns
    /// `Err(InvalidCommand)`; recover before shutdown or reopen the Core.
    pub fn recover_task(
        &self,
        id: &CommandId,
        timeout: Duration,
    ) -> Result<Option<TaskCommandSuccess>, TaskCommandError> {
        let (sender, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::Recover {
                id: id.clone(),
                response: sender,
            })
            .map_err(|_| TaskCommandError::InvalidCommand("runtime unavailable".to_owned()))?;
        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => Err(TaskCommandError::InvalidCommand(
                "recovery timed out".to_owned(),
            )),
        }
    }

    /// Convenience: request a controlled shutdown.
    pub fn request_shutdown(&self, reason: impl Into<String>) -> Result<(), RuntimeRejection> {
        self.submit(RuntimeCommand::Shutdown {
            reason: reason.into(),
        })
    }
}

/// Core runtime loop.
#[derive(Debug)]
pub struct RuntimeLoop {
    core: PersistentCore,
    receiver: Receiver<RuntimeCommand>,
    handle: RuntimeHandle,
    queue: VecDeque<RuntimeCommand>,
    /// Command pulled from the channel when the drain batch is full; it is
    /// carried to the next iteration instead of being dropped.
    overflow: Option<RuntimeCommand>,
    /// The single business command processor (stateless).
    processor: TaskCommandProcessor,
    /// Deterministic in-process executor (no Store access).
    executor: DeterministicLocalExecutor,
    /// Accumulated dispatch counters (observation only).
    dispatch: DispatchReport,
    /// Recorded Store-close result of the shutdown sequence.
    shutdown_outcome: Option<ShutdownOutcome>,
    /// Test-only switch selecting the failing close path (feature gated).
    #[cfg(feature = "test-close-failure")]
    fail_close_next: bool,
    /// Test-only barrier the loop pauses at before executing a Task command.
    #[cfg(test)]
    pub(crate) execution_barrier: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
}

/// Terminal report returned by [`RuntimeLoop::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeReport {
    pub state: RuntimeState,
    pub drain: DrainResult,
}

impl RuntimeReport {
    #[must_use]
    pub fn is_clean_shutdown(&self) -> bool {
        self.state == RuntimeState::Stopped
            && self.drain.is_complete()
            && self.drain.shutdown.as_ref().is_some_and(|o| o.is_success())
    }
}

impl RuntimeLoop {
    /// Create a runtime loop over an already-admitted `PersistentCore`.
    ///
    /// `Started` is only reachable through [`RuntimeLoop::start`]; creation does
    /// not claim Running.
    #[must_use]
    pub fn new(core: PersistentCore) -> Self {
        let (sender, receiver) = mpsc::channel();
        let inner = Arc::new(Mutex::new(LoopInner {
            state: RuntimeState::Starting,
            accepted: 0,
            processed: 0,
            rejected: 0,
            last_error: None,
            admission_closed: false,
        }));
        let handle = RuntimeHandle {
            sender,
            state: Arc::clone(&inner),
            pending: Arc::new(AtomicU64::new(0)),
        };
        Self {
            core,
            receiver,
            handle,
            queue: VecDeque::with_capacity(RUNTIME_QUEUE_CAPACITY),
            overflow: None,
            processor: TaskCommandProcessor,
            executor: DeterministicLocalExecutor,
            dispatch: DispatchReport::default(),
            shutdown_outcome: None,
            #[cfg(feature = "test-close-failure")]
            fail_close_next: false,
            #[cfg(test)]
            execution_barrier: None,
        }
    }

    /// Handle for submitting commands.
    #[must_use]
    pub fn handle(&self) -> RuntimeHandle {
        self.handle.clone()
    }

    /// Current state.
    #[must_use]
    pub fn state(&self) -> RuntimeState {
        self.handle.status().state
    }

    /// Observable queue-drain report. `Stopped` alone does not prove the drain.
    #[must_use]
    pub fn drain_result(&self) -> DrainResult {
        let inner = self.handle.state.lock().expect("runtime poisoned");
        let accepted = inner.accepted;
        let processed = inner.processed;
        let rejected = inner.rejected;
        // Every accepted command is processed or carried; `pending` counts
        // commands admitted but not yet consumed from the channel.
        let leftovers = self.handle.pending.load(Ordering::SeqCst);
        let incomplete = processed + leftovers < accepted;
        DrainResult {
            accepted,
            processed,
            rejected,
            incomplete,
            shutdown: self.shutdown_outcome.clone(),
        }
    }

    /// Store close result observed during shutdown, if shutdown ran.
    #[must_use]
    pub fn shutdown_outcome(&self) -> Option<&ShutdownOutcome> {
        self.shutdown_outcome.as_ref()
    }

    /// Borrowed PersistentCore (single Store owner).
    #[must_use]
    pub fn core(&self) -> &PersistentCore {
        &self.core
    }

    /// Mutable Core access for test/diagnostic command execution.
    pub fn core_mut(&mut self) -> &mut PersistentCore {
        &mut self.core
    }

    /// One bounded dispatch step over durable execution intents.
    ///
    /// Runs on the loop thread against the loop's own Store. The executor only
    /// receives immutable request data; all commits go through the Store's
    /// atomic execution-result transaction.
    fn dispatch_execution(&mut self, now_ms: u64) {
        let Some(store) = self.core.store_mut() else {
            return;
        };
        match dispatch_pending(
            store,
            &self.executor,
            now_ms,
            std::time::Duration::from_millis(2_000),
        ) {
            Ok(report) => {
                self.dispatch.claimed += report.claimed;
                self.dispatch.executed += report.executed;
                self.dispatch.committed += report.committed;
                self.dispatch.rejected += report.rejected;
                self.dispatch.errors += report.errors;
            }
            Err(_error) => {
                self.dispatch.errors += 1;
            }
        }
    }

    /// Observation snapshot of execution dispatch counters.
    #[must_use]
    pub fn dispatch_report(&self) -> &DispatchReport {
        &self.dispatch
    }

    fn transition(&self, next: RuntimeState) -> Result<(), RuntimeRejection> {
        let mut inner = self.handle.state.lock().expect("runtime poisoned");
        if !inner.state.can_transition_to(next) {
            return Err(RuntimeRejection::NotRunning);
        }
        inner.state = next;
        // Entering ShuttingDown seals admission in the same critical section as
        // the state change, so no command can slip in afterwards.
        if next == RuntimeState::ShuttingDown {
            inner.admission_closed = true;
        }
        Ok(())
    }

    fn fail(&self, reason: impl Into<String>) -> RuntimeState {
        let mut inner = self.handle.state.lock().expect("runtime poisoned");
        inner.last_error = Some(reason.into());
        inner.state = RuntimeState::Failed;
        inner.admission_closed = true;
        RuntimeState::Failed
    }

    /// Run the loop until shutdown or failure. Returns the terminal state.
    ///
    /// The loop blocks on a bounded wait and processes at most
    /// `RUNTIME_QUEUE_CAPACITY` commands per iteration; it never spins.
    pub fn run(self) -> RuntimeState {
        self.run_with_report().state
    }

    /// Run the loop and return the terminal state together with the drain
    /// report, so callers do not have to infer a completed drain from `Stopped`.
    pub fn run_with_report(mut self) -> RuntimeReport {
        // Admission may already be sealed (shutdown requested before `run`
        // started); in that case stay in ShuttingDown and drain normally.
        if self.state() == RuntimeState::Starting && self.transition(RuntimeState::Running).is_err()
        {
            let drain = self.drain_result();
            return RuntimeReport {
                state: self.state(),
                drain,
            };
        }
        // Startup rediscovery: durable pending execution intents from a prior
        // process are dispatched before the loop starts serving commands.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| {
                u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
            });
        self.dispatch_execution(now_ms);
        let state = self.run_loop();
        let drain = self.drain_result();
        RuntimeReport { state, drain }
    }

    fn run_loop(&mut self) -> RuntimeState {
        let wait = Duration::from_millis(RUNTIME_WAIT_MS);
        loop {
            match self.receiver.recv_timeout(wait) {
                Ok(command) => {
                    if let Some(state) = self.process(command) {
                        return state;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // All handles dropped: treat as a shutdown request and run
                    // the same drain + Store close sequence.
                    let _ = self.transition(RuntimeState::ShuttingDown);
                    let outcome = self.core.shutdown();
                    self.shutdown_outcome = Some(outcome);
                    let _ = self.transition(RuntimeState::Stopped);
                    return RuntimeState::Stopped;
                }
            }
            // Drain a bounded batch, carrying over any command that did not fit.
            if let Some(command) = self.overflow.take() {
                if let Some(state) = self.process(command) {
                    return state;
                }
            }
            loop {
                match self.receiver.try_recv() {
                    Ok(command) => {
                        // R2: channel delivery order equals admission order, so
                        // a bounded drain must never drop an admitted command by
                        // silently discarding it — carry it to the next batch.
                        if self.queue.len() >= RUNTIME_QUEUE_CAPACITY {
                            self.overflow = Some(command);
                            break;
                        }
                        self.queue.push_back(command);
                        if self.queue.len() >= RUNTIME_QUEUE_CAPACITY {
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
            while let Some(command) = self.queue.pop_front() {
                self.handle.pending.fetch_sub(1, Ordering::Relaxed);
                if let Some(state) = self.process(command) {
                    return state;
                }
            }
        }
    }

    fn process(&mut self, command: RuntimeCommand) -> Option<RuntimeState> {
        match command {
            RuntimeCommand::Task { command, response } => {
                self.handle
                    .state
                    .lock()
                    .expect("runtime poisoned")
                    .processed += 1;
                // Test-only deterministic pause at the execution boundary.
                #[cfg(test)]
                if let Some(barrier) = self.execution_barrier.take() {
                    let (lock, condvar) = &*barrier;
                    let mut released = lock.lock().expect("barrier");
                    while !*released {
                        released = condvar.wait(released).expect("barrier wait");
                    }
                    // The pause applies to exactly one command; recovery and
                    // later commands must not be blocked by a stale barrier.
                }
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| {
                        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                    });
                let result = self
                    .core
                    .execute_task_command(&self.processor, &command, now_ms);
                match &result {
                    Ok(_) => {
                        // A dropped receiver must not undo a committed command.
                        let _ = response.send(result);
                        // Bounded execution dispatch after a committed command;
                        // the durable intent makes this recoverable even if the
                        // process dies before this step runs.
                        self.dispatch_execution(now_ms);
                        None
                    }
                    Err(TaskCommandError::CommitOutcomeUnknown) => {
                        // Fail-closed: a second execution must never be attempted.
                        let _ = response.send(result);
                        Some(self.fail("task command commit outcome unknown"))
                    }
                    Err(_) => {
                        let _ = response.send(result);
                        None
                    }
                }
            }
            RuntimeCommand::Query { request, response } => {
                // Queries count as processed work but never change business
                // state or RuntimeState.
                self.handle
                    .state
                    .lock()
                    .expect("runtime poisoned")
                    .processed += 1;
                // Test-only deterministic pause at the execution boundary.
                #[cfg(test)]
                if let Some(barrier) = self.execution_barrier.take() {
                    let (lock, condvar) = &*barrier;
                    let mut released = lock.lock().expect("barrier");
                    while !*released {
                        released = condvar.wait(released).expect("barrier wait");
                    }
                }
                let result = match *request {
                    QueryRequest::Task { task_id } => {
                        self.core.query_task(&task_id).map(QueryResponse::Task)
                    }
                    QueryRequest::Tasks { query } => {
                        self.core.query_tasks(&query).map(QueryResponse::Tasks)
                    }
                    QueryRequest::Snapshot { page_size } => self
                        .core
                        .query_snapshot(page_size)
                        .map(QueryResponse::Snapshot),
                    QueryRequest::TaskEvents { task_id, limit } => self
                        .core
                        .query_task_events(&task_id, limit)
                        .map(QueryResponse::TaskEvents),
                };
                let _ = response.send(result);
                None
            }
            RuntimeCommand::Recover { id, response } => {
                self.handle
                    .state
                    .lock()
                    .expect("runtime poisoned")
                    .processed += 1;
                let result = self.core.recover_task_command(&self.processor, &id);
                let _ = response.send(result);
                None
            }
            RuntimeCommand::Tick { sequence } => {
                if self.core.business_admission().is_err() {
                    return Some(self.fail("business admission denied"));
                }
                let mut inner = self.handle.state.lock().expect("runtime poisoned");
                inner.processed += 1;
                drop(inner);
                let _ = sequence;
                None
            }
            RuntimeCommand::Shutdown { reason } => {
                self.handle
                    .state
                    .lock()
                    .expect("runtime poisoned")
                    .processed += 1;
                // Admission was already sealed by `submit`; a Shutdown reaching
                // the loop always linearizes to ShuttingDown here.
                let already_shutting = self.state() == RuntimeState::ShuttingDown;
                if !already_shutting {
                    if let Err(_error) = self.transition(RuntimeState::ShuttingDown) {
                        return Some(
                            self.fail(format!("illegal shutdown from {:?}", self.state())),
                        );
                    }
                }
                // P2.2.3 shutdown sequence: business admission is already closed
                // by the gate, then drain the Store (bounded, no waiting) and
                // close it. The process WriterLock is NOT released here; it stays
                // owned by PersistentCore until process termination (ADR-053).
                #[cfg(feature = "test-close-failure")]
                let outcome = if self.fail_close_next {
                    self.core.shutdown_fail_close_for_test()
                } else {
                    self.core.shutdown()
                };
                #[cfg(not(feature = "test-close-failure"))]
                let outcome = self.core.shutdown();
                self.shutdown_outcome = Some(outcome.clone());
                let failed = !outcome.is_success();
                if self.transition(RuntimeState::Stopped).is_err() {
                    return Some(self.fail("shutdown could not reach Stopped"));
                }
                if failed {
                    // Record the failure without leaving `Stopped`: the loop has
                    // terminated, and `DrainResult::shutdown` carries the detail.
                    let mut inner = self.handle.state.lock().expect("runtime poisoned");
                    inner.last_error = Some(format!(
                        "shutdown failed: {}",
                        match &outcome {
                            ShutdownOutcome::FailClosed(failure) => failure.to_string(),
                            ShutdownOutcome::StoreClosed(_) => "unknown".to_owned(),
                        }
                    ));
                    return Some(RuntimeState::Stopped);
                }
                let mut inner = self.handle.state.lock().expect("runtime poisoned");
                inner.last_error = if reason.is_empty() {
                    None
                } else {
                    Some(reason)
                };
                drop(inner);
                Some(RuntimeState::Stopped)
            }
            RuntimeCommand::Fail { reason } => Some(self.fail(reason)),
        }
    }

    /// Test-only: request the failing Store-close shutdown path.
    ///
    /// Compiled only with the `test-close-failure` feature (test harnesses).
    /// The normal `Shutdown` command keeps using the production close path.
    #[cfg(feature = "test-close-failure")]
    pub fn request_failing_close_for_test(&mut self) {
        self.fail_close_next = true;
    }

    /// Test/diagnostic helper: process one command synchronously.
    pub fn process_one(&mut self, command: RuntimeCommand) -> Option<RuntimeState> {
        self.process(command)
    }

    /// Test/diagnostic helper: pop at most one queued command and process it.
    /// Returns `None` when the queue is empty (never blocks).
    pub fn process_one_dequeue_once(&mut self) -> Option<RuntimeState> {
        let command = match self.queue.pop_front().or_else(|| self.overflow.take()) {
            Some(command) => command,
            None => match self.receiver.try_recv() {
                Ok(command) => command,
                Err(_) => return None,
            },
        };
        self.handle.pending.fetch_sub(1, Ordering::Relaxed);
        self.process(command)
    }

    /// Test/diagnostic helper: pop the next admitted command from the queue
    /// (the same order `run` consumes) and process it.
    pub fn process_one_dequeue(&mut self) -> Option<RuntimeState> {
        let command = match self.queue.pop_front() {
            Some(command) => command,
            None => match self.receiver.try_recv() {
                Ok(command) => command,
                Err(_) => return None,
            },
        };
        self.handle.pending.fetch_sub(1, Ordering::Relaxed);
        self.process(command)
    }

    /// Test/diagnostic helper: enter Running state.
    pub fn begin_running(&mut self) -> Result<(), RuntimeRejection> {
        self.transition(RuntimeState::Running)
    }

    /// Test/diagnostic helper: run the loop until stop, with a deadline.
    ///
    /// Consumes the channel in FIFO order, so unprocessed admitted commands are
    /// always handled before a trailing `Shutdown`.
    pub fn run_until(&mut self, deadline: Duration) -> RuntimeState {
        let start = Instant::now();
        while start.elapsed() < deadline {
            match self
                .receiver
                .recv_timeout(Duration::from_millis(RUNTIME_WAIT_MS))
            {
                Ok(command) => {
                    if let Some(state) = self.process(command) {
                        return state;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.state()
    }

    /// Test/diagnostic helper: drain every already-admitted command in FIFO
    /// order, then run until the deadline.
    pub fn drain_until(&mut self, deadline: Duration) -> RuntimeState {
        while let Ok(command) = self.receiver.try_recv() {
            if let Some(state) = self.process(command) {
                return state;
            }
        }
        self.run_until(deadline)
    }
}

/// Reject a command when the Core gate itself denies business.
#[must_use]
pub fn gate_allows(gate: &CoreQuarantineGate) -> bool {
    gate.check_business().is_ok()
}
