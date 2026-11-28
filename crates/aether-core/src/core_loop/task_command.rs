//! P2.3 Task command processor: CreateTask and TransitionTask.
//!
//! The processor is the single business-state mutation path. It validates
//! strongly typed input, derives a data-only `MutationPlan`, and delegates the
//! atomic commit to `Store::execute_idempotent` (one SQLite transaction covering
//! task state, aggregate revision, event journal, outbox and idempotency).
//!
//! This is an internal trusted-process command origin. It is not a security
//! authorization mechanism for future Shell, Agent or App callers.

use aether_domain::{RuntimeProvenance, TaskId, TaskStatus};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::core_loop::persistence::{
    payload_fingerprint, CommandOutcome, CommandRequest, EventDraft, IdempotentCommand,
    MutationPlan, PersistenceError, Store, TaskState, TaskStateDraft,
};

/// Aggregate type used for Task revisions and journal entries.
pub const TASK_AGGREGATE_TYPE: &str = "task";
/// Stable command identity for CreateTask.
pub const CREATE_TASK_COMMAND_IDENTITY: &str = "aether.task.create/v1";
/// Stable command identity for TransitionTask.
pub const TRANSITION_TASK_COMMAND_IDENTITY: &str = "aether.task.transition/v1";
/// Idempotency scope for Task commands.
pub const TASK_COMMAND_SCOPE: &str = "aether.task";
/// Domain event type emitted on creation.
pub const TASK_CREATED_EVENT: &str = "task.created";
/// Domain event type emitted on a successful transition.
pub const TASK_TRANSITIONED_EVENT: &str = "task.transitioned";
/// Event payload schema version.
pub const TASK_EVENT_SCHEMA_VERSION: u32 = 1;
/// Outbox destination once used for Task domain (audit) events.
///
/// **Historical — no longer produced.** Task domain events (`task.created`,
/// `task.transitioned`) are non-dispatchable: the fact they record is already
/// durably persisted by `event_journal` and can be read back through the Task
/// event query API. Per the Event Journal/Outbox design ("one outbox row per
/// dispatchable committed event … a non-dispatchable event has no outbox row"),
/// those events must not create a delivery intent.
///
/// P0-4C-B1 removed the two `with_outbox(TASK_OUTBOX_DESTINATION)` calls from
/// this module. The constant is retained because tests still refer to the
/// destination name when describing *legacy* rows; nothing in the production
/// write path emits it any more.
#[allow(dead_code)] // Kept for tests that name legacy destinations; unused in production.
pub const TASK_OUTBOX_DESTINATION: &str = "task.journal";
/// Outbox destination for durable Task execution intent. Only a future
/// ExecutionDispatcher may claim this destination; never the journal one.
pub const TASK_EXECUTION_DESTINATION: &str = "task.execution";
/// Event type emitted when a Task becomes executable (Queued -> Running).
pub const TASK_EXECUTION_REQUESTED_EVENT: &str = "task.execution_requested";

/// Internal command origin. Only the in-process Host/Core may construct this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOrigin {
    /// Command issued by the local Core host process. May request execution
    /// (Queued -> Running) but may NOT commit an execution outcome.
    LocalHost,
    /// Internal execution-result path. The only origin allowed to commit
    /// Running -> Completed / Running -> Failed.
    ///
    /// This is a crate-internal Rust enum, NOT a cryptographic or OS security
    /// boundary: any in-crate code can construct it. It exists so the execution
    /// outcome cannot be reached through the ordinary command API.
    ExecutionResult,
}

impl CommandOrigin {
    const fn can_commit_execution_outcome(self) -> bool {
        matches!(self, Self::ExecutionResult)
    }
}

/// Business command accepted by the Core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskCommand {
    CreateTask {
        origin: CommandOrigin,
        request_id: String,
        idempotency_key: String,
        task_id: String,
        run_id: String,
        agent_id: String,
        title: String,
        provenance: RuntimeProvenance,
    },
    TransitionTask {
        origin: CommandOrigin,
        request_id: String,
        idempotency_key: String,
        task_id: String,
        target_status: TaskStatus,
        expected_revision: u64,
        provenance: RuntimeProvenance,
    },
}

impl TaskCommand {
    /// Idempotency key carried by this command.
    #[must_use]
    pub fn idempotency_key(&self) -> &str {
        match self {
            Self::CreateTask {
                idempotency_key, ..
            }
            | Self::TransitionTask {
                idempotency_key, ..
            } => idempotency_key,
        }
    }

    /// Request identity carried by this command.
    #[must_use]
    pub fn request_id(&self) -> &str {
        match self {
            Self::CreateTask { request_id, .. } | Self::TransitionTask { request_id, .. } => {
                request_id
            }
        }
    }

    const fn command_identity(&self) -> &'static str {
        match self {
            Self::CreateTask { .. } => CREATE_TASK_COMMAND_IDENTITY,
            Self::TransitionTask { .. } => TRANSITION_TASK_COMMAND_IDENTITY,
        }
    }
}

/// Business-level command failure. Persistence errors are mapped here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskCommandError {
    /// Command failed local validation before any persistence mutation.
    InvalidCommand(String),
    /// Target status is not reachable from the current status.
    InvalidTransition {
        task_id: String,
        from: TaskStatus,
        to: TaskStatus,
    },
    /// The Task does not exist.
    TaskNotFound { task_id: String },
    /// `expected_revision` does not match the stored aggregate revision.
    StaleRevision {
        task_id: String,
        expected: u64,
        actual: u64,
    },
    /// The same idempotency key was reused with a different payload.
    IdempotencyConflict { key: String },
    /// Persistence rejected the command.
    Persistence(String),
    /// The SQLite COMMIT outcome could not be established; fail-closed.
    CommitOutcomeUnknown,
}

impl std::fmt::Display for TaskCommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCommand(message) => write!(formatter, "invalid command: {message}"),
            Self::InvalidTransition { task_id, from, to } => {
                write!(
                    formatter,
                    "invalid transition for {task_id}: {from:?} -> {to:?}"
                )
            }
            Self::TaskNotFound { task_id } => write!(formatter, "task not found: {task_id}"),
            Self::StaleRevision {
                task_id,
                expected,
                actual,
            } => write!(
                formatter,
                "stale revision for {task_id}: expected {expected}, actual {actual}"
            ),
            Self::IdempotencyConflict { key } => {
                write!(formatter, "idempotency key conflict: {key}")
            }
            Self::Persistence(message) => write!(formatter, "persistence failure: {message}"),
            Self::CommitOutcomeUnknown => formatter.write_str("commit outcome unknown"),
        }
    }
}

impl std::error::Error for TaskCommandError {}

/// Successful command outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCommandSuccess {
    pub task: TaskState,
    pub revision: u64,
    pub replayed: bool,
    pub response_json: String,
}

/// Deterministic transition matrix derived from `TaskStatus`.
///
/// `Completed`, `Cancelled` and `Failed` are terminal: they are never
/// reactivated. `Queued` may start or be cancelled/failed; `Running` may move to
/// review, completion, cancellation or failure; `Review` may complete, return to
/// running, be cancelled or fail.
#[must_use]
pub const fn is_valid_transition(from: TaskStatus, to: TaskStatus) -> bool {
    use TaskStatus::{Cancelled, Completed, Failed, Queued, Review, Running};
    matches!(
        (from, to),
        (Queued, Running)
            | (Queued, Cancelled)
            | (Queued, Failed)
            | (Running, Review)
            | (Running, Completed)
            | (Running, Cancelled)
            | (Running, Failed)
            | (Review, Running)
            | (Review, Completed)
            | (Review, Cancelled)
            | (Review, Failed)
    )
}

fn status_wire(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Queued => "queued",
        TaskStatus::Running => "running",
        TaskStatus::Review => "review",
        TaskStatus::Completed => "completed",
        TaskStatus::Cancelled => "cancelled",
        TaskStatus::Failed => "failed",
    }
}

fn provenance_json(provenance: &RuntimeProvenance) -> Result<String, TaskCommandError> {
    serde_json::to_string(provenance)
        .map_err(|error| TaskCommandError::InvalidCommand(format!("provenance: {error}")))
}

/// Persisted command response shape (internal, version-tagged).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TaskResponseV1 {
    schema_version: u32,
    command: String,
    task_id: String,
    status: String,
    revision: u64,
    request_id: String,
    replayed: bool,
}

const RESPONSE_SCHEMA: u32 = 1;

fn validate_origin(origin: CommandOrigin) -> Result<(), TaskCommandError> {
    match origin {
        CommandOrigin::LocalHost | CommandOrigin::ExecutionResult => Ok(()),
    }
}

/// Execution outcome transitions are reserved for the internal result path.
const fn is_execution_outcome_transition(target: TaskStatus) -> bool {
    matches!(target, TaskStatus::Completed | TaskStatus::Failed)
}

fn validate_common(request_id: &str, idempotency_key: &str) -> Result<(), TaskCommandError> {
    if request_id.trim().is_empty() {
        return Err(TaskCommandError::InvalidCommand(
            "request_id must not be empty".to_owned(),
        ));
    }
    if idempotency_key.trim().is_empty() {
        return Err(TaskCommandError::InvalidCommand(
            "idempotency_key must not be empty".to_owned(),
        ));
    }
    Ok(())
}

fn command_request(command: &TaskCommand, payload: Value) -> CommandRequest {
    CommandRequest {
        scope: TASK_COMMAND_SCOPE.to_owned(),
        idempotency_key: command.idempotency_key().to_owned(),
        command_identity: command.command_identity().to_owned(),
        payload,
    }
}

fn build_response_json(
    command: &str,
    task_id: &str,
    status: TaskStatus,
    revision: u64,
    request_id: &str,
) -> Result<String, TaskCommandError> {
    let response = TaskResponseV1 {
        schema_version: RESPONSE_SCHEMA,
        command: command.to_owned(),
        task_id: task_id.to_owned(),
        status: status_wire(status).to_owned(),
        revision,
        request_id: request_id.to_owned(),
        replayed: false,
    };
    serde_json::to_string(&response)
        .map_err(|error| TaskCommandError::InvalidCommand(format!("response: {error}")))
}

/// Recompute the canonical payload fingerprint exactly as the processor would
/// build it, so a stored row can be compared before entering the transaction.
fn payload_fingerprint_fallback(
    _stored_identity: &str,
    command: &TaskCommand,
) -> Result<String, TaskCommandError> {
    let payload = payload_for(command)?;
    Ok(payload_fingerprint(&payload))
}

fn payload_for(command: &TaskCommand) -> Result<Value, TaskCommandError> {
    let provenance_json = match command {
        TaskCommand::CreateTask { provenance, .. }
        | TaskCommand::TransitionTask { provenance, .. } => provenance_json(provenance)?,
    };
    let provenance: Value = serde_json::from_str(&provenance_json)
        .map_err(|error| TaskCommandError::InvalidCommand(format!("provenance: {error}")))?;
    Ok(match command {
        TaskCommand::CreateTask {
            task_id,
            run_id,
            agent_id,
            title,
            ..
        } => json!({
            "command": "create_task",
            "task_id": task_id,
            "run_id": run_id,
            "agent_id": agent_id,
            "title": title,
            "provenance": provenance,
        }),
        TaskCommand::TransitionTask {
            task_id,
            target_status,
            expected_revision,
            ..
        } => json!({
            "command": "transition_task",
            "task_id": task_id,
            "target_status": status_wire(*target_status),
            "expected_revision": expected_revision,
            "provenance": provenance,
        }),
    })
}

fn map_persistence_error(error: &PersistenceError) -> TaskCommandError {
    match error {
        PersistenceError::IdempotencyConflict { key, .. } => {
            TaskCommandError::IdempotencyConflict { key: key.clone() }
        }
        PersistenceError::CommitOutcomeUnknown(_) => TaskCommandError::CommitOutcomeUnknown,
        PersistenceError::StaleAggregateRevision {
            aggregate_id,
            expected,
            actual,
            ..
        } => TaskCommandError::StaleRevision {
            task_id: aggregate_id.clone(),
            expected: *expected,
            actual: *actual,
        },
        other => TaskCommandError::Persistence(other.to_string()),
    }
}

/// Task command processor. Stateless: every call runs inside one Store
/// transaction owned by `Store::execute_idempotent`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TaskCommandProcessor;

impl TaskCommandProcessor {
    /// Validate and execute one Task command.
    pub fn execute(
        &self,
        store: &mut Store,
        command: &TaskCommand,
        now_ms: u64,
    ) -> Result<TaskCommandSuccess, TaskCommandError> {
        match command {
            TaskCommand::CreateTask {
                origin,
                request_id,
                idempotency_key,
                task_id,
                run_id,
                agent_id,
                title,
                provenance,
            } => {
                validate_origin(*origin)?;
                validate_common(request_id, idempotency_key)?;
                let task_id = TaskId::new(task_id.clone())
                    .map_err(|error| TaskCommandError::InvalidCommand(error.to_string()))?;
                if run_id.trim().is_empty() || agent_id.trim().is_empty() {
                    return Err(TaskCommandError::InvalidCommand(
                        "run_id and agent_id must not be empty".to_owned(),
                    ));
                }
                if title.trim().is_empty() {
                    return Err(TaskCommandError::InvalidCommand(
                        "title must not be empty".to_owned(),
                    ));
                }
                self.create_task(
                    store, command, request_id, &task_id, run_id, agent_id, title, provenance,
                    now_ms,
                )
            }
            TaskCommand::TransitionTask {
                origin,
                request_id,
                idempotency_key,
                task_id,
                target_status,
                expected_revision,
                provenance,
            } => {
                validate_origin(*origin)?;
                validate_common(request_id, idempotency_key)?;
                // Execution outcomes may only be committed by the internal
                // execution-result path. A LocalHost caller can start a Task
                // (queued -> running) but cannot fabricate its terminal result.
                if is_execution_outcome_transition(*target_status)
                    && !origin.can_commit_execution_outcome()
                {
                    return Err(TaskCommandError::InvalidCommand(
                        "execution outcome transitions are reserved for the execution result path"
                            .to_owned(),
                    ));
                }
                let task_id = TaskId::new(task_id.clone())
                    .map_err(|error| TaskCommandError::InvalidCommand(error.to_string()))?;
                self.transition_task(
                    store,
                    command,
                    request_id,
                    &task_id,
                    *target_status,
                    *expected_revision,
                    provenance,
                    now_ms,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_task(
        &self,
        store: &mut Store,
        command: &TaskCommand,
        request_id: &str,
        task_id: &TaskId,
        run_id: &str,
        agent_id: &str,
        title: &str,
        provenance: &RuntimeProvenance,
        now_ms: u64,
    ) -> Result<TaskCommandSuccess, TaskCommandError> {
        // Idempotent replay must be able to return the original response even
        // though the Task already exists, so existence is enforced by the
        // aggregate revision precondition (expected 0) inside the transaction.
        if let Some(replay) = self.pending_replay(store, command)? {
            return Ok(replay);
        }
        let provenance_json = provenance_json(provenance)?;
        let payload = json!({
            "command": "create_task",
            "task_id": task_id.as_str(),
            "run_id": run_id,
            "agent_id": agent_id,
            "title": title,
            "provenance": serde_json::from_str::<Value>(&provenance_json)
                .map_err(|error| TaskCommandError::InvalidCommand(error.to_string()))?,
        });
        let request = command_request(command, payload);
        // Initial aggregate revision is 0 (no prior mutations), matching
        // `aggregate_revisions` semantics: bump expects the current value.
        let plan = MutationPlan::new()
            .bump_aggregate_revision(TASK_AGGREGATE_TYPE, task_id.as_str(), 0, now_ms)
            .upsert_task_state(TaskStateDraft {
                task_id: task_id.as_str().to_owned(),
                run_id: run_id.to_owned(),
                agent_id: agent_id.to_owned(),
                title: title.to_owned(),
                status: status_wire(TaskStatus::Queued).to_owned(),
                provenance_json: provenance_json.clone(),
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            })
            .append_event(
                EventDraft::new(
                    TASK_AGGREGATE_TYPE,
                    task_id.as_str(),
                    TASK_CREATED_EVENT,
                    TASK_EVENT_SCHEMA_VERSION,
                    json!({
                        "task_id": task_id.as_str(),
                        "run_id": run_id,
                        "agent_id": agent_id,
                        "title": title,
                        "status": status_wire(TaskStatus::Queued),
                        "revision": 1,
                    })
                    .to_string(),
                    provenance_json,
                    now_ms,
                ),
            );

        let response_json = build_response_json(
            "create_task",
            task_id.as_str(),
            TaskStatus::Queued,
            1,
            request_id,
        )?;
        let idempotent = IdempotentCommand {
            request,
            response_json,
            plan,
        };
        let outcome = store
            .execute_idempotent(&idempotent, now_ms)
            .map_err(|error| map_persistence_error(&error))?;
        self.finish(store, task_id, outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn transition_task(
        &self,
        store: &mut Store,
        command: &TaskCommand,
        request_id: &str,
        task_id: &TaskId,
        target_status: TaskStatus,
        expected_revision: u64,
        provenance: &RuntimeProvenance,
        now_ms: u64,
    ) -> Result<TaskCommandSuccess, TaskCommandError> {
        // Idempotent replay must be answered before any domain validation, so
        // a repeated command returns the persisted response even though the
        // state has already moved on. The authoritative re-check still happens
        // inside `execute_idempotent`.
        if let Some(replay) = self.pending_replay(store, command)? {
            return Ok(replay);
        }
        let current = store
            .task_state(task_id.as_str())
            .map_err(|error| map_persistence_error(&error))?
            .ok_or_else(|| TaskCommandError::TaskNotFound {
                task_id: task_id.as_str().to_owned(),
            })?;
        let from = parse_status(&current.status)?;
        // Validation happens before any mutation plan is built.
        if !is_valid_transition(from, target_status) {
            return Err(TaskCommandError::InvalidTransition {
                task_id: task_id.as_str().to_owned(),
                from,
                to: target_status,
            });
        }
        if current.revision != expected_revision {
            return Err(TaskCommandError::StaleRevision {
                task_id: task_id.as_str().to_owned(),
                expected: expected_revision,
                actual: current.revision,
            });
        }
        let provenance_json = provenance_json(provenance)?;
        let next_revision = expected_revision.saturating_add(1);
        let payload = json!({
            "command": "transition_task",
            "task_id": task_id.as_str(),
            "target_status": status_wire(target_status),
            "expected_revision": expected_revision,
            "provenance": serde_json::from_str::<Value>(&provenance_json)
                .map_err(|error| TaskCommandError::InvalidCommand(error.to_string()))?,
        });
        let request = command_request(command, payload);
        let mut plan = MutationPlan::new()
            .bump_aggregate_revision(
                TASK_AGGREGATE_TYPE,
                task_id.as_str(),
                expected_revision,
                now_ms,
            )
            .upsert_task_state(TaskStateDraft {
                task_id: current.task_id.clone(),
                run_id: current.run_id.clone(),
                agent_id: current.agent_id.clone(),
                title: current.title.clone(),
                status: status_wire(target_status).to_owned(),
                provenance_json: provenance_json.clone(),
                created_at_ms: current.created_at_ms,
                updated_at_ms: now_ms.max(current.updated_at_ms),
            })
            .append_event(
                EventDraft::new(
                    TASK_AGGREGATE_TYPE,
                    task_id.as_str(),
                    TASK_TRANSITIONED_EVENT,
                    TASK_EVENT_SCHEMA_VERSION,
                    json!({
                        "task_id": task_id.as_str(),
                        "from": status_wire(from),
                        "to": status_wire(target_status),
                        "revision": next_revision,
                    })
                    .to_string(),
                    provenance_json.clone(),
                    now_ms,
                ),
            );
        // A Task becomes executable exactly at Queued -> Running. The intent is
        // appended to the same plan, so it commits atomically with the state
        // change; no execution happens in this phase.
        if target_status == TaskStatus::Running && from == TaskStatus::Queued {
            plan = plan.append_event(
                EventDraft::new(
                    TASK_AGGREGATE_TYPE,
                    task_id.as_str(),
                    TASK_EXECUTION_REQUESTED_EVENT,
                    TASK_EVENT_SCHEMA_VERSION,
                    json!({
                        "task_id": task_id.as_str(),
                        "run_id": current.run_id,
                        "agent_id": current.agent_id,
                        "revision": next_revision,
                        "from": status_wire(from),
                        "to": status_wire(target_status),
                    })
                    .to_string(),
                    provenance_json,
                    now_ms,
                )
                .with_outbox(TASK_EXECUTION_DESTINATION),
            );
        }

        let response_json = build_response_json(
            "transition_task",
            task_id.as_str(),
            target_status,
            next_revision,
            request_id,
        )?;
        let idempotent = IdempotentCommand {
            request,
            response_json,
            plan,
        };
        let outcome = store
            .execute_idempotent(&idempotent, now_ms)
            .map_err(|error| map_persistence_error(&error))?;
        self.finish(store, task_id, outcome)
    }

    /// Read back the persisted result of an already-committed command by its
    /// stable id. Uses only the existing `command_idempotency` record.
    #[allow(clippy::unnecessary_wraps)]
    pub fn recover(
        &self,
        store: &Store,
        id: &crate::core_loop::CommandId,
    ) -> Result<Option<TaskCommandSuccess>, TaskCommandError> {
        let Some(record) = store
            .lookup_idempotency(id.scope(), id.idempotency_key())
            .map_err(|error| map_persistence_error(&error))?
        else {
            return Ok(None);
        };
        let decoded: TaskResponseV1 = serde_json::from_str(&record.response_json)
            .map_err(|error| TaskCommandError::Persistence(format!("response decode: {error}")))?;
        if decoded.schema_version != RESPONSE_SCHEMA {
            return Err(TaskCommandError::Persistence(format!(
                "response schema version {} unsupported",
                decoded.schema_version
            )));
        }
        let task = store
            .task_state(&decoded.task_id)
            .map_err(|error| map_persistence_error(&error))?
            .ok_or_else(|| TaskCommandError::TaskNotFound {
                task_id: decoded.task_id.clone(),
            })?;
        Ok(Some(TaskCommandSuccess {
            task,
            revision: decoded.revision,
            replayed: true,
            response_json: record.response_json,
        }))
    }

    /// Return the persisted response of an already-committed command, if the
    /// same idempotency scope/key was seen before. This only reports stored
    /// state; the authoritative conflict check stays in `execute_idempotent`.
    fn pending_replay(
        &self,
        store: &Store,
        command: &TaskCommand,
    ) -> Result<Option<TaskCommandSuccess>, TaskCommandError> {
        let Some(key) = Some(command.idempotency_key()) else {
            return Ok(None);
        };
        let Some(record) = store
            .lookup_idempotency(super::task_command::TASK_COMMAND_SCOPE, key)
            .map_err(|error| map_persistence_error(&error))?
        else {
            return Ok(None);
        };
        // A stored key with a different command identity or payload fingerprint
        // is a conflict, not a replay. `execute_idempotent` performs the same
        // authoritative check inside the transaction.
        let current_fingerprint = payload_fingerprint_fallback(&record.command_identity, command)?;
        if record.command_identity != command.command_identity()
            || record.request_fingerprint != current_fingerprint
        {
            return Err(TaskCommandError::IdempotencyConflict {
                key: key.to_owned(),
            });
        }
        let decoded: TaskResponseV1 = serde_json::from_str(&record.response_json)
            .map_err(|error| TaskCommandError::Persistence(format!("response decode: {error}")))?;
        if decoded.schema_version != RESPONSE_SCHEMA {
            return Err(TaskCommandError::Persistence(format!(
                "response schema version {} unsupported",
                decoded.schema_version
            )));
        }
        let task = store
            .task_state(&decoded.task_id)
            .map_err(|error| map_persistence_error(&error))?
            .ok_or_else(|| TaskCommandError::TaskNotFound {
                task_id: decoded.task_id.clone(),
            })?;
        Ok(Some(TaskCommandSuccess {
            task,
            revision: decoded.revision,
            replayed: true,
            response_json: record.response_json,
        }))
    }

    fn finish(
        &self,
        store: &Store,
        task_id: &TaskId,
        outcome: CommandOutcome,
    ) -> Result<TaskCommandSuccess, TaskCommandError> {
        // Decode the persisted response in a version-aware way.
        let decoded: TaskResponseV1 = serde_json::from_str(&outcome.response_json)
            .map_err(|error| TaskCommandError::Persistence(format!("response decode: {error}")))?;
        if decoded.schema_version != RESPONSE_SCHEMA {
            return Err(TaskCommandError::Persistence(format!(
                "response schema version {} unsupported",
                decoded.schema_version
            )));
        }
        if decoded.task_id != task_id.as_str() {
            return Err(TaskCommandError::Persistence(
                "response task id mismatch".to_owned(),
            ));
        }
        let task = store
            .task_state(task_id.as_str())
            .map_err(|error| map_persistence_error(&error))?
            .ok_or_else(|| TaskCommandError::TaskNotFound {
                task_id: task_id.as_str().to_owned(),
            })?;
        // `committed_revision` is the system revision; the Task aggregate
        // revision is authoritative in `aggregate_revisions` and is what the
        // caller must present on the next transition.
        Ok(TaskCommandSuccess {
            revision: task.revision,
            replayed: outcome.replayed,
            response_json: outcome.response_json,
            task,
        })
    }
}

fn parse_status(value: &str) -> Result<TaskStatus, TaskCommandError> {
    match value {
        "queued" => Ok(TaskStatus::Queued),
        "running" => Ok(TaskStatus::Running),
        "review" => Ok(TaskStatus::Review),
        "completed" => Ok(TaskStatus::Completed),
        "cancelled" => Ok(TaskStatus::Cancelled),
        "failed" => Ok(TaskStatus::Failed),
        other => Err(TaskCommandError::Persistence(format!(
            "unknown persisted status: {other}"
        ))),
    }
}

/// Canonical payload fingerprint of a command payload (diagnostics only).
#[must_use]
#[allow(dead_code)]
pub fn fingerprint(payload: &Value) -> String {
    payload_fingerprint(payload)
}
