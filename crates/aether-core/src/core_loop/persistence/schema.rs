//! Central schema, configuration and value types for persistence.

use serde_json::Value;

/// Highest schema version this build understands.
pub const CURRENT_SCHEMA_VERSION: u32 = 12;

/// Maximum accepted event payload size in bytes.
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 1_048_576;

/// P1-2E-B2-7: most recovery decisions one history read will return.
///
/// A run normally has one or two decisions; the cap exists so a pathological
/// audit table cannot turn one read into an unbounded response. The reader asks
/// for one row MORE than this and drops it, so "exactly at the cap" is not
/// reported as truncated.
pub const RECOVERY_HISTORY_LIMIT: i64 = 100;

/// P1-2E-B2-7-CLOSE: one page of recovery decisions, with an honest flag.
///
/// `truncated` is true only when rows exist beyond the returned page. A run with
/// exactly [`RECOVERY_HISTORY_LIMIT`] decisions has `truncated == false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryHistoryPage {
    pub records: Vec<RecoveryAuditRecord>,
    pub truncated: bool,
}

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
    /// P1-2A: materialize (INSERT or UPDATE) one AgentRun row.
    ///
    /// It rides in the same [`MutationPlan`] as the AgentRun's aggregate
    /// revision bump and its lifecycle event, so the row, the fence and the
    /// journal entry commit or roll back together.
    UpsertAgentRun {
        agent_run: AgentRunStateDraft,
    },
        /// P1-2E-B: append one recovery decision (automatic or human).
        ///
        /// Rides in the same plan as the AgentRun write it justifies, so the
        /// state change and its audit record commit or roll back together.
        InsertRecoveryDecision {
            decision: RecoveryDecisionDraft,
        },
    /// P1-3A-3-B1: materialize one AgentResult delivery row.
    ///
    /// Rides in the same [`MutationPlan`] as the AgentRun transition that
    /// produced it, so "the run finished" and "the deliverable exists" are
    /// never observable apart. A plan that fails rolls both back.
    InsertAgentResult {
        result: AgentResultDraft,
    },
}

/// P1-2A: data-only description of an `agent_runs` row to materialize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunStateDraft {
    pub agent_run_id: String,
    pub task_id: String,
    pub status: String,
    pub revision: u64,
    pub cancel_requested: bool,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    pub failure_code: Option<String>,
    pub metadata_json: String,
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// P1-2E-B: what this write intends to do with the attempt identity.
    ///
    /// Not a bare `Option<String>`: a plain upsert sets every column, so an
    /// unset `None` would silently clear an in-flight attempt.
    pub attempt: AttemptDirective,
    /// P1-2E-B: the committed execution result, set exactly when the run moves
    /// to `verifying`. `None` on every other transition.
    pub result_json: Option<String>,
    /// P1-2E-B: recovery marker, orthogonal to `status`.
    pub recovery_state: Option<String>,
}

/// P1-3A-3-B1: data-only description of one `agent_results` row.
///
/// Kept a plain struct, like every other draft here: the persistence layer owns
/// SQL, the domain owns meaning. Constructing a draft does not validate it; the
/// writer enforces the column CHECKs and returns a typed error when they reject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResultDraft {
    pub result_id: String,
    pub agent_run_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub result_status: String,
    pub content_kind: String,
    pub content: String,
    pub content_digest: String,
    pub verification: String,
    pub executor_kind: String,
    /// Only ever `Some` for `executor_kind = "llm"`.
    pub model_id: Option<String>,
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub schema_version: u32,
}

/// P1-3A-3-B1: one persisted AgentResult, as read back from storage.
///
/// Distinct from [`AgentResultDraft`]: a draft is what a caller asks to write, a
/// record is what the database gave back. Keeping them apart means a read can
/// carry the stored digest for re-verification without letting a caller supply
/// one it made up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResultRecord {
    pub result_id: String,
    pub agent_run_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub result_status: String,
    pub content_kind: String,
    pub content: String,
    pub content_digest: String,
    pub verification: String,
    pub executor_kind: String,
    pub model_id: Option<String>,
    pub provenance_json: String,
    pub created_at_ms: u64,
    pub schema_version: u32,
}

/// P1-2E-B: intent for the attempt identity columns on one write.
///
/// `Preserve` is the default for every transition that is not a dispatch, a
/// deterministic compensation or a terminal move. It must be honoured by
/// omitting the columns from the `ON CONFLICT DO UPDATE SET` list -- writing
/// the stored value back would work too, but omitting it makes "leave alone"
/// impossible to get subtly wrong.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AttemptDirective {
    /// Leave `attempt_id` and `attempt_reserved_at_ms` untouched.
    #[default]
    Preserve,
    /// Stamp a new attempt identity.
    Set {
        attempt_id: String,
        reserved_at_ms: u64,
    },
    /// Clear both columns unconditionally.
    Clear,
    /// Clear both columns only when the stored id equals this one.
    ///
    /// Used by a late writer that must not disturb a newer attempt.
    ClearIf(String),
}

/// P1-2E-B: one structured recovery decision record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryDecisionDraft {
    pub recovery_id: String,
    pub agent_run_id: String,
    pub attempt_id: Option<String>,
    pub from_status: String,
    pub to_status: String,
    /// `automatic` for startup recovery, `human` for an operator decision.
    pub actor: String,
    pub decision: String,
    pub reason: String,
    pub evidence_json: Option<String>,
    pub operator: String,
    pub from_revision: u64,
    pub decided_at_ms: u64,
}


/// P1-2E-B2-3: one unsettled AgentRun as the startup recovery scan sees it.
///
/// Carries the recovery columns that the ordinary `AgentRun` read path omits, so
/// the coordinator can classify a row without a second round trip per run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunRecoveryRow {
    pub agent_run_id: String,
    pub task_id: String,
    pub status: String,
    pub revision: u64,
    pub cancel_requested: bool,
    pub started_at_ms: Option<u64>,
    /// Carried so a recovery write restores it instead of blanking it: the
    /// `agent_runs` upsert overwrites this column on every update.
    pub metadata_json: String,
    pub provenance_json: String,
    pub created_at_ms: u64,
    /// `None` means no attempt identity is attached to this run.
    pub attempt_id: Option<String>,
    /// `None` means no committed result was ever written.
    pub result_json: Option<String>,
    /// `None`, `outcome_unknown` or `retry_authorized`.
    pub recovery_state: Option<String>,
}

/// P1-2E-B2-3: one recovery decision already recorded for a run.
///
/// Used to decide whether the audit for a recovery condition is already present,
/// which is a different fact from `recovery_state`.
///
/// P1-2E-B2-7: carries every column of `agent_run_recovery`, so the same record
/// also serves the read-only decision-history projection. The table is the
/// authoritative audit trail and deliberately does not depend on
/// `event_journal` retention (see migration 0007).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryAuditRecord {
    /// Primary key of the audit row, e.g. `rec:{run}:{decision}:{attempt}`.
    pub recovery_id: String,
    pub agent_run_id: String,
    pub attempt_id: Option<String>,
    pub from_status: String,
    pub to_status: String,
    /// `automatic` or `human`. One query returns both kinds, so callers filter
    /// by actor rather than assuming whose decision they are looking at.
    pub actor: String,
    pub decision: String,
    /// Human-readable justification recorded with the decision.
    pub reason: String,
    /// Raw evidence JSON, up to 1 MiB. Opaque: never interpreted as proof that
    /// anything in it is true, and never rendered as HTML.
    pub evidence_json: Option<String>,
    /// The operator string stored with the decision. For automatic decisions
    /// this is `system:startup_recovery`; for human decisions it is
    /// [`crate::core_loop::agent_run_recovery::LOCAL_OPERATOR`], which names a
    /// process session and NOT a person.
    pub operator: String,
    /// The AgentRun revision the decision was taken against.
    pub from_revision: u64,
    pub decided_at_ms: u64,
}

/// Data-only description of a Task state row to materialize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStateDraft {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub title: String,
    /// The user's free-text description of the Task (P1-3A-12).
    ///
    /// Empty is a legitimate value: a Task may be described by its title alone,
    /// and rows that predate schema v9 also read back as empty. Never synthesise
    /// content here -- an invented description would be fabricated user intent.
    pub description: String,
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

    /// P1-2A: materialize one AgentRun row in this same transaction.
    #[must_use]
    pub fn push_agent_run(mut self, agent_run: AgentRunStateDraft) -> Self {
        self.mutations.push(Mutation::UpsertAgentRun { agent_run });
        self
    }

    /// P1-2E-B: append one recovery decision row.
    #[must_use]
    pub fn insert_recovery_decision(mut self, decision: RecoveryDecisionDraft) -> Self {
        self.mutations
            .push(Mutation::InsertRecoveryDecision { decision });
        self
    }

    /// P1-3A-3-B1: append one AgentResult delivery row.
    ///
    /// Put it in the same plan as the AgentRun transition that produced it, so
    /// "the run finished" and "the deliverable exists" commit or roll back
    /// together and a reader can never see one without the other.
    #[must_use]
    pub fn insert_agent_result(mut self, result: AgentResultDraft) -> Self {
        self.mutations.push(Mutation::InsertAgentResult { result });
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
    /// The user's free-text description, or empty when none was given (P1-3A-12).
    pub description: String,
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
    /// The stored user description (P1-3A-12); empty when none was given.
    pub description: String,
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
