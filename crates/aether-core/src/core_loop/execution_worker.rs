//! P1-1F Phase 2: single execution worker.
//!
//! # Why this module exists
//!
//! P1-1E established that the Runtime Loop calls the executor **synchronously**
//! on the loop thread (`dispatch_execution` -> `dispatch_pending` ->
//! `executor.execute_with_steps`). A real model call takes seconds to minutes, so
//! the loop would stop polling its command channel for that whole time: HTTP
//! requests queue, `Shutdown` cannot be delivered, and the queued-Task scheduler
//! starves.
//!
//! This module moves **only the execute phase** onto a dedicated thread.
//!
//! # Ownership
//!
//! ```text
//! RuntimeLoop thread (Core)              Worker thread
//!   |                                       |
//!   |-- claim_execution_intents(store) --   |   (Core only)
//!   |-- Dispatch { claim, request } ------>|
//!   |                                       |-- executor.execute_with_steps()
//!   |   (loop keeps serving commands)       |      (may block for minutes)
//!   |<-------- Completed/Failed { record }--|
//!   |-- commit_execution_record(store) --   |   (Core only)
//! ```
//!
//! The worker receives [`ClaimedExecution`] (plain data) and returns an
//! [`ExecutionRecord`] (plain data). It never receives a `Store`, a SQLite
//! connection, an Outbox row handle or a commit primitive, so it physically
//! cannot write business state. **The Core remains the only DB writer.**
//!
//! # Concurrency
//!
//! Exactly one worker thread and at most one task in flight. A `Dispatch` is only
//! sent when the Core has no in-flight claim, and the channel is bounded, so
//! dispatches can never pile up. Single-flight is therefore structural, not
//! merely asserted.
//!
//! # Failure semantics
//!
//! * A panicking executor is caught with `catch_unwind` and reported as
//!   `Failed`, never as success.
//! * A disconnected channel means the worker is gone; the Core stops dispatching
//!   and leaves the row in `delivery_started`, which the existing startup
//!   Recovery Coordinator converges to `outcome_unknown`.
//! * Shutdown is cooperative: Rust threads cannot be safely killed, so the Core
//!   waits a bounded grace period and then leaves any unconfirmed attempt
//!   uncertain. It never fabricates a result.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::core_loop::execution::{
    AgentExecutionOutcome, AgentExecutionRecord, AgentExecutor, ClaimedAgentExecution,
    ClaimedExecution, ExecutionRecord, Executor,
};
use crate::core_loop::persistence::process_owner::ProcessWriterOwnerGuard;

/// How long `Drop` waits for the worker thread to exit.
///
/// Short on purpose: this runs on the Core thread during shutdown, after the
/// cooperative Shutdown command has already been issued.
pub const EXECUTION_WORKER_JOIN_MS: u64 = 500;

/// Messages the Core sends to the worker.
#[derive(Debug)]
pub enum WorkerCommand {
    /// Execute one claimed intent. Only ever sent when nothing is in flight.
    Dispatch(Box<ClaimedExecution>),
    /// P1-2B: execute one claimed AgentRun attempt.
    ///
    /// A separate variant rather than a widened `Dispatch` so the Task path
    /// keeps its exact type, and so the worker can never confuse a Task intent
    /// with an agent run.
    DispatchAgent(Box<ClaimedAgentExecution>),
    /// Ask the worker to abandon the current attempt cooperatively.
    ///
    /// This sets a flag the executor may observe. It cannot pre-empt a blocking
    /// call: Rust cannot safely kill a thread.
    Cancel,
    /// Stop after the current attempt (if any) finishes.
    Shutdown,
}

/// Messages the worker sends back to the Core.
#[derive(Debug)]
pub enum WorkerEvent {
    /// The executor returned a result for the given attempt.
    ///
    /// Carries the full claim identity so the Core can fence it before commit.
    Finished {
        claim: Box<ClaimedExecution>,
        record: Box<ExecutionRecord>,
    },
    /// The executor panicked. Reported as a failure, never as success.
    Panicked { claim: Box<ClaimedExecution> },
    /// P1-2B: the agent executor returned a staged record.
    AgentFinished {
        claim: Box<ClaimedAgentExecution>,
        record: Box<AgentExecutionRecord>,
    },
    /// P1-2B: the agent executor panicked. Never reported as success.
    AgentPanicked { claim: Box<ClaimedAgentExecution> },
}

/// Handle to the running worker.
///
/// Dropping it drops the command channel, which makes the worker exit after its
/// current attempt; the Core then observes `Disconnected` on the event channel.
pub struct ExecutionWorker {
    commands: SyncSender<WorkerCommand>,
    events: Receiver<WorkerEvent>,
    join: Option<JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    /// Set once the worker thread has been told to stop.
    stopping: bool,
    /// Cleared when the worker thread actually exits.
    ///
    /// The loop checks this before spawning a replacement so an abandoned worker
    /// can never overlap a new one.
    alive: Arc<AtomicBool>,
}

impl std::fmt::Debug for ExecutionWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecutionWorker")
            .field("stopping", &self.stopping)
            .finish_non_exhaustive()
    }
}

impl ExecutionWorker {
    /// Spawn the worker thread.
    ///
    /// `command_capacity` bounds the dispatch queue. With a single in-flight
    /// rule the Core needs capacity for at most the in-flight dispatch plus a
    /// cancel/shutdown, so a small bound is sufficient and makes back-pressure
    /// observable rather than silent.
    #[must_use]
    /// Spawn the worker thread.
    ///
    /// `owner_guard` is moved **into the thread closure** and held for the whole
    /// life of the thread. That is what keeps the OS writer lock held while an
    /// executor runs, even after the `RuntimeLoop` and `PersistentCore` are gone.
    ///
    /// It is deliberately not stored in `ExecutionWorker`: the struct may be
    /// dropped (or detached after a bounded-join timeout) while the thread keeps
    /// running, and the guard must outlive that.
    ///
    /// Normal exit, `Shutdown`, and unwind/panic all release it automatically via
    /// Rust's drop of the closure environment.
    pub fn spawn(
        executor: Box<dyn Executor>,
        command_capacity: usize,
        owner_guard: ProcessWriterOwnerGuard,
    ) -> Self {
        Self::spawn_inner(executor, None, command_capacity, owner_guard)
    }

    /// P1-2B: spawn the worker with an AgentRun executor alongside the Task
    /// executor.
    ///
    /// Both strategies run on this **same** thread: an agent attempt and a Task
    /// attempt can never execute in parallel, which is what keeps the single
    /// worker guarantee intact while adding the agent channel.
    #[must_use]
    pub fn spawn_with_agent(
        executor: Box<dyn Executor>,
        agent_executor: Box<dyn AgentExecutor>,
        command_capacity: usize,
        owner_guard: ProcessWriterOwnerGuard,
    ) -> Self {
        Self::spawn_inner(
            executor,
            Some(agent_executor),
            command_capacity,
            owner_guard,
        )
    }

    fn spawn_inner(
        executor: Box<dyn Executor>,
        agent_executor: Option<Box<dyn AgentExecutor>>,
        command_capacity: usize,
        owner_guard: ProcessWriterOwnerGuard,
    ) -> Self {
        let (command_tx, command_rx) = mpsc::sync_channel::<WorkerCommand>(command_capacity);
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let alive = Arc::new(AtomicBool::new(true));
        let worker_alive = Arc::clone(&alive);

        let join = thread::Builder::new()
            .name("aether-executor".to_owned())
            .spawn(move || {
                // P1-1F-R3: bind the guard into this thread's stack frame BEFORE
                // entering the loop. It is released only when this closure
                // returns or unwinds.
                let _owner_guard = owner_guard;
                worker_loop(
                    executor,
                    agent_executor,
                    &command_rx,
                    &event_tx,
                    &worker_cancel,
                );
                // Publish exit only after the loop body has fully returned.
                worker_alive.store(false, Ordering::SeqCst);
            })
            .expect("spawn executor worker");

        Self {
            commands: command_tx,
            events: event_rx,
            join: Some(join),
            cancel,
            stopping: false,
            alive,
        }
    }

    /// Signal cooperative cancellation of the current attempt.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// The cancellation flag an executor may observe.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Whether the worker thread is still running.
    ///
    /// `false` means the thread has fully exited, so its JoinHandle can be
    /// reaped and no further executor call can be in flight from it.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Send one dispatch. Returns `Err` if the worker is gone or the queue is
    /// full, so the caller never blocks the loop thread.
    pub fn try_dispatch(&self, claim: ClaimedExecution) -> Result<(), WorkerSendError> {
        self.cancel.store(false, Ordering::SeqCst);
        match self.commands.try_send(WorkerCommand::Dispatch(Box::new(claim))) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(WorkerSendError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(WorkerSendError::Gone),
        }
    }

    /// P1-2B: hand one claimed AgentRun attempt to the worker.
    pub fn try_dispatch_agent(
        &self,
        claim: ClaimedAgentExecution,
    ) -> Result<(), WorkerSendError> {
        self.cancel.store(false, Ordering::SeqCst);
        match self.commands.try_send(WorkerCommand::DispatchAgent(Box::new(claim))) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(WorkerSendError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(WorkerSendError::Gone),
        }
    }

    /// Ask the worker to stop after the current attempt. Best-effort.
    pub fn request_shutdown(&mut self) {
        self.stopping = true;
        let _ = self.commands.try_send(WorkerCommand::Shutdown);
    }

    /// Whether the shutdown request has been issued.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        self.stopping
    }

    /// Non-blocking poll for one event.
    pub fn try_event(&self) -> Option<WorkerEvent> {
        self.events.try_recv().ok()
    }

    /// Block up to `timeout` for one event. Used only during Shutdown drain and
    /// in tests, never on the steady-state loop path.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<WorkerEvent, RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// Wait up to `grace` for the worker thread to finish, returning whether it
    /// joined in time.
    ///
    /// Never blocks longer than `grace`; a worker stuck in a blocking executor
    /// call simply is not joined, and the caller must treat its attempt as
    /// uncertain.
    pub fn join_within(&mut self, grace: Duration) -> bool {
        let Some(handle) = self.join.take() else {
            return true;
        };
        let deadline = Instant::now() + grace;
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                // Put the handle back so a later call can still reap it.
                self.join = Some(handle);
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = handle.join();
        true
    }
}

impl Drop for ExecutionWorker {
    /// P1-1F-R1: never detach silently.
    ///
    /// Dropping a bare `JoinHandle` detaches the thread, which would let an
    /// executor keep running (and keep talking to a closed Store) after the Core
    /// believed it had stopped. Instead we ask the worker to stop and give it a
    /// short, bounded window to exit.
    ///
    /// If it still has not exited we deliberately leave the thread running: Rust
    /// cannot safely kill it. The `alive` flag stays `true`, which makes the
    /// caller refuse to treat execution as safe to restart.
    fn drop(&mut self) {
        let _ = self.commands.try_send(WorkerCommand::Shutdown);
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.join_within(Duration::from_millis(EXECUTION_WORKER_JOIN_MS));
        if self.is_alive() {
            eprintln!("execution_worker_detached_after_join_timeout");
        }
    }
}

/// Why a dispatch could not be queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerSendError {
    /// The worker queue is full; treat as back-pressure, do not block.
    Busy,
    /// The worker thread is gone.
    Gone,
}

/// Worker thread body.
fn worker_loop(
    executor: Box<dyn Executor>,
    agent_executor: Option<Box<dyn AgentExecutor>>,
    commands: &Receiver<WorkerCommand>,
    events: &mpsc::Sender<WorkerEvent>,
    cancel: &Arc<AtomicBool>,
) {
    loop {
        let Ok(command) = commands.recv() else {
            // Core dropped the command channel: exit quietly.
            return;
        };
        match command {
            WorkerCommand::Shutdown => return,
            WorkerCommand::Cancel => {
                cancel.store(true, Ordering::SeqCst);
            }
            // P1-2B: the agent channel. Both strategies run on this one thread,
            // so a Task attempt and an agent attempt can never overlap.
            WorkerCommand::DispatchAgent(claim) => {
                cancel.store(false, Ordering::SeqCst);
                // Same panic containment as the Task path: a panicking agent
                // executor must not take down the worker and must never be
                // reported as success.
                let event = match agent_executor.as_deref() {
                    None => WorkerEvent::AgentFinished {
                        claim,
                        record: Box::new(AgentExecutionRecord::new(
                            AgentExecutionOutcome::Failed {
                                failure_code: "agent.executor_missing".to_owned(),
                            },
                            Vec::new(),
                            "0/7:no_executor".to_owned(),
                        )),
                    },
                    Some(agent_executor) => {
                        let result =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                crate::core_loop::execution::execute_agent_claim(
                                    agent_executor,
                                    &claim,
                                )
                            }));
                        match result {
                            Ok(record) => WorkerEvent::AgentFinished {
                                claim,
                                record: Box::new(record),
                            },
                            Err(_) => WorkerEvent::AgentPanicked { claim },
                        }
                    }
                };
                if events.send(event).is_err() {
                    return;
                }
            }
            WorkerCommand::Dispatch(claim) => {
                cancel.store(false, Ordering::SeqCst);
                // A panicking executor must not take down the worker, and must
                // never be reported as success.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::core_loop::execution::execute_claim(executor.as_ref(), &claim)
                }));
                let event = match result {
                    Ok(record) => WorkerEvent::Finished { claim, record: Box::new(record) },
                    Err(_) => WorkerEvent::Panicked { claim },
                };
                if events.send(event).is_err() {
                    // Core is gone; nothing else to do.
                    return;
                }
            }
        }
    }
}
