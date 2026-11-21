//! Central schema, configuration and value types for persistence.

use serde_json::Value;

/// Highest schema version this build understands.
pub const CURRENT_SCHEMA_VERSION: u32 = 5;

/// Maximum accepted event payload size in bytes.
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 1_048_576;

/// Application id used by the test harness to mark a database as test-only.
///
/// Production `Store::open`/`Store::open_read_only` reject this marker. The
/// marker is a data-boundary guard, not an authentication mechanism.
pub const TEST_DATABASE_APPLICATION_ID: i32 = 0x4145_5448; // "AETH"

/// Version of the canonical fingerprint algorithm.
pub const FINGERPRINT_VERSION: u32 = 1;

/// Version of the canonical JSON encoding used by the fingerprint.
pub const CANONICALIZATION_VERSION: u32 = 1;

/// Version of the stored command response envelope.
pub const RESPONSE_SCHEMA_VERSION: u32 = 1;

/// Singleton identifier for `system_meta` and `global_sequence`.
pub const SINGLETON_ID: i64 = 1;

/// Default bounded SQLite busy timeout.
pub const DEFAULT_BUSY_TIMEOUT_MS: u64 = 5_000;

/// SQLite `synchronous=FULL` numeric value.
pub const SYNCHRONOUS_FULL: i64 = 2;

/// SQLite `foreign_keys=ON` numeric value.
pub const FOREIGN_KEYS_ON: i64 = 1;

/// Default WAL autocheckpoint threshold in pages.
pub const WAL_AUTOCHECKPOINT_PAGES: i64 = 1_000;

/// Immutable snapshot of the connection configuration that was verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigurationReport {
    pub journal_mode: String,
    pub synchronous: i64,
    pub foreign_keys: i64,
    pub busy_timeout_ms: u64,
    pub wal_autocheckpoint: i64,
    pub user_version: u32,
}

/// A global and per-aggregate sequence allocated in one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceAllocation {
    pub global_sequence: u64,
    pub aggregate_sequence: u64,
}

/// Result of applying the embedded migration chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub from_version: u32,
    pub to_version: u32,
    pub applied: bool,
    pub checksum: u64,
}

/// Stable identity of a command for idempotency purposes.
#[derive(Debug, Clone)]
pub struct CommandRequest {
    pub scope: String,
    pub idempotency_key: String,
    pub command_identity: String,
    pub payload: Value,
}

/// Data for an append-only journal event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventDraft {
    pub aggregate_type: String,
    pub aggregate_id: String,
    pub event_type: String,
    pub schema_version: u32,
    pub payload_json: String,
    pub provenance_json: String,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
    pub occurred_at_ms: u64,
    /// At most one outbox intent in A0. Fan-out is deferred.
    pub outbox_destination: Option<String>,
}

impl EventDraft {
    #[must_use]
    pub fn new(
        aggregate_type: impl Into<String>,
        aggregate_id: impl Into<String>,
        event_type: impl Into<String>,
        schema_version: u32,
        payload_json: impl Into<String>,
        provenance_json: impl Into<String>,
        occurred_at_ms: u64,
    ) -> Self {
        Self {
            aggregate_type: aggregate_type.into(),
            aggregate_id: aggregate_id.into(),
            event_type: event_type.into(),
            schema_version,
            payload_json: payload_json.into(),
            provenance_json: provenance_json.into(),
            correlation_id: None,
            causation_id: None,
            occurred_at_ms,
            outbox_destination: None,
        }
    }

    #[must_use]
    pub fn with_correlation(mut self, correlation_id: impl Into<String>) -> Self {
        self.correlation_id = Some(correlation_id.into());
        self
    }

    #[must_use]
    pub fn with_causation(mut self, causation_id: impl Into<String>) -> Self {
        self.causation_id = Some(causation_id.into());
        self
    }

    #[must_use]
    pub fn with_outbox(mut self, destination: impl Into<String>) -> Self {
        self.outbox_destination = Some(destination.into());
        self
    }
}

/// One constrained persistence mutation. Plans contain data only; there is no
/// closure, function pointer or trait object that Persistence can execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    AllocateSequences {
        aggregate_type: String,
        aggregate_id: String,
        now_ms: u64,
    },
    BumpSystemRevision {
        expected: u64,
        now_ms: u64,
    },
    BumpAggregateRevision {
        aggregate_type: String,
        aggregate_id: String,
        expected: u64,
        now_ms: u64,
    },
    AppendEvent {
        event: EventDraft,
    },
    /// Materialize (INSERT or UPDATE) the current Task state row.
    UpsertTaskState {
        task: TaskStateDraft,
    },
}

/// Data-only description of a Task state row to materialize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStateDraft {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub title: String,
    pub status: String,
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Data-only transition plan for one Persistence transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationPlan {
    pub mutations: Vec<Mutation>,
}

impl MutationPlan {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn allocate_sequences(
        mut self,
        aggregate_type: impl Into<String>,
        aggregate_id: impl Into<String>,
        now_ms: u64,
    ) -> Self {
        self.mutations.push(Mutation::AllocateSequences {
            aggregate_type: aggregate_type.into(),
            aggregate_id: aggregate_id.into(),
            now_ms,
        });
        self
    }

    #[must_use]
    pub fn bump_system_revision(mut self, expected: u64, now_ms: u64) -> Self {
        self.mutations
            .push(Mutation::BumpSystemRevision { expected, now_ms });
        self
    }

    #[must_use]
    pub fn bump_aggregate_revision(
        mut self,
        aggregate_type: impl Into<String>,
        aggregate_id: impl Into<String>,
        expected: u64,
        now_ms: u64,
    ) -> Self {
        self.mutations.push(Mutation::BumpAggregateRevision {
            aggregate_type: aggregate_type.into(),
            aggregate_id: aggregate_id.into(),
            expected,
            now_ms,
        });
        self
    }

    #[must_use]
    pub fn append_event(mut self, event: EventDraft) -> Self {
        self.mutations.push(Mutation::AppendEvent { event });
        self
    }

    #[must_use]
    pub fn upsert_task_state(mut self, task: TaskStateDraft) -> Self {
        self.mutations.push(Mutation::UpsertTaskState { task });
        self
    }
}

/// Current materialized Task business state.
///
/// `revision` is NOT stored here: it is read from `aggregate_revisions`
/// (aggregate_type = 'task'), the single authoritative revision source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskState {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub title: String,
    pub status: String,
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// Aggregate revision observed for this Task.
    pub revision: u64,
}

/// Status filter for a Task page query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatusFilter {
    Queued,
    Running,
    Review,
    Completed,
    Cancelled,
    Failed,
}

/// One Task row returned by a query, with its authoritative aggregate revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskQueryItem {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub title: String,
    pub status: String,
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub revision: u64,
}

/// Parameters of a Task page query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPageQuery {
    pub status: Option<TaskStatusFilter>,
    pub page_size: Option<u32>,
    pub cursor: Option<String>,
}

/// One page of Tasks plus the revision it was observed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPage {
    /// System revision observed in the same read transaction.
    pub system_revision: u64,
    pub items: Vec<TaskQueryItem>,
    pub page_size: u32,
    /// Cursor that resumes after the last returned row, if a further page exists.
    pub next_cursor: Option<String>,
    pub has_more: bool,
    /// Total matching count; populated only for snapshot reads.
    pub total: Option<u64>,
}

/// Identity assigned to a persisted event by Persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendedEvent {
    pub event_id: String,
    pub global_sequence: u64,
    pub aggregate_sequence: u64,
    pub outbox_id: Option<i64>,
}

/// Observable outcome of executing a data-only mutation plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationOutcome {
    pub sequence_allocations: Vec<SequenceAllocation>,
    pub system_revision: Option<u64>,
    pub aggregate_revisions: Vec<u64>,
    pub events: Vec<AppendedEvent>,
}

/// Read-only journal record used by internal verification/tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRecord {
    pub event_id: String,
    pub aggregate_type: String,
    pub aggregate_id: String,
    pub aggregate_sequence: u64,
    pub global_sequence: u64,
    pub event_type: String,
    pub schema_version: u32,
    pub payload_json: String,
    pub provenance_json: String,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
    pub created_at_ms: u64,
}

/// One Task's persisted event history plus the projection version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEventPage {
    pub task_id: String,
    pub events: Vec<EventRecord>,
}

/// Read-only outbox record used by the simulated dispatcher/tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxRecord {
    pub outbox_id: i64,
    pub event_id: String,
    pub destination: String,
    pub delivery_status: String,
    pub attempt_count: u32,
    pub next_attempt_at_ms: u64,
    pub lease_owner: Option<String>,
    pub lease_generation: u64,
    pub lease_expires_at_ms: Option<u64>,
    pub delivery_started_at_ms: Option<u64>,
    pub last_error_code: Option<String>,
    pub created_at_ms: u64,
    pub delivered_at_ms: Option<u64>,
}

/// An idempotent command carries only data and a constrained plan; no closure
/// or executable callable is accepted by Persistence.
#[derive(Debug, Clone)]
pub struct IdempotentCommand {
    pub request: CommandRequest,
    pub response_json: String,
    pub plan: MutationPlan,
}

/// Persisted or returned outcome of an idempotent command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    pub response_json: String,
    pub committed_revision: u64,
    pub replayed: bool,
}

/// Stored idempotency row as read back for diagnostics/tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyRecord {
    pub scope: String,
    pub idempotency_key: String,
    pub command_identity: String,
    pub request_fingerprint: String,
    pub response_json: String,
    pub committed_revision: u64,
    pub status: String,
    pub created_at_ms: u64,
    pub fingerprint_version: u32,
    pub canonicalization_version: u32,
    pub response_schema_version: u32,
}

/// Information about a successfully created backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub backup_path: String,
    pub integrity_verified: bool,
}

/// Canonical JSON representation of a command payload.
///
/// Version 1 canonicalization:
/// - object keys are sorted lexicographically;
/// - array order is preserved;
/// - strings use serde_json escaping;
/// - integers and floats retain their JSON lexical form, so `1` and `1.0` are
///   deliberately distinct payloads;
/// - `null` is the JSON literal `null`.
///
/// This is a data encoding, not a cryptographic hash. The version constants
/// stored with every idempotency record make a future algorithm change
/// explicit and fail closed instead of silently reinterpreting old records.
#[must_use]
pub fn payload_fingerprint(payload: &Value) -> String {
    canonical_json(payload)
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(values) => {
            let encoded = values.iter().map(canonical_json).collect::<Vec<_>>();
            format!("[{}]", encoded.join(","))
        }
        Value::Object(values) => {
            let mut keys = values.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            let encoded = keys
                .into_iter()
                .map(|key| {
                    let encoded_key =
                        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
                    let value = values
                        .get(key)
                        .map_or_else(|| "null".to_owned(), canonical_json);
                    format!("{encoded_key}:{value}")
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", encoded.join(","))
        }
    }
}
