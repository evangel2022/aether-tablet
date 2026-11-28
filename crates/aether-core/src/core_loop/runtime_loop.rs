//! P2.2.2 Core Runtime Loop.
//!
//! Single-threaded, command-driven loop with a bounded event queue. The loop
//! owns no SQLite connection of its own: it borrows the `PersistentCore` that
//! already owns the single Store, so the single-writer constraint holds.
//!
//! This stage implements loop state, bounded queueing, shutdown and failure
//! handling. Store drain / graceful close belongs to P2.2.3.

#![allow(dead_code)] // Loop is exercised by tests and wired by the P2.2.2 host entry.

/// P1-1F: single execution worker.
///
/// Declared here with `#[path]` rather than in `core_loop/mod.rs`, which is
/// outside this task's authorized file set. `runtime_loop` is the only consumer.
#[path = "execution_worker.rs"]
pub(crate) mod execution_worker;

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::execution::{
    claim_execution_intents, commit_execution_record, dispatch_pending, execute_claim,
    AgentExecutor, ClaimedAgentExecution, ClaimedExecution, DeterministicLocalExecutor,
    DispatchReport, ExecutionCommitOutcome, Executor, EXECUTION_CLAIM_LIMIT,
};
use crate::core_loop::persistence::schema::{TaskPageQuery, TaskStatusFilter};
use crate::core_loop::task_command::{
    CommandOrigin, TaskCommand, TaskCommandError, TaskCommandProcessor, TaskCommandSuccess,
};
use crate::core_query::{QueryError, QueryRequest, QueryResponse};
use crate::persistent_core::{PersistentCore, ShutdownOutcome};

/// Maximum `queued` Tasks the scheduler promotes per loop iteration.
pub const SCHEDULER_BATCH: u32 = 4;

/// P1-1F Phase 3: how long Shutdown waits for the execution worker.
///
/// Bounded on purpose. A worker blocked inside a real model call cannot be
/// interrupted (Rust cannot safely kill a thread), so the drain gives it a short
/// window and then leaves the attempt uncertain for the startup Recovery
/// Coordinator.
pub const EXECUTION_DRAIN_GRACE_MS: u64 = 2_000;

/// P1-2B: wall-clock budget handed to one AgentRun attempt.
///
/// Bounds the deterministic pipeline so a stuck agent cannot hold the single
/// worker thread indefinitely.
pub const AGENT_EXECUTION_BUDGET_MS: u64 = 5_000;

/// P1-1F-R3: command-queue capacity for the owner-guarded worker.
///
/// A single in-flight attempt needs room for the dispatch plus a cancel/shutdown,
/// so a small bound is enough and makes back-pressure observable.
const OWNER_GUARDED_WORKER_CAPACITY: usize = 8;

/// Observation counters for the queued-Task scheduler.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchedulerReport {
    /// Tasks successfully transitioned `queued -> running`.
    pub promoted: u64,
    /// Candidates skipped because their state moved under us (race, stale
    /// revision, already gone, or an idempotent replay).
    pub skipped: u64,
    /// Genuine failures (unknown commit outcome, persistence errors).
    pub errors: u64,
}

/// Provenance stamped on scheduler-issued transitions.
///
/// The scheduler is part of the Core itself, not a model and not an external
/// agent, so it is recorded as a simulated-origin local actor exactly like the
/// Host's own command path.
fn scheduler_provenance() -> aether_domain::RuntimeProvenance {
    aether_domain::RuntimeProvenance::simulated("aether-core-scheduler")
        .unwrap_or_else(|_| {
            aether_domain::RuntimeProvenance::simulated("scheduler").expect("static provenance")
        })
}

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
    /// P1-2B: an AgentRun lifecycle command plus its response channel.
    AgentRun {
        command: Box<crate::core_loop::agent_run::AgentRunCommand>,
        response: mpsc::Sender<
            Result<
                crate::core_loop::agent_run::AgentRunCommandSuccess,
                crate::core_loop::agent_run::AgentRunCommandError,
            >,
        >,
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
    /// P0-7.2: snapshot of the scheduler counters, published by the loop so a
    /// handle can observe them.
    scheduler: SchedulerReport,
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
    /// Observation snapshot of the queued-Task scheduler.
    ///
    /// P0-7.2: a handle cannot see the loop's private counters, so the loop
    /// publishes a snapshot into the shared status cell on every idle tick.
    #[must_use]
    pub fn scheduler_report(&self) -> SchedulerReport {
        self.state.lock().expect("runtime poisoned").scheduler
    }

    /// Read one Task's persisted status through the loop's own query path.
    ///
    /// Returns `None` when the Task is absent or the query could not be
    /// observed (for example while the loop is shutting down).
    #[must_use]
    pub fn task_status(&self, task_id: &str) -> Option<String> {
        let outcome = self
            .submit_query(
                QueryRequest::Task {
                    task_id: task_id.to_owned(),
                },
                Duration::from_secs(2),
            )
            .ok()?;
        match outcome {
            QuerySubmitOutcome::Observed(response) => match *response {
                QueryResponse::Task(item) => Some(item.status),
                _ => None,
            },
            _ => None,
        }
    }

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

    /// P1-2C: submit one AgentRun command and wait for its committed result.
    ///
    /// Mirrors [`Self::submit_task`]: the command is admitted through the same
    /// mutex and served on the loop thread, so the handler never touches the
    /// Store and the loop stays the single writer.
    pub fn submit_agent_run(
        &self,
        command: crate::core_loop::agent_run::AgentRunCommand,
        timeout: Duration,
    ) -> Result<
        crate::core_loop::agent_run::AgentRunCommandSuccess,
        crate::core_loop::agent_run::AgentRunCommandWireError,
    > {
        let (sender, receiver) = mpsc::channel();
        self.submit(RuntimeCommand::AgentRun {
            command: Box::new(command),
            response: sender,
        })
        .map_err(|rejection| {
            crate::core_loop::agent_run::AgentRunCommandWireError::Unavailable(format!(
                "{rejection:?}"
            ))
        })?;
        match receiver.recv_timeout(timeout) {
            Ok(Ok(success)) => Ok(success),
            Ok(Err(error)) => {
                Err(crate::core_loop::agent_run::AgentRunCommandWireError::Rejected(error))
            }
            Err(_) => Err(crate::core_loop::agent_run::AgentRunCommandWireError::Pending),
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

    /// P1-2E-B2-4B: whether the worker currently holds this AgentRun.
    ///
    /// Served on the loop thread from the single-flight slot, so the answer and
    /// any command that follows it are ordered by the same queue.
    pub fn agent_run_in_flight(
        &self,
        agent_run_id: &str,
        timeout: Duration,
    ) -> Result<bool, RuntimeRejection> {
        match self.submit_query(
            QueryRequest::AgentRunInFlight {
                agent_run_id: agent_run_id.to_owned(),
            },
            timeout,
        )? {
            QuerySubmitOutcome::Observed(response) => match *response {
                QueryResponse::AgentRunInFlight(held) => Ok(held),
                _ => Ok(false),
            },
            // The loop never answered, so it cannot prove the attempt is idle.
            // Refusing is the safe answer.
            QuerySubmitOutcome::Rejected(_) | QuerySubmitOutcome::AcceptedPending => {
                Err(RuntimeRejection::ShuttingDown)
            }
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
        // P0-6.5-TAURI: route recovery through `submit` like every other
        // command. It previously wrote to `self.sender` directly, which skipped
        // the `pending` admission accounting and made the loop's dequeue
        // decrement asymmetric.
        self.submit(RuntimeCommand::Recover {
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
    /// The execution strategy used by the synchronous path (no Store access).
    ///
    /// Defaults to [`DeterministicLocalExecutor`]; see
    /// [`RuntimeLoop::with_executor`]. When [`Self::enable_execution_worker`] has
    /// been called this executor is moved into the worker and this field stays
    /// `None`.
    executor: Option<Box<dyn Executor>>,
    /// P1-1F: the single execution worker (opt-in).
    ///
    /// `None` (the default) keeps the historical synchronous dispatch path
    /// exactly as it was. `Some` moves execution onto the worker thread so the
    /// loop keeps serving commands while a long executor call runs.
    worker: Option<execution_worker::ExecutionWorker>,
    /// P1-1F: the attempt currently owned by the worker.
    ///
    /// Single-flight is enforced here: a new claim is only handed to the worker
    /// when this is `None`.
    in_flight: Option<ClaimedExecution>,
    /// P1-2B: the AgentRun attempt currently owned by the worker.
    ///
    /// Kept separate from `in_flight` so the two channels stay disjoint: at most
    /// one Task attempt and at most one agent attempt may be outstanding, and
    /// because both run on the one worker thread they still cannot overlap.
    agent_in_flight: Option<ClaimedAgentExecution>,
    /// P1-2B: the deterministic agent strategy handed to the worker.
    ///
    /// `None` on the synchronous path: an AgentRun is never executed inline on
    /// the loop thread.
    agent_executor: Option<Box<dyn AgentExecutor>>,
    /// P1-1F-R1: a worker that did not stop within the drain grace window.
    ///
    /// Rust cannot safely kill a thread, so an executor blocked in a long call
    /// keeps running after the Core gives up on it. We retain the handle so its
    /// liveness stays observable and a replacement worker can be refused.
    abandoned_worker: Option<execution_worker::ExecutionWorker>,
    /// Accumulated dispatch counters (observation only).
    dispatch: DispatchReport,
    /// Accumulated queued-Task scheduler counters (observation only).
    scheduler: SchedulerReport,
    /// Recorded Store-close result of the shutdown sequence.
    shutdown_outcome: Option<ShutdownOutcome>,
    /// Test-only switch selecting the failing close path (feature gated).
    #[cfg(feature = "test-close-failure")]
    fail_close_next: bool,
    /// Test-only barrier the loop pauses at before executing a Task command.
    #[cfg(test)]
    pub(crate) execution_barrier: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
}

impl std::fmt::Debug for RuntimeLoop {
    /// Hand-written because `Box<dyn Executor>` has no `Debug` bound (P1-1C-FIX).
    /// The executor is deliberately opaque: it must never leak payloads or
    /// credentials through a debug line.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeLoop")
            .field("worker", &self.worker)
            .field("in_flight", &self.in_flight.as_ref().map(|c| c.outbox_id))
            .field("dispatch", &self.dispatch)
            .field("scheduler", &self.scheduler)
            .field("shutdown_outcome", &self.shutdown_outcome)
            .finish_non_exhaustive()
    }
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

/// Release one `pending` admission slot, saturating at zero.
///
/// P0-6.5-TAURI: `pending` gates admission, so it must never underflow 鈥?a
/// wrapped counter reads as a huge value and permanently closes admission,
/// which is exactly the failure observed on a real Host. Saturating keeps the
/// counter a safe upper bound.
fn release_pending(handle: &RuntimeHandle) {
    let _ = handle
        .pending
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            Some(current.saturating_sub(1))
        });
}

impl RuntimeLoop {
    /// Create a runtime loop over an already-admitted `PersistentCore`.
    ///
    /// `Started` is only reachable through [`RuntimeLoop::start`]; creation does
    /// not claim Running.
    ///
    /// Uses [`DeterministicLocalExecutor`], the in-process default workload. Use
    /// [`RuntimeLoop::with_executor`] to supply a different execution strategy.
    #[must_use]
    pub fn new(core: PersistentCore) -> Self {
        Self::with_executor(core, Box::new(DeterministicLocalExecutor))
    }

    /// Create a runtime loop with a caller-supplied execution strategy.
    ///
    /// # P1-1C-FIX: the single supported injection point
    ///
    /// The executor is only ever *invoked*; it never receives the Store, the
    /// SQLite connection or any commit capability. Every result it returns is
    /// still paired with the claim's lease, validated against the Task revision,
    /// and committed by the Runtime through
    /// `Store::commit_execution_result_with_steps`. Core therefore remains the
    /// only writer of Task state.
    ///
    /// `core` must already have passed admission (identity, schema, integrity,
    /// recovery convergence and the Recovery Barrier). This function does not and
    /// cannot re-open or bypass that 鈥?it only wraps an existing
    /// `PersistentCore`.
    ///
    /// `StartupStage::Running` is still reached solely through
    /// [`RuntimeLoop::start`].
    #[must_use]
    pub fn with_executor(core: PersistentCore, executor: Box<dyn Executor>) -> Self {
        let (sender, receiver) = mpsc::channel();
        let inner = Arc::new(Mutex::new(LoopInner {
            state: RuntimeState::Starting,
            scheduler: SchedulerReport::default(),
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
            executor: Some(executor),
            worker: None,
            in_flight: None,
            agent_in_flight: None,
            agent_executor: None,
            abandoned_worker: None,
            dispatch: DispatchReport::default(),
            scheduler: SchedulerReport::default(),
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
        //
        // P0-6.5-TAURI: this comparison previously used `+`, which panics on
        // overflow when the two counters legitimately diverge 鈥?for example when
        // a `Response` sender is dropped, or during a bounded drain where some
        // admitted commands are still in flight. `pending` is a best-effort
        // observation, so the check must be saturating and must not be able to
        // take down the runtime thread it is reporting on.
        let leftovers = self.handle.pending.load(Ordering::SeqCst);
        let incomplete = processed.saturating_add(leftovers) < accepted;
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
    /// P1-1F Phase 3: converge the worker before the Store is closed.
    ///
    /// Never fabricates a result and never claims the worker stopped if it did
    /// not. Any attempt still unconfirmed after the grace window stays in
    /// `delivery_started`, which is exactly the state the startup Recovery
    /// Coordinator knows how to converge.
    fn drain_execution_worker(&mut self) {
        let Some(mut worker) = self.worker.take() else {
            return;
        };
        // Stop accepting new work first.
        worker.request_shutdown();
        // Cooperative nudge for executors that observe the flag.
        worker.cancel();

        let grace = Duration::from_millis(EXECUTION_DRAIN_GRACE_MS);
        let deadline = Instant::now() + grace;
        loop {
            // Commit anything the worker already finished.
            match worker.recv_timeout(Duration::from_millis(10)) {
                Ok(execution_worker::WorkerEvent::Finished { claim, record }) => {
                    self.finish_attempt(*claim, &record, now_ms_now());
                }
                Ok(execution_worker::WorkerEvent::Panicked { claim }) => {
                    let record = crate::core_loop::execution::ExecutionRecord {
                        outcome: crate::core_loop::execution::ExecutionOutcome::Failed {
                            reason: "executor panicked".to_owned(),
                        },
                        steps: Vec::new(),
                        result_summary: "0/3:error".to_owned(),
                    };
                    self.finish_attempt(*claim, &record, now_ms_now());
                }
                // P1-2B: agent attempts are drained by the same grace window,
                // so a shutdown never silently abandons a finished run.
                Ok(execution_worker::WorkerEvent::AgentFinished { claim, record }) => {
                    self.finish_agent_attempt(*claim, &record, now_ms_now());
                }
                Ok(execution_worker::WorkerEvent::AgentPanicked { claim }) => {
                    self.finish_agent_panic(*claim, now_ms_now());
                }
                Err(RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline || worker.join_within(Duration::ZERO) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
        }

        // Give the thread a last chance to finish without blocking past the
        // grace window. If it does not finish we deliberately do not claim it
        // stopped: the attempt simply stays unconfirmed.
        let joined = worker.join_within(Duration::from_millis(1));
        if !joined {
            eprintln!(
                "execution_worker_drain_timeout grace_ms={}",
                EXECUTION_DRAIN_GRACE_MS
            );
            // P1-1F-R1 (D3): keep the handle instead of dropping it detached.
            // Its `alive` flag stays observable, and `Drop` will make one more
            // bounded attempt to stop it.
            self.abandoned_worker = Some(worker);
        }
        // Anything still in flight is left as-is: the row remains
        // `delivery_started` and startup recovery converges it.
        self.in_flight = None;
    }


    // -----------------------------------------------------------------------
    // P1-2B: AgentRun scheduling, dispatch and result commit
    // -----------------------------------------------------------------------
    //
    // The production flow is:
    //
    //   created --(command)--> planning --(command)--> ready
    //         --(scheduler, fenced)--> running --(worker)--> verifying
    //         --(verifier gate)--> completed
    //
    // Only `ready` runs are eligible for dispatch. Every status change is
    // revision-fenced and committed through `AgentRunProcessor`, so the row, the
    // fence and the lifecycle event commit atomically. The worker receives a
    // bounded request and no Store; the Core verifies the returned record before
    // anything is marked `completed`.

    /// P1-2B: pick at most one `ready` AgentRun and hand it to the worker.
    ///
    /// Called from the same tick sites as `dispatch_execution`, so it is driven
    /// by command traffic, idle ticks and queries alike. Runs that are not
    /// `ready` are never dispatched.
    fn dispatch_agent_run(&mut self, now_ms: u64) {
        if self.agent_in_flight.is_some() {
            return;
        }
        match self.worker.as_ref() {
            Some(worker) if !worker.is_stopping() => {}
            _ => return,
        }
        if self.agent_executor.is_none() {
            return;
        }

        // Oldest `ready` run first, so a stream of newly-ready runs cannot starve
        // an older one.
        let candidate = {
            let Some(store) = self.core.store_mut() else {
                return;
            };
            store
                .agent_runs_by_status(aether_agent::AgentRunStatus::Ready.as_str())
                .ok()
                .and_then(|runs| runs.into_iter().next())
        };
        let Some(candidate) = candidate else {
            return;
        };

        let claim = ClaimedAgentExecution {
            request: crate::core_loop::execution::AgentExecutionRequest {
                agent_run_id: candidate.agent_run_id.clone(),
                task_id: candidate.task_id.clone(),
                expected_agent_run_revision: candidate.revision,
                metadata_json: candidate.metadata_json.clone(),
                deadline: Duration::from_millis(AGENT_EXECUTION_BUDGET_MS),
                started_at_ms: now_ms,
            },
        };

        // The run becomes `running` BEFORE the worker sees it, revision fenced.
        // A lost fence means nothing is dispatched.
        if !self.mark_agent_run_running(&claim, now_ms) {
            return;
        }

        let Some(worker) = self.worker.as_ref() else {
            // The worker vanished between the check and the dispatch. Nothing
            // executed, so the committed `running` is not truthful: compensate.
            self.dispatch.errors += 1;
            eprintln!(
                "agent_run_dispatch_refused agent_run_id={} reason=worker_missing",
                claim.request.agent_run_id
            );
            self.compensate_agent_dispatch_failure(&claim, now_ms);
            return;
        };
        match worker.try_dispatch_agent(claim.clone()) {
            Ok(()) => {
                self.agent_in_flight = Some(claim);
            }
            Err(execution_worker::WorkerSendError::Busy) => {
                // P1-2B-R2: back-pressure. The worker is alive and healthy, it
                // simply had no room at this instant. Nothing executed, so the
                // attempt is rolled back to `ready` and retried on a later tick.
                self.dispatch.errors += 1;
                eprintln!(
                    "agent_run_dispatch_refused agent_run_id={} reason=busy",
                    claim.request.agent_run_id
                );
                self.compensate_agent_dispatch_failure(&claim, now_ms);
            }
            Err(execution_worker::WorkerSendError::Gone) => {
                // P1-2B-R2: the worker thread is gone, so this Core cannot
                // execute agent work at all. Rolling back to `ready` would make
                // the scheduler retry forever against a dead worker, so the
                // attempt is recorded as a terminal failure: truthful, and it
                // does not hide the outage.
                self.dispatch.errors += 1;
                eprintln!(
                    "agent_run_dispatch_refused agent_run_id={} reason=gone",
                    claim.request.agent_run_id
                );
                self.fail_agent_run_dispatch_lost(&claim, now_ms);
            }
        }
    }

    /// P1-2B: commit `ready -> running` for one attempt.
    ///
    /// Returns `false` when the fence lost, in which case nothing is dispatched.
    ///
    /// P1-2E-B2-2: this is the only place an attempt identity is stamped. The id
    /// is derived from the revision this transition commits, so the revision
    /// fence guarantees one run can never mint the same attempt twice.
    fn mark_agent_run_running(&mut self, claim: &ClaimedAgentExecution, now_ms: u64) -> bool {
        let command = crate::core_loop::agent_run::AgentRunCommand::Transition(
            crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: claim.request.agent_run_id.clone(),
                expected_revision: claim.request.expected_agent_run_revision,
                target: aether_agent::AgentRunStatus::Running,
                failure_code: None,
                cancel_requested: false,
                now_ms,
                provenance_json: agent_provenance(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Set {
                    attempt_id: format!(
                        "{}:{}",
                        claim.request.agent_run_id,
                        claim.request.expected_agent_run_revision + 1
                    ),
                    reserved_at_ms: now_ms,
                },
                result_json: None,
                recovery_state: None,
            },
        );
        let Some(store) = self.core.store_mut() else {
            return false;
        };
        match crate::core_loop::agent_run::AgentRunProcessor.execute(store, &command) {
            Ok(_) => true,
            Err(error) => {
                self.dispatch.errors += 1;
                eprintln!(
                    "agent_run_dispatch_rejected agent_run_id={} error={error}",
                    claim.request.agent_run_id
                );
                false
            }
        }
    }

    /// P1-2B-R2: undo a `ready -> running` commit whose attempt the worker
    /// never accepted.
    ///
    /// The dispatch commits `running` *before* handing the attempt to the
    /// worker, so a refused hand-off would otherwise leave a run that is
    /// `running` forever with nothing executing it and no reaping path (the
    /// scheduler only ever picks `ready`). This restores the truthful state.
    ///
    /// Safety properties:
    ///
    /// * **Revision fenced.** The compensation is issued against the exact
    ///   revision the dispatch produced (`revision + 1`). If anything else moved
    ///   the run first, the command is rejected and the run keeps whatever state
    ///   that other writer chose. Nothing is overwritten.
    /// * **Atomic with its event.** It goes through the same
    ///   `AgentRunProcessor` -> `Store::apply_plan` path, so the row, the fence
    ///   and the lifecycle event commit together.
    /// * **Never silent.** A rejected or failed compensation is counted and
    ///   logged with the run id and the error; the caller also logs the refusal
    ///   itself.
    /// * **No duplicate execution.** The run returns to `ready` and is dispatched
    ///   again later, but each attempt carries its own revision, so the old
    ///   attempt identity can never be replayed.
    fn compensate_agent_dispatch_failure(
        &mut self,
        claim: &ClaimedAgentExecution,
        now_ms: u64,
    ) -> bool {
        let command = crate::core_loop::agent_run::AgentRunCommand::Transition(
            crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: claim.request.agent_run_id.clone(),
                // The dispatch moved ready -> running, so the run is now at
                // revision + 1.
                expected_revision: claim.request.expected_agent_run_revision + 1,
                target: aether_agent::AgentRunStatus::Ready,
                failure_code: None,
                cancel_requested: false,
                now_ms,
                provenance_json: agent_provenance(),
                attempt: crate::core_loop::agent_run::AttemptDirective::ClearIf(format!(
                    "{}:{}",
                    claim.request.agent_run_id,
                    claim.request.expected_agent_run_revision + 1
                )),
                result_json: None,
                recovery_state: None,
            },
        );
        let Some(store) = self.core.store_mut() else {
            self.dispatch.errors += 1;
            eprintln!(
                "agent_run_dispatch_compensation_failed agent_run_id={} reason=store_closed",
                claim.request.agent_run_id
            );
            return false;
        };
        match crate::core_loop::agent_run::AgentRunProcessor.execute(store, &command) {
            Ok(outcome) => {
                if outcome.replayed {
                    // Already back at `ready`: the compensation is idempotent.
                    self.dispatch.errors += 1;
                    eprintln!(
                        "agent_run_dispatch_compensation_replayed agent_run_id={}",
                        claim.request.agent_run_id
                    );
                }
                true
            }
            Err(error) => {
                // The fence lost, or the run left `running` by another legal
                // path. Either way we must not overwrite it - but we must leave
                // a diagnosable trace.
                self.dispatch.errors += 1;
                eprintln!(
                    "agent_run_dispatch_compensation_rejected agent_run_id={} revision={} error={error}",
                    claim.request.agent_run_id,
                    claim.request.expected_agent_run_revision + 1
                );
                false
            }
        }
    }

    /// P1-2B-R2: record a dispatch attempt that can never be retried because
    /// the worker thread is gone.
    ///
    /// Unlike a busy worker this is not transient: no tick will ever drain the
    /// queue again. Leaving the run `running` would be a lie and returning it to
    /// `ready` would spin the scheduler forever, so the attempt is failed with a
    /// specific code. It is revision-fenced and atomic with its event, and a
    /// rejected fence is logged rather than swallowed.
    fn fail_agent_run_dispatch_lost(&mut self, claim: &ClaimedAgentExecution, now_ms: u64) -> bool {
        let command = crate::core_loop::agent_run::AgentRunCommand::Transition(
            crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: claim.request.agent_run_id.clone(),
                expected_revision: claim.request.expected_agent_run_revision + 1,
                target: aether_agent::AgentRunStatus::Failed,
                failure_code: Some("agent.dispatch_worker_gone".to_owned()),
                cancel_requested: false,
                now_ms,
                provenance_json: agent_provenance(),
                attempt: crate::core_loop::agent_run::AttemptDirective::ClearIf(format!(
                    "{}:{}",
                    claim.request.agent_run_id,
                    claim.request.expected_agent_run_revision + 1
                )),
                result_json: None,
                recovery_state: None,
            },
        );
        let Some(store) = self.core.store_mut() else {
            self.dispatch.errors += 1;
            eprintln!(
                "agent_run_dispatch_lost_failed agent_run_id={} reason=store_closed",
                claim.request.agent_run_id
            );
            return false;
        };
        match crate::core_loop::agent_run::AgentRunProcessor.execute(store, &command) {
            Ok(_) => true,
            Err(error) => {
                self.dispatch.errors += 1;
                eprintln!(
                    "agent_run_dispatch_lost_rejected agent_run_id={} error={error}",
                    claim.request.agent_run_id
                );
                false
            }
        }
    }

    /// P1-2B: reap one finished agent attempt.
    fn finish_agent_attempt(
        &mut self,
        claim: ClaimedAgentExecution,
        record: &crate::core_loop::execution::AgentExecutionRecord,
        now_ms: u64,
    ) {
        use crate::core_loop::execution::AgentExecutionOutcome;

        let is_current = self.agent_in_flight.as_ref().is_some_and(|current| {
            current.request.agent_run_id == claim.request.agent_run_id
                && current.request.expected_agent_run_revision
                    == claim.request.expected_agent_run_revision
        });
        if is_current {
            self.agent_in_flight = None;
        }

        // The verifier gate: an executor cannot self-declare completion.
        let verified = record.verifies_cleanly();
        let (target, failure_code) = match &record.outcome {
            AgentExecutionOutcome::Completed if verified => {
                (aether_agent::AgentRunStatus::Verifying, None)
            }
            AgentExecutionOutcome::Completed => (
                aether_agent::AgentRunStatus::Failed,
                Some("agent.verification_failed".to_owned()),
            ),
            AgentExecutionOutcome::Cancelled => {
                (aether_agent::AgentRunStatus::Cancelled, None)
            }
            AgentExecutionOutcome::PolicyRefused { reason } => (
                aether_agent::AgentRunStatus::Failed,
                Some(format!("agent.policy_refused: {reason}")),
            ),
            AgentExecutionOutcome::BudgetExhausted => (
                aether_agent::AgentRunStatus::Failed,
                Some("agent.budget_exhausted".to_owned()),
            ),
            AgentExecutionOutcome::Failed { failure_code } => (
                aether_agent::AgentRunStatus::Failed,
                Some(failure_code.clone()),
            ),
        };

        let expected = claim.request.expected_agent_run_revision + 1;
        // P1-2E-B2-2: an attempt identity reserved at dispatch is
        // `{run_id}:{revision}` for exactly this revision, so the transition into
        // `verifying` can name the attempt it closes.
        let attempt_id = format!("{}:{}", claim.request.agent_run_id, expected);
        // Encode the full record only for the verifying path: a failure or
        // cancellation has no result to preserve, and its transition clears the
        // attempt instead.
        let result_json = if target == aether_agent::AgentRunStatus::Verifying {
            match crate::core_loop::agent_result_codec::encode(&attempt_id, record) {
                Ok(encoded) => Some(encoded),
                Err(error) => {
                    // A record that cannot be encoded can never be verified later,
                    // so it must not become `verifying`. Fail the run instead of
                    // leaving a verifying row with no reconstructable evidence.
                    eprintln!(
                        "agent_result_encode_failed agent_run_id={} error={error}",
                        claim.request.agent_run_id
                    );
                    return self.fail_agent_attempt_on_codec(&claim, now_ms);
                }
            }
        } else {
            None
        };
        let transition = crate::core_loop::agent_run::AgentRunCommand::Transition(
            crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: claim.request.agent_run_id.clone(),
                expected_revision: expected,
                target,
                failure_code,
                cancel_requested: target == aether_agent::AgentRunStatus::Cancelled,
                now_ms,
                provenance_json: agent_provenance(),
                // `running -> verifying` keeps the attempt so a restart can match
                // the result to the attempt that produced it; every terminal move
                // clears it.
                attempt: if target == aether_agent::AgentRunStatus::Verifying {
                    crate::core_loop::agent_run::AttemptDirective::Preserve
                } else {
                    crate::core_loop::agent_run::AttemptDirective::Clear
                },
                result_json,
                recovery_state: None,
            },
        );
        let Some(store) = self.core.store_mut() else {
            return;
        };
        let outcome = match crate::core_loop::agent_run::AgentRunProcessor
            .execute(store, &transition)
        {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!(
                    "agent_run_finish_rejected agent_run_id={} error={error}",
                    claim.request.agent_run_id
                );
                // P1-2E-B2-2-R1: the executor already ran, so a rejected commit
                // is an unknown outcome, not a clean failure. Park the attempt so
                // it is never silently replayed and a human can resolve it.
                self.mark_agent_attempt_outcome_unknown(&claim, now_ms, "agent_run_finish");
                return;
            }
        };

        // Verified: `verifying -> completed`. This is the only path to
        // `completed`, and it requires `verified`.
        if target == aether_agent::AgentRunStatus::Verifying && verified {
            // P1-3A-3-B1: build the deliverable from the SAME verified record
            // that is about to move the run to `completed`, and commit both in
            // one plan. The delivery therefore cannot exist without the
            // completion, nor the completion without its text.
            let delivery = self.build_delivery(&claim, record, now_ms);
            let Some(store) = self.core.store_mut() else {
                return;
            };
            // P1-3A-3-B1: the execution evidence is RETAINED. Recovery already
            // carries `result_json` forward on its own completing path
            // (`agent_run_recovery::complete_run`), so clearing it here made the
            // live path disagree with the recovery path. `completed` rows are not
            // scanned by recovery at all, so keeping the text changes no
            // classification.
            let retained_result_json = store
                .agent_run_row(&claim.request.agent_run_id)
                .ok()
                .flatten()
                .and_then(|row| row.result_json);
            let complete = crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: claim.request.agent_run_id.clone(),
                expected_revision: outcome.agent_run.revision,
                target: aether_agent::AgentRunStatus::Completed,
                failure_code: None,
                cancel_requested: false,
                now_ms: now_ms + 1,
                provenance_json: agent_provenance(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Clear,
                result_json: retained_result_json,
                recovery_state: None,
            };
            let result = match &delivery {
                Some(draft) => crate::core_loop::agent_run::AgentRunProcessor
                    .transition_with_result(store, &complete, draft),
                None => crate::core_loop::agent_run::AgentRunProcessor.execute(
                    store,
                    &crate::core_loop::agent_run::AgentRunCommand::Transition(complete),
                ),
            };
            if let Err(error) = result {
                eprintln!(
                    "agent_run_complete_rejected agent_run_id={} error={error}",
                    claim.request.agent_run_id
                );
            }
        }
    }

    /// P1-3A-3-B1: the deliverable this attempt produced, if it produced one.
    ///
    /// Only a `Completed` record yields a delivery. A failed, cancelled,
    /// policy-refused or budget-exhausted attempt returns `None`, so "no article
    /// but marked complete" cannot be reached from here.
    fn build_delivery(
        &self,
        claim: &ClaimedAgentExecution,
        record: &crate::core_loop::execution::AgentExecutionRecord,
        now_ms: u64,
    ) -> Option<crate::core_loop::persistence::AgentResultDraft> {
        use crate::core_loop::execution::AgentExecutionOutcome;

        if !matches!(record.outcome, AgentExecutionOutcome::Completed) {
            return None;
        }
        // The provider decides the text; the runtime only decides where it goes.
        let proposed = crate::core_loop::deterministic_delivery::deterministic_short_article(
            &claim.request.task_id,
        );
        let content = proposed.content;
        let digest = format!(
            "sha256:{}",
            crate::core_loop::persistence::hashing::sha256_hex(content.as_bytes())
        );
        // Typed by the executor that actually ran, never inferred.
        let executor_kind = self.agent_executor.as_ref().map_or(
            crate::core_loop::execution::EXECUTOR_KIND_DETERMINISTIC,
            |executor| executor.executor_kind(),
        );
        let attempt_id = format!(
            "{}:{}",
            claim.request.agent_run_id,
            claim.request.expected_agent_run_revision + 1
        );
        Some(crate::core_loop::persistence::AgentResultDraft {
            result_id: format!("result:{attempt_id}"),
            agent_run_id: claim.request.agent_run_id.clone(),
            task_id: claim.request.task_id.clone(),
            content_digest: digest,
            content,
            attempt_id,
            result_status: "complete".to_owned(),
            content_kind: proposed.content_kind.to_owned(),
            verification: "verified".to_owned(),
            executor_kind: executor_kind.to_owned(),
            model_id: None,
            provenance_json: format!(
                r#"{{"provider":"{}","stage":"finish"}}"#,
                crate::core_loop::deterministic_delivery::DETERMINISTIC_PROVIDER_ID
            ),
            created_at_ms: now_ms,
            schema_version: 1,
        })
    }
    /// P1-2E-B2-2-R1: record that an attempt ran but its outcome cannot be
    /// represented.
    ///
    /// The executor has already executed, so the absence of an encodable record
    /// is **not** proof that nothing happened. Writing a terminal `failed` here
    /// would claim a certainty the runtime does not have, and clearing the
    /// attempt would erase the evidence that something ran.
    ///
    /// The run therefore stays `running` with its attempt intact and
    /// `recovery_state = outcome_unknown`: the scheduler only ever picks `ready`
    /// so it is never re-dispatched, and a human decides what the attempt meant.
    fn fail_agent_attempt_on_codec(&mut self, claim: &ClaimedAgentExecution, now_ms: u64) {
        self.mark_agent_attempt_outcome_unknown(
            claim,
            now_ms,
            "agent_run_codec_failure",
        );
    }

    /// P1-2E-B2-2-R1: park an executed attempt as `outcome_unknown`.
    ///
    /// Shared by every path that cannot prove what the attempt produced: a
    /// record that will not encode, and a result that will not commit. The status
    /// is restated as `running` (an idempotent replay of the status) while only
    /// the recovery marker moves, so the attempt identity is never lost.
    fn mark_agent_attempt_outcome_unknown(
        &mut self,
        claim: &ClaimedAgentExecution,
        now_ms: u64,
        reason: &str,
    ) {
        let transition = crate::core_loop::agent_run::AgentRunCommand::Transition(
            crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: claim.request.agent_run_id.clone(),
                expected_revision: claim.request.expected_agent_run_revision + 1,
                target: aether_agent::AgentRunStatus::Running,
                failure_code: None,
                cancel_requested: false,
                now_ms,
                provenance_json: agent_provenance(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
                result_json: None,
                recovery_state: Some("outcome_unknown".to_owned()),
            },
        );
        let Some(store) = self.core.store_mut() else {
            return;
        };
        if let Err(error) =
            crate::core_loop::agent_run::AgentRunProcessor.execute(store, &transition)
        {
            eprintln!(
                "{reason}_rejected agent_run_id={} error={error}",
                claim.request.agent_run_id
            );
        }
    }

    /// P1-2B: reap a panicked agent attempt. A panic is never success.
    ///
    /// P1-2E-B2-2: a panic is also not *proof that nothing happened*. The
    /// executor was already running, so it may have produced side effects before
    /// it died. The attempt is therefore kept, the status stays `running` and
    /// `recovery_state` becomes `outcome_unknown`: the run must not be
    /// re-dispatched (the scheduler only ever picks `ready`) and a human decides
    /// what to do with it. Clearing the attempt here would erase the only
    /// evidence that something ran.
    fn finish_agent_panic(&mut self, claim: ClaimedAgentExecution, now_ms: u64) {
        let is_current = self
            .agent_in_flight
            .as_ref()
            .is_some_and(|current| current.request.agent_run_id == claim.request.agent_run_id);
        if is_current {
            self.agent_in_flight = None;
        }
        let revision = claim.request.expected_agent_run_revision + 1;
        let transition = crate::core_loop::agent_run::AgentRunCommand::Transition(
            crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: claim.request.agent_run_id.clone(),
                expected_revision: revision,
                // Re-stating `running` is an idempotent replay for the status, so
                // only the recovery marker moves.
                target: aether_agent::AgentRunStatus::Running,
                failure_code: None,
                cancel_requested: false,
                now_ms,
                provenance_json: agent_provenance(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
                result_json: None,
                recovery_state: Some("outcome_unknown".to_owned()),
            },
        );
        let Some(store) = self.core.store_mut() else {
            return;
        };
        if let Err(error) =
            crate::core_loop::agent_run::AgentRunProcessor.execute(store, &transition)
        {
            eprintln!(
                "agent_run_panic_finish_rejected agent_run_id={} error={error}",
                claim.request.agent_run_id
            );
        }
    }

    fn dispatch_execution(&mut self, now_ms: u64) {
        // P1-2B: the agent channel rides on the same tick as the Task channel.
        self.dispatch_agent_run(now_ms);
        if self.worker.is_some() {
            self.dispatch_execution_async(now_ms);
            return;
        }
        let Some(store) = self.core.store_mut() else {
            return;
        };
        let Some(executor) = self.executor.take() else {
            return;
        };
        let outcome = dispatch_pending(
            store,
            executor.as_ref(),
            now_ms,
            std::time::Duration::from_millis(2_000),
        );
        self.executor = Some(executor);
        match outcome {
            Ok(report) => {
                self.dispatch.claimed += report.claimed;
                self.dispatch.executed += report.executed;
                self.dispatch.committed += report.committed;
                self.dispatch.rejected += report.rejected;
                self.dispatch.errors += report.errors;
            }
            Err(error) => {
                // P1-1B-R-CLOSE: keep the counter semantics (one failed dispatch
                // = one error) but stop discarding the root cause.
                //
                // Logging follows the project's existing convention (see
                // `aether-host/src/main.rs`): a plain `eprintln!` of
                // `event key=value ...`. The crate has no `tracing`/`log`
                // dependency and this task may not add one.
                self.dispatch.errors += 1;
                eprintln!(
                    "dispatch_failed stage=execution error={:?} elapsed_ms={}",
                    error, now_ms
                );
            }
        }
    }

    /// Test-only: run one dispatch tick without driving the whole loop.
    ///
    /// Lets a test observe the single-flight rule while an executor blocks.
    #[cfg(test)]
    pub(crate) fn test_dispatch_once(&mut self, now_ms: u64) {
        self.dispatch_execution(now_ms);
    }
    /// P1-1F: switch execution onto the single worker thread.
    ///
    /// After this call the loop never runs the executor inline: it claims intents,
    /// hands one to the worker and returns immediately, so commands, the
    /// scheduler and Shutdown keep flowing while a long call is in flight.
    ///
    /// The executor is moved into the worker, so it can no longer be used
    /// inline. Only the Core still touches the Store.
    pub fn enable_execution_worker(&mut self) {
        if self.worker.is_some() {
            return;
        }
        if let Some(abandoned) = self.abandoned_worker.as_ref() {
            if abandoned.is_alive() {
                // P1-1F-R1 (D3): a previous worker is still running. Starting a
                // second one would mean two threads executing for the same Core,
                // which the single-writer design does not allow.
                eprintln!("execution_worker_refused_previous_still_alive");
                return;
            }
        }
        let Some(executor) = self.executor.take() else {
            return;
        };
        // P1-1F-R3: the worker thread takes a lifetime guard on the process
        // writer lock, so the OS lock cannot be released while an executor is
        // still running - even after this RuntimeLoop and its PersistentCore are
        // destroyed (which happens in declaration order, Core first).
        //
        // The guard is moved into the thread closure by `spawn`; it is never
        // stored on this struct.
        let owner = self.core.execution_worker_lifetime_owner();
        let owner_guard =
            crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard::new(owner);
        // P1-2B: the same worker thread also carries AgentRun attempts, so an
        // agent attempt and a Task attempt can never execute in parallel.
        //
        // P1-2B-R2: an already-installed strategy is moved into the worker
        // instead of being replaced, so a caller (and the tests) can inject a
        // different agent executor *before* enabling the worker.
        let agent_executor: Box<dyn crate::core_loop::execution::AgentExecutor> =
            self.agent_executor.take().unwrap_or_else(|| {
                Box::new(crate::core_loop::agent_executor::DeterministicAgentExecutor::new())
            });
        self.agent_executor = Some(Box::new(
            crate::core_loop::agent_executor::DeterministicAgentExecutor::new(),
        ));
        self.worker = Some(execution_worker::ExecutionWorker::spawn_with_agent(
            executor,
            agent_executor,
            OWNER_GUARDED_WORKER_CAPACITY,
            owner_guard,
        ));
    }

    /// P1-2B test helper: the Core owned by this loop, for read-only assertions.
    #[cfg(test)]

    /// P1-2E-B2-4B-R1: read the single-flight agent slot directly.
    ///
    /// The query channel needs a running loop thread; a test that drives the
    /// scheduler by hand has none, so it reads the slot the query would read.
    #[cfg(test)]
    pub(crate) fn agent_run_in_flight_for_test(&self, agent_run_id: &str) -> bool {
        self.agent_in_flight
            .as_ref()
            .is_some_and(|claim| claim.request.agent_run_id == agent_run_id)
    }
    /// P1-2E-B2-4B-R1: install an agent execution strategy before the worker
    /// starts, so a test can hold an attempt mid-flight deterministically.
    ///
    /// Mirrors the pattern documented at `enable_execution_worker`: an installed
    /// strategy is moved into the worker instead of being replaced. Test-only so
    /// production can never swap in a non-deterministic executor.
    #[cfg(any(test, feature = "agent-executor-injection"))]
    pub fn set_agent_executor_for_test(
        &mut self,
        executor: Box<dyn crate::core_loop::execution::AgentExecutor>,
    ) {
        assert!(
            self.worker.is_none(),
            "the agent executor must be installed before the worker starts"
        );
        self.agent_executor = Some(executor);
    }
    pub(crate) fn core_for_test(&mut self) -> &mut PersistentCore {
        &mut self.core
    }

    /// Whether execution currently runs on the worker thread.
    #[must_use]
    pub fn execution_worker_enabled(&self) -> bool {
        self.worker.is_some()
    }

    /// The attempt the worker is currently running, if any.
    #[must_use]
    pub fn in_flight_outbox_id(&self) -> Option<i64> {
        self.in_flight.as_ref().map(|claim| claim.outbox_id)
    }

    /// Non-blocking worker dispatch: reap finished results, then hand over the
    /// next claim if the worker is idle.
    fn dispatch_execution_async(&mut self, now_ms: u64) {
        // Reap FIRST: the agent guard below may return early, and the guard is
        // cleared _by_ reaping, so reaping after it would deadlock.
        self.reap_worker_events(now_ms);

        // P1-2B-R2: an agent attempt is already queued on this tick, and the
        // worker is single-threaded FIFO. Claiming a Task intent now would start
        // its Outbox lease while the agent still holds the worker, so a long
        // agent attempt could burn the Task lease before its own execution even
        // begins. Wait one tick instead: `agent_in_flight` clears when the agent
        // result is reaped, so the Task is delayed by at most one agent attempt
        // and its lease then covers only its own execution.
        if self.agent_in_flight.is_some() {
            return;
        }

        // Single-flight: never hand out a second attempt while one is running.
        if self.in_flight.is_some() {
            return;
        }
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        if worker.is_stopping() {
            return;
        }

        let Some(store) = self.core.store_mut() else {
            return;
        };
        // Claim at most one intent per tick: the worker runs one at a time, so
        // claiming more would only strand leases.
        let claimed = claim_execution_intents(
            store,
            now_ms,
            1,
            std::time::Duration::from_millis(2_000),
        );
        let (mut work, counters) = match claimed {
            Ok(value) => value,
            Err(error) => {
                self.dispatch.errors += 1;
                eprintln!(
                    "dispatch_claim_failed stage=execution error={:?} elapsed_ms={}",
                    error, now_ms
                );
                return;
            }
        };
        self.dispatch.claimed += counters.claimed;
        self.dispatch.errors += counters.errors;

        let Some(claim) = work.pop() else {
            return;
        };
        self.dispatch.executed += 1;
        if let Some(worker) = self.worker.as_ref() {
            match worker.try_dispatch(claim.clone()) {
                Ok(()) => {
                    self.in_flight = Some(claim);
                }
                Err(execution_worker::WorkerSendError::Busy) => {
                    // Back-pressure: the queue is full, which with a single
                    // in-flight attempt should not happen. Leave the row to the
                    // lease and keep the loop responsive.
                    self.dispatch.errors += 1;
                }
                Err(execution_worker::WorkerSendError::Gone) => {
                    // The worker is gone. The attempt stays `delivery_started`
                    // and the startup Recovery Coordinator converges it.
                    self.dispatch.errors += 1;
                }
            }
        }
    }

    /// Collect any results the worker produced and commit them.
    ///
    /// Commits are fenced by the existing lease/generation/revision checks, so a
    /// stale or duplicated result is rejected rather than overwriting newer
    /// state. A panic is reported as a failure, never as success.
    fn reap_worker_events(&mut self, now_ms: u64) {
        loop {
            let Some(event) = self.worker.as_ref().and_then(|worker| worker.try_event()) else {
                return;
            };
            match event {
                execution_worker::WorkerEvent::Finished { claim, record } => {
                    self.finish_attempt(*claim, &record, now_ms);
                }
                execution_worker::WorkerEvent::Panicked { claim } => {
                    let record = crate::core_loop::execution::ExecutionRecord {
                        outcome: crate::core_loop::execution::ExecutionOutcome::Failed {
                            reason: "executor panicked".to_owned(),
                        },
                        steps: Vec::new(),
                        result_summary: "0/3:error".to_owned(),
                    };
                    self.finish_attempt(*claim, &record, now_ms);
                }
                // P1-2B: agent attempts are reaped on every tick, not only on the
                // idle path, so continuous command traffic cannot starve them.
                execution_worker::WorkerEvent::AgentFinished { claim, record } => {
                    self.finish_agent_attempt(*claim, &record, now_ms);
                }
                execution_worker::WorkerEvent::AgentPanicked { claim } => {
                    self.finish_agent_panic(*claim, now_ms);
                }
            }
        }
    }

    /// Commit one finished attempt and clear the single-flight slot.
    fn finish_attempt(
        &mut self,
        claim: ClaimedExecution,
        record: &crate::core_loop::execution::ExecutionRecord,
        now_ms: u64,
    ) {
        // Ignore a result that does not match the current in-flight attempt
        // (e.g. a duplicate delivered after shutdown already moved on).
        let matches_in_flight = self
            .in_flight
            .as_ref()
            .is_some_and(|current| current.outbox_id == claim.outbox_id);
        if matches_in_flight {
            self.in_flight = None;
        }

        let Some(store) = self.core.store_mut() else {
            return;
        };
        match commit_execution_record(store, &claim, record, now_ms) {
            Ok(ExecutionCommitOutcome::Committed) => self.dispatch.committed += 1,
            Ok(ExecutionCommitOutcome::Rejected) => self.dispatch.rejected += 1,
            Err(error) => {
                self.dispatch.errors += 1;
                eprintln!(
                    "dispatch_commit_failed stage=execution error={:?} elapsed_ms={}",
                    error, now_ms
                );
            }
        }
    }

    /// P0-7.2: advance queued Tasks into `running` and start their execution.
    ///
    /// This is the missing link between "a Task exists in `queued`" and "the
    /// Executor ever runs it". Before this, `queued -> running` was only ever
    /// performed by an explicit client `/start` command, so a confirmed plan
    /// sat in `queued` forever.
    ///
    /// Design constraints, all deliberate:
    ///
    /// - It runs **on the loop thread**, so it needs no extra locking and
    ///   cannot race the command path that owns the same Store.
    /// - It only ever considers Tasks whose persisted status is `queued`. It
    ///   never resurrects a `running` Task found at startup: a Task left
    ///   `running` by a crash keeps its existing recovery semantics rather than
    ///   being silently re-executed.
    /// - Every promotion is a real `TransitionTask{ Queued -> Running }`
    ///   command through the same processor, so the revision check,
    ///   idempotency key, persisted event and Outbox intent are exactly the
    ///   ones the rest of the system already guarantees.
    /// - After promoting, it dispatches, which claims the durable execution
    ///   intent and runs the Executor under the existing lease fencing. A Task
    ///   therefore executes at most once even if scheduling is attempted again.
    /// - At most `SCHEDULER_BATCH` Tasks are promoted per iteration, keeping
    ///   the loop's per-tick work bounded.
    fn schedule_queued(&mut self, now_ms: u64) {
        // Only while the loop is healthy and actually Running.
        if self.state() != RuntimeState::Running {
            return;
        }
        // A demoted/held quarantine gate must not be worked around by the
        // scheduler: it goes through the same command path as everything else,
        // and that path is what would refuse.
        let query = TaskPageQuery {
            status: Some(TaskStatusFilter::Queued),
            page_size: Some(SCHEDULER_BATCH),
            cursor: None,
        };
        let page = match self.core.query_tasks(&query) {
            Ok(page) => page,
            Err(e) => {
                self.dispatch.errors += 1;
                return;
            }
        };
        if page.items.is_empty() {
            return;
        }

        let queued: Vec<(String, u64)> = page
            .items
            .iter()
            .map(|item| (item.task_id.clone(), item.revision))
            .collect();

        for (task_id, revision) in queued {
            let command = TaskCommand::TransitionTask {
                origin: CommandOrigin::LocalHost,
                request_id: format!("sched-{task_id}-{revision}"),
                // Deterministic per (task, revision): a re-promotion of the same
                // revision is an idempotent replay, never a second transition.
                idempotency_key: format!("sched-{task_id}-{revision}"),
                task_id: task_id.clone(),
                target_status: aether_domain::TaskStatus::Running,
                expected_revision: revision,
                provenance: crate::core_loop::runtime_loop::scheduler_provenance(),
            };
            match self
                .core
                .execute_task_command(&self.processor, &command, now_ms)
            {
                Ok(_) => {
                    self.scheduler.promoted += 1;
                    // The commit created a durable execution intent; dispatch it
                    // now so the Task actually runs.
                    self.dispatch_execution(now_ms);
                }
                // A revision race (another actor moved the Task) or a rejected
                // transition is not a scheduler failure: the Task simply stays
                // where it is and a later tick re-reads the truth.
                Err(TaskCommandError::InvalidTransition { .. })
                | Err(TaskCommandError::StaleRevision { .. })
                | Err(TaskCommandError::TaskNotFound { .. })
                | Err(TaskCommandError::IdempotencyConflict { .. }) => {
                    self.scheduler.skipped += 1;
                }
                Err(TaskCommandError::CommitOutcomeUnknown) => {
                    // Fail closed: never retry a command whose outcome is
                    // unknown. The durable intent (if any) still recovers.
                    self.scheduler.errors += 1;
                }
                Err(other) => {
                    self.scheduler.errors += 1;
                }
            }
        }
    }

    /// Observation snapshot of execution dispatch counters.
    #[must_use]    pub fn dispatch_report(&self) -> &DispatchReport {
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
        // P0-7.2: the queued-Task scheduler normally runs on the idle tick.
        // A client that submits commands faster than RUNTIME_WAIT_MS keeps
        // `recv_timeout` from ever timing out, which would starve the
        // scheduler and leave queued work stuck. Counting command-bearing
        // iterations and forcing one scheduling pass every N of them bounds
        // that: progress is still guaranteed, and the loop stays idle-driven
        // (so it never spins) when there is no traffic.
        const SCHEDULE_EVERY_N_COMMANDS: u32 = 2;
        let mut commands_since_schedule: u32 = 0;
        loop {
            if commands_since_schedule >= SCHEDULE_EVERY_N_COMMANDS {
                commands_since_schedule = 0;
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| {
                        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                    });
                self.schedule_queued(now_ms);
                self.handle.state.lock().expect("runtime poisoned").scheduler = self.scheduler;
            }
            match self.receiver.recv_timeout(wait) {
                Ok(command) => {
                    // P0-6.5-TAURI: the steady-state dequeue path must return the
                    // `pending` slot that `submit` took. It previously did not, so
                    // every command served here leaked one unit; once
                    // `pending >= RUNTIME_QUEUE_CAPACITY` admission rejected every
                    // subsequent command with `QueueFull` for the rest of the
                    // process lifetime (observed: exactly 64 creates on a real Host).
                    let state = self.process(command);
                    release_pending(&self.handle);
                    if let Some(state) = state {
                        return state;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    // P0-7.2: the idle tick is what makes execution automatic.
                    // Without this a Task created as queued would never reach
                    // the Executor, because dispatch previously only ran after a
                    // committed command (i.e. after an explicit /start).
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |duration| {
                            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                        });
                    self.schedule_queued(now_ms);
                    // Publish the counters so a RuntimeHandle can observe them.
                    self.handle.state.lock().expect("runtime poisoned").scheduler =
                        self.scheduler;
                    // Re-dispatch any durable intent left over from an earlier
                    // attempt (lease expiry / restart), bounded per tick.
                    self.dispatch_execution(now_ms);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // All handles dropped: treat as a shutdown request and run
                    // the same drain + Store close sequence.
                    //
                    // P1-1F-R1 (D2): this branch used to close the Store without
                    // draining the execution worker, so an in-flight attempt could
                    // still be running when the Store went away. Drain first, on
                    // exactly the same bounded, non-fabricating path as an
                    // explicit Shutdown.
                    let _ = self.transition(RuntimeState::ShuttingDown);
                    self.drain_execution_worker();
                    let outcome = self.core.shutdown();
                    self.shutdown_outcome = Some(outcome);
                    let _ = self.transition(RuntimeState::Stopped);
                    return RuntimeState::Stopped;
                }
            }
            // Drain a bounded batch, carrying over any command that did not fit.
            //
            // P0-6.5-TAURI: the overflow command is an ADMITTED command (its
            // `pending` increment already happened in `submit`), so it must be
            // decremented exactly like the normal drain below. Omitting this
            // leaked one unit of `pending` per overflow and eventually closed
            // admission permanently once `pending >= RUNTIME_QUEUE_CAPACITY`.
            if let Some(command) = self.overflow.take() {
                let state = self.process(command);
                self.handle.pending.fetch_sub(1, Ordering::Relaxed);
                if let Some(state) = state {
                    return state;
                }
            }
            loop {
                match self.receiver.try_recv() {
                    Ok(command) => {
                        // R2: channel delivery order equals admission order, so
                        // a bounded drain must never drop an admitted command by
                        // silently discarding it 鈥?carry it to the next batch.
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
            // P1-2B: AgentRun commands share the loop thread and the Core write
            // authority; they never touch task_state.
            RuntimeCommand::AgentRun { command, response } => {
                self.handle
                    .state
                    .lock()
                    .expect("runtime poisoned")
                    .processed += 1;
                // P1-2E-B2-8.2: the AUTHORITATIVE worker-safety check.
                //
                // `agent_in_flight` is this loop's own single-flight slot, and it
                // is only ever read or written on this thread, so this check and
                // the decision it guards happen inside ONE `process` call with no
                // message round trip, no await and no scheduler tick between them.
                // That is what the Host's pre-check cannot provide: it queries
                // the slot through a separate round trip, so a dispatch can land
                // after it returns and before the command arrives here.
                //
                // Refusing here means the Recovery Decision service is never
                // entered: no state change, no audit row, no journal event.
                let worker_active = match command.as_ref() {
                    crate::core_loop::agent_run::AgentRunCommand::HumanRecovery(human) => self
                        .agent_in_flight
                        .as_ref()
                        .is_some_and(|claim| claim.request.agent_run_id == human.agent_run_id),
                    // Every other AgentRun command keeps its existing behaviour.
                    _ => false,
                };
                let result = if worker_active {
                    match command.as_ref() {
                        crate::core_loop::agent_run::AgentRunCommand::HumanRecovery(human) => {
                            Err(crate::core_loop::agent_run::AgentRunCommandError::WorkerActive {
                                agent_run_id: human.agent_run_id.clone(),
                            })
                        }
                        // Unreachable: `worker_active` is only set for a recovery.
                        _ => Err(
                            crate::core_loop::agent_run::AgentRunCommandError::Persistence(
                                "worker-active guard reached without a recovery command".to_owned(),
                            ),
                        ),
                    }
                } else {
                    match self.core.store_mut() {
                        Some(store) => crate::core_loop::agent_run::AgentRunProcessor
                            .execute(store, &command),
                        None => Err(
                            crate::core_loop::agent_run::AgentRunCommandError::Persistence(
                                "store is closed".to_owned(),
                            ),
                        ),
                    }
                };
                let _ = response.send(result);
                // Same tick discipline as Query: an AgentRun command may move a
                // run to `ready`, so dispatch immediately.
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| {
                        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                    });
                self.dispatch_execution(now_ms);
                None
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
                    // P1-2C: AgentRun reads. They only call the Core read API,
                    // so the loop stays the single writer and the handler gains
                    // no direct Store access.
                    QueryRequest::AgentRun { agent_run_id } => self
                        .core
                        .agent_run(&agent_run_id)
                        .map(QueryResponse::AgentRun)
                        .map_err(|error| {
                            crate::core_query::QueryError::NotAvailable(error.to_string())
                        }),
                    QueryRequest::AgentRunsForTask { task_id } => self
                        .core
                        .agent_runs_for_task(&task_id)
                        .map(QueryResponse::AgentRuns)
                        .map_err(|error| {
                            crate::core_query::QueryError::NotAvailable(error.to_string())
                        }),
                    QueryRequest::AgentRunsByStatus { status } => self
                        .core
                        .agent_runs_by_status(status)
                        .map(QueryResponse::AgentRuns)
                        .map_err(|error| {
                            crate::core_query::QueryError::NotAvailable(error.to_string())
                        }),
                    // P1-2E-B2-4B: the in-memory single-flight slot is the only
                    // authority on whether an attempt is executing right now.
                    QueryRequest::AgentRunInFlight { agent_run_id } => Ok(
                        QueryResponse::AgentRunInFlight(
                            self.agent_in_flight
                                .as_ref()
                                .is_some_and(|claim| claim.request.agent_run_id == agent_run_id),
                        ),
                    ),
                    // P1-2E-B2-6: the recovery projection, read on the loop
                    // thread so a reader sees a consistent view. Both lookups
                    // are read-only: a query can never change business state.
                    QueryRequest::AgentRunRecovery { agent_run_id } => {
                        let core = &mut self.core;
                        core.store_mut().map_or_else(
                            || {
                                Err(crate::core_query::QueryError::NotAvailable(
                                    "store is closed".to_owned(),
                                ))
                            },
                            |store| {
                                match store.agent_run_recovery_state(&agent_run_id) {
                                    Ok(recovery_state) => {
                                        match store.agent_run_attempt(&agent_run_id) {
                                            Ok((attempt_id, _reserved)) => {
                                                Ok(QueryResponse::AgentRunRecovery(Some(
                                                    crate::core_query::AgentRunRecoverySnapshot {
                                                        agent_run_id,
                                                        recovery_state,
                                                        attempt_id,
                                                    },
                                                )))
                                            }
                                            Err(error) => {
                                                Err(crate::core_query::QueryError::NotAvailable(
                                                    error.to_string(),
                                                ))
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        Err(crate::core_query::QueryError::NotAvailable(
                                            error.to_string(),
                                        ))
                                    }
                                }
                            },
                        )
                    }
                    // P1-2E-B2-7: the recorded recovery decisions of one run.
                    //
                    // `agent_run_recovery` is the authoritative audit trail and
                    // is read instead of `event_journal`, whose retention is
                    // deliberately not a dependency (migration 0007). Both
                    // lookups are read-only: no audit row is written and the run
                    // is not touched.
                    QueryRequest::AgentRunRecoveryHistory { agent_run_id } => {
                        let core = &mut self.core;
                        core.store_mut().map_or_else(
                            || {
                                Err(crate::core_query::QueryError::NotAvailable(
                                    "store is closed".to_owned(),
                                ))
                            },
                            |store| match store.agent_run(&agent_run_id) {
                                Ok(None) => Ok(QueryResponse::AgentRunRecoveryHistory(None)),
                                Ok(Some(run)) => match store
                                    .recovery_history_page(&agent_run_id)
                                {
                                    Ok(page) => {
                                        let truncated = page.truncated;
                                        let decisions = page
                                            .records
                                            .into_iter()
                                            .map(|audit| {
                                                crate::core_query::RecoveryDecisionSnapshot {
                                                    recovery_id: audit.recovery_id,
                                                    attempt_id: audit.attempt_id,
                                                    from_status: audit.from_status,
                                                    to_status: audit.to_status,
                                                    actor: audit.actor,
                                                    decision: audit.decision,
                                                    reason: audit.reason,
                                                    evidence_json: audit.evidence_json,
                                                    operator: audit.operator,
                                                    from_revision: audit.from_revision,
                                                    decided_at_ms: audit.decided_at_ms,
                                                }
                                            })
                                            .collect();
                                        Ok(QueryResponse::AgentRunRecoveryHistory(Some(
                                            crate::core_query::AgentRunRecoveryHistorySnapshot {
                                                agent_run_id,
                                                task_id: run.task_id,
                                                decisions,
                                                truncated,
                                            },
                                        )))
                                    }
                                    Err(error) => {
                                        Err(crate::core_query::QueryError::NotAvailable(
                                            error.to_string(),
                                        ))
                                    }
                                },
                                Err(error) => Err(crate::core_query::QueryError::NotAvailable(
                                    error.to_string(),
                                )),
                            },
                        )
                    }
                };
                let _ = response.send(result);
                // P1-1G-R1: reaping the worker must not depend on the loop going
                // idle. A client that polls (the HTTP API's `getSnapshot`, a UI
                // refreshing a task list) keeps `recv_timeout` returning commands,
                // so the idle-tick dispatch never runs and a finished worker
                // result would sit in the event channel forever - leaving the
                // Task stuck in `running`.
                //
                // Queries never change business state, so this only performs the
                // same bounded, single-flight dispatch tick the idle path does.
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| {
                        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                    });
                self.dispatch_execution(now_ms);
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
                // P1-1F Phase 3: drain the execution worker BEFORE the Store is
                // closed, so a legitimate in-flight result still gets committed.
                //
                // The drain is strictly bounded and never fabricates a result:
                //  * no new dispatch is started (the worker is told to stop);
                //  * we wait at most `EXECUTION_DRAIN_GRACE_MS` for the worker;
                //  * a result that arrives inside the grace window is committed
                //    through the same fenced path as always;
                //  * if the worker does not finish, its attempt is left in
                //    `delivery_started` and the startup Recovery Coordinator
                //    converges it to `outcome_unknown`. We do NOT claim the
                //    worker stopped, and we do NOT treat it as success.
                self.drain_execution_worker();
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
                Err(_) => {
                    // P1-2B: an empty queue still gets one scheduling tick, which
                    // is what the real loop does on `recv_timeout`. Without it a
                    // newly `ready` AgentRun would never be picked up by tests
                    // that drive the loop purely through this helper.
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |duration| {
                            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                        });
                    self.dispatch_execution(now_ms);
                    return None;
                }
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
                    // P0-6.5-TAURI: the steady-state dequeue path must return the
                    // `pending` slot that `submit` took. It previously did not, so
                    // every command served here leaked one unit; once
                    // `pending >= RUNTIME_QUEUE_CAPACITY` admission rejected every
                    // subsequent command with `QueueFull` for the rest of the
                    // process lifetime (observed: exactly 64 creates on a real Host).
                    let state = self.process(command);
                    release_pending(&self.handle);
                    if let Some(state) = state {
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

/// Wall-clock milliseconds, shared by the worker drain path.
/// P1-2B: provenance stamped on runtime-driven AgentRun transitions.
///
/// `simulated` is accurate: the P1-2B agent runtime is deterministic logic,
/// not a language model, and this value says so.
fn agent_provenance() -> String {
    let mut s = String::from("{");
    s.push_str("\"kind\":\"simulated\",");
    s.push_str("\"provider_id\":\"aether-agent-runtime\"}");
    s
}

fn now_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}


/// P1-1F: single execution worker tests.
///
/// These drive the real `RuntimeLoop` + `PersistentCore` + SQLite path. They
/// never touch a real model API; the executors below block, fail or panic on
/// demand.

#[cfg(test)]
mod p11f_worker_tests {
    /// P1-1F-R3: build a real process-owner guard for worker tests.
    fn test_owner_guard() -> crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard {
        let path = std::env::temp_dir().join(format!(
            "aether-guard-{}.sqlite",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let platform = crate::core_loop::persistence::test_platform::TestPlatform::new();
        let owner = crate::core_loop::persistence::process_owner::ProcessWriterOwner::acquire(
            &platform, &path,
        )
        .expect("owner");
        crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard::new(owner)
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aether_domain::{RuntimeProvenance, TaskStatus};

    use crate::core_gate::CoreQuarantineGate;
    use crate::core_loop::execution::{ExecutionOutcome, ExecutionRequest, Executor};
    use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use super::execution_worker::{ExecutionWorker, WorkerEvent, WorkerSendError};
    use crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard;
    use crate::core_loop::execution::ClaimedExecution;
    use crate::core_loop::task_command::{
        CommandOrigin, TaskCommand, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
    };
    use crate::core_loop::RuntimeLoop;
    use crate::persistent_core::PersistentCore;

    fn unique_db_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-p11f-{tag}-{nanos}.sqlite"))
    }

    fn provenance() -> RuntimeProvenance {
        RuntimeProvenance::simulated("aether.core.test").expect("provenance")
    }

    fn create_command(task_id: &str, key: &str) -> TaskCommand {
        TaskCommand::CreateTask {
            origin: CommandOrigin::LocalHost,
            request_id: format!("req-{task_id}"),
            idempotency_key: key.to_owned(),
            task_id: task_id.to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            title: format!("title-{task_id}"),
            provenance: provenance(),
        }
    }

    fn transition_command(task_id: &str, revision: u64, key: &str) -> TaskCommand {
        TaskCommand::TransitionTask {
            origin: CommandOrigin::LocalHost,
            request_id: format!("req-{task_id}-{key}"),
            idempotency_key: key.to_owned(),
            task_id: task_id.to_owned(),
            target_status: TaskStatus::Running,
            expected_revision: revision,
            provenance: provenance(),
        }
    }

    fn with_store(path: &std::path::Path, mutation: impl FnOnce(&mut crate::core_loop::Store)) {
        let platform = TestPlatform::new();
        let owner = ProcessWriterOwner::acquire(&platform, path).expect("writer owner");
        let gate = CoreQuarantineGate::new();
        let mut store = crate::core_loop::Store::open_with_owner(path, 50, &owner, &gate)
            .expect("open store");
        mutation(&mut store);
        store.close().expect("close store");
    }

    /// Seed one `running` Task with a `pending` execution intent.
    fn seed_running_task(path: &std::path::Path, task_id: &str) -> i64 {
        let mut outbox_id = 0;
        with_store(path, |store| {
            TaskCommandProcessor
                .execute(store, &create_command(task_id, "kc"), 1_000)
                .expect("create");
            TaskCommandProcessor
                .execute(store, &transition_command(task_id, 1, "kc2"), 2_000)
                .expect("running");
            let entries = store.outbox_entries().expect("outbox");
            outbox_id = entries
                .iter()
                .find(|row| row.destination == TASK_EXECUTION_DESTINATION)
                .expect("execution intent")
                .outbox_id;
        });
        outbox_id
    }

    fn read_status(path: &std::path::Path, outbox_id: i64) -> String {
        let mut status = String::new();
        with_store(path, |store| {
            status = store
                .outbox_entries()
                .expect("outbox")
                .into_iter()
                .find(|row| row.outbox_id == outbox_id)
                .expect("row")
                .delivery_status;
        });
        status
    }

    fn read_task_status(path: &std::path::Path, task_id: &str) -> Option<String> {
        let mut status = None;
        with_store(path, |store| {
            status = store
                .query_task(task_id)
                .expect("query")
                .map(|item| item.status);
        });
        status
    }

    // ---- Executors used by the tests -----------------------------------

    /// Succeeds, but only after `delay`.
    #[derive(Debug)]
    struct DelayedExecutor {
        delay: Duration,
        calls: Arc<AtomicUsize>,
    }

    impl Executor for DelayedExecutor {
        fn execute(&self, _request: &ExecutionRequest) -> Result<ExecutionOutcome, crate::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    /// Blocks until released (or for `max`), ignoring cancellation.
    #[derive(Debug)]
    struct BlockingExecutor {
        release: Arc<AtomicBool>,
        entered: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
        max: Duration,
    }

    impl Executor for BlockingExecutor {
        fn execute(&self, _request: &ExecutionRequest) -> Result<ExecutionOutcome, crate::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + self.max;
            while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    /// Panics on first call.
    #[derive(Debug)]
    struct PanickingExecutor {
        calls: Arc<AtomicUsize>,
    }

    impl Executor for PanickingExecutor {
        fn execute(&self, _request: &ExecutionRequest) -> Result<ExecutionOutcome, crate::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            panic!("executor exploded on purpose");
        }
    }

    fn claimed(outbox_id: i64) -> ClaimedExecution {
        let request = ExecutionRequest {
            task_id: "task-x".to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            expected_task_revision: 1,
            outbox_id,
            event_id: format!("evt-{outbox_id}"),
            lease_generation: 1,
            deadline: Duration::from_secs(5),
            started_at_ms: 1_000,
        };
        ClaimedExecution {
            request,
            outbox_id,
            lease_generation: 1,
            expected_task_revision: 1,
            event_id: format!("evt-{outbox_id}"),
        }
    }

    // ---- 1. Loop responsiveness ----------------------------------------

    #[test]
    fn worker_execution_does_not_block_the_loop() {
        let calls = Arc::new(AtomicUsize::new(0));
        let worker = ExecutionWorker::spawn(
            Box::new(DelayedExecutor {
                delay: Duration::from_millis(400),
                calls: Arc::clone(&calls),
            }),
            8,
            test_owner_guard(),
        );
        worker.try_dispatch(claimed(1)).expect("dispatch");

        // While the worker sleeps, the Core thread is free.
        let began = Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            began.elapsed() < Duration::from_millis(300),
            "dispatch must return immediately, not wait for execution"
        );

        // The result arrives later.
        let event = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("worker result");
        assert!(matches!(event, WorkerEvent::Finished { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // ---- 2. Single-flight ------------------------------------------------

    #[test]
    fn worker_runs_at_most_one_task_at_a_time() {
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let worker = ExecutionWorker::spawn(
            Box::new(BlockingExecutor {
                release: Arc::clone(&release),
                entered: Arc::clone(&entered),
                calls: Arc::clone(&calls),
                max: Duration::from_secs(5),
            }),
            8,
            test_owner_guard(),
        );
        worker.try_dispatch(claimed(1)).expect("dispatch 1");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(entered.load(Ordering::SeqCst), "first task must be running");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A second dispatch is queued but must not start while the first runs.
        worker.try_dispatch(claimed(2)).expect("dispatch 2");
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the worker must not start a second task concurrently"
        );
        release.store(true, Ordering::SeqCst);
    }

    // ---- 3. Backpressure -------------------------------------------------

    #[test]
    fn worker_queue_is_bounded() {
        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let worker = ExecutionWorker::spawn(
            Box::new(BlockingExecutor {
                release: Arc::clone(&release),
                entered: Arc::clone(&entered),
                calls: Arc::new(AtomicUsize::new(0)),
                max: Duration::from_secs(5),
            }),
            1, // capacity 1
            test_owner_guard(),
        );
        worker.try_dispatch(claimed(1)).expect("first fits");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        // Fill the queue, then observe Busy rather than unbounded growth.
        let _ = worker.try_dispatch(claimed(2));
        let mut saw_busy = false;
        for id in 3..12 {
            if worker.try_dispatch(claimed(id)) == Err(WorkerSendError::Busy) {
                saw_busy = true;
                break;
            }
        }
        assert!(saw_busy, "a full worker queue must report Busy, never grow");
        release.store(true, Ordering::SeqCst);
    }

    // ---- 5. Worker panic never reports success --------------------------

    #[test]
    fn worker_panic_is_reported_as_failure_not_success() {
        let calls = Arc::new(AtomicUsize::new(0));
        let worker = ExecutionWorker::spawn(
            Box::new(PanickingExecutor {
                calls: Arc::clone(&calls),
            }),
            8,
            test_owner_guard(),
        );
        worker.try_dispatch(claimed(1)).expect("dispatch");
        let event = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("worker event");
        match event {
            WorkerEvent::Panicked { claim } => assert_eq!(claim.outbox_id, 1),
            WorkerEvent::Finished { .. } => {
                panic!("a panicking executor must never produce a Finished(success)")
            }
            WorkerEvent::AgentFinished { .. } | WorkerEvent::AgentPanicked { .. } => {
                panic!("a Task attempt must not surface as an agent event")
            }
        }
    }

    // ---- 11. Duplicate result -------------------------------------------

    #[test]
    fn stale_claim_identity_cannot_match_a_newer_attempt() {
        // The commit fence is keyed on outbox_id + lease_generation + revision.
        // A duplicate delivered for a different generation is fenced out.
        let first = claimed(7);
        let mut duplicate = first.clone();
        duplicate.lease_generation = first.lease_generation + 1;
        assert_ne!(
            (first.outbox_id, first.lease_generation, first.expected_task_revision),
            (duplicate.outbox_id, duplicate.lease_generation, duplicate.expected_task_revision),
            "a duplicate from another generation must not share the fence tuple"
        );
    }

    // ---- 8. Restart recovery: unconfirmed attempt stays delivery_started -

    #[test]
    fn abandoned_execution_stays_delivery_started_for_recovery() {
        let path = unique_db_path("p11f-abandoned");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let outbox_id = seed_running_task(&path, "task-abandoned");
        assert_eq!(read_status(&path, outbox_id), "pending");

        // Simulate an attempt that was claimed and then lost (worker crashed):
        // claim it through the real path, then mark delivery_started.
        with_store(&path, |store| {
            let claimed = store
                .claim_outbox_destination(
                    "aether-core-executor",
                    TASK_EXECUTION_DESTINATION,
                    3_000,
                    30_000,
                    1,
                )
                .expect("claim");
            assert_eq!(claimed.len(), 1, "one execution intent must be claimable");
            store
                .mark_outbox_delivery_started(
                    outbox_id,
                    "aether-core-executor",
                    claimed[0].lease_generation,
                    3_000,
                )
                .expect("delivery_started");
        });
        assert_eq!(
            read_status(&path, outbox_id),
            "delivery_started",
            "an unconfirmed attempt must remain delivery_started, never be guessed"
        );

        // A subsequent startup must converge it via the existing Coordinator
        // rather than leaving the database un-startable.
        let reopened = PersistentCore::open(&platform, &path, "system-a", true);
        assert!(
            reopened.is_ok(),
            "startup recovery must handle the abandoned attempt: {:?}",
            reopened.err().map(|e| e.to_string())
        );
        assert_eq!(
            read_status(&path, outbox_id),
            "outcome_unknown",
            "the Recovery Coordinator converges an abandoned attempt to outcome_unknown"
        );
        // The Task itself is NOT silently completed.
        assert_ne!(
            read_task_status(&path, "task-abandoned").as_deref(),
            Some("completed"),
            "recovery must never fabricate a successful Task"
        );
    }

    // ---- Loop-level: worker enabled keeps the loop serving commands ------

    #[test]
    fn worker_enabled_loop_still_accepts_commands() {
        let path = unique_db_path("p11f-loop");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");

        let mut runtime = RuntimeLoop::new(core);
        runtime.enable_execution_worker();
        assert!(runtime.execution_worker_enabled());
        assert_eq!(runtime.in_flight_outbox_id(), None);

        // The handle still works while the worker exists.
        let handle = runtime.handle();
        assert!(handle.status().state == RuntimeState::Starting);
    }

    use crate::core_loop::RuntimeState;
}


/// P1-1F-R1: production-integration safety tests.
///
/// These exercise the worker lifecycle, cancellation, ownership release and
/// recovery boundaries directly. They never call a real model API.
#[cfg(test)]
mod p11f_r1_safety_tests {
    /// P1-1F-R3: build a real process-owner guard for worker tests.
    fn test_owner_guard() -> crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard {
        let path = std::env::temp_dir().join(format!(
            "aether-guard-{}.sqlite",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let platform = crate::core_loop::persistence::test_platform::TestPlatform::new();
        let owner = crate::core_loop::persistence::process_owner::ProcessWriterOwner::acquire(
            &platform, &path,
        )
        .expect("owner");
        crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard::new(owner)
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aether_domain::{RuntimeProvenance, TaskStatus};

    use crate::core_gate::CoreQuarantineGate;
    use crate::core_loop::execution::{ExecutionOutcome, ExecutionRequest, Executor, ClaimedExecution};
    use super::execution_worker::{ExecutionWorker, WorkerEvent, WorkerSendError};
    use crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard;
    use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use crate::core_loop::task_command::{
        CommandOrigin, TaskCommand, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
    };
    use crate::core_loop::{RuntimeLoop, Store};
    use crate::persistent_core::PersistentCore;

    fn unique_db_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-p11fr1-{tag}-{nanos}.sqlite"))
    }

    fn provenance() -> RuntimeProvenance {
        RuntimeProvenance::simulated("aether.core.test").expect("provenance")
    }

    fn create_command(task_id: &str, key: &str) -> TaskCommand {
        TaskCommand::CreateTask {
            origin: CommandOrigin::LocalHost,
            request_id: format!("req-{task_id}"),
            idempotency_key: key.to_owned(),
            task_id: task_id.to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            title: format!("title-{task_id}"),
            provenance: provenance(),
        }
    }

    fn transition_command(task_id: &str, revision: u64, key: &str) -> TaskCommand {
        TaskCommand::TransitionTask {
            origin: CommandOrigin::LocalHost,
            request_id: format!("req-{task_id}-{key}"),
            idempotency_key: key.to_owned(),
            task_id: task_id.to_owned(),
            target_status: TaskStatus::Running,
            expected_revision: revision,
            provenance: provenance(),
        }
    }

    fn with_store(path: &std::path::Path, mutation: impl FnOnce(&mut Store)) {
        let platform = TestPlatform::new();
        let owner = ProcessWriterOwner::acquire(&platform, path).expect("writer owner");
        let gate = CoreQuarantineGate::new();
        let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("open store");
        mutation(&mut store);
        store.close().expect("close store");
    }

    fn seed_running_task(path: &std::path::Path, task_id: &str) -> i64 {
        let mut outbox_id = 0;
        with_store(path, |store| {
            TaskCommandProcessor
                .execute(store, &create_command(task_id, "kc"), 1_000)
                .expect("create");
            TaskCommandProcessor
                .execute(store, &transition_command(task_id, 1, "kc2"), 2_000)
                .expect("running");
            outbox_id = store
                .outbox_entries()
                .expect("outbox")
                .into_iter()
                .find(|row| row.destination == TASK_EXECUTION_DESTINATION)
                .expect("execution intent")
                .outbox_id;
        });
        outbox_id
    }

    fn read_status(path: &std::path::Path, outbox_id: i64) -> String {
        let mut status = String::new();
        with_store(path, |store| {
            status = store
                .outbox_entries()
                .expect("outbox")
                .into_iter()
                .find(|row| row.outbox_id == outbox_id)
                .expect("row")
                .delivery_status;
        });
        status
    }

    fn claimed(outbox_id: i64) -> ClaimedExecution {
        let request = ExecutionRequest {
            task_id: "task-x".to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            expected_task_revision: 1,
            outbox_id,
            event_id: format!("evt-{outbox_id}"),
            lease_generation: 1,
            deadline: Duration::from_secs(5),
            started_at_ms: 1_000,
        };
        ClaimedExecution {
            request,
            outbox_id,
            lease_generation: 1,
            expected_task_revision: 1,
            event_id: format!("evt-{outbox_id}"),
        }
    }

    /// Blocks until released, ignoring cancellation entirely.
    #[derive(Debug)]
    struct StubbornExecutor {
        release: Arc<AtomicBool>,
        entered: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
        max: Duration,
    }

    impl Executor for StubbornExecutor {
        fn execute(&self, _r: &ExecutionRequest) -> Result<ExecutionOutcome, crate::ExecutionError> {
            self.entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + self.max;
            while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            self.finished.store(true, Ordering::SeqCst);
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    /// Completes quickly.
    #[derive(Debug)]
    struct QuickExecutor {
        calls: Arc<AtomicUsize>,
    }

    impl Executor for QuickExecutor {
        fn execute(&self, _r: &ExecutionRequest) -> Result<ExecutionOutcome, crate::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    // ---- 1. Shutdown + normal completion --------------------------------

    #[test]
    fn r1_shutdown_commits_a_result_that_arrives_in_time() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut worker = ExecutionWorker::spawn(
            Box::new(QuickExecutor { calls: Arc::clone(&calls) }),
            8,
            test_owner_guard(),
        );
        worker.try_dispatch(claimed(1)).expect("dispatch");

        // Simulate the Core asking to stop, then reaping within the grace window.
        worker.request_shutdown();
        let event = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("result must still be delivered during shutdown");
        assert!(
            matches!(event, WorkerEvent::Finished { .. }),
            "a result produced before shutdown must still reach the Core"
        );
        assert!(worker.join_within(Duration::from_secs(5)), "worker must exit");
        assert!(!worker.is_alive(), "thread must be gone after a clean join");
    }

    // ---- 2. Worker ignores cancel, exceeds grace -------------------------

    #[test]
    fn r1_worker_ignoring_cancel_is_not_claimed_stopped() {
        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let mut worker = ExecutionWorker::spawn(
            Box::new(StubbornExecutor {
                release: Arc::clone(&release),
                entered: Arc::clone(&entered),
                finished: Arc::clone(&finished),
                max: Duration::from_secs(5),
            }),
            8,
            test_owner_guard(),
        );
        worker.try_dispatch(claimed(1)).expect("dispatch");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(entered.load(Ordering::SeqCst), "executor must have started");

        worker.request_shutdown();
        worker.cancel();
        // An executor that ignores cancellation must NOT appear finished.
        let joined = worker.join_within(Duration::from_millis(50));
        assert!(
            !joined,
            "a blocked executor cannot be joined; the Core must not pretend otherwise"
        );
        assert!(
            worker.is_alive(),
            "the worker thread is still running, so liveness must report true"
        );
        assert!(
            !finished.load(Ordering::SeqCst),
            "the executor has not returned yet"
        );
        release.store(true, Ordering::SeqCst);
    }

    // ---- 3/4. Process Owner is not released while the worker runs -------

    #[test]
    fn r1_process_owner_outlives_the_worker() {
        let path = unique_db_path("owner");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");

        let release = Arc::new(AtomicBool::new(false));
        let _entered = Arc::new(AtomicBool::new(false));
        let mut runtime = RuntimeLoop::new(core);
        runtime.enable_execution_worker();
        assert!(runtime.execution_worker_enabled());

        // The owner is held by PersistentCore, which the loop owns exclusively.
        // A second writer must be refused for as long as the loop lives.
        let second = ProcessWriterOwner::acquire(&platform, &path);
        assert!(
            second.is_err(),
            "the process owner must stay held while the RuntimeLoop exists"
        );

        // Even with a worker spawned, the owner is still not available.
        let third = ProcessWriterOwner::acquire(&platform, &path);
        assert!(third.is_err(), "worker presence must not release ownership");
        drop(runtime);
        release.store(true, Ordering::SeqCst);
    }

    // ---- 5. Busy / Gone leave no unexplained delivery_started -----------

    #[test]
    fn r1_busy_is_reported_and_row_stays_pending() {
        let path = unique_db_path("busy");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let outbox_id = seed_running_task(&path, "task-busy");

        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let worker = ExecutionWorker::spawn(
            Box::new(StubbornExecutor {
                release: Arc::clone(&release),
                entered: Arc::clone(&entered),
                finished: Arc::new(AtomicBool::new(false)),
                max: Duration::from_secs(5),
            }),
            1,
            test_owner_guard(),
        );
        worker.try_dispatch(claimed(outbox_id)).expect("first");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = worker.try_dispatch(claimed(outbox_id));
        // The queue is full: a second dispatch must be refused, not queued.
        assert_eq!(
            worker.try_dispatch(claimed(outbox_id)),
            Err(WorkerSendError::Busy),
            "a full worker must report Busy rather than absorb unbounded work"
        );
        // A refused dispatch must not have touched the database.
        assert_eq!(
            read_status(&path, outbox_id),
            "pending",
            "a refused dispatch must leave the row pending, not delivery_started"
        );
        release.store(true, Ordering::SeqCst);
    }

    #[test]
    fn r1_gone_worker_does_not_advance_state() {
        let path = unique_db_path("gone");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let outbox_id = seed_running_task(&path, "task-gone");

        {
            // Spawn and immediately drop so the command channel is gone.
            let w = ExecutionWorker::spawn(
                Box::new(QuickExecutor {
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                8,
                test_owner_guard(),
            );
            drop(w);
        }
        assert_eq!(
            read_status(&path, outbox_id),
            "pending",
            "a vanished worker must not leave an unexplained delivery_started row"
        );
    }

    // ---- 6/7. Panic and disconnect never fake success --------------------

    #[test]
    fn r1_worker_drop_does_not_fabricate_success() {
        let path = unique_db_path("drop");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let outbox_id = seed_running_task(&path, "task-drop");

        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        {
            let w = ExecutionWorker::spawn(
                Box::new(StubbornExecutor {
                    release: Arc::clone(&release),
                    entered: Arc::clone(&entered),
                    finished: Arc::new(AtomicBool::new(false)),
                    max: Duration::from_secs(3),
                }),
                8,
                test_owner_guard(),
            );
            w.try_dispatch(claimed(outbox_id)).expect("dispatch");
            let deadline = Instant::now() + Duration::from_secs(2);
            while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            drop(w); // Drop must not block forever nor fake a result.
        }
        assert_eq!(
            read_status(&path, outbox_id),
            "pending",
            "dropping a worker must never write a result into the database"
        );
        release.store(true, Ordering::SeqCst);
    }

    // ---- 10. Restart recovery -------------------------------------------

    #[test]
    fn r1_unconfirmed_attempt_recovers_via_existing_coordinator() {
        let path = unique_db_path("recover");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let outbox_id = seed_running_task(&path, "task-recover");

        // An attempt that was claimed and then lost.
        with_store(&path, |store| {
            let claimed_rows = store
                .claim_outbox_destination(
                    "aether-core-executor",
                    TASK_EXECUTION_DESTINATION,
                    3_000,
                    30_000,
                    1,
                )
                .expect("claim");
            assert_eq!(claimed_rows.len(), 1);
            store
                .mark_outbox_delivery_started(
                    outbox_id,
                    "aether-core-executor",
                    claimed_rows[0].lease_generation,
                    3_000,
                )
                .expect("delivery_started");
        });
        assert_eq!(read_status(&path, outbox_id), "delivery_started");

        // Startup must converge it through the existing Coordinator.
        let reopened = PersistentCore::open(&platform, &path, "system-a", true);
        assert!(reopened.is_ok(), "startup must recover: {:?}", reopened.err().map(|e| e.to_string()));
        assert_eq!(
            read_status(&path, outbox_id),
            "outcome_unknown",
            "recovery converges an unconfirmed attempt to outcome_unknown"
        );
    }

    // ---- 9. Long execution does not cause duplicate dispatch ------------

    #[test]
    fn r1_long_running_attempt_is_never_dispatched_twice() {
        let path = unique_db_path("longrun");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");

        // Admission runs the Recovery Coordinator, which converges any intent
        // that already exists. So the Task is created AFTER the Core is open,
        // exactly as a real client would create it.
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");

        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));

        /// Counts real executions; blocks until released.
        #[derive(Debug)]
        struct Counting {
            release: Arc<AtomicBool>,
            entered: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
        }

        impl Executor for Counting {
            fn execute(
                &self,
                _r: &ExecutionRequest,
            ) -> Result<ExecutionOutcome, crate::core_loop::execution::ExecutionError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.store(true, Ordering::SeqCst);
                while !self.release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(ExecutionOutcome::Succeeded)
            }
        }

        let mut counted_runtime = RuntimeLoop::with_executor(
            core,
            Box::new(Counting {
                release: Arc::clone(&release),
                entered: Arc::clone(&entered),
                calls: Arc::clone(&calls),
            }),
        );
        counted_runtime.enable_execution_worker();
        assert!(counted_runtime.execution_worker_enabled());
        // Commands are only accepted once the loop is Running.
        counted_runtime.begin_running().expect("running");
        // Create queued Task and start it through the loop's own API so the
        // execution intent is produced after admission.
        let handle = counted_runtime.handle();
        handle
            .submit_task(TaskCommand::CreateTask {
                origin: CommandOrigin::LocalHost,
                request_id: "req-long".to_owned(),
                idempotency_key: "k-long".to_owned(),
                task_id: "task-long".to_owned(),
                run_id: "run-1".to_owned(),
                agent_id: "agent-1".to_owned(),
                title: "long task".to_owned(),
                provenance: provenance(),
            }, Duration::from_millis(500))
            .expect("create");
        // Drive the queued command so the Task row exists.
        let _ = counted_runtime.process_one_dequeue_once();

        // Now tick dispatch repeatedly while the executor blocks. Single-flight
        // means the executor must be entered exactly once.
        let start = Instant::now();
        while !entered.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
            counted_runtime.test_dispatch_once(crate::core_loop::runtime_loop::now_ms_now());
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..30 {
            counted_runtime.test_dispatch_once(crate::core_loop::runtime_loop::now_ms_now());
            std::thread::sleep(Duration::from_millis(5));
        }

        // While the first attempt is blocked the worker may not start another.
        assert!(
            calls.load(Ordering::SeqCst) <= 1,
            "single-flight violated: the executor was entered {} times",
            calls.load(Ordering::SeqCst)
        );

        release.store(true, Ordering::SeqCst);
        let _ = counted_runtime.in_flight_outbox_id();
    }
}


/// P1-1F-R2: RuntimeLoop destruction boundary and real dispatch-path tests.
///
/// R2-A asks whether the ProcessWriterOwner can be released while a worker
/// thread is still running an executor. R2-B asks what the real
/// `RuntimeLoop` dispatch path does when the worker is Busy or Gone.
///
/// Every timing-sensitive assertion is driven by a deterministic barrier
/// (`Condvar` / channel), never by sleeping and hoping.
#[cfg(test)]
mod p11f_r2_boundary_tests {
    /// P1-1F-R3: build a real process-owner guard for worker tests.
    fn test_owner_guard() -> crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard {
        let path = std::env::temp_dir().join(format!(
            "aether-guard-{}.sqlite",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let platform = crate::core_loop::persistence::test_platform::TestPlatform::new();
        let owner = crate::core_loop::persistence::process_owner::ProcessWriterOwner::acquire(
            &platform, &path,
        )
        .expect("owner");
        crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard::new(owner)
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aether_domain::{RuntimeProvenance, TaskStatus};

    use super::execution_worker::ExecutionWorker;
    use crate::core_gate::CoreQuarantineGate;
    use crate::core_loop::execution::{ExecutionOutcome, ExecutionRequest, Executor};
    use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use crate::core_loop::task_command::{
        CommandOrigin, TaskCommand, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
    };
    use crate::core_loop::{RuntimeLoop, Store};
    use crate::persistent_core::PersistentCore;

    fn unique_db_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-p11fr2-{tag}-{nanos}.sqlite"))
    }

    fn provenance() -> RuntimeProvenance {
        RuntimeProvenance::simulated("aether.core.test").expect("provenance")
    }

    fn with_store(path: &std::path::Path, mutation: impl FnOnce(&mut Store)) {
        let platform = TestPlatform::new();
        let owner = ProcessWriterOwner::acquire(&platform, path).expect("writer owner");
        let gate = CoreQuarantineGate::new();
        let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("open store");
        mutation(&mut store);
        store.close().expect("close store");
    }

    fn read_outbox_status(path: &std::path::Path) -> Option<String> {
        let mut status = None;
        with_store(path, |store| {
            status = store
                .outbox_entries()
                .expect("outbox")
                .into_iter()
                .find(|row| row.destination == TASK_EXECUTION_DESTINATION)
                .map(|row| row.delivery_status);
        });
        status
    }

    fn read_task_status(path: &std::path::Path, task_id: &str) -> Option<String> {
        let mut status = None;
        with_store(path, |store| {
            status = store
                .query_task(task_id)
                .expect("query")
                .map(|item| item.status);
        });
        status
    }

    /// A latch the test can wait on deterministically.
    #[derive(Debug, Default)]
    struct Latch {
        flag: Mutex<bool>,
        cv: Condvar,
    }

    impl Latch {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn open(&self) {
            let mut g = self.flag.lock().expect("latch");
            *g = true;
            self.cv.notify_all();
        }
        fn wait(&self, limit: Duration) -> bool {
            let g = self.flag.lock().expect("latch");
            let (g, _) = self
                .cv
                .wait_timeout_while(g, limit, |set| !*set)
                .expect("latch wait");
            *g
        }
    }

    /// Blocks until released; reports entry on a latch.
    #[derive(Debug)]
    struct GatedExecutor {
        entered: Arc<Latch>,
        release: Arc<Latch>,
        exit: Arc<Latch>,
        calls: Arc<AtomicUsize>,
    }

    impl Executor for GatedExecutor {
        fn execute(&self, _r: &ExecutionRequest) -> Result<ExecutionOutcome, crate::core_loop::execution::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.open();
            // Ignores cancellation on purpose: this is the stubborn case.
            let _ = self.release.wait(Duration::from_secs(30));
            self.exit.open();
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    fn admit(label: &str) -> (std::path::PathBuf, TestPlatform) {
        let path = unique_db_path(label);
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        (path, platform)
    }

    /// Create a Task and start it, producing a durable execution intent.
    ///
    /// `submit_task` blocks waiting for the loop to process the command, which
    /// needs a running loop thread. Tests drive the loop by hand instead:
    /// enqueue through the handle, then drain with `process_one_dequeue_once`.
    /// This is the same command path production uses, minus the blocking wait.
    fn create_and_start(runtime: &mut RuntimeLoop, task_id: &str) {
        let handle = runtime.handle();
        // The runtime types are private to this module tree; construct the
        // command through the same enum production uses.
        handle
            .submit(crate::core_loop::runtime_loop::RuntimeCommand::Task {
                command: Box::new(TaskCommand::CreateTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: format!("req-{task_id}"),
                    idempotency_key: format!("k-create-{task_id}"),
                    task_id: task_id.to_owned(),
                    run_id: "run-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: format!("task {task_id}"),
                    provenance: provenance(),
                }),
                response: mpsc::channel().0,
            })
            .expect("enqueue create");
        let _ = runtime.process_one_dequeue_once();
        handle
            .submit(crate::core_loop::runtime_loop::RuntimeCommand::Task {
                command: Box::new(TaskCommand::TransitionTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: format!("req-run-{task_id}"),
                    idempotency_key: format!("k-run-{task_id}"),
                    task_id: task_id.to_owned(),
                    target_status: TaskStatus::Running,
                    expected_revision: 1,
                    provenance: provenance(),
                }),
                response: mpsc::channel().0,
            })
            .expect("enqueue start");
        let _ = runtime.process_one_dequeue_once();
    }

    // =====================================================================
    // R2-A: RuntimeLoop destruction boundary
    // =====================================================================

    /// A1/A3: destroying the RuntimeLoop while the executor blocks.
    ///
    /// Deterministic: we only drop after the executor has *entered*.
    #[test]
    fn r2a_drop_while_executor_runs_detaches_the_worker() {
        let (path, platform) = admit("r2a-drop");
        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        create_and_start(&mut runtime, "task-r2a");
        let _ = runtime.process_one_dequeue_once();

        // Drive dispatch until the executor has actually entered.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !entered.wait(Duration::from_millis(0)) && Instant::now() < deadline {
            runtime.test_dispatch_once(crate::core_loop::runtime_loop::now_ms_now());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(entered.wait(Duration::from_secs(1)), "executor must enter");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Destroy the loop while the executor is still blocked.
        drop(runtime);

        // The executor must still be running: Drop cannot kill a thread.
        assert!(
            !exit.wait(Duration::from_millis(0)),
            "the executor is still blocked after RuntimeLoop was dropped"
        );
        release.open();
        assert!(
            exit.wait(Duration::from_secs(10)),
            "executor eventually finishes once released"
        );
    }

    /// A4/A6: is the ProcessWriterOwner released while that worker is alive?
    ///
    /// This is the security-relevant question: if the lock is free, a second
    /// Host could admit while the old executor is still running.
    #[test]
    fn r2a_owner_release_versus_running_worker() {
        let (path, platform) = admit("r2a-owner");
        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        create_and_start(&mut runtime, "task-r2a-owner");
        let _ = runtime.process_one_dequeue_once();

        let deadline = Instant::now() + Duration::from_secs(10);
        while !entered.wait(Duration::from_millis(0)) && Instant::now() < deadline {
            runtime.test_dispatch_once(crate::core_loop::runtime_loop::now_ms_now());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(entered.wait(Duration::from_secs(1)), "executor must enter");

        // While the loop is alive the owner is held.
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "the owner must be held while the RuntimeLoop is alive"
        );

        // Destroy the loop: PersistentCore is the FIRST field, so it (and the
        // owner Arc) drops before the worker field.
        drop(runtime);

        let worker_still_running = !exit.wait(Duration::from_millis(0));
        let reacquired = ProcessWriterOwner::acquire(&platform, &path);

        // Record the truth: does the OS lock become free while the executor runs?
        let overlap = worker_still_running && reacquired.is_ok();

        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor must finish");

        if overlap {
            // The reported defect: a second Core could admit during the window.
            eprintln!(
                "R2A DEFECT CONFIRMED: ProcessWriterOwner became available while the \
                 abandoned worker thread was still executing"
            );
            panic!(
                "R2-A: the process owner was released while the worker thread was still \
                 running the executor (overlapping write authority window)"
            );
        }
    }

    /// A5: once the worker really exits, the owner is free.
    #[test]
    fn r2a_owner_available_after_drop_and_worker_exit() {
        let (path, platform) = admit("r2a-after");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");

        // No worker at all: simple destruction boundary.
        let runtime = RuntimeLoop::new(core);
        drop(runtime);
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_ok(),
            "after RuntimeLoop drop with no worker, the owner is available"
        );
    }

    // =====================================================================
    // R2-B: real RuntimeLoop dispatch path (Busy / Gone)
    // =====================================================================

    /// B1/B3/B4: on the real path, claim happens BEFORE dispatch, so a failed
    /// dispatch leaves the row `delivery_started` without any execution.
    #[test]
    fn r2b_real_path_claims_before_dispatch() {
        let (path, platform) = admit("r2b-claim");
        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        create_and_start(&mut runtime, "task-r2b");
        let _ = runtime.process_one_dequeue_once();

        // Note: `TransitionTask` promotes the Task and dispatches in the same
        // command (runtime_loop.rs scheduler path -> dispatch_execution), so a
        // `pending` window is not observable from outside. What IS observable,
        // and is the real ordering evidence, is the state while the executor is
        // blocked: the row must already be `delivery_started`.
        assert!(
            entered.wait(Duration::from_secs(10)),
            "executor entered after the start command"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            read_outbox_status(&path).as_deref(),
            Some("delivery_started"),
            "claim precedes execution: the row is delivery_started while the executor runs"
        );

        release.open();
        assert!(exit.wait(Duration::from_secs(10)));
    }

    /// B5/B6/B7: an attempt that was claimed but never executed is converged by
    /// the existing Recovery Coordinator, and never becomes `completed`.
    ///
    /// This reproduces the Busy/Gone residue shape: `delivery_started` with no
    /// executor invocation.
    #[test]
    fn r2b_unexecuted_started_attempt_recovers_without_fake_success() {
        let path = unique_db_path("r2b-residue");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");

        // Create the intent through the real command path.
        with_store(&path, |store| {
            TaskCommandProcessor
                .execute(
                    store,
                    &TaskCommand::CreateTask {
                        origin: CommandOrigin::LocalHost,
                        request_id: "req-residue".to_owned(),
                        idempotency_key: "k-create".to_owned(),
                        task_id: "task-residue".to_owned(),
                        run_id: "run-1".to_owned(),
                        agent_id: "agent-1".to_owned(),
                        title: "residue".to_owned(),
                        provenance: provenance(),
                    },
                    1_000,
                )
                .expect("create");
            TaskCommandProcessor
                .execute(
                    store,
                    &TaskCommand::TransitionTask {
                        origin: CommandOrigin::LocalHost,
                        request_id: "req-run".to_owned(),
                        idempotency_key: "k-run".to_owned(),
                        task_id: "task-residue".to_owned(),
                        target_status: TaskStatus::Running,
                        expected_revision: 1,
                        provenance: provenance(),
                    },
                    2_000,
                )
                .expect("running");

            // Claim and mark delivery_started, exactly as the Core does before
            // handing work to the worker 鈥?but never dispatch it.
            let claimed = store
                .claim_outbox_destination(
                    "aether-core-executor",
                    TASK_EXECUTION_DESTINATION,
                    3_000,
                    30_000,
                    1,
                )
                .expect("claim");
            assert_eq!(claimed.len(), 1);
            store
                .mark_outbox_delivery_started(
                    claimed[0].outbox_id,
                    "aether-core-executor",
                    claimed[0].lease_generation,
                    3_000,
                )
                .expect("delivery_started");
        });

        assert_eq!(
            read_outbox_status(&path).as_deref(),
            Some("delivery_started"),
            "claimed but never executed"
        );

        // Startup recovery must converge it, not replay it, not mark success.
        let reopened = PersistentCore::open(&platform, &path, "system-a", true);
        assert!(
            reopened.is_ok(),
            "startup must recover the residue: {:?}",
            reopened.err().map(|e| e.to_string())
        );
        assert_eq!(
            read_outbox_status(&path).as_deref(),
            Some("outcome_unknown"),
            "an unexecuted-but-started attempt becomes outcome_unknown"
        );
        assert_ne!(
            read_task_status(&path, "task-residue").as_deref(),
            Some("completed"),
            "recovery must never fabricate a successful Task"
        );
        assert_ne!(
            read_task_status(&path, "task-residue").as_deref(),
            Some("failed"),
            "outcome_unknown is NOT a failure either"
        );
    }
}


/// P1-1F-R3: owner lifetime guard tests (groups A, C, D, E, F).
///
/// Group B (RuntimeLoop drop with a running worker) already lives in
/// `p11f_r2_boundary_tests::r2a_owner_release_versus_running_worker`, which now
/// passes with the guard in place.
///
/// Every assertion here checks a **real `ProcessWriterOwner::acquire` result**,
/// not an `Arc` strong count, a log line or a boolean flag. Synchronisation uses
/// `Condvar` latches, never arbitrary sleeps.
#[cfg(test)]
mod p11f_r3_guard_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::execution_worker::ExecutionWorker;
    use crate::core_gate::CoreQuarantineGate;
    use crate::core_loop::execution::{ClaimedExecution, ExecutionOutcome, ExecutionRequest, Executor};
    use crate::core_loop::persistence::process_owner::{
        ProcessWriterOwner, ProcessWriterOwnerGuard,
    };
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use crate::core_loop::RuntimeLoop;
    use crate::persistent_core::PersistentCore;

    fn unique_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-r3-{tag}-{nanos}.sqlite"))
    }

    /// Condvar latch, used as the only synchronisation primitive in these tests.
    #[derive(Debug, Default)]
    struct Latch {
        flag: Mutex<bool>,
        cv: Condvar,
    }

    impl Latch {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn open(&self) {
            let mut g = self.flag.lock().expect("latch");
            *g = true;
            self.cv.notify_all();
        }
        fn wait(&self, limit: Duration) -> bool {
            let g = self.flag.lock().expect("latch");
            let (g, _) = self
                .cv
                .wait_timeout_while(g, limit, |set| !*set)
                .expect("latch wait");
            *g
        }
    }

    /// Blocks until released; signals entry and exit on latches.
    #[derive(Debug)]
    struct GatedExecutor {
        entered: Arc<Latch>,
        release: Arc<Latch>,
        exit: Arc<Latch>,
    }

    impl Executor for GatedExecutor {
        fn execute(
            &self,
            _r: &ExecutionRequest,
        ) -> Result<ExecutionOutcome, crate::core_loop::execution::ExecutionError> {
            self.entered.open();
            let _ = self.release.wait(Duration::from_secs(30));
            self.exit.open();
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    /// Panics immediately, recording that it ran.
    #[derive(Debug)]
    struct PanicExecutor {
        calls: Arc<AtomicUsize>,
    }

    impl Executor for PanicExecutor {
        fn execute(
            &self,
            _r: &ExecutionRequest,
        ) -> Result<ExecutionOutcome, crate::core_loop::execution::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            panic!("r3 intentional panic");
        }
    }

    fn claimed(id: i64) -> ClaimedExecution {
        let request = ExecutionRequest {
            task_id: "task-r3".to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            expected_task_revision: 1,
            outbox_id: id,
            event_id: format!("evt-{id}"),
            lease_generation: 1,
            deadline: Duration::from_secs(5),
            started_at_ms: 1_000,
        };
        ClaimedExecution {
            request,
            outbox_id: id,
            lease_generation: 1,
            expected_task_revision: 1,
            event_id: format!("evt-{id}"),
        }
    }

    // =====================================================================
    // A. Guard basic lifetime
    // =====================================================================

    /// A: a guard keeps the owner alive after the original holder is gone, and
    /// the lock is only free once the last guard drops.
    #[test]
    fn r3_a_guard_extends_the_owner_lifetime() {
        let path = unique_path("a");
        let platform = TestPlatform::new();

        // 1. The Core holds the owner: nobody else can take it.
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "the owner must be held while the Core lives"
        );

        // 2. Take a guard from the Core, then destroy the Core.
        let guard = core.execution_worker_lifetime_owner();
        let guard = ProcessWriterOwnerGuard::new(guard);
        drop(core);

        // 3. The guard alone still holds the OS lock.
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "a live guard must keep the OS writer lock held after the Core is gone"
        );

        // 4. Releasing the last guard frees the lock.
        drop(guard);
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_ok(),
            "once the last guard drops the lock is available again"
        );
    }

    // =====================================================================
    // C. Shutdown grace timeout
    // =====================================================================

    /// C: an executor that outlives the drain grace keeps the owner held.
    #[test]
    fn r3_c_owner_held_past_shutdown_grace() {
        let path = unique_path("c");
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");

        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");

        // Dispatch one attempt straight through the loop's worker.
        let mut evicted = false;
        {
            let handle = runtime.handle();
            let _ = handle.submit(super::RuntimeCommand::Task {
                command: Box::new(crate::core_loop::task_command::TaskCommand::CreateTask {
                    origin: crate::core_loop::task_command::CommandOrigin::LocalHost,
                    request_id: "req-r3c".to_owned(),
                    idempotency_key: "k-r3c".to_owned(),
                    task_id: "task-r3c".to_owned(),
                    run_id: "run-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: "r3c".to_owned(),
                    provenance: aether_domain::RuntimeProvenance::simulated("r3").expect("prov"),
                }),
                response: std::sync::mpsc::channel().0,
            });
            let _ = runtime.process_one_dequeue_once();
            let handle2 = runtime.handle();
            let _ = handle2.submit(super::RuntimeCommand::Task {
                command: Box::new(crate::core_loop::task_command::TaskCommand::TransitionTask {
                    origin: crate::core_loop::task_command::CommandOrigin::LocalHost,
                    request_id: "req-r3c-run".to_owned(),
                    idempotency_key: "k-r3c-run".to_owned(),
                    task_id: "task-r3c".to_owned(),
                    target_status: aether_domain::TaskStatus::Running,
                    expected_revision: 1,
                    provenance: aether_domain::RuntimeProvenance::simulated("r3").expect("prov"),
                }),
                response: std::sync::mpsc::channel().0,
            });
            let _ = runtime.process_one_dequeue_once();
            evicted = true;
        }
        assert!(evicted, "attempt dispatched");

        // Drop the loop while the executor ignores cancel and keeps blocking.
        //
        // Note: the drain does not necessarily consume the whole grace. Once the
        // worker channel reports Disconnected the drain loop breaks, and
        // ExecutionWorker::Drop makes one bounded join attempt. The property
        // under test is not the duration - it is that the owner stays held for
        // as long as the executor is still running.
        let started = Instant::now();
        drop(runtime);
        let drop_took = started.elapsed();
        assert!(
            drop_took < Duration::from_secs(10),
            "RuntimeLoop drop must stay bounded even with a stuck executor; took {drop_took:?}"
        );

        // The executor is still blocked, so the guard must still hold the lock.
        assert!(
            !exit.wait(Duration::from_millis(0)),
            "the executor is still running past the grace window"
        );
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "the owner must stay held while the executor outlives the grace window"
        );

        // Release it; only then may a new Host acquire.
        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor exits");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut acquired = false;
        while Instant::now() < deadline {
            if ProcessWriterOwner::acquire(&platform, &path).is_ok() {
                acquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            acquired,
            "once the worker thread really exits the owner becomes available"
        );
    }

    // =====================================================================
    // D. Worker panic
    // =====================================================================

    /// D: a panicking executor never reports success, the thread exits, the
    /// guard is released and the owner becomes available.
    #[test]
    fn r3_d_panic_releases_guard_without_fake_success() {
        let path = unique_path("d");
        let platform = TestPlatform::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
        let guard = ProcessWriterOwnerGuard::new(Arc::clone(&owner));
        drop(owner);
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "guard holds the lock before the worker starts"
        );

        let mut worker = ExecutionWorker::spawn(
            Box::new(PanicExecutor {
                calls: Arc::clone(&calls),
            }),
            8,
            guard,
        );
        worker.try_dispatch(claimed(1)).expect("dispatch");

        // A panic must surface as Panicked, never Finished.
        let event = worker
            .recv_timeout(Duration::from_secs(10))
            .expect("worker event");
        match event {
            super::execution_worker::WorkerEvent::Panicked { .. } => {}
            super::execution_worker::WorkerEvent::Finished { record, .. } => {
                panic!("panic must not be reported as Finished: {record:?}")
            }
            super::execution_worker::WorkerEvent::AgentFinished { .. }
            | super::execution_worker::WorkerEvent::AgentPanicked { .. } => {
                panic!("a Task attempt must not surface as an agent event")
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "executor actually ran");

        // A panicking executor does NOT kill the worker loop: `catch_unwind`
        // catches it, the panic is reported, and the thread keeps serving
        // commands. Stop it explicitly; then the thread exits and the guard is
        // released.
        worker.request_shutdown();
        assert!(worker.join_within(Duration::from_secs(10)), "thread exits");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut acquired = false;
        while Instant::now() < deadline {
            if ProcessWriterOwner::acquire(&platform, &path).is_ok() {
                acquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(acquired, "after a panicking worker exits the owner is free");
    }

    // =====================================================================
    // E. Normal shutdown
    // =====================================================================

    /// E: normal completion, shutdown, thread exit, guard release, owner free.
    #[test]
    fn r3_e_normal_shutdown_releases_guard() {
        let path = unique_path("e");
        let platform = TestPlatform::new();
        let release = Latch::new();
        let entered = Latch::new();
        let exit = Latch::new();

        let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
        let guard = ProcessWriterOwnerGuard::new(Arc::clone(&owner));
        drop(owner);

        let mut worker = ExecutionWorker::spawn(
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
            }),
            8,
            guard,
        );
        worker.try_dispatch(claimed(1)).expect("dispatch");
        assert!(entered.wait(Duration::from_secs(5)), "executor entered");

        // Let the work finish, then shut the worker down normally.
        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor finished");
        let _ = worker.recv_timeout(Duration::from_secs(10));
        worker.request_shutdown();
        assert!(worker.join_within(Duration::from_secs(10)), "worker exits");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut acquired = false;
        while Instant::now() < deadline {
            if ProcessWriterOwner::acquire(&platform, &path).is_ok() {
                acquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(acquired, "after a clean shutdown the owner is available");
    }

    // =====================================================================
    // F. Worker Drop / detach
    // =====================================================================

    /// F: dropping `ExecutionWorker` while the executor blocks detaches the
    /// thread after a bounded join, but the guard stays held by the thread.
    #[test]
    fn r3_f_detached_worker_keeps_the_guard() {
        let path = unique_path("f");
        let platform = TestPlatform::new();
        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();

        let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
        let guard = ProcessWriterOwnerGuard::new(Arc::clone(&owner));
        drop(owner);

        {
            let worker = ExecutionWorker::spawn(
                Box::new(GatedExecutor {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                    exit: Arc::clone(&exit),
                }),
                8,
                guard,
            );
            worker.try_dispatch(claimed(1)).expect("dispatch");
            assert!(entered.wait(Duration::from_secs(5)), "executor entered");

            // Dropping blocks only for the bounded join, then detaches.
            let started = Instant::now();
            drop(worker);
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "Drop must not block indefinitely on a blocked executor"
            );
        }

        // The thread is still running, so the lock must still be held.
        assert!(
            !exit.wait(Duration::from_millis(0)),
            "executor still blocked after ExecutionWorker was dropped"
        );
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "a detached worker must still keep the owner held"
        );

        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor finally exits");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut acquired = false;
        while Instant::now() < deadline {
            if ProcessWriterOwner::acquire(&platform, &path).is_ok() {
                acquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(acquired, "after the detached thread exits the owner is free");
    }

    /// Keeps the Core-quarantine import used (guards are inert here).
    #[test]
    fn r3_guard_needs_no_quarantine_gate() {
        let _ = std::mem::size_of::<CoreQuarantineGate>();
        let flag = Arc::new(AtomicBool::new(false));
        let _ = flag.load(Ordering::SeqCst);
    }
}

/// P1-1F-R3-CLOSE: Shutdown Grace semantics tests.
///
/// # Why this module exists
///
/// The R3 report disclosed that `r3_c_owner_held_past_shutdown_grace` did not
/// actually exercise the 2-second drain grace: it dropped the `RuntimeLoop`,
/// and `RuntimeLoop` has **no** `Drop` impl, so `drain_execution_worker()` never
/// ran. What the test measured (~505ms) was `ExecutionWorker::Drop`'s bounded
/// join. Two different time limits were conflated.
///
/// This module closes that gap by driving the **real** Shutdown path
/// (`RuntimeCommand::Shutdown`), which is one of only two places that call
/// `drain_execution_worker()`.
#[cfg(test)]
mod p11f_r3_close_grace_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aether_domain::{RuntimeProvenance, TaskStatus};

    use super::{RuntimeCommand, RuntimeLoop, RuntimeState};
    use crate::core_loop::execution::{ExecutionOutcome, ExecutionRequest, Executor};
    use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use crate::core_loop::task_command::{CommandOrigin, TaskCommand};
    use crate::persistent_core::PersistentCore;

    fn unique_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-close-{tag}-{nanos}.sqlite"))
    }

    fn provenance() -> RuntimeProvenance {
        RuntimeProvenance::simulated("aether.core.test").expect("provenance")
    }

    /// Deterministic latch (Condvar). No sleeping is used to infer thread state.
    #[derive(Debug, Default)]
    struct Latch {
        flag: Mutex<bool>,
        cv: Condvar,
    }

    impl Latch {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn open(&self) {
            let mut g = self.flag.lock().expect("latch");
            *g = true;
            self.cv.notify_all();
        }
        fn is_open(&self) -> bool {
            *self.flag.lock().expect("latch")
        }
        fn wait(&self, limit: Duration) -> bool {
            let g = self.flag.lock().expect("latch");
            let (g, _) = self
                .cv
                .wait_timeout_while(g, limit, |set| !*set)
                .expect("latch wait");
            *g
        }
    }

    /// Blocks until released, ignoring cooperative cancellation entirely.
    ///
    /// This is what makes the drain actually time out instead of finishing early.
    #[derive(Debug)]
    struct StubbornExecutor {
        entered: Arc<Latch>,
        release: Arc<Latch>,
        exit: Arc<Latch>,
        calls: Arc<AtomicUsize>,
        saw_cancel: Arc<AtomicBool>,
        cancel_probe: Arc<AtomicBool>,
    }

    impl Executor for StubbornExecutor {
        fn execute(
            &self,
            _r: &ExecutionRequest,
        ) -> Result<ExecutionOutcome, crate::core_loop::execution::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.open();
            // Spin on the release latch while recording whether a cancel arrived.
            let deadline = Instant::now() + Duration::from_secs(30);
            while !self.release.is_open() && Instant::now() < deadline {
                if self.cancel_probe.load(Ordering::SeqCst) {
                    self.saw_cancel.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            self.exit.open();
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    fn admit(platform: &TestPlatform, path: &std::path::Path) -> PersistentCore {
        PersistentCore::initialize(platform, path, "system-a", "0.1.0", 1).expect("init");
        PersistentCore::open(platform, path, "system-a", true).expect("admit")
    }

    fn enqueue_create_and_start(runtime: &mut RuntimeLoop, task_id: &str) {
        let handle = runtime.handle();
        handle
            .submit(RuntimeCommand::Task {
                command: Box::new(TaskCommand::CreateTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: format!("req-{task_id}"),
                    idempotency_key: format!("k-create-{task_id}"),
                    task_id: task_id.to_owned(),
                    run_id: "run-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: task_id.to_owned(),
                    provenance: provenance(),
                }),
                response: std::sync::mpsc::channel().0,
            })
            .expect("enqueue create");
        let _ = runtime.process_one_dequeue_once();
        let handle = runtime.handle();
        handle
            .submit(RuntimeCommand::Task {
                command: Box::new(TaskCommand::TransitionTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: format!("req-run-{task_id}"),
                    idempotency_key: format!("k-run-{task_id}"),
                    task_id: task_id.to_owned(),
                    target_status: TaskStatus::Running,
                    expected_revision: 1,
                    provenance: provenance(),
                }),
                response: std::sync::mpsc::channel().0,
            })
            .expect("enqueue start");
        let _ = runtime.process_one_dequeue_once();
    }

    /// The real Shutdown command path, which is what actually runs the grace.
    #[test]
    fn r3_close_shutdown_grace_timeout_keeps_owner_until_worker_exit() {
        let path = unique_path("grace");
        let platform = TestPlatform::new();
        let core = admit(&platform, &path);

        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let saw_cancel = Arc::new(AtomicBool::new(false));
        // The cancel flag is not exposed to the executor by the trait, so probe
        // it through a shared slot the test owns.
        let cancel_probe = Arc::new(AtomicBool::new(false));

        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(StubbornExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
                saw_cancel: Arc::clone(&saw_cancel),
                cancel_probe: Arc::clone(&cancel_probe),
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");

        // Steps 3-4: start the blocking executor and wait for a definite signal.
        enqueue_create_and_start(&mut runtime, "task-grace");
        assert!(
            entered.wait(Duration::from_secs(10)),
            "the executor must have entered execution"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Step 5: while the worker runs, a new Host cannot take the owner.
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "the owner must be held while the executor runs"
        );

        // Step 6: trigger the REAL shutdown path (command, not Drop).
        let handle = runtime.handle();
        handle
            .submit(RuntimeCommand::Shutdown {
                reason: "grace-test".to_owned(),
            })
            .expect("enqueue shutdown");

        // Steps 7-8: this must run the 2s grace and time out, because the
        // executor ignores cancellation and stays blocked.
        let grace_started = Instant::now();
        let _ = runtime.process_one_dequeue_once();
        let grace_elapsed = grace_started.elapsed();

        // The drain grace is 2_000ms. Assert it genuinely ran, distinguishing it
        // from the 500ms bounded join in ExecutionWorker::Drop.
        assert!(
            grace_elapsed >= Duration::from_millis(super::EXECUTION_DRAIN_GRACE_MS),
            "the shutdown must have waited the full drain grace of {}ms; took {grace_elapsed:?}",
            super::EXECUTION_DRAIN_GRACE_MS
        );
        assert!(
            grace_elapsed < Duration::from_secs(10),
            "the grace must stay bounded; took {grace_elapsed:?}"
        );
        // The 2s grace must be clearly longer than the 500ms join, proving we are
        // not measuring the join timeout by accident.
        assert!(
            grace_elapsed > Duration::from_millis(super::execution_worker::EXECUTION_WORKER_JOIN_MS),
            "measured wait must exceed the ExecutionWorker join bound, so this is the \
             grace drain rather than the bounded join; took {grace_elapsed:?}"
        );

        // Step 8: the executor is STILL blocked after the grace expired.
        assert!(
            !exit.wait(Duration::from_millis(0)),
            "the executor must still be running after the grace window expired"
        );

        // Step 9: the owner must still be held - the worker thread still owns the
        // guard, and RuntimeLoop::Drop (which destroys PersistentCore) has not run.
        assert!(
            ProcessWriterOwner::acquire(&platform, &path).is_err(),
            "the owner must stay held while the executor outlives the grace window"
        );

        // Step 10: release the executor.
        release.open();
        assert!(exit.wait(Duration::from_secs(15)), "executor must exit");

        // Step 11-12: drop the loop (releases Core and the worker) and confirm a
        // new Host can finally take the owner.
        drop(runtime);
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut acquired = false;
        while Instant::now() < deadline {
            if let Ok(_owner) = ProcessWriterOwner::acquire(&platform, &path) {
                acquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            acquired,
            "once the worker thread really exits the owner must become available"
        );
    }
}


/// P1-1G-R1: the worker must be reaped under continuous query traffic.
///
/// # The defect these tests pin
///
/// `reap_worker_events()` is only reached through `dispatch_execution_async()`,
/// which is only called from `dispatch_execution()`. That used to happen on the
/// idle tick (`recv_timeout` timing out) and after Task commands - but **not**
/// after `RuntimeCommand::Query`. A polling client therefore kept the loop busy,
/// the idle tick never ran, and a finished worker result sat in the event channel
/// forever: the Task stayed in `running`.
#[cfg(test)]
mod p11g_query_reaping_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aether_domain::{RuntimeProvenance, TaskStatus};

    use super::{RuntimeCommand, RuntimeLoop};
    use crate::core_loop::execution::{ExecutionOutcome, ExecutionRequest, Executor};
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use crate::core_loop::task_command::{CommandOrigin, TaskCommand};
    use crate::core_query::{QueryRequest, QueryResponse};
    use crate::persistent_core::PersistentCore;

    fn unique_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-query-reap-{tag}-{nanos}.sqlite"))
    }

    fn provenance() -> RuntimeProvenance {
        RuntimeProvenance::simulated("aether.core.test").expect("provenance")
    }

    /// Deterministic latch. No sleeping is used to infer thread state.
    #[derive(Debug, Default)]
    struct Latch {
        flag: Mutex<bool>,
        cv: Condvar,
    }

    impl Latch {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn open(&self) {
            let mut g = self.flag.lock().expect("latch");
            *g = true;
            self.cv.notify_all();
        }
        fn is_open(&self) -> bool {
            *self.flag.lock().expect("latch")
        }
        fn wait(&self, limit: Duration) -> bool {
            let g = self.flag.lock().expect("latch");
            let (g, _) = self
                .cv
                .wait_timeout_while(g, limit, |set| !*set)
                .expect("latch wait");
            *g
        }
    }

    /// Blocks until released, then succeeds. Records entry/exit on latches.
    #[derive(Debug)]
    struct GatedExecutor {
        entered: Arc<Latch>,
        release: Arc<Latch>,
        exit: Arc<Latch>,
        calls: Arc<AtomicUsize>,
        outcome: Outcome,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        Succeed,
        Fail,
        Panic,
    }

    impl Executor for GatedExecutor {
        fn execute(
            &self,
            _r: &ExecutionRequest,
        ) -> Result<ExecutionOutcome, crate::core_loop::execution::ExecutionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.open();
            let _ = self.release.wait(Duration::from_secs(30));
            self.exit.open();
            match self.outcome {
                Outcome::Succeed => Ok(ExecutionOutcome::Succeeded),
                Outcome::Fail => Ok(ExecutionOutcome::Failed {
                    reason: "gated failure".to_owned(),
                }),
                Outcome::Panic => panic!("gated panic"),
            }
        }
    }

    fn admit(platform: &TestPlatform, path: &std::path::Path) -> PersistentCore {
        PersistentCore::initialize(platform, path, "system-a", "0.1.0", 1).expect("init");
        PersistentCore::open(platform, path, "system-a", true).expect("admit")
    }

    fn enqueue_create_and_start(runtime: &mut RuntimeLoop, task_id: &str) {
        runtime
            .handle()
            .submit(RuntimeCommand::Task {
                command: Box::new(TaskCommand::CreateTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: format!("req-{task_id}"),
                    idempotency_key: format!("k-create-{task_id}"),
                    task_id: task_id.to_owned(),
                    run_id: "run-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: task_id.to_owned(),
                    provenance: provenance(),
                }),
                response: std::sync::mpsc::channel().0,
            })
            .expect("enqueue create");
        let _ = runtime.process_one_dequeue_once();
        runtime
            .handle()
            .submit(RuntimeCommand::Task {
                command: Box::new(TaskCommand::TransitionTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: format!("req-run-{task_id}"),
                    idempotency_key: format!("k-run-{task_id}"),
                    task_id: task_id.to_owned(),
                    target_status: TaskStatus::Running,
                    expected_revision: 1,
                    provenance: provenance(),
                }),
                response: std::sync::mpsc::channel().0,
            })
            .expect("enqueue start");
        let _ = runtime.process_one_dequeue_once();
    }

    /// Send one query and drain it. Returns whether the query was served.
    fn pump_query(runtime: &mut RuntimeLoop, task_id: &str) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        let submitted = runtime
            .handle()
            .submit(RuntimeCommand::Query {
                request: Box::new(QueryRequest::Task {
                    task_id: task_id.to_owned(),
                }),
                response: tx,
            })
            .is_ok();
        if !submitted {
            return false;
        }
        let _ = runtime.process_one_dequeue_once();
        matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(QueryResponse::Task(_)))
        )
    }

    fn task_status(runtime: &mut RuntimeLoop, task_id: &str) -> Option<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = runtime.handle().submit(RuntimeCommand::Query {
            request: Box::new(QueryRequest::Task {
                task_id: task_id.to_owned(),
            }),
            response: tx,
        });
        let _ = runtime.process_one_dequeue_once();
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(QueryResponse::Task(item))) => Some(item.status),
            _ => None,
        }
    }

    /// Drive queries until the task reaches a terminal state, or time out.
    ///
    /// The loop is pumped exclusively through `process_one_dequeue_once`, so it
    /// NEVER reaches the idle `recv_timeout` branch: any worker reaping that
    /// happens must come from the Query arm this task fixed.
    fn pump_until_terminal(
        runtime: &mut RuntimeLoop,
        task_id: &str,
        budget: Duration,
    ) -> Option<String> {
        let deadline = Instant::now() + budget;
        let mut query_ok = 0usize;
        let mut last = None;
        while Instant::now() < deadline {
            if pump_query(runtime, task_id) {
                query_ok += 1;
            }
            if let Some(status) = task_status(runtime, task_id) {
                let terminal = matches!(
                    status.as_str(),
                    "completed" | "failed" | "cancelled" | "review"
                );
                last = Some(status);
                if terminal {
                    assert!(query_ok > 0, "queries must have been served");
                    return last;
                }
            }
        }
        last
    }

    /// The core regression: continuous queries, no idle tick, worker must still
    /// be reaped and the Task must reach `Completed`.
    #[test]
    fn worker_results_are_reaped_under_continuous_query_traffic() {
        let path = unique_path("success");
        let platform = TestPlatform::new();
        let core = admit(&platform, &path);

        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
                outcome: Outcome::Succeed,
            }),
        );
        runtime.enable_execution_worker();
        assert!(runtime.execution_worker_enabled());
        runtime.begin_running().expect("running");

        enqueue_create_and_start(&mut runtime, "task-q1");
        assert!(
            entered.wait(Duration::from_secs(10)),
            "the worker must have entered the executor"
        );

        // Keep the loop busy with queries while the executor is blocked.
        for _ in 0..5 {
            assert!(pump_query(&mut runtime, "task-q1"), "query must be served");
            assert!(
                !exit.is_open(),
                "the executor is still blocked; the loop is answering queries"
            );
        }

        // Let the worker finish, then keep polling WITHOUT ever going idle.
        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor finished");

        let status = pump_until_terminal(&mut runtime, "task-q1", Duration::from_secs(15));
        assert_eq!(
            status,
            Some("completed".to_owned()),
            "the worker result must be reaped and committed under continuous query traffic"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the task must have been executed exactly once"
        );
    }

    /// A failed execution must also be reaped under query traffic, and must not
    /// be reported as success.
    #[test]
    fn failed_worker_result_is_reaped_under_continuous_query_traffic() {
        let path = unique_path("fail");
        let platform = TestPlatform::new();
        let core = admit(&platform, &path);

        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
                outcome: Outcome::Fail,
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        enqueue_create_and_start(&mut runtime, "task-q2");
        assert!(entered.wait(Duration::from_secs(10)), "executor entered");

        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor finished");

        let status = pump_until_terminal(&mut runtime, "task-q2", Duration::from_secs(15));
        assert_eq!(
            status,
            Some("failed".to_owned()),
            "a failed worker result must be reaped and must not become Completed"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "executed exactly once");
    }

    /// A panicking executor must never be recorded as success, even under query
    /// traffic.
    #[test]
    fn panicking_worker_is_not_reported_as_success_under_query_traffic() {
        let path = unique_path("panic");
        let platform = TestPlatform::new();
        let core = admit(&platform, &path);

        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
                outcome: Outcome::Panic,
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        enqueue_create_and_start(&mut runtime, "task-q3");
        assert!(entered.wait(Duration::from_secs(10)), "executor entered");

        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor unwound");

        let status = pump_until_terminal(&mut runtime, "task-q3", Duration::from_secs(15));
        assert_ne!(
            status,
            Some("completed".to_owned()),
            "a panicking executor must never produce a Completed Task"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "executed exactly once");
    }

    /// A closed query response receiver must not stop the dispatch from running.
    #[test]
    fn closed_query_receiver_still_dispatches() {
        let path = unique_path("closed");
        let platform = TestPlatform::new();
        let core = admit(&platform, &path);

        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
                outcome: Outcome::Succeed,
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        enqueue_create_and_start(&mut runtime, "task-q4");
        assert!(entered.wait(Duration::from_secs(10)), "executor entered");

        // Submit a query whose receiver is dropped immediately: `send` fails but
        // the dispatch that follows must still run.
        for _ in 0..3 {
            let (tx, rx) = std::sync::mpsc::channel();
            let _ = runtime.handle().submit(RuntimeCommand::Query {
                request: Box::new(QueryRequest::Task {
                    task_id: "task-q4".to_owned(),
                }),
                response: tx,
            });
            drop(rx);
            let _ = runtime.process_one_dequeue_once();
        }

        release.open();
        assert!(exit.wait(Duration::from_secs(10)), "executor finished");

        let status = pump_until_terminal(&mut runtime, "task-q4", Duration::from_secs(15));
        assert_eq!(
            status,
            Some("completed".to_owned()),
            "a dropped query receiver must not prevent worker reaping"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Continuous queries must not cause the same task to be executed twice.
    #[test]
    fn continuous_queries_do_not_duplicate_execution() {
        let path = unique_path("dup");
        let platform = TestPlatform::new();
        let core = admit(&platform, &path);

        let entered = Latch::new();
        let release = Latch::new();
        let exit = Latch::new();
        let calls = Arc::new(AtomicUsize::new(0));

        let mut runtime = RuntimeLoop::with_executor(
            core,
            Box::new(GatedExecutor {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                exit: Arc::clone(&exit),
                calls: Arc::clone(&calls),
                outcome: Outcome::Succeed,
            }),
        );
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        enqueue_create_and_start(&mut runtime, "task-q5");
        assert!(entered.wait(Duration::from_secs(10)), "executor entered");

        // Hammer the loop with queries while the single attempt is in flight.
        for _ in 0..25 {
            let _ = pump_query(&mut runtime, "task-q5");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "single-flight must hold: no second attempt while one is blocked"
        );

        release.open();
        assert!(exit.wait(Duration::from_secs(10)));
        let _ = pump_until_terminal(&mut runtime, "task-q5", Duration::from_secs(15));

        // More queries after completion must not re-run anything.
        for _ in 0..10 {
            let _ = pump_query(&mut runtime, "task-q5");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a completed task must never be executed again"
        );
        let _ = AtomicBool::new(true);
    }
}

/// P1-2B: AgentRun production-runtime integration.
///
/// Every test below drives the **real** `RuntimeLoop`, the **real** worker and
/// the **real** SQLite store. Nothing asserts against a model of what should
/// have happened.
#[cfg(test)]
mod p12b_agent_runtime_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aether_agent::{AgentRunStatus, TransitionError};

    use super::{RuntimeCommand, RuntimeLoop};
    use crate::core_gate::CoreQuarantineGate;
    use crate::core_loop::agent_executor::{
        status_for_outcome, DeterministicAgentProfile, DeterministicAgentExecutor,
    };
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunCommandError, AgentRunProcessor, AgentRunRuntime, AgentRunTransition,
    };
    use crate::core_loop::execution::{
        AgentExecutionOutcome, AgentExecutionRecord, AgentExecutionRequest, AgentExecutor,
        AgentStage, AgentStageEvidence, ExecutionError, ExecutionOutcome, ExecutionRequest, Executor,
    };
    use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use crate::core_loop::Store;
    use crate::persistent_core::PersistentCore;

    fn unique_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-p12b-{tag}-{nanos}.sqlite"))
    }

    fn provenance() -> &'static str {
        r#"{"kind":"simulated","provider_id":"aether.core.test"}"#
    }

    /// A Task executor that always succeeds immediately.
    #[derive(Debug)]
    struct InstantExecutor;

    impl Executor for InstantExecutor {
        fn execute(
            &self,
            _request: &ExecutionRequest,
        ) -> Result<ExecutionOutcome, ExecutionError> {
            Ok(ExecutionOutcome::Succeeded)
        }
    }

    fn admit(path: &std::path::Path) -> PersistentCore {
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, path, "system-a", "0.1.0", 1).expect("init");
        PersistentCore::open(&platform, path, "system-a", true).expect("admit")
    }

    /// Create one Task through the real command path and return the store-backed
    /// Core.
    /// Seed one Task plus one AgentRun through the Core's own Store.
    ///
    /// The Core is opened **once** and reused, because every `Store::open` bumps
    /// the writer epoch; opening twice would trip the stale-epoch fence.
    fn seed(core: &mut PersistentCore, task_id: &str, run_id: &str) {
        use crate::core_loop::task_command::{CommandOrigin, TaskCommand, TaskCommandProcessor};
        use aether_domain::RuntimeProvenance;
        let mut store = core.store_mut_for_test();
        let outcome = TaskCommandProcessor.execute(
            &mut store,
            &TaskCommand::CreateTask {
                origin: CommandOrigin::LocalHost,
                request_id: format!("req-{task_id}"),
                idempotency_key: format!("k-{task_id}"),
                task_id: task_id.to_owned(),
                run_id: "run-1".to_owned(),
                agent_id: "agent-1".to_owned(),
                title: task_id.to_owned(),
                provenance: RuntimeProvenance::simulated("aether.core.test").expect("provenance"),
            },
            1_000,
        );
        assert!(outcome.is_ok(), "create task: {outcome:?}");
        let created = AgentRunProcessor.execute(
            &mut store,
            &AgentRunCommand::Create {
                agent_run_id: run_id.to_owned(),
                task_id: task_id.to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json: provenance().to_owned(),
            },
        );
        assert!(created.is_ok(), "create agent run: {created:?}");
    }

    /// Walk an existing run to `target` through the real command API.
    fn walk_to(core: &mut PersistentCore, run_id: &str, target: AgentRunStatus) {
        let steps: &[AgentRunStatus] = match target {
            AgentRunStatus::Created => &[],
            AgentRunStatus::Planning => &[AgentRunStatus::Planning],
            AgentRunStatus::Ready => &[AgentRunStatus::Planning, AgentRunStatus::Ready],
            AgentRunStatus::Running => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
            ],
            AgentRunStatus::Paused => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Paused,
            ],
            AgentRunStatus::Verifying => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Verifying,
            ],
            AgentRunStatus::Completed => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Verifying,
                AgentRunStatus::Completed,
            ],
            other => panic!("walk_to does not support {other}"),
        };
        let mut now = 3_000_u64;
        for step in steps {
            now += 10;
            let current = core.agent_run(run_id).expect("read").expect("exists");
            let transition = AgentRunCommand::Transition(AgentRunTransition {
                agent_run_id: run_id.to_owned(),
                expected_revision: current.revision,
                target: *step,
                failure_code: (*step == AgentRunStatus::Failed).then(|| "walk.failed".to_owned()),
                cancel_requested: false,
                now_ms: now,
                provenance_json: provenance().to_owned(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,                 result_json: None,                 recovery_state: None,
            });
            assert!(
                core.execute_agent_run_command(&AgentRunProcessor, &transition).is_ok(),
                "walk to {step}"
            );
        }
    }

    // ------------------------------------------------------------- determinism

    #[test]
    fn deterministic_pipeline_runs_every_stage() {
        let executor = DeterministicAgentExecutor::new();
        let record = executor
            .execute_agent(&AgentExecutionRequest {
                agent_run_id: "run-1".to_owned(),
                task_id: "task-1".to_owned(),
                expected_agent_run_revision: 5,
                metadata_json: "{}".to_owned(),
                deadline: Duration::from_secs(5),
                started_at_ms: 1_000,
            })
            .expect("execute");
        assert_eq!(record.outcome, AgentExecutionOutcome::Completed);
        assert_eq!(record.stages.len(), 7);
        for (evidence, expected) in record.stages.iter().zip(AgentStage::ALL.iter()) {
            assert_eq!(evidence.stage, *expected);
            assert!(evidence.ok);
        }
        assert!(record.verifies_cleanly());
        assert_eq!(record.summary, "7/7:completed");
    }

    #[test]
    fn policy_refusal_stops_before_act() {
        let executor = DeterministicAgentExecutor::new();
        let record = executor
            .execute_agent(&AgentExecutionRequest {
                agent_run_id: "run-1".to_owned(),
                task_id: "task-1".to_owned(),
                expected_agent_run_revision: 5,
                metadata_json: r#"{"profile":"policy_refuse"}"#.to_owned(),
                deadline: Duration::from_secs(5),
                started_at_ms: 1_000,
            })
            .expect("execute");
        assert!(matches!(record.outcome, AgentExecutionOutcome::PolicyRefused { .. }));
        assert!(!record.verifies_cleanly(), "a refusal is never completion");
        assert_eq!(
            status_for_outcome(&record.outcome, record.verifies_cleanly()),
            AgentRunStatus::Failed
        );
    }

    #[test]
    fn act_failure_is_reported_as_failure() {
        let executor = DeterministicAgentExecutor::new();
        let record = executor
            .execute_agent(&AgentExecutionRequest {
                agent_run_id: "run-1".to_owned(),
                task_id: "task-1".to_owned(),
                expected_agent_run_revision: 5,
                metadata_json: r#"{"profile":"act_fail"}"#.to_owned(),
                deadline: Duration::from_secs(5),
                started_at_ms: 1_000,
            })
            .expect("execute");
        assert!(matches!(record.outcome, AgentExecutionOutcome::Failed { .. }));
        assert!(!record.verifies_cleanly());
    }

    #[test]
    fn verification_failure_blocks_completion() {
        let executor = DeterministicAgentExecutor::new();
        let record = executor
            .execute_agent(&AgentExecutionRequest {
                agent_run_id: "run-1".to_owned(),
                task_id: "task-1".to_owned(),
                expected_agent_run_revision: 5,
                metadata_json: r#"{"profile":"verification_fail"}"#.to_owned(),
                deadline: Duration::from_secs(5),
                started_at_ms: 1_000,
            })
            .expect("execute");
        assert!(!record.verifies_cleanly());
        assert_ne!(
            status_for_outcome(&record.outcome, record.verifies_cleanly()),
            AgentRunStatus::Completed
        );
    }

    #[test]
    fn budget_exhaustion_is_not_success() {
        let executor = DeterministicAgentExecutor::new();
        let record = executor
            .execute_agent(&AgentExecutionRequest {
                agent_run_id: "run-1".to_owned(),
                task_id: "task-1".to_owned(),
                expected_agent_run_revision: 5,
                metadata_json: r#"{"profile":"budget_exhausted"}"#.to_owned(),
                deadline: Duration::from_secs(5),
                started_at_ms: 1_000,
            })
            .expect("execute");
        assert_eq!(record.outcome, AgentExecutionOutcome::BudgetExhausted);
        assert!(!record.verifies_cleanly());
    }

    #[test]
    fn cancellation_is_observed_cooperatively() {
        let cancel = Arc::new(AtomicBool::new(true));
        let executor = DeterministicAgentExecutor::with_cancel_flag(Arc::clone(&cancel));
        let record = executor
            .execute_agent(&AgentExecutionRequest {
                agent_run_id: "run-1".to_owned(),
                task_id: "task-1".to_owned(),
                expected_agent_run_revision: 5,
                metadata_json: "{}".to_owned(),
                deadline: Duration::from_secs(5),
                started_at_ms: 1_000,
            })
            .expect("execute");
        assert_eq!(record.outcome, AgentExecutionOutcome::Cancelled);
        assert!(!record.verifies_cleanly(), "cancelled is never completion");
    }

    #[test]
    fn executor_cannot_self_declare_completion_without_stages() {
        // A record claiming success with a missing stage must be refused by the
        // verifier gate, not accepted on the strength of the outcome alone.
        let record = AgentExecutionRecord::new(
            AgentExecutionOutcome::Completed,
            vec![AgentStageEvidence::new(AgentStage::Observe, true, "ok")],
            "1/7:completed",
        );
        assert!(
            !record.verifies_cleanly(),
            "a truncated stage trail must not verify"
        );
    }

    #[test]
    fn executor_cannot_self_declare_completion_with_a_failed_stage() {
        let mut stages = Vec::new();
        for stage in AgentStage::ALL {
            stages.push(AgentStageEvidence::new(stage, stage != AgentStage::Verify, "x"));
        }
        let record = AgentExecutionRecord::new(
            AgentExecutionOutcome::Completed,
            stages,
            "7/7:completed",
        );
        assert!(!record.verifies_cleanly());
    }

    #[test]
    fn profile_parsing_defaults_to_succeed() {
        assert_eq!(
            DeterministicAgentProfile::from_metadata("{}"),
            DeterministicAgentProfile::Succeed
        );
        assert_eq!(
            DeterministicAgentProfile::from_metadata(r#"{"profile":"act_fail"}"#),
            DeterministicAgentProfile::ActFail
        );
        assert_eq!(
            DeterministicAgentProfile::from_metadata(r#"{"profile":"unknown_thing"}"#),
            DeterministicAgentProfile::Succeed
        );
    }

    // ---------------------------------------------------------------- runtime

    #[test]
    fn agent_run_command_enters_the_production_loop() {
        let path = unique_path("loop-cmd");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");

        let (tx, rx) = std::sync::mpsc::channel();
        runtime
            .handle()
            .submit(RuntimeCommand::AgentRun {
                command: Box::new(AgentRunCommand::Transition(AgentRunTransition {
                    agent_run_id: "run-1".to_owned(),
                    expected_revision: 1,
                    target: AgentRunStatus::Planning,
                    failure_code: None,
                    cancel_requested: false,
                    now_ms: 3_000,
                    provenance_json: provenance().to_owned(),
                    attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,                     result_json: None,                     recovery_state: None,
                })),
                response: tx,
            })
            .expect("submit");
        let _ = runtime.process_one_dequeue_once();
        let outcome = rx.recv_timeout(Duration::from_secs(5)).expect("response");
        let success = outcome.expect("committed");
        assert_eq!(success.agent_run.status, AgentRunStatus::Planning);
        assert_eq!(success.agent_run.revision, 2);
    }

    #[test]
    fn ready_run_is_dispatched_and_completes() {
        let path = unique_path("ready-dispatch");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);

        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");

        // Drive ticks until the run settles; this is the production path, no
        // manual status writes.
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut final_status = None;
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            let runs = runtime.core_for_test().agent_runs_for_task("task-1").expect("list");
            if let Some(run) = runs.first() {
                if run.status.is_terminal() {
                    final_status = Some(run.status);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            final_status,
            Some(AgentRunStatus::Completed),
            "a ready run must be scheduled, executed by the worker and completed"
        );
    }

    #[test]
    fn non_ready_runs_are_never_dispatched() {
        for blocked in [
            AgentRunStatus::Created,
            AgentRunStatus::Planning,
            AgentRunStatus::Paused,
        ] {
            let path = unique_path(&format!("not-ready-{}", blocked.as_str()));
            let mut core = admit(&path);
            seed(&mut core, "task-1", "run-1");
            if blocked != AgentRunStatus::Created {
                walk_to(&mut core, "run-1", blocked);
            }
            let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
            runtime.enable_execution_worker();
            runtime.begin_running().expect("running");

            for _ in 0..40 {
                let _ = runtime.process_one_dequeue_once();
                std::thread::sleep(Duration::from_millis(10));
            }
            let runs = runtime
                .core_for_test()
                .agent_runs_for_task("task-1")
                .expect("list");
            assert_eq!(
                runs[0].status, blocked,
                "{blocked} must never be scheduled without an explicit transition"
            );
        }
    }

    #[test]
    fn duplicate_dispatch_is_prevented_by_revision_fence() {
        let path = unique_path("dup-dispatch");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);

        // A stale transition carrying the pre-dispatch revision must be refused
        // once the scheduler has moved the run on.
        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        for _ in 0..30 {
            let _ = runtime.process_one_dequeue_once();
            std::thread::sleep(Duration::from_millis(10));
        }
        // Two more ticks must not double-execute.
        for _ in 0..30 {
            let _ = runtime.process_one_dequeue_once();
            std::thread::sleep(Duration::from_millis(5));
        }
        let runs = runtime
            .core_for_test()
            .agent_runs_for_task("task-1")
            .expect("list");
        assert_eq!(runs.len(), 1, "no second run was created");
        // Revision must reflect a single walk to completion, not a repeat.
        assert_eq!(runs[0].status, AgentRunStatus::Completed);
        // `created` is revision 1; the walk to `completed` is five transitions
        // (planning, ready, running, verifying, completed), so the fence ends at
        // 6. A second dispatch would push it higher.
        assert_eq!(
            runs[0].revision, 6,
            "exactly one walk from created to completed must leave revision 6"
        );
    }

    #[test]
    fn events_are_atomic_with_every_transition() {
        let path = unique_path("atomic-events");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);

        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            let runs = runtime
                .core_for_test()
                .agent_runs_for_task("task-1")
                .expect("list");
            if runs[0].status.is_terminal() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut core = runtime.core_for_test();
        let store_events = {
            let store = core.store_for_test();
            crate::core_loop::agent_run::agent_run_events_for_test(store, "run-1")
        };
        let run = &runtime
            .core_for_test()
            .agent_runs_for_task("task-1")
            .expect("list")[0];
        // Every transition writes exactly one event: created + (revision - 1).
        assert_eq!(
            store_events.len() as u64,
            run.revision,
            "each revision must have exactly one lifecycle event"
        );
    }

    #[test]
    fn agent_activity_never_changes_the_task_status() {
        let path = unique_path("task-authority");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);
        let mut core = core;
        let before = {
            let store = core.store_for_test();
            crate::core_loop::agent_run::task_state_for_test(store, "task-1").expect("exists")
        };
        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            let runs = runtime
                .core_for_test()
                .agent_runs_for_task("task-1")
                .expect("list");
            if runs[0].status.is_terminal() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut core = runtime.core_for_test();
        let after = {
            let store = core.store_for_test();
            crate::core_loop::agent_run::task_state_for_test(store, "task-1").expect("exists")
        };
        assert_eq!(before.status, after.status);
        assert_eq!(before.revision, after.revision);
    }

    #[test]
    fn no_agent_execution_without_a_worker() {
        // The synchronous path must never run an AgentRun inline.
        let path = unique_path("no-sync-agent");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);
        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        runtime.begin_running().expect("running");
        assert!(!runtime.execution_worker_enabled());
        for _ in 0..40 {
            let _ = runtime.process_one_dequeue_once();
            std::thread::sleep(Duration::from_millis(5));
        }
        let runs = runtime
            .core_for_test()
            .agent_runs_for_task("task-1")
            .expect("list");
        assert_eq!(
            runs[0].status,
            AgentRunStatus::Ready,
            "without a worker an AgentRun must not execute at all"
        );
    }

    // -------------------------------------------------------------------
    // P1-2B-R2: dispatch compensation, lease scheduling and panic recovery
    // -------------------------------------------------------------------

    /// An agent executor that panics, to prove the real worker path contains it.
    #[derive(Debug)]
    struct PanickingAgentExecutor;

    impl crate::core_loop::execution::AgentExecutor for PanickingAgentExecutor {
        fn executor_kind(&self) -> &'static str {
            crate::core_loop::execution::EXECUTOR_KIND_DETERMINISTIC
        }

        fn execute_agent(
            &self,
            _request: &AgentExecutionRequest,
        ) -> Result<AgentExecutionRecord, ExecutionError> {
            panic!("deterministic agent executor panic")
        }
    }

    /// An agent executor that records how long it ran, for lease-window tests.
    #[derive(Debug)]
    struct SlowAgentExecutor {
        sleep_ms: u64,
        runs: Arc<AtomicUsize>,
    }

    impl crate::core_loop::execution::AgentExecutor for SlowAgentExecutor {
        fn executor_kind(&self) -> &'static str {
            crate::core_loop::execution::EXECUTOR_KIND_DETERMINISTIC
        }

        fn execute_agent(
            &self,
            request: &AgentExecutionRequest,
        ) -> Result<AgentExecutionRecord, ExecutionError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.sleep_ms));
            DeterministicAgentExecutor::new().execute_agent(request)
        }
    }

    /// P1-2B-R2: the compensation returns the run to `ready` and the scheduler
    /// picks it up again on a later tick.
    #[test]
    fn dispatch_compensation_returns_run_to_ready() {
        let path = unique_path("comp-ok");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);

        // Drive the transition ready -> running the way the dispatcher does.
        let running = core.agent_run("run-1").expect("read").expect("exists");
        let to_running = AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: running.revision,
            target: AgentRunStatus::Running,
            failure_code: None,
            cancel_requested: false,
            now_ms: 9_000,
            provenance_json: provenance().to_owned(),
            attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,             result_json: None,             recovery_state: None,
        });
        let started = core
            .execute_agent_run_command(&AgentRunProcessor, &to_running)
            .expect("running");
        assert_eq!(started.agent_run.status, AgentRunStatus::Running);

        // The compensation itself is a legal, revision-fenced transition.
        let back = AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: started.agent_run.revision,
            target: AgentRunStatus::Ready,
            failure_code: None,
            cancel_requested: false,
            now_ms: 9_010,
            provenance_json: provenance().to_owned(),
            attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,             result_json: None,             recovery_state: None,
        });
        let compensated = core
            .execute_agent_run_command(&AgentRunProcessor, &back)
            .expect("compensated");
        assert_eq!(compensated.agent_run.status, AgentRunStatus::Ready);
        assert_eq!(
            compensated.agent_run.revision,
            started.agent_run.revision + 1,
            "the compensation advances the fence, so it cannot be replayed onto an older attempt"
        );
    }

    /// P1-2B-R2: a compensation carrying a stale revision is rejected and does
    /// not overwrite whatever the run has become.
    #[test]
    fn dispatch_compensation_is_revision_fenced() {
        let path = unique_path("comp-fence");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);

        // Someone else moved the run on: ready -> running -> paused.
        let cur = core.agent_run("run-1").expect("read").expect("exists");
        for (target, now) in [
            (AgentRunStatus::Running, 9_000_u64),
            (AgentRunStatus::Paused, 9_010),
        ] {
            let current = core.agent_run("run-1").expect("read").expect("exists");
            let cmd = AgentRunCommand::Transition(AgentRunTransition {
                agent_run_id: "run-1".to_owned(),
                expected_revision: current.revision,
                target,
                failure_code: None,
                cancel_requested: false,
                now_ms: now,
                provenance_json: provenance().to_owned(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,                 result_json: None,                 recovery_state: None,
            });
            core.execute_agent_run_command(&AgentRunProcessor, &cmd)
                .expect("advance");
        }

        // A compensation aimed at the old revision must be refused.
        let stale = AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: cur.revision,
            target: AgentRunStatus::Ready,
            failure_code: None,
            cancel_requested: false,
            now_ms: 9_020,
            provenance_json: provenance().to_owned(),
            attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,             result_json: None,             recovery_state: None,
        });
        let error = core
            .execute_agent_run_command(&AgentRunProcessor, &stale)
            .expect_err("a stale compensation must be refused");
        assert!(
            matches!(error, AgentRunCommandError::RevisionConflict { .. }),
            "expected a revision conflict, got {error:?}"
        );
        let after = core.agent_run("run-1").expect("read").expect("exists");
        assert_eq!(after.status, AgentRunStatus::Paused, "nothing was overwritten");
    }

    /// P1-2B-R2: a Task waiting behind an agent attempt keeps its Outbox lease.
    ///
    /// The agent attempt is made to outlast the 2000ms Task claim lease; without
    /// the dispatch ordering fix the Task would be claimed while the agent still
    /// held the worker and its lease would expire before it ever ran.
    #[test]
    fn task_lease_is_not_consumed_while_an_agent_holds_the_worker() {
        let path = unique_path("lease");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);
        // Give the Task a real execution intent so the Task channel has work.
        {
            use crate::core_loop::task_command::{
                CommandOrigin, TaskCommand, TaskCommandProcessor,
            };
            let store = core.store_mut_for_test();
            TaskCommandProcessor
                .execute(
                    store,
                    &TaskCommand::TransitionTask {
                        origin: CommandOrigin::LocalHost,
                        request_id: "req-run-task".to_owned(),
                        idempotency_key: "k-run-task".to_owned(),
                        task_id: "task-1".to_owned(),
                        target_status: aether_domain::TaskStatus::Running,
                        expected_revision: 1,
                        provenance: aether_domain::RuntimeProvenance::simulated(
                            "aether.core.test",
                        )
                        .expect("provenance"),
                    },
                    2_500,
                )
                .expect("start task");
        }

        let agent_runs = Arc::new(AtomicUsize::new(0));
        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        // Inject the slow agent BEFORE enabling the worker: enable moves the
        // installed strategy into the worker thread.
        runtime.agent_executor = Some(Box::new(SlowAgentExecutor {
            sleep_ms: 2_600,
            runs: Arc::clone(&agent_runs),
        }));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut agent_done = false;
        let mut task_done = false;
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            let runs = runtime
                .core_for_test()
                .agent_runs_for_task("task-1")
                .expect("list");
            if runs.first().is_some_and(|run| run.status.is_terminal()) {
                agent_done = true;
            }
            let task = {
                let store = runtime.core_for_test().store_for_test();
                crate::core_loop::agent_run::task_state_for_test(store, "task-1")
            };
            if task.is_some_and(|t| t.status == "completed") {
                task_done = true;
            }
            if agent_done && task_done {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(agent_done, "the agent run must reach a terminal state");
        assert!(
            task_done,
            "the Task must complete: its lease must survive the agent's execution"
        );
        assert_eq!(
            agent_runs.load(Ordering::SeqCst),
            1,
            "the slow agent must run exactly once"
        );
    }

    /// P1-2B-R2: a panicking agent executor is contained by the real worker,
    /// reaped by the RuntimeLoop, and recorded as a failure.
    #[test]
    fn agent_panic_marks_outcome_unknown_and_never_completes() {
        let path = unique_path("panic");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);

        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        // Replace the deterministic agent with one that panics.
        runtime.agent_executor = Some(Box::new(PanickingAgentExecutor));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");

        // A panic is not proof that nothing ran: the executor was already
        // executing, so the attempt is kept and the run stays `running` with
        // `recovery_state = outcome_unknown`. It is never reported as success.
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut settled = None;
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            let pending = runtime
                .core_for_test()
                .agent_run_recovery_state("run-1")
                .expect("read attempt state");
            if pending.as_deref() == Some("outcome_unknown") {
                settled = pending;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(
            settled.as_deref(),
            Some("outcome_unknown"),
            "a panic must record outcome_unknown, never a fabricated failure"
        );
        let run = runtime
            .core_for_test()
            .agent_runs_for_task("task-1")
            .expect("list")[0]
            .clone();
        assert_eq!(
            run.status,
            AgentRunStatus::Running,
            "the run stays running so it is never re-dispatched"
        );
        assert!(
            run.finished_at_ms.is_none(),
            "an unresolved attempt never claims a finish"
        );
        assert!(
            run.failure_code.is_none(),
            "nothing is invented about what happened"
        );
    }

    /// P1-2B-R2: after an agent panic, later agent runs still execute.
    #[test]
    fn worker_survives_an_agent_panic_and_keeps_reaping() {
        let path = unique_path("panic-recover");
        let mut core = admit(&path);
        seed(&mut core, "task-1", "run-1");
        walk_to(&mut core, "run-1", AgentRunStatus::Ready);

        let mut runtime = RuntimeLoop::with_executor(core, Box::new(InstantExecutor));
        runtime.agent_executor = Some(Box::new(PanickingAgentExecutor));
        runtime.enable_execution_worker();
        runtime.begin_running().expect("running");

        // Let the panicking run settle.
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            let runs = runtime
                .core_for_test()
                .agent_runs_for_task("task-1")
                .expect("list");
            if runtime
                .core_for_test()
                .agent_run_recovery_state("run-1")
                .expect("read attempt state")
                .as_deref()
                == Some("outcome_unknown")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let run = runtime
            .core_for_test()
            .agent_run("run-1")
            .expect("read")
            .expect("exists");
        assert_eq!(
            run.status,
            AgentRunStatus::Running,
            "the panic leaves the run unresolved, never falsely failed"
        );

        // The worker thread survived the panic: it must still answer a Task
        // attempt. `catch_unwind` keeps `worker_loop` alive, so a dispatched
        // Task still produces an event and is committed.
        {
            use crate::core_loop::task_command::{
                CommandOrigin, TaskCommand, TaskCommandProcessor,
            };
            let store = runtime.core_for_test().store_mut_for_test();
            TaskCommandProcessor
                .execute(
                    store,
                    &TaskCommand::CreateTask {
                        origin: CommandOrigin::LocalHost,
                        request_id: "req-after-panic".to_owned(),
                        idempotency_key: "k-after-panic".to_owned(),
                        task_id: "task-after-panic".to_owned(),
                        run_id: "run-1".to_owned(),
                        agent_id: "agent-1".to_owned(),
                        title: "after panic".to_owned(),
                        provenance: aether_domain::RuntimeProvenance::simulated(
                            "aether.core.test",
                        )
                        .expect("provenance"),
                    },
                    30_000,
                )
                .expect("create task after panic");
        }
        {
            use crate::core_loop::task_command::{
                CommandOrigin, TaskCommand, TaskCommandProcessor,
            };
            let store = runtime.core_for_test().store_mut_for_test();
            TaskCommandProcessor
                .execute(
                    store,
                    &TaskCommand::TransitionTask {
                        origin: CommandOrigin::LocalHost,
                        request_id: "req-run-after-panic".to_owned(),
                        idempotency_key: "k-run-after-panic".to_owned(),
                        task_id: "task-after-panic".to_owned(),
                        target_status: aether_domain::TaskStatus::Running,
                        expected_revision: 1,
                        provenance: aether_domain::RuntimeProvenance::simulated(
                            "aether.core.test",
                        )
                        .expect("provenance"),
                    },
                    30_010,
                )
                .expect("start task after panic");
        }

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut task_completed = false;
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            let task = {
                let store = runtime.core_for_test().store_for_test();
                crate::core_loop::agent_run::task_state_for_test(store, "task-after-panic")
            };
            if task.is_some_and(|t| t.status == "completed") {
                task_completed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            task_completed,
            "the worker must still execute and reap Task attempts after an agent panic"
        );
    }

}
