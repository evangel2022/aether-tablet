//! P1-2A: the AgentRun lifecycle.
//!
//! # What this crate is
//!
//! An [`AgentRun`] is a *subordinate execution record*. The **Task remains the
//! top-level business status authority**: nothing in this crate can move a Task
//! between `queued` / `running` / `completed` / ..., and no AgentRun status is
//! ever derived from, or written back into, the Task state machine.
//!
//! This crate owns three things and nothing else:
//!
//! * the [`AgentRunStatus`] enumeration and the legal [`transition`] matrix,
//! * the [`AgentRun`] value type,
//! * the [`AgentRunRepository`] port that the Core implements.
//!
//! It deliberately cannot persist anything: its only dependency is
//! `aether-domain`, so it has no path to SQLite, to the Core's `Store`, or to a
//! write transaction. Durability arrives through the port.
//!
//! # P1-2A scope
//!
//! One AgentRun at a time per runtime instance, no multi-agent, no LLM, no
//! external tools. The runtime that drives these transitions is deliberately a
//! deterministic slice (see the Core's `agent_run` module); it is **not** a
//! language-model agent and must never be described as one.

use std::fmt;

/// Lifecycle status of one AgentRun.
///
/// The variants are exactly the P1-2A required set, in lifecycle order. The
/// numeric-free ordering matters: [`AgentRunStatus::is_terminal`] is what the
/// whole "a terminal run can never be reopened" rule is built on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentRunStatus {
    /// Record created; nothing has been decided yet.
    Created,
    /// The runtime is deciding what to do.
    Planning,
    /// Waiting for a human decision before it may proceed.
    AwaitingConfirmation,
    /// A plan exists and the run may start executing.
    Ready,
    /// Executing.
    Running,
    /// Execution finished; the result is being checked.
    Verifying,
    /// Deliberately stopped and resumable. **Not** a terminal state, and never
    /// treated as a completion.
    Paused,
    /// Terminal success.
    Completed,
    /// Terminal failure.
    Failed,
    /// Terminal, and only ever reached through an explicit cancellation.
    Cancelled,
}

impl AgentRunStatus {
    /// Every status, in lifecycle order.
    pub const ALL: [AgentRunStatus; 10] = [
        AgentRunStatus::Created,
        AgentRunStatus::Planning,
        AgentRunStatus::AwaitingConfirmation,
        AgentRunStatus::Ready,
        AgentRunStatus::Running,
        AgentRunStatus::Verifying,
        AgentRunStatus::Paused,
        AgentRunStatus::Completed,
        AgentRunStatus::Failed,
        AgentRunStatus::Cancelled,
    ];

    /// The exact string persisted in `agent_runs.status`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            AgentRunStatus::Created => "created",
            AgentRunStatus::Planning => "planning",
            AgentRunStatus::AwaitingConfirmation => "awaiting_confirmation",
            AgentRunStatus::Ready => "ready",
            AgentRunStatus::Running => "running",
            AgentRunStatus::Verifying => "verifying",
            AgentRunStatus::Paused => "paused",
            AgentRunStatus::Completed => "completed",
            AgentRunStatus::Failed => "failed",
            AgentRunStatus::Cancelled => "cancelled",
        }
    }

    /// Parse the persisted string. Unknown values are rejected rather than
    /// defaulted, so a corrupted row fails closed.
    #[must_use]
    pub fn parse(raw: &str) -> Option<AgentRunStatus> {
        AgentRunStatus::ALL
            .into_iter()
            .find(|status| status.as_str() == raw)
    }

    /// Terminal statuses are final: nothing may leave them.
    ///
    /// `paused` is deliberately **not** terminal - a paused run can be resumed
    /// and is never counted as a completion.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            AgentRunStatus::Completed | AgentRunStatus::Failed | AgentRunStatus::Cancelled
        )
    }

    /// Whether this status counts as an *active* run for the single-run policy.
    #[must_use]
    pub const fn is_active(self) -> bool {
        !self.is_terminal()
    }
}

impl fmt::Display for AgentRunStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why a transition was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionError {
    /// The status pair is not in the legal matrix.
    IllegalTransition {
        from: AgentRunStatus,
        to: AgentRunStatus,
    },
    /// The run is terminal and can never move again.
    TerminalState { from: AgentRunStatus },
    /// A cancellation was requested but the requested target is not
    /// `cancelled`. Cancellation must never be laundered into success.
    CancellationNotRecorded {
        cancel_requested: bool,
        to: AgentRunStatus,
    },
    /// `failed` requires a failure code; every other status forbids one.
    FailureCodeMismatch {
        to: AgentRunStatus,
        has_code: bool,
    },
}

impl fmt::Display for TransitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IllegalTransition { from, to } => {
                write!(formatter, "illegal AgentRun transition {from} -> {to}")
            }
            Self::TerminalState { from } => {
                write!(formatter, "AgentRun is terminal ({from}) and cannot transition")
            }
            Self::CancellationNotRecorded {
                cancel_requested,
                to,
            } => {
                write!(
                    formatter,
                    "cancellation was requested (cancel_requested={cancel_requested}) \
                     but the target is {to}, not cancelled"
                )
            }
            Self::FailureCodeMismatch { to, has_code } => {
                write!(
                    formatter,
                    "failure code presence ({has_code}) does not match target status {to}"
                )
            }
        }
    }
}

impl std::error::Error for TransitionError {}

/// The legal transition matrix.
///
/// This is the single source of truth for "may this run move from A to B". It is
/// exhaustive and deliberately tight - there is no wildcard, no "any status to
/// any status", and no self-transition: re-entering the current status is a
/// no-op at the command layer (idempotent replay), never a transition.
///
/// | from | may become |
/// |---|---|
/// | created | planning, cancelled, failed |
/// | planning | awaiting_confirmation, ready, paused, failed, cancelled |
/// | awaiting_confirmation | ready, paused, failed, cancelled |
/// | ready | running, paused, failed, cancelled |
/// | running | verifying, paused, completed, failed, cancelled, ready |
/// | verifying | completed, failed, cancelled |
/// | paused | planning, ready, running, cancelled, failed |
/// | completed / failed / cancelled | (nothing - terminal) |
#[must_use]
pub const fn allowed_targets(from: AgentRunStatus) -> &'static [AgentRunStatus] {
    use AgentRunStatus as S;
    match from {
        S::Created => &[S::Planning, S::Cancelled, S::Failed],
        S::Planning => &[
            S::AwaitingConfirmation,
            S::Ready,
            S::Paused,
            S::Failed,
            S::Cancelled,
        ],
        S::AwaitingConfirmation => &[S::Ready, S::Paused, S::Failed, S::Cancelled],
        S::Ready => &[S::Running, S::Paused, S::Failed, S::Cancelled],
        S::Running => &[
            S::Verifying,
            S::Paused,
            S::Completed,
            S::Failed,
            S::Cancelled,
            // P1-2B-R2: `running -> ready` exists solely for dispatch-failure
            // compensation. The runtime commits `ready -> running` before the
            // worker accepts the attempt; when the worker refuses it (busy/gone)
            // nothing ever executes, so returning to `ready` is the truthful
            // record and lets the scheduler retry on a later tick.
            //
            // This is NOT a general "undo": the compensation is revision-fenced,
            // requires the run to still be at the revision the dispatch produced,
            // and writes its own lifecycle event so the failed dispatch stays
            // auditable.
            S::Ready,
        ],
        S::Verifying => &[S::Completed, S::Failed, S::Cancelled],
        S::Paused => &[
            S::Planning,
            S::Ready,
            S::Running,
            S::Failed,
            S::Cancelled,
        ],
        S::Completed | S::Failed | S::Cancelled => &[],
    }
}

/// Whether `from -> to` is legal.
#[must_use]
pub fn is_allowed(from: AgentRunStatus, to: AgentRunStatus) -> bool {
    allowed_targets(from).contains(&to)
}

/// One lifecycle record.
///
/// This is a *value*: it is what the Core reads back out of `agent_runs`. It is
/// never constructed by the caller to be written directly, and it exposes no way
/// to change a Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRun {
    pub agent_run_id: String,
    pub task_id: String,
    pub status: AgentRunStatus,
    pub revision: u64,
    pub cancel_requested: bool,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    pub failure_code: Option<String>,
    pub metadata_json: String,
    /// Serialized provenance, exactly as stored. This crate does not interpret
    /// it; it round-trips the Core value unchanged.
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl AgentRun {
    /// Whether the run has reached a terminal status.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    /// `true` only for a genuine `completed` run.
    ///
    /// Callers must use this rather than "not failed", so that `cancelled` and
    /// `paused` can never be mistaken for success.
    #[must_use]
    pub fn is_completed(&self) -> bool {
        self.status == AgentRunStatus::Completed
    }
}

/// Port the Core implements so this crate can read and write AgentRuns.
///
/// Every method is revision-fenced by the caller passing the revision it
/// observed. The Core is the only implementer and the only writer.
pub trait AgentRunRepository {
    /// Error type the Core reports back.
    type Error;

    /// Read one AgentRun, or `None` when it does not exist.
    fn load(&mut self, agent_run_id: &str) -> Result<Option<AgentRun>, Self::Error>;

    /// Every run belonging to one Task, oldest first.
    fn list_for_task(&mut self, task_id: &str) -> Result<Vec<AgentRun>, Self::Error>;
}
