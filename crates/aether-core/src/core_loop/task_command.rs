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
/// Stable command identity for DeleteTask.
pub const DELETE_TASK_COMMAND_IDENTITY: &str = "aether.task.delete/v1";
/// Idempotency scope for Task commands.
pub const TASK_COMMAND_SCOPE: &str = "aether.task";
/// Domain event type emitted on creation.
pub const TASK_CREATED_EVENT: &str = "task.created";
/// Domain event type emitted on a successful transition.
pub const TASK_TRANSITIONED_EVENT: &str = "task.transitioned";
/// Domain event type emitted when a Task and its exclusive data are removed.
pub const TASK_DELETED_EVENT: &str = "task.deleted";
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
    /// BATCH-2: the internal agent-run path. Allowed to commit a Task outcome
    /// because for an Agent-backed Task the AgentRun *is* the execution.
    ///
    /// The verifier gate is unchanged and still applies: the Runtime only reaches
    /// here for an attempt the verifier accepted, and `settle_task_from_agent_run`
    /// refuses once the Task is already terminal. As with `ExecutionResult`, this
    /// is a crate-internal marker, not an external permission.
    AgentRun,
}

impl CommandOrigin {
    const fn can_commit_execution_outcome(self) -> bool {
        matches!(self, Self::ExecutionResult | Self::AgentRun)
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
        /// The user's free-text description; empty when none was given (P1-3A-12).
        description: String,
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
    /// Remove a terminal Task and everything that belongs exclusively to it.
    ///
    /// Only reachable through `CoreTaskApi::delete_task`, which proves the agent
    /// slot is free before submitting: the worker-safety check is not something
    /// this command can perform, because the slot lives in the runtime loop.
    DeleteTask {
        origin: CommandOrigin,
        request_id: String,
        idempotency_key: String,
        task_id: String,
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
            }
            | Self::DeleteTask {
                idempotency_key, ..
            } => idempotency_key,
        }
    }

    /// Request identity carried by this command.
    #[must_use]
    pub fn request_id(&self) -> &str {
        match self {
            Self::CreateTask { request_id, .. }
            | Self::TransitionTask { request_id, .. }
            | Self::DeleteTask { request_id, .. } => request_id,
        }
    }

    const fn command_identity(&self) -> &'static str {
        match self {
            Self::CreateTask { .. } => CREATE_TASK_COMMAND_IDENTITY,
            Self::TransitionTask { .. } => TRANSITION_TASK_COMMAND_IDENTITY,
            Self::DeleteTask { .. } => DELETE_TASK_COMMAND_IDENTITY,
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
/// Version of the delete-specific response envelope.
const DELETE_RESPONSE_SCHEMA: u32 = 1;

/// Response shape persisted for a DeleteTask command.
///
/// # Why this is not `TaskResponseV1`
///
/// `TaskResponseV1` carries only scalars a reader can re-derive from the row it
/// names, and it assumes the row still exists. A delete removes the row, so:
///
///  * the result has to carry the last known state itself, because there is
///    nothing left to read back;
///  * and it has to carry what was removed, because that is the only record of the
///    work besides the journal.
///
/// Widening `TaskResponseV1` would change a shared type for one command's benefit;
/// adding this one leaves every existing reader untouched. The two are told apart
/// by `command`, which is why a delete response can never be mistaken for a create
/// or transition response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DeleteResponseV1 {
    schema_version: u32,
    /// The command identity, checked against the stored idempotency row.
    command: String,
    task_id: String,
    /// The Task's status immediately before deletion.
    status: String,
    /// The Task's revision immediately before deletion.
    revision: u64,
    request_id: String,
    replayed: bool,
    /// The last known state of the row that was removed.
    snapshot: TaskSnapshotV1,
    /// What the cascade removed and what it queued for cleanup.
    report: TaskDeleteReportV1,
}

/// The `TaskState` fields, flattened for JSON so a restore needs no schema database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TaskSnapshotV1 {
    task_id: String,
    run_id: String,
    agent_id: String,
    title: String,
    description: String,
    status: String,
    provenance_json: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    revision: u64,
}

impl TaskSnapshotV1 {
    fn of(state: &TaskState) -> Self {
        Self {
            task_id: state.task_id.clone(),
            run_id: state.run_id.clone(),
            agent_id: state.agent_id.clone(),
            title: state.title.clone(),
            description: state.description.clone(),
            status: state.status.clone(),
            provenance_json: state.provenance_json.clone(),
            created_at_ms: state.created_at_ms,
            updated_at_ms: state.updated_at_ms,
            revision: state.revision,
        }
    }

    fn into_state(self) -> TaskState {
        TaskState {
            task_id: self.task_id,
            run_id: self.run_id,
            agent_id: self.agent_id,
            title: self.title,
            description: self.description,
            status: self.status,
            provenance_json: self.provenance_json,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            revision: self.revision,
        }
    }
}

/// The delete counters, flattened for JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TaskDeleteReportV1 {
    deleted_runs: usize,
    deleted_results: usize,
    deleted_recoveries: usize,
    deleted_messages: usize,
    deleted_artifacts: usize,
    queued_cleanups: usize,
}

fn validate_origin(origin: CommandOrigin) -> Result<(), TaskCommandError> {
    match origin {
        CommandOrigin::LocalHost | CommandOrigin::ExecutionResult | CommandOrigin::AgentRun => {
            Ok(())
        }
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

/// Whether a stored row is a DeleteTask response at all, regardless of whether it
/// belongs to `id`.
///
/// This is the router, not the check. It answers only "which decoder does this row
/// need", so that a delete response whose `request_id` does not match is reported as
/// a request-id mismatch by `recover_delete` rather than falling through to the
/// `TaskResponseV1` path and surfacing as an unrelated `TaskNotFound`.
///
/// The identity compared here is the stored one, so a row can never be routed into
/// the delete path by anything the caller supplies.
fn is_delete_response(record: &crate::core_loop::persistence::IdempotencyRecord) -> bool {
    if record.command_identity != DELETE_TASK_COMMAND_IDENTITY {
        return false;
    }
    serde_json::from_str::<DeleteResponseV1>(&record.response_json)
        .is_ok_and(|decoded| decoded.command == DELETE_TASK_COMMAND_IDENTITY)
}

/// Decode a stored DeleteTask response, refusing anything else.
///
/// The version is checked explicitly rather than defaulted: a stored response this
/// build cannot read is an error the caller must see, not something to fall back
/// from silently. `command` is checked too, so a create or transition response
/// stored under the same key can never be mistaken for a delete.
fn decode_delete_response(raw: &str) -> Result<DeleteResponseV1, TaskCommandError> {
    let decoded: DeleteResponseV1 = serde_json::from_str(raw)
        .map_err(|error| TaskCommandError::Persistence(format!("delete response decode: {error}")))?;
    if decoded.schema_version != DELETE_RESPONSE_SCHEMA {
        return Err(TaskCommandError::Persistence(format!(
            "delete response schema version {} unsupported",
            decoded.schema_version
        )));
    }
    if decoded.command != DELETE_TASK_COMMAND_IDENTITY {
        return Err(TaskCommandError::Persistence(format!(
            "stored response is {:?}, not a delete response",
            decoded.command
        )));
    }
    Ok(decoded)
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
        | TaskCommand::TransitionTask { provenance, .. }
        | TaskCommand::DeleteTask { provenance, .. } => provenance_json(provenance)?,
    };
    let provenance: Value = serde_json::from_str(&provenance_json)
        .map_err(|error| TaskCommandError::InvalidCommand(format!("provenance: {error}")))?;
    Ok(match command {
        TaskCommand::CreateTask {
            task_id,
            run_id,
            agent_id,
            title,
            description,
            ..
        } => json!({
            "command": "create_task",
            "task_id": task_id,
            "run_id": run_id,
            "agent_id": agent_id,
            "title": title,
            "description": description,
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
        TaskCommand::DeleteTask {
            task_id,
            expected_revision,
            ..
        } => json!({
            "command": "delete_task",
            "task_id": task_id,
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
                description,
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
                    store,
                    command,
                    request_id,
                    &task_id,
                    run_id,
                    agent_id,
                    title,
                    description,
                    provenance,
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
            TaskCommand::DeleteTask {
                origin,
                request_id,
                idempotency_key,
                task_id,
                expected_revision,
                provenance,
            } => {
                validate_origin(*origin)?;
                validate_common(request_id, idempotency_key)?;
                let task_id = TaskId::new(task_id.clone())
                    .map_err(|error| TaskCommandError::InvalidCommand(error.to_string()))?;
                self.delete_task(
                    store,
                    command,
                    request_id,
                    &task_id,
                    *expected_revision,
                    provenance,
                    now_ms,
                )
            }
        }
    }

    /// Execute a DeleteTask command.
    ///
    /// The command carries no agent-slot evidence: that check happens in
    /// `CoreTaskApi::delete_task`, which is the only layer that can ask the runtime
    /// loop. By the time this runs the caller has proven no attempt holds the run,
    /// and this method re-validates everything still visible in the database --
    /// existence, terminal status, and revision.
    ///
    /// # Why this does not use `pending_replay`
    ///
    /// `pending_replay` decodes `TaskResponseV1` and then reads the Task row back.
    /// A delete removes that row, so the read would fail with `TaskNotFound` even
    /// for a perfectly valid replay. This method therefore does its own replay: it
    /// looks up the same idempotency row, verifies the same command identity and
    /// payload fingerprint the shared path verifies, and decodes the delete
    /// response instead.
    ///
    /// The returned `TaskCommandSuccess.task` is the **pre-delete snapshot**: the
    /// last known state of a row that no longer exists. Callers must not treat it
    /// as a live Task.
    #[allow(clippy::too_many_arguments)]
    fn delete_task(
        &self,
        store: &mut Store,
        command: &TaskCommand,
        request_id: &str,
        task_id: &TaskId,
        expected_revision: u64,
        provenance: &RuntimeProvenance,
        now_ms: u64,
    ) -> Result<TaskCommandSuccess, TaskCommandError> {
        let _ = provenance;
        let payload = payload_for(command)?;
        let request = command_request(command, payload);

        // --- Replay, by the delete's own rules ------------------------------
        //
        // The stored row is verified exactly as the shared path verifies it: the
        // command identity and payload fingerprint must match, so a different
        // command reusing this key is a conflict rather than a replay.
        if let Some(record) = store
            .lookup_idempotency(&request.scope, &request.idempotency_key)
            .map_err(|error| map_persistence_error(&error))?
        {
            let fingerprint = payload_fingerprint(&request.payload);
            if record.command_identity != request.command_identity
                || record.request_fingerprint != fingerprint
            {
                return Err(TaskCommandError::IdempotencyConflict {
                    key: request.idempotency_key.clone(),
                });
            }
            if record.status != "committed" {
                return Err(TaskCommandError::Persistence(format!(
                    "idempotency row for {:?} is {}",
                    request.idempotency_key, record.status
                )));
            }
            // Same verification the recovery path performs, so a replay and a
            // recovery can never accept different things.
            return self.recover_delete(&record, request_id, Some(task_id.as_str()));
        }

        // --- First execution --------------------------------------------------
        //
        // The snapshot is read before the cascade, so the success result describes
        // exactly the row that is about to go rather than something reconstructed
        // afterwards.
        let mut snapshot = store
            .task_state(task_id.as_str())
            .map_err(|error| map_persistence_error(&error))?
            .ok_or_else(|| TaskCommandError::TaskNotFound {
                task_id: task_id.as_str().to_owned(),
            })?;
        snapshot.revision = expected_revision;

        // Why this is checked here as well as inside the cascade:
        //
        // The cascade has to repeat these two checks, because it is the only thing
        // that can see the row inside its own transaction. But it can only report
        // them as a `PersistenceError`, which the shared mapping turns into a
        // generic persistence failure -- and the transport answers that with 500.
        // "You asked to delete a Task that is still running" is a client mistake,
        // not a server fault, so the refusal has to be raised here where the typed
        // command error is still available.
        //
        // A `changed` verdict from either check here does not weaken the cascade:
        // it re-reads both values in its own transaction and refuses again if the
        // world moved between the two reads.
        let from = parse_status(&snapshot.status)?;
        // BATCH-3 (R1): a Task may also be deleted while still `queued`, provided
        // it owns no AgentRun that is actually executing.
        //
        // A `queued` Task with a `created` run is the "asked for it, never
        // submitted it" shape: nothing is running, nothing will run unless
        // somebody submits, and refusing the delete stranded the row forever.
        // A `queued` Task with a `running`/`verifying`/`paused` run is *not*
        // deletable -- that would be a delete used to skip cancellation.
        //
        // `running` Tasks stay undeletable for the same reason as before: the
        // executor owns the row, and the delete must be reached through cancel.
        let deletable = if matches!(
            from,
            TaskStatus::Completed | TaskStatus::Cancelled | TaskStatus::Failed
        ) {
            true
        } else if from == TaskStatus::Queued {
            // BATCH-3 (R1): "executing" excludes `created`. A run that was created
            // but never submitted is waiting for a client, not for the executor --
            // it holds no worker slot and will never run on its own. Treating it
            // as active stranded the Task forever.
            //
            // `planning`/`ready`/`running`/`verifying`/`paused` DO count: those
            // have been handed to the scheduler or are in the worker now, and
            // deleting under them would be deleting to skip cancellation.
            match store.agent_runs_for_task(task_id.as_str()) {
                Ok(runs) => !runs
                    .iter()
                    .any(|run| !run.status.is_terminal() && run.status.as_str() != "created"),
                Err(error) => return Err(map_persistence_error(&error)),
            }
        } else {
            false
        };
        if !deletable {
            return Err(TaskCommandError::InvalidTransition {
                task_id: task_id.as_str().to_owned(),
                from,
                // A delete has no target status; the terminal state the Task would
                // have needed to reach is the closest honest answer.
                to: TaskStatus::Cancelled,
            });
        }
        let stored_revision = store
            .aggregate_revision(TASK_AGGREGATE_TYPE, task_id.as_str())
            .map_err(|error| map_persistence_error(&error))?;
        if stored_revision != expected_revision {
            return Err(TaskCommandError::StaleRevision {
                task_id: task_id.as_str().to_owned(),
                expected: expected_revision,
                actual: stored_revision,
            });
        }

        let outcome = crate::core_loop::persistence::sqlite::execute_delete_task(
            store,
            &request,
            task_id.as_str(),
            &snapshot,
            request_id,
            expected_revision,
            now_ms,
        )
        .map_err(|error| map_persistence_error(&error))?;

        // `execute_delete_task` stores the response it will replay, so this decodes
        // that one rather than building a second, potentially different, response.
        let decoded = decode_delete_response(&outcome.response_json)?;
        Ok(TaskCommandSuccess {
            task: decoded.snapshot.into_state(),
            revision: decoded.revision,
            replayed: outcome.replayed,
            response_json: outcome.response_json,
        })
    }

    /// Read back a stored DeleteTask response.
    ///
    /// Used by both the replay path in [`Self::delete_task`] and by
    /// [`Self::recover`], so the two can never disagree about what a stored delete
    /// looks like.
    ///
    /// Three things are checked before the snapshot is handed back, none of them
    /// optional:
    ///
    ///  * `expected_request_id` must equal the stored `request_id` exactly -- an
    ///    empty or different value is a different command, not a replay;
    ///  * `expected_task_id`, when supplied, must equal the stored `task_id`;
    ///  * the envelope's `task_id`/`status`/`revision` must agree with the
    ///    snapshot it carries, because a response whose halves disagree describes no
    ///    Task at all and must not be returned as if it did.
    fn recover_delete(
        &self,
        record: &crate::core_loop::persistence::IdempotencyRecord,
        expected_request_id: &str,
        expected_task_id: Option<&str>,
    ) -> Result<TaskCommandSuccess, TaskCommandError> {
        let decoded = decode_delete_response(&record.response_json)?;

        // The stored request id is the only thing tying the response to the
        // command that produced it, so it is compared exactly. `decode_delete_response`
        // has already refused an unsupported version and a foreign command identity.
        if decoded.request_id != expected_request_id {
            return Err(TaskCommandError::Persistence(format!(
                "delete response belongs to request {:?}, not {:?}",
                decoded.request_id, expected_request_id
            )));
        }

        if let Some(expected) = expected_task_id {
            if decoded.task_id != expected {
                return Err(TaskCommandError::Persistence(format!(
                    "delete response names task {} but the caller asked for {expected}",
                    decoded.task_id
                )));
            }
        }

        // The envelope and the snapshot are written from the same row, so they must
        // agree. A mismatch means the stored response was assembled wrong (or
        // tampered with), and returning either half would misreport the deleted Task.
        if decoded.snapshot.task_id != decoded.task_id {
            return Err(TaskCommandError::Persistence(format!(
                "delete response is internally inconsistent: envelope task_id {} vs snapshot {}",
                decoded.task_id, decoded.snapshot.task_id
            )));
        }
        if decoded.snapshot.status != decoded.status {
            return Err(TaskCommandError::Persistence(format!(
                "delete response is internally inconsistent: envelope status {} vs snapshot {}",
                decoded.status, decoded.snapshot.status
            )));
        }
        if decoded.snapshot.revision != decoded.revision {
            return Err(TaskCommandError::Persistence(format!(
                "delete response is internally inconsistent: envelope revision {} vs snapshot {}",
                decoded.revision, decoded.snapshot.revision
            )));
        }

        Ok(TaskCommandSuccess {
            task: decoded.snapshot.into_state(),
            revision: decoded.revision,
            replayed: true,
            response_json: record.response_json.clone(),
        })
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
        description: &str,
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
            // P1-3A-12: must match `payload_for` exactly. The stored idempotency
            // fingerprint is computed from THIS payload, while a replay compares
            // against `payload_for`'s reconstruction -- if the two disagree, an
            // identical retry is rejected as a conflict instead of replayed.
            "description": description,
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
                description: description.to_owned(),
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
                description: current.description.clone(),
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

        // A DeleteTask response is a different shape from `TaskResponseV1`: it
        // carries the snapshot itself, because the row it describes is gone. The
        // two are distinguished by the stored `command` identity, which is the same
        // value `CommandId` cannot give us -- `CommandId::of` always uses the Task
        // scope, so the identity has to come from the stored record.
        //
        // Routing on identity means every delete response is decided by
        // `recover_delete`, including the ones that turn out not to belong to this
        // caller: a request-id mismatch is reported as exactly that, instead of
        // falling through and surfacing as a confusing `TaskNotFound`.
        if is_delete_response(&record) {
            return Ok(Some(self.recover_delete(&record, id.request_id(), None)?));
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
