//! P2.4 read-only Core query surface.
//!
//! These are the only query entry points the runtime and host may use. They
//! execute on the caller's thread against the Core's single Store connection and
//! never mutate business state.

use std::fmt;

use crate::core_loop::{TaskEventPage, TaskPage, TaskPageQuery, TaskQueryItem};

/// P1-2E-B2-6: the recovery projection of one AgentRun.
///
/// These are the columns a reader needs to tell "this run finished" from
/// "this run is waiting for a person". They live beside the domain `AgentRun`
/// rather than inside it: the domain type models the lifecycle, and nothing in
/// the lifecycle depends on the recovery marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunRecoverySnapshot {
    pub agent_run_id: String,
    /// The stored marker: `outcome_unknown`, `retry_authorized`, or `None`.
    pub recovery_state: Option<String>,
    /// The attempt this run currently names, if any.
    pub attempt_id: Option<String>,
}

/// P1-2E-B2-7: one recorded recovery decision, as the history reader sees it.
///
/// Mirrors the `agent_run_recovery` row one-for-one. `evidence_json` is passed
/// through untouched: the Core does not interpret it, and neither should any
/// consumer treat its contents as verified fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryDecisionSnapshot {
    pub recovery_id: String,
    pub attempt_id: Option<String>,
    pub from_status: String,
    pub to_status: String,
    /// `automatic` or `human`.
    pub actor: String,
    pub decision: String,
    pub reason: String,
    /// Raw evidence JSON, if the decision recorded any.
    pub evidence_json: Option<String>,
    /// The stored operator string. Never a user identity: see
    /// [`crate::core_loop::agent_run_recovery::LOCAL_OPERATOR`].
    pub operator: String,
    pub from_revision: u64,
    pub decided_at_ms: u64,
}

/// P1-2E-B2-7: the read-only decision history of one AgentRun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunRecoveryHistorySnapshot {
    pub agent_run_id: String,
    pub task_id: String,
    /// Newest first, at most `RECOVERY_HISTORY_LIMIT` entries. May be empty: a
    /// run under recovery can legitimately have no decision recorded yet.
    pub decisions: Vec<RecoveryDecisionSnapshot>,
    /// True when the read returned exactly the cap, so the caller must not
    /// present the list as complete.
    pub truncated: bool,
}

/// P1-3A-3-B2: one delivered AgentResult, as read for an API caller.
///
/// Mirrors the persisted record one field at a time so a reader can verify the
/// digest itself. `model_id` is `None` whenever `executor_kind` is
/// `deterministic`: a deterministic delivery must never be able to look like a
/// model's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResultSnapshot {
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
    pub content_digest: String,
    /// `verified`, `unverified` or `rejected`.
    pub verification: String,
    /// `deterministic` or `llm`.
    pub executor_kind: String,
    pub model_id: Option<String>,
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub schema_version: u32,
}

/// Read-only runtime query request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryRequest {
    /// Fetch one Task by id.
    Task { task_id: String },
    /// Fetch one page of Tasks.
    Tasks { query: TaskPageQuery },
    /// Fetch a consistent Core Snapshot.
    Snapshot { page_size: Option<u32> },
    /// Fetch the persisted event history of one Task.
    TaskEvents { task_id: String, limit: Option<u32> },
    /// P1-2C: fetch one AgentRun by id.
    AgentRun { agent_run_id: String },
    /// P1-2C: fetch every AgentRun of one Task, oldest first.
    AgentRunsForTask { task_id: String },
    /// P1-8-3: fetch every AgentRun attached to one conversation, oldest first.
    ///
    /// The conversation is the only thing that ties several Tasks together, and
    /// `task_state` carries no conversation column, so this is the one query that
    /// answers "which runs belong to this chat". A conversation delete needs it in
    /// order to check every related worker slot rather than a single one.
    AgentRunsForConversation { conversation_id: String },
    /// P1-2C: fetch every AgentRun in one status, oldest first.
    AgentRunsByStatus { status: aether_agent::AgentRunStatus },
    /// P1-2E-B2-4B: is this AgentRun currently held by the execution worker?
    ///
    /// The answer lives in the runtime loop's in-memory single-flight slot, not
    /// in the database, so a human recovery decision cannot infer it from a
    /// revision alone.
    AgentRunInFlight { agent_run_id: String },
    /// P1-2E-B2-6: the recovery columns of one AgentRun.
    ///
    /// The domain `AgentRun` type deliberately does not carry `recovery_state`
    /// or `attempt_id`, so a reader that needs to show whether a run is waiting
    /// for a human asks for them here instead of widening the domain model.
    AgentRunRecovery { agent_run_id: String },
    /// P1-2E-B2-7: the recorded recovery decisions of one AgentRun, newest first.
    ///
    /// Read-only. Serving this never writes an audit row and never changes run
    /// state.
    AgentRunRecoveryHistory { agent_run_id: String },
    /// P1-3A-3-B2: the delivered AgentResult of one AgentRun, if one exists.
    ///
    /// Read-only. The selection order (verified first, then newest) lives in the
    /// store's own query, so serving this cannot disagree with the persisted
    /// ordering.
    AgentRunResult { agent_run_id: String },
    /// P1-5: every conversation, most recently touched first.
    Conversations { limit: Option<u32> },
    /// P1-5: one conversation, or `None`.
    Conversation { conversation_id: String },
    /// P1-5: the messages of one conversation, oldest first.
    Messages { conversation_id: String },
    /// P1-5: one artifact's metadata, or `None`.
    Artifact { artifact_id: String },
    /// P1-5: the storage key of one artifact.
    ///
    /// Kept separate from `Artifact` because the key is the one thing that must
    /// never leave the process: the API view deliberately omits it, and only the
    /// Host's download path asks for it here.
    ArtifactStorageKey { artifact_id: String },
    /// P1-5C: every artifact delivered into one conversation, oldest first.
    ///
    /// Artifacts hang off the message they were delivered with, and messages
    /// hang off a conversation, so this answers "which files belong to this
    /// chat" without a second round trip per message. Read-only: serving it never
    /// writes and never touches the artifact store.
    ArtifactsForConversation { conversation_id: String },
}

/// Typed result of a read-only runtime query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryResponse {
    Task(TaskQueryItem),
    Tasks(TaskPage),
    Snapshot(TaskPage),
    TaskEvents(TaskEventPage),
    /// P1-2C: one AgentRun, or `None` when it does not exist.
    AgentRun(Option<aether_agent::AgentRun>),
    /// P1-2C: every AgentRun of one Task, oldest first.
    AgentRuns(Vec<aether_agent::AgentRun>),
    /// P1-2E-B2-4B: whether the worker currently holds that AgentRun.
    AgentRunInFlight(bool),
    /// P1-2E-B2-6: the recovery columns of one AgentRun.
    ///
    /// `None` when the run does not exist. `recovery_state` is the stored
    /// marker (for example `outcome_unknown`); `attempt_id` is the attempt the
    /// run currently names, if any.
    AgentRunRecovery(Option<AgentRunRecoverySnapshot>),
    /// P1-2E-B2-7: the recorded recovery decisions of one AgentRun.
    ///
    /// `None` when the run does not exist. An existing run with no decisions
    /// yields `Some` with an empty `decisions` list.
    AgentRunRecoveryHistory(Option<AgentRunRecoveryHistorySnapshot>),
    /// P1-3A-3-B2: the AgentRun's delivered result.
    ///
    /// `None` when nothing has been delivered for that run yet -- which is a
    /// normal state (a run that failed, or one that completed before results
    /// existed), not an error. Callers translate it into 404.
    AgentRunResult(Option<AgentResultSnapshot>),
    /// P1-5: conversations, newest activity first.
    Conversations(Vec<crate::core_loop::conversation::Conversation>),
    /// P1-5: one conversation, or `None` when it does not exist.
    Conversation(Option<crate::core_loop::conversation::Conversation>),
    /// P1-5: the messages of one conversation, oldest first.
    ///
    /// An unknown conversation yields an empty list rather than an error: "this
    /// chat has no messages" and "this chat does not exist" are told apart by
    /// asking for the conversation itself.
    Messages(Vec<crate::core_loop::conversation::Message>),
    /// P1-5: one artifact's metadata, or `None`.
    Artifact(Option<crate::core_loop::conversation::Artifact>),
    /// P1-5: one artifact's storage key, or `None` when it does not exist.
    ArtifactStorageKey(Option<String>),
    /// P1-5C: artifacts of one conversation, oldest first.
    ///
    /// An unknown conversation yields an empty list rather than an error, for the
    /// same reason `Messages` does: the caller tells the two cases apart by
    /// asking for the conversation itself.
    Artifacts(Vec<crate::core_loop::conversation::Artifact>),
}

use crate::persistent_core::PersistentCore;

/// Typed failure of a read-only Core query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryError {
    /// The Core is shutting down or quarantined and refuses queries.
    NotAvailable(String),
    /// The Task does not exist.
    TaskNotFound { task_id: String },
    /// Query parameters were rejected (page size, cursor, status, id).
    InvalidQuery(String),
    /// The read failed at the persistence boundary.
    Persistence(String),
}

impl fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAvailable(reason) => write!(formatter, "query unavailable: {reason}"),
            Self::TaskNotFound { task_id } => write!(formatter, "task not found: {task_id}"),
            Self::InvalidQuery(message) => write!(formatter, "invalid query: {message}"),
            Self::Persistence(message) => write!(formatter, "query persistence failure: {message}"),
        }
    }
}

impl std::error::Error for QueryError {}

fn map_error(error: crate::core_loop::PersistenceError) -> QueryError {
    use crate::core_loop::PersistenceError as P;
    match &error {
        P::InvalidArgument(message) => QueryError::InvalidQuery(message.clone()),
        other => QueryError::Persistence(other.to_string()),
    }
}

impl PersistentCore {
    fn query_store(&mut self) -> Result<&mut crate::core_loop::Store, QueryError> {
        self.gate
            .check_business()
            .map_err(|error| QueryError::NotAvailable(error.to_string()))?;
        self.store
            .as_mut()
            .ok_or_else(|| QueryError::NotAvailable("store is closed".to_owned()))
    }

    /// Read one Task plus its authoritative aggregate revision.
    pub fn query_task(&mut self, task_id: &str) -> Result<TaskQueryItem, QueryError> {
        let store = self.query_store()?;
        let item = store
            .query_task(task_id)
            .map_err(map_error)?
            .ok_or_else(|| QueryError::TaskNotFound {
                task_id: task_id.to_owned(),
            })?;
        Ok(item)
    }

    /// Read one page of Tasks in stable `(created_at_ms, task_id)` order.
    pub fn query_tasks(&mut self, query: &TaskPageQuery) -> Result<TaskPage, QueryError> {
        let store = self.query_store()?;
        store.query_tasks(query).map_err(map_error)
    }

    /// Read a consistent Core Snapshot (system revision + first bounded page +
    /// total count) from a single read transaction.
    /// Read one Task's persisted event history.
    ///
    /// A missing Task and an empty history are distinguished: the former is
    /// `TaskNotFound`, the latter returns an empty event list. Reads the
    /// authoritative Event Journal through one read transaction.
    pub fn query_task_events(
        &mut self,
        task_id: &str,
        limit: Option<u32>,
    ) -> Result<TaskEventPage, QueryError> {
        let store = self.query_store()?;
        // Establish Task existence first so "no events" is distinguishable.
        store
            .query_task(task_id)
            .map_err(map_error)?
            .ok_or_else(|| QueryError::TaskNotFound {
                task_id: task_id.to_owned(),
            })?;
        let events = store.query_task_events(task_id, limit).map_err(map_error)?;
        Ok(TaskEventPage {
            task_id: task_id.to_owned(),
            events,
        })
    }

    pub fn query_snapshot(&mut self, page_size: Option<u32>) -> Result<TaskPage, QueryError> {
        let store = self.query_store()?;
        store.query_snapshot(page_size).map_err(map_error)
    }
}
