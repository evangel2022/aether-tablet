//! P1-8-5-1-B1: the artifact cleanup worker.
//!
//! # Why this exists
//!
//! The first implementation of the cleanup drained one queue row per tick
//! *inline* on the runtime loop thread. `ArtifactStore::remove` is a synchronous
//! `DeleteFileW` call, so a slow removal (a network share, a real-time antivirus
//! scan, a file system fault) stalled the loop -- and with it every command, the
//! agent dispatch, the tick schedule and shutdown. The requirement was explicit
//! that cleanup must not block the loop, and it did.
//!
//! This module moves the blocking call onto its own thread while keeping the
//! durable protocol exactly where it was: the *loop* still owns every SQLite
//! write (`claim_due`, `finish_done`, `finish_failed`, `requeue_expired_claim`),
//! and the worker thread only ever calls `ArtifactStore::remove` and reports back
//! a result. That split is what makes the thread safe to abandon: it holds no
//! Store handle, so a worker stuck in a system call cannot corrupt or outlive the
//! database.
//!
//! # The handshake (why the channel has capacity zero)
//!
//! `sync_channel(0)` is a rendezvous: `try_send` succeeds only if the receiver is
//! parked in `recv` at that moment. That gives at most one claim in flight, which
//! is exactly the property we want -- a second claim could only wait in a buffer
//! while its lease ticked away. But it also means "the worker is idle" is not
//! something the sender can infer, so the two sides coordinate explicitly:
//!
//! ```text
//!   worker thread                          loop thread
//!   ------------                           -----------
//!   recv(cmd)  <---------- Ready ----------
//!                       (loop parks here
//!                        in recv with the
//!                        claim already
//!                        pending)
//! ```
//!
//! The loop does not claim a row and then hope the worker is free. It asks for a
//! `Ready` token first; only when it holds one does it call `claim_due` and then
//! hand the claim over. A `Ready` that arrives and finds no claim is simply
//! dropped. That ordering is what guarantees the loop never strands a claim:
//! there is no window in which a row is `claimed` with nobody to work on it.
//!
//! # Lifecycle of one claim
//!
//! ```text
//!   (none) --ready()--> Ready --claim_due()--> claimed --dispatch()--> in flight
//!        --> Finished/Err event --> persisted by the loop --> (none)
//! ```
//!
//! `CleanupWorker::settle` is the only way back to `(none)`, and it must be called
//! after the result has been written to the database -- not when the event merely
//! arrived. That is what "at most one claim" means here: the slot is occupied
//! until the *durable* record agrees the attempt is over.
//!
//! # Shutdown
//!
//! `request_shutdown` sends a `Shutdown` command. The worker finishes whatever it
//! is already doing (a system call cannot be cancelled), sends its result, and
//! then exits on the next command. The loop's drain window is bounded; if the
//! thread has not exited by then it is kept in `RuntimeLoop::abandoned_worker` and
//! its late result is dropped when the event channel closes. The row stays
//! `claimed` in the database, and the worker lease recovery
//! (`requeue_expired_claim`) converges it on the next start. Nothing is lost --
//! the durable row is the fallback, always.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::core_loop::artifact_store::{ArtifactStore, ArtifactStoreError};
use crate::core_loop::persistence::sqlite::CleanupQueueItem;

/// How long the worker thread is given to exit during a drop.
///
/// Matches `EXECUTION_WORKER_JOIN_MS`: the same reasoning applies -- a thread
/// blocked in a system call cannot be killed, so the wait has to be bounded and
/// the abandonment has to be visible.
pub const CLEANUP_WORKER_JOIN_MS: u64 = 500;

/// One cleanup attempt, in flight on the worker thread.
///
/// `claim_id` and `claim_token` travel together because they are never useful
/// separately: every completion write is fenced on the pair, and a result that
/// arrives without its token cannot be applied at all.
#[derive(Debug, Clone)]
pub struct CleanupTask {
    pub claim_id: i64,
    pub claim_token: String,
    pub storage_key: String,
}

impl CleanupTask {
    /// Build the task from a row the loop just claimed.
    #[must_use]
    pub fn from_claim(item: &CleanupQueueItem, claim_token: &str) -> Self {
        Self {
            claim_id: item.cleanup_id,
            claim_token: claim_token.to_owned(),
            storage_key: item.storage_key.clone(),
        }
    }
}

/// What the worker sends back once it has tried the removal.
#[derive(Debug)]
pub struct CleanupResult {
    pub claim_id: i64,
    pub claim_token: String,
    /// `Ok(())` means the key is gone -- including the case where it was already
    /// absent, because that is the state the caller wanted.
    pub outcome: Result<(), String>,
}

impl CleanupResult {
    /// Whether the attempt removed nothing but still finished the job.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.outcome.is_ok()
    }
}

/// A permit to hand one task to the worker.
///
/// Ownership of this value is the proof that the worker is parked and waiting. It
/// deliberately has no `Clone`: one permit, one task.
#[must_use = "a ready permit must be used or dropped, otherwise the worker waits forever"]
pub struct ReadyPermit {
    sender: SyncSender<WorkerMessage>,
}

impl ReadyPermit {
    /// Hand the task over. Consumes the permit so it cannot be reused.
    ///
    /// Only `Full`/`Disconnected` can happen here, and neither strands the claim:
    /// the caller still owns the `CleanupTask` and decides what to do with it.
    pub fn dispatch(self, task: CleanupTask) -> Result<(), DispatchError> {
        match self.sender.try_send(WorkerMessage::Run(Box::new(task))) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(DispatchError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(DispatchError::Gone),
        }
    }

    /// Give the permit back unused.
    ///
    /// The worker is parked in `recv` waiting for one message on the capacity-zero
    /// channel, so simply dropping the sender would leave it blocked until the
    /// next shutdown -- and it would never offer `Ready` again. Sending an explicit
    /// `Ready` unblocks it, and its loop treats that as "nothing this time, offer
    /// readiness again".
    pub fn release(self) {
        // Best-effort: if the worker is already gone there is nothing to return.
        let _ = self.sender.try_send(WorkerMessage::Ready);
    }
}

/// Why a task could not be handed to the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchError {
    /// The permit was issued but the worker is no longer waiting for a task.
    Busy,
    /// The worker thread is gone.
    Gone,
}

/// What the loop sends down the command channel.
enum WorkerMessage {
    /// The worker is parked and can take one task.
    Ready,
    /// Do this removal.
    Run(Box<CleanupTask>),
    Shutdown,
}

/// What the worker sends back up the event channel.
#[derive(Debug)]
pub enum CleanupEvent {
    /// The worker is parked and ready for one task.
    Ready,
    /// A removal was attempted; this is its outcome.
    Finished(Box<CleanupResult>),
    /// The removal panicked. The attempt is over and counts as a failure.
    Panicked { claim_id: i64, claim_token: String },
}

/// Counters for diagnostics. Observation only -- nothing branches on them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupWorkerReport {
    /// Tasks dispatched to the thread.
    pub dispatched: u64,
    /// Results received from the thread.
    pub completed: u64,
    /// Removals that reported success.
    pub succeeded: u64,
    /// Removals that reported a failure.
    pub failed: u64,
    /// Attempts that panicked inside the worker.
    pub panicked: u64,
    /// Ready permits that arrived with nothing to do.
    pub idle_ready: u64,
    /// Claims kept back because no permit was available.
    pub deferred: u64,
}

/// The cleanup thread, owned by the runtime loop.
///
/// Dropping it asks the thread to stop and waits a bounded time; a thread that
/// does not stop is reported rather than silently detached.
pub struct CleanupWorker {
    commands: SyncSender<WorkerMessage>,
    events: Receiver<CleanupEvent>,
    join: Option<JoinHandle<()>>,
    /// Set once shutdown has been requested; no new work is offered afterwards.
    stopping: bool,
    /// Cleared when the thread's loop body returns.
    alive: Arc<AtomicBool>,
    report: Arc<Mutex<CleanupWorkerReport>>,
    /// Events seen by `try_acquire_ready` that must be replayed by the drain path,
    /// oldest first. `mpsc` cannot push back into its own receiver, so they are
    /// parked here instead of being dropped.
    pending: std::collections::VecDeque<CleanupEvent>,
}

impl std::fmt::Debug for CleanupWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CleanupWorker")
            .field("stopping", &self.stopping)
            .field("alive", &self.is_alive())
            .finish_non_exhaustive()
    }
}

impl CleanupWorker {
    /// Spawn the worker thread.
    ///
    /// The store is moved **into** the thread: the loop never calls `remove` on
    /// this thread's behalf, and the thread never touches SQLite. Each side owns
    /// exactly one capability.
    #[must_use]
    pub fn spawn(store: Arc<dyn ArtifactStore>) -> Self {
        // Capacity zero: `try_send` succeeds only when the worker is parked in
        // `recv`. There is therefore no buffer a task could wait in while its
        // lease aged.
        let (command_tx, command_rx) = mpsc::sync_channel::<WorkerMessage>(0);
        let (event_tx, event_rx) = mpsc::channel::<CleanupEvent>();
        let alive = Arc::new(AtomicBool::new(true));
        let worker_alive = Arc::clone(&alive);
        let report = Arc::new(Mutex::new(CleanupWorkerReport::default()));
        let worker_report = Arc::clone(&report);

        let join = thread::Builder::new()
            .name("aether-cleanup".to_owned())
            .spawn(move || {
                worker_loop(store, &command_rx, &event_tx, &worker_report);
                // Publish exit only after the loop body has fully returned, so an
                // observer never sees a dead flag while work is still running.
                worker_alive.store(false, Ordering::SeqCst);
            })
            .expect("spawn cleanup worker");

        Self {
            commands: command_tx,
            events: event_rx,
            join: Some(join),
            stopping: false,
            alive,
            report,
            pending: std::collections::VecDeque::new(),
        }
    }

    /// Whether the thread is still running.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Whether shutdown has been requested.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        self.stopping
    }

    /// Snapshot of the counters.
    #[must_use]
    pub fn report(&self) -> CleanupWorkerReport {
        *self.report.lock().expect("cleanup report lock")
    }

    /// Non-blocking check for a `Ready` permit.
    ///
    /// Returns `Some(permit)` only when the worker is genuinely parked and waiting
    /// for a task. The permit is consumed by [`ReadyPermit::dispatch`] or released,
    /// so a permit can never be held across ticks.
    ///
    /// Other events (results) are left on the channel for [`Self::drain_events`];
    /// this function never consumes them, so a result can never be lost by a caller
    /// that only wanted to know whether the worker was free.
    pub fn try_acquire_ready(&mut self) -> Option<ReadyPermit> {
        if self.stopping {
            return None;
        }
        // A `Ready` parked by the drain path is still valid while the worker is
        // parked in `recv` -- and it can only be parked *because* it was, since the
        // worker sends `Ready` immediately before blocking. Replaying one is what
        // keeps the handshake alive between ticks.
        while let Some(event) = self.pending.pop_front() {
            match event {
                CleanupEvent::Ready => {
                    return Some(ReadyPermit {
                        sender: self.commands.clone(),
                    });
                }
                other => {
                    // A result seen before the permit: put it back in order.
                    self.pending.push_front(other);
                    return None;
                }
            }
        }
        match self.events.try_recv() {
            Ok(CleanupEvent::Ready) => Some(ReadyPermit {
                sender: self.commands.clone(),
            }),
            // A result is waiting. Park it for the drain path and report busy: the
            // loop drains results before asking again, so this delays a claim by one
            // tick rather than stalling it.
            //
            // Note what this must NOT do: consume a `Ready` and discard it. That was
            // the bug in the first cut of this file -- `drain_events` ran first and
            // swallowed the permit, so `try_acquire_ready` never saw one and no row
            // was ever claimed.
            Ok(other) => {
                self.stash(other);
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => None,
        }
    }

    /// Park one event back at the END of our own queue.
    ///
    /// `mpsc` gives no way to push back into the receiver, so results seen during
    /// `try_acquire_ready` are kept here and replayed by [`Self::drain_events`].
    /// They are never dropped: losing a result would leave a row `claimed` until
    /// its lease expired, which is exactly the delay this design exists to avoid.
    fn stash(&mut self, event: CleanupEvent) {
        self.pending.push_back(event);
    }

    /// Drain every event currently available, without blocking.
    ///
    /// Returns the results in arrival order. `Ready` events are counted and
    /// discarded: the permit model means a `Ready` with no task waiting is simply
    /// an idle worker.
    pub fn drain_events(&mut self) -> Vec<CleanupEvent> {
        let mut out = Vec::new();
        // A parked `Ready` is not a result: keep it available for
        // `try_acquire_ready` instead of consuming it here.
        let parked: Vec<CleanupEvent> = self.pending.drain(..).collect();
        for event in parked {
            match event {
                CleanupEvent::Ready => self.pending.push_back(CleanupEvent::Ready),
                other => out.push(other),
            }
        }
        loop {
            match self.events.try_recv() {
                Ok(CleanupEvent::Ready) => self.pending.push_back(CleanupEvent::Ready),
                Ok(event) => out.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        let mut report = self.report.lock().expect("cleanup report lock");
        for event in &out {
            match event {
                CleanupEvent::Finished(result) => {
                    report.completed += 1;
                    if result.succeeded() {
                        report.succeeded += 1;
                    } else {
                        report.failed += 1;
                    }
                }
                CleanupEvent::Panicked { .. } => {
                    report.completed += 1;
                    report.panicked += 1;
                }
                CleanupEvent::Ready => report.idle_ready += 1,
            }
        }
        drop(report);
        out
    }

    /// Record that a task was handed to the worker.
    pub fn note_dispatched(&self) {
        self.report.lock().expect("cleanup report lock").dispatched += 1;
    }

    /// Record that a claim was kept back because no permit was available.
    pub fn note_deferred(&self) {
        self.report.lock().expect("cleanup report lock").deferred += 1;
    }

    /// Ask the worker to stop after whatever it is currently doing.
    ///
    /// Best-effort: a worker parked in a system call is not waiting on the
    /// channel, so the send can fail. That is not an error -- the drain window
    /// and the durable lease are what handle it.
    pub fn request_shutdown(&mut self) {
        self.stopping = true;
        let _ = self.commands.try_send(WorkerMessage::Shutdown);
    }

    /// Try to receive one event without blocking.
    pub fn try_event(&self) -> Option<CleanupEvent> {
        self.events.try_recv().ok()
    }

    /// Wait up to `timeout` for one event. Shutdown drain only.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<CleanupEvent, RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// Wait up to `grace` for the thread to finish, returning whether it joined.
    ///
    /// A thread blocked in a system call simply is not joined; the handle is put
    /// back so a later call can still reap it.
    pub fn join_within(&mut self, grace: Duration) -> bool {
        let Some(handle) = self.join.take() else {
            return true;
        };
        let deadline = Instant::now() + grace;
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                self.join = Some(handle);
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = handle.join();
        true
    }
}

impl Drop for CleanupWorker {
    /// Never detach silently.
    ///
    /// The thread holds no Store, so leaving it running cannot corrupt anything --
    /// its only output is an event nobody will read. It is still reported, because
    /// a thread that outlives its owner is a fact worth seeing in a log.
    fn drop(&mut self) {
        let _ = self.commands.try_send(WorkerMessage::Shutdown);
        let _ = self.join_within(Duration::from_millis(CLEANUP_WORKER_JOIN_MS));
        if self.is_alive() {
            eprintln!("cleanup_worker_detached_after_join_timeout");
        }
    }
}

/// The worker thread body.
fn worker_loop(
    store: Arc<dyn ArtifactStore>,
    commands: &Receiver<WorkerMessage>,
    events: &mpsc::Sender<CleanupEvent>,
    report: &Mutex<CleanupWorkerReport>,
) {
    let _ = report;
    loop {
        // Offer readiness, then wait for the answer. The offer and the wait are
        // separate messages because the loop needs to know it holds a permit
        // *before* it claims a row.
        if events.send(CleanupEvent::Ready).is_err() {
            return;
        }
        let Ok(message) = commands.recv() else {
            // The loop dropped its end: nothing more will be asked of us.
            return;
        };
        match message {
            WorkerMessage::Shutdown => return,
            WorkerMessage::Ready => {
                // A permit arrived instead of a task: the loop decided not to
                // claim anything this tick. Offer readiness again.
                continue;
            }
            WorkerMessage::Run(task) => {
                let event = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    store.remove(&task.storage_key)
                })) {
                    Ok(outcome) => {
                        CleanupEvent::Finished(Box::new(CleanupResult {
                            claim_id: task.claim_id,
                            claim_token: task.claim_token.clone(),
                            outcome: outcome.map_err(|error: ArtifactStoreError| error.to_string()),
                        }))
                    }
                    // A panicking store must not take the thread down and must never
                    // be reported as success.
                    Err(_) => CleanupEvent::Panicked {
                        claim_id: task.claim_id,
                        claim_token: task.claim_token.clone(),
                    },
                };
                if events.send(event).is_err() {
                    // The loop is gone. The row stays `claimed` and the lease
                    // recovery converges it on the next start.
                    return;
                }
            }
        }
    }
}

/// Process-wide counter used to make worker tokens unique.
static TOKEN_SEQ: AtomicU64 = AtomicU64::new(0);

/// Mint a token that names one attempt.
///
/// Unique per process per attempt: the fencing comparison is equality, so two
/// attempts must never share a token even if they start in the same millisecond.
#[must_use]
pub fn mint_cleanup_token(now_ms: u64) -> String {
    let sequence = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("cleanup-{now_ms}-{sequence}")
}
