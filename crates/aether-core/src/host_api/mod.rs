//! CP2-B1 public Core Application API.
//!
//! This is the only supported application-facing boundary of `aether-core`.
//! It exposes *application concepts* (create a Task, start a Task, list Tasks,
//! read Task history) and deliberately hides every Core implementation concept:
//!
//! - no `RuntimeLoop` / `RuntimeHandle`
//! - no `Store` / `WriteTransaction` / `ReadTransaction`
//! - no persistence, SQLite or journal write API
//! - no dispatcher or executor types
//!
//! All business mutations continue to flow through the existing Core Loop
//! command path (`submit_task` → `TaskCommandProcessor` → one IMMEDIATE
//! transaction). This module never opens a database, never writes the journal
//! directly and never retries a command whose outcome is unknown.

/// P1-2E-B2-4B: evidence document size limit for a human recovery decision.
///
/// Mirrors the Core's own limit. Declared here as an application constant so the
/// host never reaches into `core_loop`.
pub const MAX_RECOVERY_EVIDENCE_BYTES: usize = 1_048_576;

/// P1-2E-B2-4B: the decisions a person may record about an unsettled run.
///
/// An application-level enum: the HTTP adapter parses the wire spelling into
/// this, and the Core maps it onto its internal decision type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecisionView {
    ConfirmedCompleted,
    ConfirmedFailed,
    RetryAuthorized,
    KeptUnresolved,
}

impl RecoveryDecisionView {
    /// Parse the wire spelling.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "confirmed_completed" => Self::ConfirmedCompleted,
            "confirmed_failed" => Self::ConfirmedFailed,
            "retry_authorized" => Self::RetryAuthorized,
            "kept_unresolved" => Self::KeptUnresolved,
            _ => return None,
        })
    }

    /// The wire spelling, which is also the audit `decision` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmedCompleted => "confirmed_completed",
            Self::ConfirmedFailed => "confirmed_failed",
            Self::RetryAuthorized => "retry_authorized",
            Self::KeptUnresolved => "kept_unresolved",
        }
    }

    /// Map to the Core's internal decision type.
    fn to_core(self) -> crate::core_loop::agent_run_recovery::HumanDecision {
        use crate::core_loop::agent_run_recovery::HumanDecision;
        match self {
            Self::ConfirmedCompleted => HumanDecision::ConfirmedCompleted,
            Self::ConfirmedFailed => HumanDecision::ConfirmedFailed,
            Self::RetryAuthorized => HumanDecision::RetryAuthorized,
            Self::KeptUnresolved => HumanDecision::KeptUnresolved,
        }
    }
}
use std::time::Duration;

use aether_domain::{RuntimeProvenance, TaskStatus, UnixMillis};

use crate::core_loop::{
    CommandOrigin, QuerySubmitOutcome, RuntimeHandle, RuntimeRejection, RuntimeState, TaskCommand,
    TaskCommandError, TaskSubmitOutcome,
};
use crate::core_query::{QueryError, QueryRequest, QueryResponse};

/// Default budget for one application command.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum page size accepted by [`CoreTaskApi::list_tasks`].
pub const MAX_TASK_LIST_PAGE_SIZE: u32 = 200;
/// Maximum number of Task events returned by one history read.
pub const MAX_TASK_EVENT_PAGE_SIZE: u32 = 500;

/* -------------------------------------------------------------------------- */
/*  Application view types                                                    */
/* -------------------------------------------------------------------------- */

/// Lifecycle status of a Task as seen by an application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatusView {
    Queued,
    Running,
    Review,
    Completed,
    Cancelled,
    Failed,
}

impl TaskStatusView {
    /// Parse the persisted wire status. Returns `None` for unknown values.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "review" => Some(Self::Review),
            "completed" => Some(Self::Completed),
            "cancelled" => Some(Self::Cancelled),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// Stable wire label used by the persisted Task state.
    #[must_use]
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Review => "review",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    /// Terminal states never transition again.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
}

/// A Task as an application sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub title: String,
    /// The stored user description (P1-3A-12); empty when none was given.
    ///
    /// Never `None`: "no description" and "the row predates schema v9" are the
    /// same observable thing to a reader, and both are honestly `""`.
    pub description: String,
    /// `None` when the persisted status string is not a known status.
    pub status: Option<TaskStatusView>,
    /// Raw persisted status, always available for diagnostics.
    ///
    /// Never published on the wire: the contract carries exactly one status
    /// field. See [`task_snapshot_from_view`].
    pub status_wire: String,
    /// Runtime provenance decoded from the persisted `provenance_json`.
    ///
    /// Provenance is a product invariant, so it is carried on every view and
    /// published unchanged; it is not an optional audit extra.
    pub provenance: RuntimeProvenance,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// Authoritative aggregate revision used for optimistic concurrency.
    pub revision: u64,
}

/// One page of Tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskListView {
    pub system_revision: u64,
    pub items: Vec<TaskView>,
    pub has_more: bool,
    /// Opaque cursor for the next page, or `None` at the end.
    pub next_cursor: Option<String>,
    pub total: u64,
}

/// Parameters of a Task list query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskListQuery {
    pub status: Option<TaskStatusView>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

/// P1-2C: upper bound on AgentRuns returned by one list query.
pub const MAX_AGENT_RUN_LIST_LIMIT: u32 = 200;

/// P1-2E-B2-7: one recorded recovery decision, as the Host exposes it.
///
/// Field-for-field the `agent_run_recovery` row. `evidence_json` stays a raw
/// string: the Core does not interpret it, so no consumer should treat anything
/// inside it as verified fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryDecisionRecordView {
    pub recovery_id: String,
    pub attempt_id: Option<String>,
    pub from_status: String,
    pub to_status: String,
    /// `automatic` or `human`.
    pub actor: String,
    pub decision: String,
    pub reason: String,
    pub evidence_json: Option<String>,
    /// The stored operator string. Never a user identity.
    pub operator: String,
    pub from_revision: u64,
    pub decided_at_ms: u64,
}

/// P1-2E-B2-7: the recovery decision history of one AgentRun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryHistoryView {
    pub agent_run_id: String,
    pub task_id: String,
    /// Newest first, at most `RECOVERY_HISTORY_LIMIT` entries.
    pub decisions: Vec<RecoveryDecisionRecordView>,
    /// True when the read hit the cap, so a client must not present the list as
    /// complete.
    pub truncated: bool,
}

/// P1-2C: application view of one AgentRun.
///
/// This is a *subordinate execution record*: it carries the run's own status and
/// revision, never a Task status. A caller that needs the Task's business state
/// must read the Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunView {
    pub agent_run_id: String,
    pub task_id: String,
    /// The AgentRun's own lifecycle status.
    pub status: aether_agent::AgentRunStatus,
    /// Fence value for optimistic concurrency on the AgentRun itself.
    pub revision: u64,
    /// Cooperative cancellation intent recorded by the Core.
    pub cancel_requested: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// `None` until the run leaves `created`.
    pub started_at_ms: Option<u64>,
    /// `None` until the run is terminal.
    pub finished_at_ms: Option<u64>,
    /// Set only when the run failed.
    pub failure_code: Option<String>,
    /// Opaque run metadata as persisted. Bounded on write by the Core schema.
    pub metadata_json: String,
    /// P1-2E-B2-6: the stored recovery marker, when one is set.
    ///
    /// `Some("outcome_unknown")` means the run is waiting for a person to
    /// decide what happened. `Some("retry_authorized")` records that a person
    /// authorized a retry. `None` means no recovery decision is pending.
    pub recovery_state: Option<String>,
    /// P1-2E-B2-6: the attempt this run currently names, if any.
    ///
    /// Persisted beside the lifecycle, not inside the domain `AgentRun`, so a
    /// reader that shows "which attempt is this" asks the view, not the domain.
    pub attempt_id: Option<String>,
}

/// P1-3A-3-B2: the delivered result of one AgentRun, as served to an API caller.
///
/// The content and its digest are both exposed so a reader can recompute the
/// digest itself rather than trusting the server. `model_id` stays `None` for
/// deterministic deliveries; the database CHECK constraint enforces that, and
/// this view never invents a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResultView {
    pub result_id: String,
    pub agent_run_id: String,
    pub task_id: String,
    pub attempt_id: String,
    /// `complete`, `partial`, `failed` or `empty`.
    pub result_status: String,
    /// `text`, `markdown` or `json`.
    pub content_kind: String,
    pub content: String,
    /// `sha256:<hex>` over the exact UTF-8 bytes of `content`.
    pub digest: String,
    /// `verified`, `unverified` or `rejected`.
    pub verification: String,
    /// `deterministic` or `llm`.
    pub executor_kind: String,
    /// Always `null` when `executor_kind` is `deterministic`.
    pub model_id: Option<String>,
    /// P1-3A-7C: where the content came from, exactly as the runtime stored it.
    ///
    /// This is the persisted `agent_results.provenance_json` string — a small JSON
    /// object naming the provider, model, request id and token counts for a model
    /// delivery. It is carried as a **string**, matching how the column is stored
    /// and how every other opaque JSON column in this API (`metadata_json`,
    /// `evidence_json`) is exposed. A client parses it if it cares; a client that
    /// does not is unaffected, and the server never invents or reshapes its
    /// contents.
    pub provenance_json: String,
    pub created_at_ms: u64,
}

impl AgentRunView {
    /// `true` only for a genuine `completed` run.
    ///
    /// Callers must use this rather than "not failed", so `cancelled` and
    /// `paused` can never be mistaken for success.
    #[must_use]
    pub fn is_completed(&self) -> bool {
        self.status == aether_agent::AgentRunStatus::Completed
    }
}

/// P1-2C: one page of AgentRuns, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunListView {
    pub items: Vec<AgentRunView>,
    /// `true` when more runs exist than the requested limit.
    pub truncated: bool,
}

/// P1-2C: parameters of an AgentRun creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunCreateRequest {
    pub agent_run_id: String,
    /// The Task this run belongs to. Must already exist.
    pub task_id: String,
    /// Opaque run metadata, persisted verbatim.
    pub metadata_json: String,
}

/// P1-2C: build the application view from the Core's AgentRun value.
/// P1-2E-B2-6: project a Core AgentRun into the application view.
///
/// `recovery` carries the columns the domain type deliberately omits. Passing
/// `None` keeps the historical behaviour (no recovery columns), which is what
/// command acknowledgements use: they already know the decision they just
/// applied and must not pay a second read for it.
fn agent_run_view(
    run: &aether_agent::AgentRun,
    recovery: Option<&crate::core_query::AgentRunRecoverySnapshot>,
) -> Result<AgentRunView, CoreApiError> {
    Ok(AgentRunView {
        agent_run_id: run.agent_run_id.clone(),
        task_id: run.task_id.clone(),
        status: run.status,
        revision: run.revision,
        cancel_requested: run.cancel_requested,
        created_at_ms: run.created_at_ms,
        updated_at_ms: run.updated_at_ms,
        started_at_ms: run.started_at_ms,
        finished_at_ms: run.finished_at_ms,
        failure_code: run.failure_code.clone(),
        metadata_json: run.metadata_json.clone(),
        recovery_state: recovery.and_then(|snapshot| snapshot.recovery_state.clone()),
        attempt_id: recovery.and_then(|snapshot| snapshot.attempt_id.clone()),
    })
}

/// P1-2C: classify an AgentRun command failure for transport.
///
/// The messages are product-level; no SQL, path or internal type name leaks.
fn map_agent_run_error(
    error: crate::core_loop::agent_run::AgentRunCommandError,
) -> CoreApiError {
    use crate::core_loop::agent_run::AgentRunCommandError as E;
    match error {
        E::TaskNotFound { task_id } => CoreApiError::TaskNotFound { task_id },
        E::AgentRunNotFound { agent_run_id } => CoreApiError::AgentRunNotFound { agent_run_id },
        E::RevisionConflict { expected, actual } => CoreApiError::InvalidRequest(format!(
            "agent run revision conflict: expected {expected}, actual {actual}"
        )),
        E::IllegalTransition(inner) => CoreApiError::InvalidRequest(inner.to_string()),
        E::ActiveRunExists { task_id, .. } => CoreApiError::InvalidRequest(format!(
            "task {task_id} already has an active agent run"
        )),
        // P1-2D-B: the id belongs to another Task. Distinct from a plain
        // invalid request: the caller used an identifier it does not own here.
        E::AgentRunOwnershipConflict {
            agent_run_id,
            expected_task_id,
            actual_task_id,
        } => CoreApiError::AgentRunOwnershipConflict {
            agent_run_id,
            expected_task_id,
            actual_task_id,
        },
        E::CancellationNotCancelled { .. } | E::FailureCodeMismatch { .. } => {
            CoreApiError::InvalidRequest(error.to_string())
        }
        // P1-2E-B2-4B: human recovery refusals, each with its own transport
        // meaning. They are distinct types so the host can answer 409 / 422
        // instead of collapsing them into a generic 400.
        E::WorkerActive { agent_run_id } => CoreApiError::AgentRunWorkerActive { agent_run_id },
        E::NotRecoverable {
            agent_run_id,
            status,
            decision,
        } => CoreApiError::AgentRunNotRecoverable {
            agent_run_id,
            reason: format!("status {status} cannot be decided as {decision}"),
        },
        E::EvidenceInsufficient {
            agent_run_id,
            reason,
        } => CoreApiError::AgentRunNotRecoverable {
            agent_run_id,
            reason,
        },
        E::AlreadyDecided { agent_run_id } => CoreApiError::AgentRunAlreadyDecided { agent_run_id },
        E::Persistence(reason) => CoreApiError::PersistenceFailure(reason),
    }
}


/// Application-level record of a persisted Task event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEventView {
    pub event_id: String,
    pub event_type: String,
    pub aggregate_sequence: u64,
    pub global_sequence: u64,
    pub created_at_ms: u64,
    /// Decoded payload when the event type and version are supported.
    pub detail: TaskEventDetail,
}

/// Typed projection of a persisted Task event payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEventDetail {
    /// `task.created`
    Created { revision: Option<u64> },
    /// `task.transitioned`
    Transitioned {
        from: Option<String>,
        to: Option<String>,
        revision: Option<u64>,
    },
    /// `task.execution_requested`
    ExecutionRequested {
        revision: Option<u64>,
        run_id: Option<String>,
        agent_id: Option<String>,
    },
    /// `task.execution_completed` (terminal outcome committed by the executor).
    ExecutionCompleted {
        to: Option<String>,
        revision: Option<u64>,
        reason: Option<String>,
    },
    /// A Task event whose type this API version does not decode.
    Unsupported {
        event_type: String,
        schema_version: u32,
        payload_json: String,
    },
}

/// Result of a successful Task history read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEventPage {
    pub task_id: String,
    pub events: Vec<TaskEventView>,
}

/// Outcome of one application command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// The command committed (or replayed an earlier identical command).
    Committed { task: TaskView, replayed: bool },
    /// The command was rejected before any mutation.
    Rejected(TaskCommandErrorView),
    /// Accepted into the queue but the caller stopped waiting. The command keeps
    /// running; its result is recoverable only through an identical resubmission
    /// using the same idempotency key. It must never be blindly retried.
    AcceptedPending,
}

/// Application-level view of a rejected Task command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskCommandErrorView {
    InvalidRequest(String),
    InvalidTransition {
        task_id: String,
        from: TaskStatusView,
        to: TaskStatusView,
    },
    TaskNotFound {
        task_id: String,
    },
    RevisionConflict {
        task_id: String,
        expected: u64,
        actual: u64,
    },
    IdempotencyConflict {
        key: String,
    },
}

/// Application-level failure of a Core API call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreApiError {
    /// The request itself is malformed before reaching the Core.
    InvalidRequest(String),
    /// The Task does not exist.
    TaskNotFound { task_id: String },
    /// P1-2C: the AgentRun does not exist.
    AgentRunNotFound { agent_run_id: String },
    /// P1-5: the conversation does not exist.
    ConversationNotFound { conversation_id: String },
    /// P1-5: the artifact does not exist.
    ArtifactNotFound { artifact_id: String },
    /// P1-5: the artifact exists but its bytes are missing or damaged.
    ///
    /// Distinct from `ArtifactNotFound`: the metadata row is real, so the user
    /// asked for something that should exist. Reporting "not found" would hide a
    /// corrupted delivery.
    ArtifactUnavailable { artifact_id: String, reason: String },
    /// P1-2D-B: the AgentRun id already belongs to a different Task.
    AgentRunOwnershipConflict {
        agent_run_id: String,
        expected_task_id: String,
        actual_task_id: String,
    },
    /// P1-2D-D: the caller's expected revision does not match the stored one.
    ///
    /// Distinct from `InvalidRequest`: the request was well formed, it simply
    /// lost a race against a concurrent writer. A client should re-read and
    /// retry rather than fix its payload.
    AgentRunRevisionConflict { expected: u64, actual: u64 },
    /// P1-2D-D: the run is in a lifecycle state that cannot be submitted.
    ///
    /// Distinct from both `InvalidRequest` and `AgentRunRevisionConflict`: the
    /// payload and the revision were both correct, but the run itself refuses.
    AgentRunNotSubmittable {
        agent_run_id: String,
        status: String,
    },

    /// P1-2E-B2-4B: the worker currently holds this AgentRun.
    ///
    /// Distinct from a revision conflict: the caller may be perfectly current
    /// and still be refused, because the attempt is executing right now.
    AgentRunWorkerActive { agent_run_id: String },
    /// P1-2E-B2-4B: the run's status or evidence does not allow this decision.
    AgentRunNotRecoverable { agent_run_id: String, reason: String },
    /// P1-2E-B2-4B: the decision was already recorded; the call changed nothing.
    AgentRunAlreadyDecided { agent_run_id: String },
    /// P1-3A-3-B2: this AgentRun has no delivered result.
    ///
    /// Not an error in the Core's own terms -- a failed run, or one that
    /// completed before results existed, legitimately has none -- but an API
    /// caller asked for a thing that is not there, so it maps to 404.
    AgentResultNotFound { agent_run_id: String },
    /// The runtime is not accepting work (not running, shutting down, failed).
    RuntimeUnavailable(String),
    /// Admission rejected the command (queue full, admission closed).
    AdmissionRejected { reason: String, retryable: bool },
    /// Persistence failed before commit; no business state was written.
    PersistenceFailure(String),
    /// The COMMIT outcome could not be established. Fail-closed: do not retry.
    CommitOutcomeUnknown,
    /// The Core Loop stopped before reaching the command; nothing committed.
    NotProcessed,
    /// A read failed at the persistence boundary.
    ReadFailed(String),
}

impl std::fmt::Display for CoreApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            Self::TaskNotFound { task_id } => write!(f, "task not found: {task_id}"),
            Self::AgentRunNotFound { agent_run_id } => {
                write!(f, "agent run not found: {agent_run_id}")
            }
            Self::ConversationNotFound { conversation_id } => {
                write!(f, "conversation not found: {conversation_id}")
            }
            Self::ArtifactNotFound { artifact_id } => {
                write!(f, "artifact not found: {artifact_id}")
            }
            Self::ArtifactUnavailable {
                artifact_id,
                reason,
            } => write!(f, "artifact {artifact_id} is unavailable: {reason}"),
            Self::AgentRunOwnershipConflict {
                agent_run_id,
                expected_task_id,
                actual_task_id,
            } => write!(
                f,
                "agent run {agent_run_id} belongs to task {actual_task_id}, not {expected_task_id}"
            ),
            Self::AgentRunRevisionConflict { expected, actual } => write!(
                f,
                "agent run revision conflict: expected {expected}, actual {actual}"
            ),
            Self::AgentRunNotSubmittable {
                agent_run_id,
                status,
            } => write!(
                f,
                "agent run {agent_run_id} is {status} and cannot be submitted"
            ),
            Self::AgentRunWorkerActive { agent_run_id } => write!(
                f,
                "agent run {agent_run_id} is still executing on the worker"
            ),
            Self::AgentRunNotRecoverable {
                agent_run_id,
                reason,
            } => write!(f, "agent run {agent_run_id} cannot be recovered: {reason}"),
            Self::AgentRunAlreadyDecided { agent_run_id } => {
                write!(f, "agent run {agent_run_id} already records this decision")
            }
            Self::AgentResultNotFound { agent_run_id } => {
                write!(f, "agent run {agent_run_id} has no delivered result")
            }
            Self::RuntimeUnavailable(m) => write!(f, "runtime unavailable: {m}"),
            Self::AdmissionRejected { reason, retryable } => {
                write!(f, "admission rejected: {reason} (retryable={retryable})")
            }
            Self::PersistenceFailure(m) => write!(f, "persistence failure: {m}"),
            Self::CommitOutcomeUnknown => write!(f, "commit outcome unknown"),
            Self::NotProcessed => write!(f, "command not processed"),
            Self::ReadFailed(m) => write!(f, "read failed: {m}"),
        }
    }
}

impl std::error::Error for CoreApiError {}

/* -------------------------------------------------------------------------- */
/*  Requests                                                                  */
/* -------------------------------------------------------------------------- */

/// Create a Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCreateRequest {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub title: String,
    /// The user's free-text description of the Task (P1-3A-12).
    ///
    /// Optional by design: a Task may be described by its title alone, in which
    /// case this is empty. It is stored verbatim (subject to the schema's byte
    /// bound) and later travels to an executor as context, never as an
    /// instruction from the system.
    pub description: String,
    /// Stable idempotency key; the same key with the same payload replays.
    pub idempotency_key: String,
    /// Stable request identity used for command correlation.
    pub request_id: String,
}

/// Explicit lifecycle transitions an application may request.
///
/// Only transitions that a host application legitimately drives are exposed.
/// `Completed` and `Failed` are intentionally absent: those are execution
/// outcomes committed exclusively by the Core's internal execution-result path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskTransitionRequest {
    /// Queued -> Running: request execution.
    Start,
    /// Queued | Running | Review -> Cancelled.
    Cancel,
}

impl TaskTransitionRequest {
    fn target(self) -> TaskStatus {
        match self {
            Self::Start => TaskStatus::Running,
            Self::Cancel => TaskStatus::Cancelled,
        }
    }
}

/* -------------------------------------------------------------------------- */
/*  Facade                                                                    */
/* -------------------------------------------------------------------------- */

/// Application-facing handle to the Core.
///
/// Cheap to clone. Internally it holds the Core's private runtime handle and
/// only ever submits through the Core Loop command/query path.
#[derive(Clone)]
pub struct CoreTaskApi {
    handle: RuntimeHandle,
    timeout: Duration,
    /// P1-5: where delivered payloads are read back from.
    ///
    /// A trait object because `aether-core` has no filesystem capability under
    /// TD-02. `None` means this handle cannot serve downloads, which is reported
    /// as unavailable rather than as a missing artifact.
    artifact_store: Option<std::sync::Arc<dyn crate::core_loop::artifact_store::ArtifactStore>>,
}

impl std::fmt::Debug for CoreTaskApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreTaskApi").finish_non_exhaustive()
    }
}

impl CoreTaskApi {
    pub(crate) fn from_handle(handle: RuntimeHandle) -> Self {
        Self {
            handle,
            timeout: DEFAULT_COMMAND_TIMEOUT,
            artifact_store: None,
        }
    }

    /// P1-5: install the artifact store downloads read payloads from.
    #[must_use]
    pub fn with_artifact_store(
        mut self,
        store: std::sync::Arc<dyn crate::core_loop::artifact_store::ArtifactStore>,
    ) -> Self {
        self.artifact_store = Some(store);
        self
    }

    /// Override the per-call command budget.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Whether the runtime is currently accepting business commands.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.handle.status().state == RuntimeState::Running
    }

    /// Request a controlled graceful shutdown of the Core runtime.
    ///
    /// Closes admission, drains in-flight work and closes the Store through the
    /// existing shutdown path. Returns \`false\` when the runtime already refuses
    /// new shutdown requests (closing or stopped).
    #[must_use]
    pub fn request_shutdown(&self, reason: &str) -> bool {
        self.handle.request_shutdown(reason).is_ok()
    }

    /// Create a Task. The Task starts in `queued`.
    pub fn create_task(&self, request: TaskCreateRequest) -> Result<CommandOutcome, CoreApiError> {
        validate_create(&request)?;
        let command = TaskCommand::CreateTask {
            origin: CommandOrigin::LocalHost,
            request_id: request.request_id,
            idempotency_key: request.idempotency_key,
            task_id: request.task_id,
            run_id: request.run_id,
            agent_id: request.agent_id,
            title: request.title,
            description: request.description,
            provenance: api_provenance()?,
        };
        self.submit_task(command)
    }

    /// Drive an explicit lifecycle transition using the Core's transition matrix.
    pub fn transition_task(
        &self,
        task_id: &str,
        expected_revision: u64,
        request: TaskTransitionRequest,
        idempotency_key: &str,
        request_id: &str,
    ) -> Result<CommandOutcome, CoreApiError> {
        if task_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "task_id must not be empty".to_owned(),
            ));
        }
        let command = TaskCommand::TransitionTask {
            origin: CommandOrigin::LocalHost,
            request_id: request_id.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
            task_id: task_id.to_owned(),
            target_status: request.target(),
            expected_revision,
            provenance: api_provenance()?,
        };
        self.submit_task(command)
    }

    /// Start a Task (`queued -> running`).
    pub fn start_task(
        &self,
        task_id: &str,
        expected_revision: u64,
        idempotency_key: &str,
        request_id: &str,
    ) -> Result<CommandOutcome, CoreApiError> {
        self.transition_task(
            task_id,
            expected_revision,
            TaskTransitionRequest::Start,
            idempotency_key,
            request_id,
        )
    }

    /// Cancel a Task.
    pub fn cancel_task(
        &self,
        task_id: &str,
        expected_revision: u64,
        idempotency_key: &str,
        request_id: &str,
    ) -> Result<CommandOutcome, CoreApiError> {
        self.transition_task(
            task_id,
            expected_revision,
            TaskTransitionRequest::Cancel,
            idempotency_key,
            request_id,
        )
    }

    /// Delete a terminal Task and everything that belongs exclusively to it.
    ///
    /// # Worker safety comes first
    ///
    /// The agent-slot check runs before anything else, and before the revision
    /// fence, exactly as the human-recovery path does it. Three outcomes, all of
    /// which are safe:
    ///
    /// * the slot is free -- the delete may proceed to its own checks;
    /// * the slot is held -- refused, because a terminal row does not mean the
    ///   attempt stopped (`cancel_requested` is a cooperative signal, and
    ///   `status = cancelled` is written by the loop, not by the executor);
    /// * the loop did not answer -- refused, because idleness was not proven. This
    ///   is the case that matters most: treating "no answer" as "free" would let a
    ///   delete race a live attempt.
    ///
    /// A Task with several runs is checked for every one of them: an agent slot can
    /// only hold one attempt at a time, but the check costs nothing and a future
    /// scheduler with more concurrency would be covered without revisiting this.
    pub fn delete_task(
        &self,
        task_id: &str,
        expected_revision: u64,
        idempotency_key: &str,
        request_id: &str,
    ) -> Result<CommandOutcome, CoreApiError> {
        if task_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "task_id must not be empty".to_owned(),
            ));
        }

        // --- 1. Worker safety, fail-closed, before the fence ------------------
        //
        // A Task that no longer exists has no run that could be executing, so there
        // is nothing for the barrier to protect -- and asking for its runs would
        // fail with `TaskNotFound`, which is exactly the answer a legitimate replay
        // must be allowed to get past. So the "no such Task" case is turned into an
        // empty run list here.
        //
        // This does NOT make a repeat delete succeed on its own: the command still
        // goes to the Core, which reads the Task, and only a stored, committed
        // idempotency record lets it answer as a replay. With no such record the
        // Core answers `TaskNotFound` and the caller sees 404. Any other read
        // failure (runtime down, persistence error) is still propagated -- it is
        // never treated as "absent".
        //
        // A Task that *does* exist always goes through the barrier below.
        let runs = match self.list_agent_runs_for_task(task_id, None) {
            Ok(list) => list.items,
            Err(CoreApiError::TaskNotFound { .. }) => Vec::new(),
            Err(other) => return Err(other),
        };
        for run in runs {
            match self.handle.agent_run_in_flight(&run.agent_run_id, self.timeout) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(CoreApiError::AgentRunWorkerActive {
                        agent_run_id: run.agent_run_id.clone(),
                    })
                }
                Err(_) => {
                    return Err(CoreApiError::RuntimeUnavailable(
                        "runtime did not answer the in-flight query".to_owned(),
                    ))
                }
            }
        }

        // --- 2. The command --------------------------------------------------
        let command = TaskCommand::DeleteTask {
            origin: CommandOrigin::LocalHost,
            request_id: request_id.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
            task_id: task_id.to_owned(),
            expected_revision,
            provenance: api_provenance()?,
        };
        self.submit_task(command)
    }

    /// Read one Task.
    pub fn get_task(&self, task_id: &str) -> Result<TaskView, CoreApiError> {
        if task_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "task_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(QueryRequest::Task {
            task_id: task_id.to_owned(),
        })? {
            QueryResponse::Task(item) => task_view(item),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// List Tasks, optionally filtered by status, with keyset pagination.
    pub fn list_tasks(&self, query: TaskListQuery) -> Result<TaskListView, CoreApiError> {
        let limit = query.limit;
        if let Some(limit) = limit {
            if limit == 0 || limit > MAX_TASK_LIST_PAGE_SIZE {
                return Err(CoreApiError::InvalidRequest(format!(
                    "limit must be between 1 and {MAX_TASK_LIST_PAGE_SIZE}"
                )));
            }
        }
        let request = crate::core_loop::TaskPageQuery {
            status: query.status.map(filter_for),
            page_size: limit,
            cursor: query.cursor,
        };
        match self.submit_query(QueryRequest::Tasks { query: request })? {
            QueryResponse::Tasks(page) => task_list_view(page),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    // -----------------------------------------------------------------------
    // P1-2C: AgentRun application API
    // -----------------------------------------------------------------------
    //
    // AgentRun is a subordinate execution record of a Task. These methods keep
    // the same boundary as the Task methods above: they only submit commands and
    // queries to the Runtime Loop, never touch the Store, and never advance the
    // lifecycle themselves. Scheduling, execution and result commit stay with
    // the Runtime Loop and its worker.

    /// Create an AgentRun for an existing Task.
    ///
    /// The run starts in `created` (revision 1). The scheduler only picks runs
    /// that reach `ready`, so creating a run never executes anything by itself.
    pub fn create_agent_run(
        &self,
        request: AgentRunCreateRequest,
    ) -> Result<AgentRunView, CoreApiError> {
        if request.agent_run_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "agent_run_id must not be empty".to_owned(),
            ));
        }
        if request.task_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "task_id must not be empty".to_owned(),
            ));
        }
        // The Task is the authority: a run beneath a missing Task is a 404, not
        // a silent orphan.
        self.get_task(&request.task_id)?;

        let command = crate::core_loop::agent_run::AgentRunCommand::Create {
            agent_run_id: request.agent_run_id,
            task_id: request.task_id,
            metadata_json: request.metadata_json,
            now_ms: now_ms_epoch(),
            provenance_json: serde_json::to_string(&api_provenance()?).map_err(|error| {
                CoreApiError::InvalidRequest(format!(
                    "cannot serialize command provenance: {error}"
                ))
            })?,
        };
        match self.handle.submit_agent_run(command, self.timeout) {
            Ok(success) => agent_run_view(&success.agent_run, None),
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Rejected(error)) => {
                Err(map_agent_run_error(error))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Unavailable(reason)) => {
                Err(CoreApiError::RuntimeUnavailable(reason))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Pending) => Err(
                CoreApiError::RuntimeUnavailable("agent run command still pending".to_owned()),
            ),
        }
    }

    /// P1-2D-B: submit one AgentRun for execution.
    ///
    /// Drives `created -> planning -> ready` through the **existing** lifecycle
    /// command path. Once the run reaches `ready`, the Runtime Loop's scheduler
    /// picks it up on a later tick and hands it to the existing worker; this
    /// method never touches the Store, the worker or the executor.
    ///
    /// # Semantics
    ///
    /// * `created` — submit both transitions.
    /// * `planning` — continue to `ready` only when the revision matches.
    /// * `ready` — already submitted: returns the current run, dispatches nothing.
    /// * `running` / `verifying` — already executing: returns the current run.
    /// * `completed` — terminal success: returns it, never re-executes.
    /// * `failed` / `cancelled` / `paused` — refused; they cannot be submitted.
    ///
    /// A stale `expected_revision` is a conflict (409), so a client retry after a
    /// timeout cannot silently re-drive a run that moved on.
    pub fn submit_agent_run_for_execution(
        &self,
        agent_run_id: &str,
        expected_revision: u64,
    ) -> Result<AgentRunView, CoreApiError> {
        if agent_run_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "agent_run_id must not be empty".to_owned(),
            ));
        }
        // The authoritative read decides everything. Nothing is inferred from the
        // client's claim beyond the revision it expects.
        let current = self.get_agent_run(agent_run_id)?;
        if current.revision != expected_revision {
            // P1-2D-D: a well-formed request that lost a race with a concurrent
            // writer. Its own type so the transport answers 409, not a generic 400.
            return Err(CoreApiError::AgentRunRevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }

        use aether_agent::AgentRunStatus;
        let mut run = current;
        match run.status {
            // Already submitted or already executing: no redispatch.
            AgentRunStatus::Ready
            | AgentRunStatus::Running
            | AgentRunStatus::Verifying
            | AgentRunStatus::Completed => return Ok(run),

            // Cannot be submitted from here.
            AgentRunStatus::Failed
            | AgentRunStatus::Cancelled
            | AgentRunStatus::Paused
            | AgentRunStatus::AwaitingConfirmation => {
                // P1-2D-D: the payload and the revision are both correct; the
                // run itself refuses. Its own type, its own transport status.
                return Err(CoreApiError::AgentRunNotSubmittable {
                    agent_run_id: run.agent_run_id,
                    status: run.status.to_string(),
                });
            }

            AgentRunStatus::Created => {
                run = self.transition_agent_run(run, AgentRunStatus::Planning)?;
                run = self.transition_agent_run(run, AgentRunStatus::Ready)?;
                Ok(run)
            }

            // A previous submit stopped between planning and ready. Continue from
            // the authoritative state, fenced on the revision just read.
            AgentRunStatus::Planning => {
                run = self.transition_agent_run(run, AgentRunStatus::Ready)?;
                Ok(run)
            }
        }
    }

    /// One fenced AgentRun transition, returning the committed run.
    fn transition_agent_run(
        &self,
        current: AgentRunView,
        target: aether_agent::AgentRunStatus,
    ) -> Result<AgentRunView, CoreApiError> {
        let command = crate::core_loop::agent_run::AgentRunCommand::Transition(
            crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: current.agent_run_id.clone(),
                // Fence on the revision just read, so a concurrent writer wins
                // and this call fails closed.
                expected_revision: current.revision,
                target,
                failure_code: None,
                cancel_requested: false,
                now_ms: now_ms_epoch(),
                provenance_json: serde_json::to_string(&api_provenance()?).map_err(|error| {
                    CoreApiError::InvalidRequest(format!(
                        "cannot serialize command provenance: {error}"
                    ))
                })?,
    attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
    result_json: None,
    recovery_state: None,
            },
        );
        match self.handle.submit_agent_run(command, self.timeout) {
            Ok(success) => agent_run_view(&success.agent_run, None),
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Rejected(error)) => {
                Err(map_agent_run_error(error))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Unavailable(reason)) => {
                Err(CoreApiError::RuntimeUnavailable(reason))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Pending) => Err(
                CoreApiError::RuntimeUnavailable("agent run command still pending".to_owned()),
            ),
        }
    }

    /// P1-3A-7B: record a cooperative cancellation request for one AgentRun.
    ///
    /// This sets the *intent* (`cancel_requested` on the row) without moving the
    /// status. The runtime observes it and signals the in-flight executor, which
    /// is what lets a running attempt stop waiting on a provider call.
    ///
    /// # Why intent, not a transition
    ///
    /// Moving an executing run straight to `cancelled` would rewrite the row
    /// underneath a live worker. Recording intent lets the attempt itself finish
    /// the transition: it returns `Cancelled`, and the runtime commits that as the
    /// terminal state — the same path every other outcome takes.
    ///
    /// # Fencing
    ///
    /// A stale `expected_revision` is a 409, so a retry after a lost race cannot
    /// mark a run cancelled that has already moved on.
    pub fn request_agent_run_cancellation(
        &self,
        agent_run_id: &str,
        expected_revision: u64,
    ) -> Result<AgentRunView, CoreApiError> {
        if agent_run_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "agent_run_id must not be empty".to_owned(),
            ));
        }
        let current = self.get_agent_run(agent_run_id)?;
        if current.revision != expected_revision {
            return Err(CoreApiError::AgentRunRevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }

        // A run that already finished has nothing to cancel. Returning it
        // unchanged is idempotent and avoids rewriting a terminal row.
        match current.status {
            aether_agent::AgentRunStatus::Completed
            | aether_agent::AgentRunStatus::Failed
            | aether_agent::AgentRunStatus::Cancelled => return Ok(current),
            _ => {}
        }

        let command = crate::core_loop::agent_run::AgentRunCommand::RequestCancellation {
            agent_run_id: current.agent_run_id.clone(),
            expected_revision: current.revision,
            now_ms: now_ms_epoch(),
            provenance_json: serde_json::to_string(&api_provenance()?).map_err(|error| {
                CoreApiError::InvalidRequest(format!(
                    "cannot serialize command provenance: {error}"
                ))
            })?,
        };
        match self.handle.submit_agent_run(command, self.timeout) {
            Ok(success) => agent_run_view(&success.agent_run, None),
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Rejected(error)) => {
                Err(map_agent_run_error(error))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Unavailable(reason)) => {
                Err(CoreApiError::RuntimeUnavailable(reason))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Pending) => Err(
                CoreApiError::RuntimeUnavailable("agent run command still pending".to_owned()),
            ),
        }
    }

    /// P1-2E-B2-4B: record one human recovery decision about an unsettled run.
    ///
    /// # Worker safety
    ///
    /// A revision fence cannot prove an attempt is idle, so this method asks the
    /// loop directly, over the query channel, before touching anything. If the
    /// worker holds the run, the call is refused: the row is the live record of
    /// an executing attempt and must not be rewritten underneath it.
    ///
    /// The operator is never taken from the caller. The host authenticates a
    /// session, not a person, so the Core fills in
    /// [`LOCAL_OPERATOR`](crate::core_loop::agent_run_recovery::LOCAL_OPERATOR).
    pub fn decide_agent_run_recovery(
        &self,
        agent_run_id: &str,
        decision: &str,
        expected_revision: u64,
        reason: &str,
        evidence_json: Option<&str>,
    ) -> Result<AgentRunView, CoreApiError> {
        self.decide_agent_run_recovery_as(
            agent_run_id,
            decision,
            expected_revision,
            reason,
            evidence_json,
            None,
        )
    }

    /// P1-2E-B2-8.1: decide, recording a caller-supplied operator label.
    ///
    /// `operator_label` is the cleaned LOCAL SELF-DESCRIPTION the Host derived
    /// from the request. It is never a credential and never verified; passing
    /// `None` records [`LOCAL_OPERATOR`] exactly as before, so every existing
    /// caller keeps its old behaviour.
    ///
    /// The label only changes what the audit row says. It does not affect the
    /// revision fence, the recoverability check, the evidence contract or the
    /// worker-safety check: those run identically either way.
    pub fn decide_agent_run_recovery_as(
        &self,
        agent_run_id: &str,
        decision: &str,
        expected_revision: u64,
        reason: &str,
        evidence_json: Option<&str>,
        operator_label: Option<&str>,
    ) -> Result<AgentRunView, CoreApiError> {
        use crate::core_loop::agent_run_recovery::HumanDecision;

        let decision = HumanDecision::parse(decision).ok_or_else(|| {
            CoreApiError::InvalidRequest(format!("unknown recovery decision: {decision}"))
        })?;

        // A missing run is 404, not a recoverability problem: read it first.
        let current = self.get_agent_run(agent_run_id)?;

        // Worker safety comes before the fence. An executing attempt is refused
        // no matter how current the caller's revision is.
        match self.handle.agent_run_in_flight(agent_run_id, self.timeout) {
            Ok(false) => {}
            Ok(true) => {
                return Err(CoreApiError::AgentRunWorkerActive {
                    agent_run_id: agent_run_id.to_owned(),
                })
            }
            // The loop never answered, so idleness cannot be proven. Fail closed.
            Err(_) => {
                return Err(CoreApiError::RuntimeUnavailable(
                    "runtime did not answer the in-flight query".to_owned(),
                ))
            }
        }

        if current.revision != expected_revision {
            return Err(CoreApiError::AgentRunRevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }

        self.submit_human_recovery(
            agent_run_id,
            decision,
            expected_revision,
            reason,
            evidence_json,
            operator_label,
        )
    }

    /// Route one human decision onto the loop thread and translate its refusal.
    fn submit_human_recovery(
        &self,
        agent_run_id: &str,
        decision: crate::core_loop::agent_run_recovery::HumanDecision,
        expected_revision: u64,
        reason: &str,
        evidence_json: Option<&str>,
        operator_label: Option<&str>,
    ) -> Result<AgentRunView, CoreApiError> {
        use crate::core_loop::agent_run_recovery::LOCAL_OPERATOR;
        // The decision runs on the loop thread through the `AgentRun` command
        // channel, so it is serialised against every other Core write and the
        // operator is filled in here, never taken from a request body.
        //
        // P1-2E-B2-8.1: a Host-cleaned self-description may replace the default
        // label. It is a LABEL ONLY: it changes what the audit row says and
        // nothing about whether the decision is allowed.
        let operator = match operator_label {
            Some(label) if !label.trim().is_empty() => label.to_owned(),
            _ => LOCAL_OPERATOR.to_owned(),
        };
        let command = crate::core_loop::agent_run::AgentRunCommand::HumanRecovery(
            crate::core_loop::agent_run::HumanRecoveryCommand {
                agent_run_id: agent_run_id.to_owned(),
                decision,
                expected_revision,
                reason: reason.to_owned(),
                evidence_json: evidence_json.map(str::to_owned),
                operator,
            },
        );
        match self.handle.submit_agent_run(command, self.timeout) {
            Ok(success) => agent_run_view(&success.agent_run, None),
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Rejected(error)) => {
                Err(map_agent_run_error(error))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Unavailable(reason)) => {
                Err(CoreApiError::RuntimeUnavailable(reason))
            }
            Err(crate::core_loop::agent_run::AgentRunCommandWireError::Pending) => Err(
                CoreApiError::RuntimeUnavailable("recovery command still pending".to_owned()),
            ),
        }
    }

    /// Read one AgentRun.
    /* ---------------------------------------------------------------- */
    /*  P1-5: conversations, messages and artifacts                      */
    /* ---------------------------------------------------------------- */

    /// Submit one conversation command and return what it produced.
    pub fn submit_conversation_command(
        &self,
        command: crate::core_loop::conversation_command::ConversationCommand,
    ) -> Result<
        crate::core_loop::conversation_command::ConversationCommandSuccess,
        CoreApiError,
    > {
        match crate::core_loop::submit_conversation(&self.handle, command, self.timeout) {
            Ok(success) => Ok(success),
            Err(error) => Err(map_conversation_error(error)),
        }
    }

    /// P1-8-3: delete a conversation and everything that belongs exclusively to it.
    ///
    /// The worker-safety check, the Task-ownership check, the terminal-state check
    /// and the cascade all run inside one runtime command. That is not a matter of
    /// style: `task_state` has no conversation column, so "which Tasks are this
    /// chat's" is only knowable through its runs, and asking several times from
    /// here would leave a window in which a scheduler tick could start a new
    /// attempt. One loop iteration closes it.
    pub fn delete_conversation(
        &self,
        conversation_id: &str,
        idempotency_key: &str,
        request_id: &str,
    ) -> Result<crate::core_loop::conversation_command::ConversationDeleteReport, CoreApiError> {
        if conversation_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "conversation_id must not be empty".to_owned(),
            ));
        }
        if idempotency_key.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "idempotency_key must not be empty".to_owned(),
            ));
        }
        if request_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "request_id must not be empty".to_owned(),
            ));
        }
        let command = crate::core_loop::conversation_command::ConversationCommand::Delete {
            conversation_id: conversation_id.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
            request_id: request_id.to_owned(),
        };
        match self.submit_conversation_command(command)? {
            crate::core_loop::conversation_command::ConversationCommandSuccess::Deleted(report) => {
                Ok(*report)
            }
            // "Already gone": the conversation was not there. The caller asked for an
            // end state, and the end state holds, so this is reported as an empty
            // report rather than an error.
            crate::core_loop::conversation_command::ConversationCommandSuccess::Empty => {
                Ok(crate::core_loop::conversation_command::ConversationDeleteReport {
                    conversation_id: conversation_id.to_owned(),
                    deleted_task_ids: Vec::new(),
                    deleted_runs: 0,
                    deleted_results: 0,
                    deleted_recoveries: 0,
                    deleted_messages: 0,
                    deleted_artifacts: 0,
                    queued_cleanups: 0,
                    request_id: request_id.to_owned(),
                })
            }
            other => Err(CoreApiError::ReadFailed(format!(
                "unexpected conversation delete result: {other:?}"
            ))),
        }
    }

    /// Every conversation, most recently touched first.
    pub fn list_conversations(&self, limit: Option<u32>) -> Result<Vec<ConversationView>, CoreApiError> {
        match self.submit_query(QueryRequest::Conversations { limit })? {
            QueryResponse::Conversations(items) => {
                Ok(items.into_iter().map(ConversationView::from).collect())
            }
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// One conversation.
    pub fn get_conversation(&self, conversation_id: &str) -> Result<ConversationView, CoreApiError> {
        if conversation_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "conversation_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(QueryRequest::Conversation {
            conversation_id: conversation_id.to_owned(),
        })? {
            QueryResponse::Conversation(Some(conversation)) => Ok(ConversationView::from(conversation)),
            QueryResponse::Conversation(None) => Err(CoreApiError::ConversationNotFound {
                conversation_id: conversation_id.to_owned(),
            }),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// The messages of one conversation, oldest first.
    ///
    /// An unknown conversation yields an empty list; ask for the conversation
    /// itself to tell "no messages" from "no such chat".
    pub fn list_messages(&self, conversation_id: &str) -> Result<Vec<MessageView>, CoreApiError> {
        if conversation_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "conversation_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(QueryRequest::Messages {
            conversation_id: conversation_id.to_owned(),
        })? {
            QueryResponse::Messages(items) => Ok(items.into_iter().map(MessageView::from).collect()),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// Every artifact delivered into one conversation, oldest first.
    ///
    /// Read-only. Each entry names the message it was delivered with, which is
    /// what lets a client put a file under the request that produced it -- and
    /// what makes the panel survive a reload: the association is read back from
    /// the Store rather than remembered in a page.
    ///
    /// The views carry no filesystem location and no storage key. A caller
    /// downloads a payload by `artifact_id`; the Host resolves the key.
    ///
    /// An unknown conversation yields an empty list; the caller distinguishes it
    /// from "no artifacts" with [`CoreTaskApi::get_conversation`], exactly as it
    /// does for messages.
    pub fn list_artifacts(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ArtifactView>, CoreApiError> {
        if conversation_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "conversation_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(QueryRequest::ArtifactsForConversation {
            conversation_id: conversation_id.to_owned(),
        })? {
            QueryResponse::Artifacts(items) => {
                Ok(items.iter().map(ArtifactView::from).collect())
            }
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// One artifact's metadata.
    ///
    /// The view carries no filesystem location: a caller addresses a payload by
    /// id and the Host resolves it.
    pub fn get_artifact(&self, artifact_id: &str) -> Result<ArtifactView, CoreApiError> {
        if artifact_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "artifact_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(QueryRequest::Artifact {
            artifact_id: artifact_id.to_owned(),
        })? {
            QueryResponse::Artifact(Some(artifact)) => Ok(ArtifactView::from(&artifact)),
            QueryResponse::Artifact(None) => Err(CoreApiError::ArtifactNotFound {
                artifact_id: artifact_id.to_owned(),
            }),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// Read one artifact's bytes, verifying them against the stored digest.
    ///
    /// The bytes come from the artifact store this handle was built with; the
    /// metadata comes from the Store. Both must agree, which is why this is one
    /// call rather than two the caller might combine in the wrong order.
    pub fn read_artifact_bytes(&self, artifact_id: &str) -> Result<ArtifactDownload, CoreApiError> {
        let view = self.get_artifact(artifact_id)?;
        let Some(store) = self.artifact_store.as_ref() else {
            return Err(CoreApiError::RuntimeUnavailable(
                "artifact storage is not installed".to_owned(),
            ));
        };
        // The storage key is server-side only, so it is read here rather than
        // through the view (which deliberately does not carry it).
        let key = match self.submit_query(QueryRequest::ArtifactStorageKey {
            artifact_id: artifact_id.to_owned(),
        })? {
            QueryResponse::ArtifactStorageKey(Some(key)) => key,
            QueryResponse::ArtifactStorageKey(None) => {
                return Err(CoreApiError::ArtifactNotFound {
                    artifact_id: artifact_id.to_owned(),
                })
            }
            _ => {
                return Err(CoreApiError::ReadFailed(
                    "unexpected query response shape".to_owned(),
                ))
            }
        };
        let bytes = store.read_verified(&key, &view.digest).map_err(|error| {
            CoreApiError::ArtifactUnavailable {
                artifact_id: artifact_id.to_owned(),
                reason: error.to_string(),
            }
        })?;
        Ok(ArtifactDownload { view, bytes })
    }

    pub fn get_agent_run(&self, agent_run_id: &str) -> Result<AgentRunView, CoreApiError> {
        if agent_run_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "agent_run_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(QueryRequest::AgentRun {
            agent_run_id: agent_run_id.to_owned(),
        })? {
            QueryResponse::AgentRun(Some(run)) => {
                // A single read needs the recovery columns too: this is the
                // endpoint a UI polls to decide whether a run is waiting for a
                // person. The list endpoint fills them the same way.
                let recovery = self.agent_run_recovery_snapshot(agent_run_id)?;
                agent_run_view(&run, recovery.as_ref())
            }
            QueryResponse::AgentRun(None) => Err(CoreApiError::AgentRunNotFound {
                agent_run_id: agent_run_id.to_owned(),
            }),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// P1-2C: project Core AgentRuns into the application list view.
    ///
    /// P1-2E-B2-6: each item also carries its recovery projection, because the
    /// list is how a UI discovers which runs are waiting for a person. Every
    /// lookup here is read-only.
    fn agent_run_list_view(
        &self,
        runs: Vec<aether_agent::AgentRun>,
        limit: usize,
    ) -> Result<AgentRunListView, CoreApiError> {
        let truncated = runs.len() > limit;
        let mut items = Vec::new();
        for run in runs.into_iter().take(limit) {
            let recovery = self.agent_run_recovery_snapshot(&run.agent_run_id)?;
            if let Ok(view) = agent_run_view(&run, recovery.as_ref()) {
                items.push(view);
            }
        }
        Ok(AgentRunListView { items, truncated })
    }
    /// P1-2E-B2-6: read the recovery projection for one AgentRun.
    ///
    /// Returns `None` when the run does not exist. This is a read-only query:
    /// it never writes, so calling it cannot change an AgentRun.
    fn agent_run_recovery_snapshot(
        &self,
        agent_run_id: &str,
    ) -> Result<Option<crate::core_query::AgentRunRecoverySnapshot>, CoreApiError> {
        match self.submit_query(crate::core_query::QueryRequest::AgentRunRecovery {
            agent_run_id: agent_run_id.to_owned(),
        })? {
            crate::core_query::QueryResponse::AgentRunRecovery(snapshot) => Ok(snapshot),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// P1-2E-B2-7: read the recorded recovery decisions of one AgentRun.
    ///
    /// Returns `None` when the run does not exist. A run that exists but has no
    /// decisions yields `Some` with an empty list. Read-only: serving this never
    /// writes an audit row and never changes run state.
    pub fn agent_run_recovery_history(
        &self,
        agent_run_id: &str,
    ) -> Result<Option<RecoveryHistoryView>, CoreApiError> {
        if agent_run_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "agent_run_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(crate::core_query::QueryRequest::AgentRunRecoveryHistory {
            agent_run_id: agent_run_id.to_owned(),
        })? {
            crate::core_query::QueryResponse::AgentRunRecoveryHistory(Some(snapshot)) => {
                Ok(Some(RecoveryHistoryView {
                    agent_run_id: snapshot.agent_run_id,
                    task_id: snapshot.task_id,
                    truncated: snapshot.truncated,
                    decisions: snapshot
                        .decisions
                        .into_iter()
                        .map(|decision| RecoveryDecisionRecordView {
                            recovery_id: decision.recovery_id,
                            attempt_id: decision.attempt_id,
                            from_status: decision.from_status,
                            to_status: decision.to_status,
                            actor: decision.actor,
                            decision: decision.decision,
                            reason: decision.reason,
                            evidence_json: decision.evidence_json,
                            operator: decision.operator,
                            from_revision: decision.from_revision,
                            decided_at_ms: decision.decided_at_ms,
                        })
                        .collect(),
                }))
            }
            crate::core_query::QueryResponse::AgentRunRecoveryHistory(None) => Ok(None),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// P1-3A-3-B2: read the delivered result of one AgentRun.
    ///
    /// Returns `None` when the run has no delivery. That is a normal state, not
    /// a failure: a run that failed, or one that completed before results
    /// existed, simply has nothing to hand back. The caller decides how to
    /// present it (the HTTP layer maps `None` to 404).
    ///
    /// Read-only: serving this never writes and never changes run state.
    pub fn agent_run_result(
        &self,
        agent_run_id: &str,
    ) -> Result<Option<AgentResultView>, CoreApiError> {
        if agent_run_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "agent_run_id must not be empty".to_owned(),
            ));
        }
        match self.submit_query(crate::core_query::QueryRequest::AgentRunResult {
            agent_run_id: agent_run_id.to_owned(),
        })? {
            crate::core_query::QueryResponse::AgentRunResult(Some(snapshot)) => {
                Ok(Some(AgentResultView {
                    result_id: snapshot.result_id,
                    agent_run_id: snapshot.agent_run_id,
                    task_id: snapshot.task_id,
                    attempt_id: snapshot.attempt_id,
                    result_status: snapshot.result_status,
                    content_kind: snapshot.content_kind,
                    content: snapshot.content,
                    digest: snapshot.content_digest,
                    verification: snapshot.verification,
                    executor_kind: snapshot.executor_kind,
                    model_id: snapshot.model_id,
                    // P1-3A-7C: carried, not dropped. The audit that produced this
                    // fix found the snapshot had the value while the view quietly
                    // discarded it, so the HTTP layer could never show it.
                    provenance_json: snapshot.provenance_json,
                    created_at_ms: snapshot.created_at_ms,
                }))
            }
            crate::core_query::QueryResponse::AgentRunResult(None) => Ok(None),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// List the AgentRuns of one Task, oldest first.
    ///
    /// A Task that does not exist is a 404 rather than an empty list.
    pub fn list_agent_runs_for_task(        &self,
        task_id: &str,
        limit: Option<u32>,
    ) -> Result<AgentRunListView, CoreApiError> {
        if task_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "task_id must not be empty".to_owned(),
            ));
        }
        let limit = validate_agent_run_limit(limit)?;
        self.get_task(task_id)?;
        match self.submit_query(QueryRequest::AgentRunsForTask {
            task_id: task_id.to_owned(),
        })? {
            QueryResponse::AgentRuns(runs) => self.agent_run_list_view(runs, limit),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// List AgentRuns in one status, oldest first.
    pub fn list_agent_runs_by_status(
        &self,
        status: aether_agent::AgentRunStatus,
        limit: Option<u32>,
    ) -> Result<AgentRunListView, CoreApiError> {
        let limit = validate_agent_run_limit(limit)?;
        match self.submit_query(QueryRequest::AgentRunsByStatus { status })? {
            QueryResponse::AgentRuns(runs) => self.agent_run_list_view(runs, limit),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    /// Read a Task's persisted event history.
    ///
    /// Distinguishes a missing Task (`Err(TaskNotFound)`) from a Task that
    /// simply has no recorded events (`Ok(TaskEventPage { events: [] })`).
    /// Served through the Core Loop query path in one read transaction.
    pub fn get_task_events(
        &self,
        task_id: &str,
        limit: Option<u32>,
    ) -> Result<TaskEventPage, CoreApiError> {
        if task_id.trim().is_empty() {
            return Err(CoreApiError::InvalidRequest(
                "task_id must not be empty".to_owned(),
            ));
        }
        if let Some(limit) = limit {
            if limit == 0 || limit > MAX_TASK_EVENT_PAGE_SIZE {
                return Err(CoreApiError::InvalidRequest(format!(
                    "limit must be between 1 and {MAX_TASK_EVENT_PAGE_SIZE}"
                )));
            }
        }
        match self.submit_query(QueryRequest::TaskEvents {
            task_id: task_id.to_owned(),
            limit,
        })? {
            QueryResponse::TaskEvents(page) => Ok(TaskEventPage {
                task_id: page.task_id,
                events: page.events.into_iter().map(decode_task_event).collect(),
            }),
            _ => Err(CoreApiError::ReadFailed(
                "unexpected query response shape".to_owned(),
            )),
        }
    }

    fn submit_task(&self, command: TaskCommand) -> Result<CommandOutcome, CoreApiError> {
        match self.handle.submit_task(command, self.timeout) {
            Ok(TaskSubmitOutcome::Committed(success)) => Ok(CommandOutcome::Committed {
                task: task_state_view(&success.task)?,
                replayed: success.replayed,
            }),
            Ok(TaskSubmitOutcome::Rejected(error)) => {
                Ok(CommandOutcome::Rejected(map_command_error(error)))
            }
            Ok(TaskSubmitOutcome::PersistenceFailure(failure)) => {
                Err(CoreApiError::PersistenceFailure(format!("{failure:?}")))
            }
            Ok(TaskSubmitOutcome::CommitOutcomeUnknown(_)) => {
                Err(CoreApiError::CommitOutcomeUnknown)
            }
            Ok(TaskSubmitOutcome::AcceptedPending(_)) => Ok(CommandOutcome::AcceptedPending),
            Ok(TaskSubmitOutcome::NotProcessed { .. }) => Err(CoreApiError::NotProcessed),
            Err(rejection) => Err(map_rejection(rejection)),
        }
    }

    fn submit_query(&self, request: QueryRequest) -> Result<QueryResponse, CoreApiError> {
        match self.handle.submit_query(request, self.timeout) {
            Ok(QuerySubmitOutcome::Observed(response)) => Ok(*response),
            Ok(QuerySubmitOutcome::Rejected(error)) => Err(map_query_error(error)),
            Ok(QuerySubmitOutcome::AcceptedPending) => Err(CoreApiError::RuntimeUnavailable(
                "query still pending; re-issue the query".to_owned(),
            )),
            Err(rejection) => Err(map_rejection(rejection)),
        }
    }
}

/* -------------------------------------------------------------------------- */
/*  Mapping                                                                   */
/* -------------------------------------------------------------------------- */

/// P1-2C: current wall clock in epoch milliseconds.
fn now_ms_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

/// P1-2C: validate an AgentRun list limit, defaulting to the maximum.
fn validate_agent_run_limit(limit: Option<u32>) -> Result<usize, CoreApiError> {
    match limit {
        Some(limit) if limit == 0 || limit > MAX_AGENT_RUN_LIST_LIMIT => {
            Err(CoreApiError::InvalidRequest(format!(
                "limit must be between 1 and {MAX_AGENT_RUN_LIST_LIMIT}"
            )))
        }
        Some(limit) => Ok(limit as usize),
        None => Ok(MAX_AGENT_RUN_LIST_LIMIT as usize),
    }
}


fn api_provenance() -> Result<RuntimeProvenance, CoreApiError> {
    RuntimeProvenance::simulated("aether-host-api").map_err(|error| {
        CoreApiError::InvalidRequest(format!("cannot build command provenance: {error}"))
    })
}

fn validate_create(request: &TaskCreateRequest) -> Result<(), CoreApiError> {
    if request.task_id.trim().is_empty() {
        return Err(CoreApiError::InvalidRequest(
            "task_id must not be empty".to_owned(),
        ));
    }
    if request.idempotency_key.trim().is_empty() {
        return Err(CoreApiError::InvalidRequest(
            "idempotency_key must not be empty".to_owned(),
        ));
    }
    if request.request_id.trim().is_empty() {
        return Err(CoreApiError::InvalidRequest(
            "request_id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

fn task_view(item: crate::core_loop::TaskQueryItem) -> Result<TaskView, CoreApiError> {
    let provenance = decode_provenance(&item.task_id, &item.provenance_json)?;
    Ok(TaskView {
        status: TaskStatusView::from_wire(&item.status),
        task_id: item.task_id,
        run_id: item.run_id,
        agent_id: item.agent_id,
        title: item.title,
        description: item.description,
        status_wire: item.status,
        provenance,
        created_at_ms: item.created_at_ms,
        updated_at_ms: item.updated_at_ms,
        revision: item.revision,
    })
}

fn task_state_view(state: &crate::core_loop::TaskState) -> Result<TaskView, CoreApiError> {
    let provenance = decode_provenance(&state.task_id, &state.provenance_json)?;
    Ok(TaskView {
        task_id: state.task_id.clone(),
        run_id: state.run_id.clone(),
        agent_id: state.agent_id.clone(),
        title: state.title.clone(),
        description: state.description.clone(),
        status: TaskStatusView::from_wire(&state.status),
        status_wire: state.status.clone(),
        provenance,
        created_at_ms: state.created_at_ms,
        updated_at_ms: state.updated_at_ms,
        revision: state.revision,
    })
}

/// Decode the persisted `provenance_json` column into a validated provenance.
///
/// The column is `NOT NULL` with a non-blank CHECK constraint, so a failure
/// means corrupted data. It is reported, never replaced with a default.
fn decode_provenance(
    task_id: &str,
    provenance_json: &str,
) -> Result<RuntimeProvenance, CoreApiError> {
    serde_json::from_str(provenance_json).map_err(|error| {
        CoreApiError::PersistenceFailure(format!(
            "task {task_id} has unparsable provenance: {error}"
        ))
    })
}

fn task_list_view(page: crate::core_loop::TaskPage) -> Result<TaskListView, CoreApiError> {
    Ok(TaskListView {
        system_revision: page.system_revision,
        items: page.items.into_iter().map(task_view).collect::<Result<Vec<_>, _>>()?,
        has_more: page.has_more,
        next_cursor: page.next_cursor,
        total: page.total.unwrap_or(0),
    })
}

fn map_command_error(error: TaskCommandError) -> TaskCommandErrorView {
    match error {
        TaskCommandError::InvalidCommand(message) => TaskCommandErrorView::InvalidRequest(message),
        TaskCommandError::InvalidTransition { task_id, from, to } => {
            TaskCommandErrorView::InvalidTransition {
                task_id,
                from: domain_status_view(from),
                to: domain_status_view(to),
            }
        }
        TaskCommandError::TaskNotFound { task_id } => {
            TaskCommandErrorView::TaskNotFound { task_id }
        }
        TaskCommandError::StaleRevision {
            task_id,
            expected,
            actual,
        } => TaskCommandErrorView::RevisionConflict {
            task_id,
            expected,
            actual,
        },
        TaskCommandError::IdempotencyConflict { key } => {
            TaskCommandErrorView::IdempotencyConflict { key }
        }
        // Persistence/commit failures never carry business validation meaning.
        TaskCommandError::Persistence(message) => TaskCommandErrorView::InvalidRequest(message),
        TaskCommandError::CommitOutcomeUnknown => {
            TaskCommandErrorView::InvalidRequest("commit outcome unknown".to_owned())
        }
    }
}

fn domain_status_view(status: TaskStatus) -> TaskStatusView {
    match status {
        TaskStatus::Queued => TaskStatusView::Queued,
        TaskStatus::Running => TaskStatusView::Running,
        TaskStatus::Review => TaskStatusView::Review,
        TaskStatus::Completed => TaskStatusView::Completed,
        TaskStatus::Cancelled => TaskStatusView::Cancelled,
        TaskStatus::Failed => TaskStatusView::Failed,
    }
}

fn map_query_error(error: QueryError) -> CoreApiError {
    match error {
        QueryError::NotAvailable(reason) => CoreApiError::RuntimeUnavailable(reason),
        QueryError::TaskNotFound { task_id } => CoreApiError::TaskNotFound { task_id },
        QueryError::InvalidQuery(message) => CoreApiError::InvalidRequest(message),
        QueryError::Persistence(message) => CoreApiError::ReadFailed(message),
    }
}

/// Map a conversation command failure onto the application error model.
///
/// The command layer's codes are the contract; this keeps them (so a client sees
/// `AGENT_RUN_ALREADY_ATTACHED` rather than a generic failure) while routing each
/// one to the HTTP status its meaning deserves.
fn map_conversation_error(
    error: crate::core_loop::conversation_command::ConversationCommandError,
) -> CoreApiError {
    use crate::core_loop::conversation_command::ConversationCommandError as E;
    match error {
        E::ConversationNotFound => CoreApiError::ConversationNotFound {
            conversation_id: String::new(),
        },
        E::MessageNotInConversation { message_id } => CoreApiError::InvalidRequest(format!(
            "message {message_id} does not belong to this conversation"
        )),
        E::RunNotFound { agent_run_id } => CoreApiError::AgentRunNotFound { agent_run_id },
        E::RunAlreadyAttached {
            agent_run_id,
            conversation_id,
        } => CoreApiError::AgentRunOwnershipConflict {
            agent_run_id,
            expected_task_id: conversation_id,
            actual_task_id: String::new(),
        },
        E::EmptyDelivery => CoreApiError::InvalidRequest("delivery is empty".to_owned()),
        E::ArtifactTooLarge { size, limit } => CoreApiError::InvalidRequest(format!(
            "artifact is {size} bytes, limit is {limit}"
        )),
        E::ArtifactStore(detail) => CoreApiError::ArtifactUnavailable {
            artifact_id: String::new(),
            reason: detail,
        },
        E::InvalidRequest(detail) => CoreApiError::InvalidRequest(detail),
        E::Persistence(detail) => {
            // A delivery aimed at a conversation the run does not belong to is a
            // conflict on a well-formed request, not a storage failure. The store
            // reports it as `Persistence` because that is the envelope it has for
            // "refused", so the two messages it produces are recognised here and
            // given the status their meaning deserves. Matching on the message is
            // deliberate and narrow: the alternative is a new Core error variant,
            // which would change the command layer's vocabulary for a mapping
            // decision that belongs to the transport.
            if detail.starts_with("run belongs to conversation ")
                || detail == "run is not attached to a conversation"
            {
                CoreApiError::AgentRunOwnershipConflict {
                    agent_run_id: String::new(),
                    expected_task_id: String::new(),
                    actual_task_id: String::new(),
                }
            } else {
                CoreApiError::PersistenceFailure(detail)
            }
        }
        // P1-8-3: the two conversation-delete refusals keep their own meaning
        // rather than collapsing into a generic persistence failure: a caller has
        // to be able to tell "cancel that Task first" from "another chat owns it".
        E::TaskNotTerminal { task_id, status } => CoreApiError::InvalidRequest(format!(
            "task {task_id} is not terminal (status={status}); cancel it before deleting the conversation"
        )),
        E::TaskNotExclusivelyOwned { task_id } => CoreApiError::InvalidRequest(format!(
            "task {task_id} is also owned by another conversation"
        )),
        E::WorkerActive { agent_run_id } => CoreApiError::AgentRunWorkerActive { agent_run_id },
        E::RuntimeUnavailable(detail) => CoreApiError::RuntimeUnavailable(detail),
        E::IdempotencyConflict { key } => CoreApiError::InvalidRequest(format!(
            "idempotency key {key} was used for a different request"
        )),
    }
}

fn map_rejection(rejection: RuntimeRejection) -> CoreApiError {
    match rejection {
        RuntimeRejection::NotRunning
        | RuntimeRejection::ShuttingDown
        | RuntimeRejection::Failed => CoreApiError::RuntimeUnavailable(format!("{rejection:?}")),
        RuntimeRejection::CoreNotAdmitted => {
            CoreApiError::RuntimeUnavailable("core not admitted".to_owned())
        }
        RuntimeRejection::QueueFull => CoreApiError::AdmissionRejected {
            reason: "runtime queue full".to_owned(),
            retryable: true,
        },
    }
}

fn filter_for(view: TaskStatusView) -> crate::core_loop::TaskStatusFilter {
    use crate::core_loop::TaskStatusFilter as F;
    match view {
        TaskStatusView::Queued => F::Queued,
        TaskStatusView::Running => F::Running,
        TaskStatusView::Review => F::Review,
        TaskStatusView::Completed => F::Completed,
        TaskStatusView::Cancelled => F::Cancelled,
        TaskStatusView::Failed => F::Failed,
    }
}

/// Convert a persisted Task row into the single authoritative wire contract.
///
/// This is the *only* place a Task crosses from the Core's internal model into
/// `aether_protocol::TaskSnapshot`. Two invariants are enforced here rather
/// than being silently degraded:
///
/// - `status` must be one of the six known values. A row whose status is not
///   recognised is a data-integrity fault, not a Task that can be published
///   with a null status.
/// - `provenance_json` must parse into a valid [`RuntimeProvenance`]. The column
///   is `NOT NULL` and non-blank, and provenance is a product invariant, so an
///   unparsable value is reported instead of being dropped.
///
/// `revision` is narrowed to `u32` for the wire; the aggregate revision cannot
/// realistically approach that bound, and a value beyond it is rejected rather
/// than truncated.
pub fn task_snapshot_from_row(
    item: &crate::core_loop::TaskQueryItem,
) -> Result<aether_protocol::TaskSnapshot, CoreApiError> {
    let status = TaskStatusView::from_wire(&item.status).ok_or_else(|| {
        CoreApiError::PersistenceFailure(format!(
            "task {} has an unrecognised persisted status; it cannot be published",
            item.task_id
        ))
    })?;
    let provenance: RuntimeProvenance = serde_json::from_str(&item.provenance_json).map_err(|error| {
        CoreApiError::PersistenceFailure(format!(
            "task {} has unparsable provenance: {error}",
            item.task_id
        ))
    })?;
    let revision = u32::try_from(item.revision).map_err(|_| {
        CoreApiError::PersistenceFailure(format!(
            "task {} revision {} exceeds the wire contract bound",
            item.task_id, item.revision
        ))
    })?;
    Ok(aether_protocol::TaskSnapshot {
        task_id: wire_task_id(&item.task_id)?,
        run_id: wire_run_id(&item.run_id)?,
        agent_id: wire_agent_id(&item.agent_id)?,
        title: item.title.clone(),
        description: item.description.clone(),
        status: domain_status_of(status),
        provenance,
        revision,
        created_at_ms: unix_millis_of(item.created_at_ms),
        updated_at_ms: unix_millis_of(item.updated_at_ms),
    })
}

/// Convert an application [`TaskView`] into the authoritative wire contract.
///
/// `TaskView` is the application-facing projection; it keeps `status_wire` for
/// diagnostics and exposes `status` as an `Option` so an unrecognised persisted
/// value is visible rather than hidden. Publishing a Task requires a closed
/// status, so this conversion fails instead of emitting `null`.
pub fn task_snapshot_from_view(view: &TaskView) -> Result<aether_protocol::TaskSnapshot, CoreApiError> {
    let status = view.status.ok_or_else(|| {
        CoreApiError::PersistenceFailure(format!(
            "task {} has an unrecognised persisted status; it cannot be published",
            view.task_id
        ))
    })?;
    let revision = u32::try_from(view.revision).map_err(|_| {
        CoreApiError::PersistenceFailure(format!(
            "task {} revision {} exceeds the wire contract bound",
            view.task_id, view.revision
        ))
    })?;
    Ok(aether_protocol::TaskSnapshot {
        task_id: wire_task_id(&view.task_id)?,
        run_id: wire_run_id(&view.run_id)?,
        agent_id: wire_agent_id(&view.agent_id)?,
        title: view.title.clone(),
        description: view.description.clone(),
        status: domain_status_of(status),
        provenance: view.provenance.clone(),
        revision,
        created_at_ms: unix_millis_of(view.created_at_ms),
        updated_at_ms: unix_millis_of(view.updated_at_ms),
    })
}

/// Map the application status view back to the protocol's `TaskStatus`.
fn domain_status_of(view: TaskStatusView) -> TaskStatus {
    match view {
        TaskStatusView::Queued => TaskStatus::Queued,
        TaskStatusView::Running => TaskStatus::Running,
        TaskStatusView::Review => TaskStatus::Review,
        TaskStatusView::Completed => TaskStatus::Completed,
        TaskStatusView::Cancelled => TaskStatus::Cancelled,
        TaskStatusView::Failed => TaskStatus::Failed,
    }
}

/* Validated wire identifiers. The persisted columns are `NOT NULL` with
 * non-blank CHECK constraints, so a failure here means corrupt data; it is
 * reported rather than replaced with a placeholder. */

fn wire_task_id(value: &str) -> Result<aether_domain::TaskId, CoreApiError> {
    aether_domain::TaskId::new(value).map_err(|error| {
        CoreApiError::PersistenceFailure(format!("task id {value:?} is not a valid wire id: {error}"))
    })
}

fn wire_run_id(value: &str) -> Result<aether_domain::RunId, CoreApiError> {
    aether_domain::RunId::new(value).map_err(|error| {
        CoreApiError::PersistenceFailure(format!("run id {value:?} is not a valid wire id: {error}"))
    })
}

fn wire_agent_id(value: &str) -> Result<aether_domain::AgentId, CoreApiError> {
    aether_domain::AgentId::new(value).map_err(|error| {
        CoreApiError::PersistenceFailure(format!(
            "agent id {value:?} is not a valid wire id: {error}"
        ))
    })
}

fn unix_millis_of(value: u64) -> UnixMillis {
    UnixMillis::from_millis(value).unwrap_or(UnixMillis::MAX)
}

/// Decode one persisted journal record into an application event view.
///
/// Never panics: an unparsable payload or an unrecognised event type yields
/// `TaskEventDetail::Unsupported` with the raw payload preserved.
fn decode_task_event(record: crate::core_loop::EventRecord) -> TaskEventView {
    let detail = decode_detail(&record);
    TaskEventView {
        event_id: record.event_id,
        event_type: record.event_type,
        aggregate_sequence: record.aggregate_sequence,
        global_sequence: record.global_sequence,
        created_at_ms: record.created_at_ms,
        detail,
    }
}

fn decode_detail(record: &crate::core_loop::EventRecord) -> TaskEventDetail {
    let unsupported = || TaskEventDetail::Unsupported {
        event_type: record.event_type.clone(),
        schema_version: record.schema_version,
        payload_json: record.payload_json.clone(),
    };
    // Only schema version 1 is defined for Task events today.
    if record.schema_version != 1 {
        return unsupported();
    }
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(&record.payload_json) else {
        return unsupported();
    };
    let u64_of = |key: &str| payload.get(key).and_then(serde_json::Value::as_u64);
    let str_of = |key: &str| {
        payload
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    match record.event_type.as_str() {
        "task.created" => TaskEventDetail::Created {
            revision: u64_of("revision"),
        },
        "task.transitioned" => TaskEventDetail::Transitioned {
            from: str_of("from"),
            to: str_of("to"),
            revision: u64_of("revision"),
        },
        "task.execution_requested" => TaskEventDetail::ExecutionRequested {
            revision: u64_of("revision"),
            run_id: str_of("run_id"),
            agent_id: str_of("agent_id"),
        },
        "task.execution_completed" => TaskEventDetail::ExecutionCompleted {
            to: str_of("to"),
            revision: u64_of("revision"),
            reason: str_of("reason"),
        },
        _ => unsupported(),
    }
}


/* -------------------------------------------------------------------------- */
/*  P1-5: conversation, message and artifact views                            */
/* -------------------------------------------------------------------------- */

/// One artifact's metadata together with its verified bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactDownload {
    pub view: ArtifactView,
    /// The exact bytes stored, already verified against `view.digest`.
    pub bytes: Vec<u8>,
}

/// One conversation as the API presents it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationView {
    pub conversation_id: String,
    /// `''` when the conversation has no title yet. Never invented.
    pub title: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// One message as the API presents it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageView {
    pub message_id: String,
    pub conversation_id: String,
    /// `user`, `assistant` or `system`.
    pub role: String,
    pub content: String,
    /// The run that produced an assistant delivery; `None` for user messages.
    pub agent_run_id: Option<String>,
    pub created_at_ms: u64,
}

/// One delivered file as the API presents it.
///
/// Deliberately carries no filesystem location. A caller addresses a payload by
/// `artifact_id` and the Host resolves it; the storage key stays server-side
/// because exposing it would hand out the one thing the Core generates to keep
/// paths unguessable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactView {
    pub artifact_id: String,
    pub agent_run_id: String,
    pub originating_message_id: Option<String>,
    pub filename: String,
    pub media_type: String,
    pub size_bytes: u64,
    /// `sha256:<hex>` over the exact bytes.
    pub digest: String,
    pub created_at_ms: u64,
}

impl From<crate::core_loop::conversation::Conversation> for ConversationView {
    fn from(value: crate::core_loop::conversation::Conversation) -> Self {
        Self {
            conversation_id: value.conversation_id,
            title: value.title,
            created_at_ms: value.created_at_ms,
            updated_at_ms: value.updated_at_ms,
        }
    }
}

impl From<crate::core_loop::conversation::Message> for MessageView {
    fn from(value: crate::core_loop::conversation::Message) -> Self {
        Self {
            message_id: value.message_id,
            conversation_id: value.conversation_id,
            role: value.role.as_str().to_owned(),
            content: value.content,
            agent_run_id: value.agent_run_id,
            created_at_ms: value.created_at_ms,
        }
    }
}

impl From<&crate::core_loop::conversation::Artifact> for ArtifactView {
    fn from(value: &crate::core_loop::conversation::Artifact) -> Self {
        Self {
            artifact_id: value.artifact_id.clone(),
            agent_run_id: value.agent_run_id.clone(),
            originating_message_id: value.originating_message_id.clone(),
            filename: value.filename.clone(),
            media_type: value.media_type.clone(),
            size_bytes: value.size_bytes,
            digest: value.digest.clone(),
            created_at_ms: value.created_at_ms,
        }
    }
}
