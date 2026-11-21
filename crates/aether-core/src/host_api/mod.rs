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

use std::time::Duration;

use aether_domain::{RuntimeProvenance, TaskStatus};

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
    /// `None` when the persisted status string is not a known status.
    pub status: Option<TaskStatusView>,
    /// Raw persisted status, always available for diagnostics.
    pub status_wire: String,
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
        }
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
            QueryResponse::Task(item) => Ok(task_view(item)),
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
            QueryResponse::Tasks(page) => Ok(task_list_view(page)),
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
                task: task_state_view(&success.task),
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

fn task_view(item: crate::core_loop::TaskQueryItem) -> TaskView {
    TaskView {
        status: TaskStatusView::from_wire(&item.status),
        task_id: item.task_id,
        run_id: item.run_id,
        agent_id: item.agent_id,
        title: item.title,
        status_wire: item.status,
        created_at_ms: item.created_at_ms,
        updated_at_ms: item.updated_at_ms,
        revision: item.revision,
    }
}

fn task_state_view(state: &crate::core_loop::TaskState) -> TaskView {
    TaskView {
        task_id: state.task_id.clone(),
        run_id: state.run_id.clone(),
        agent_id: state.agent_id.clone(),
        title: state.title.clone(),
        status: TaskStatusView::from_wire(&state.status),
        status_wire: state.status.clone(),
        created_at_ms: state.created_at_ms,
        updated_at_ms: state.updated_at_ms,
        revision: state.revision,
    }
}

fn task_list_view(page: crate::core_loop::TaskPage) -> TaskListView {
    TaskListView {
        system_revision: page.system_revision,
        items: page.items.into_iter().map(task_view).collect(),
        has_more: page.has_more,
        next_cursor: page.next_cursor,
        total: page.total.unwrap_or(0),
    }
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
