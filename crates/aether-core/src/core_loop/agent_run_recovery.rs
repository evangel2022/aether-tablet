//! P1-2E-B2-3: startup recovery for unsettled AgentRuns.
//!
//! # Why this exists
//!
//! A process can die between committing `ready -> running` and committing the
//! attempt's result. The run then sits in `running` (or `verifying`) with an
//! attempt identity and, possibly, a committed result — and the scheduler only
//! ever picks `ready`, so nothing would ever move it again.
//!
//! This module runs once at startup, before the worker can accept work, and
//! decides what each such run is: still uncertain, or provably complete.
//!
//! # What it never does
//!
//! * It never calls an [`AgentExecutor`](crate::core_loop::execution::AgentExecutor).
//! * It never touches the worker, a tool or any external system.
//! * It never retries or replays an attempt.
//! * It never clears `outcome_unknown` on its own.
//! * It never fabricates a result, an attempt identity or a failure cause.
//!
//! The only state change it makes on its own is the one the evidence supports: a
//! `verifying` run whose persisted result revalidates becomes `completed`.
//! Everything else is *parked* — the status is left exactly as it was,
//! `recovery_state` becomes `outcome_unknown`, and a human decides later.
//!
//! # Two separate facts
//!
//! `recovery_state = outcome_unknown` and "an automatic recovery audit exists"
//! are independent. A run can carry the marker without its audit row. Every scan
//! therefore checks audit completeness on its own and appends the missing record
//! exactly once, keyed by a deterministic recovery id.

use aether_agent::AgentRunStatus;

use crate::core_loop::agent_result_codec;
use crate::core_loop::execution::AgentExecutionOutcome;
use crate::core_loop::agent_run::{AttemptDirective, AGENT_RUN_AGGREGATE_TYPE};
use crate::core_loop::persistence::error::Result;
use crate::core_loop::persistence::schema::{
    AgentRunRecoveryRow, AgentRunStateDraft, EventDraft, MutationPlan, RecoveryAuditRecord,
    RecoveryDecisionDraft,
};
use crate::core_loop::persistence::sqlite::Store;

/// Journal event schema version used by the AgentRun lifecycle.
const AGENT_RUN_EVENT_SCHEMA_VERSION: u32 = 1;

/// Provenance recorded by the runtime on every AgentRun write.
const AGENT_PROVENANCE: &str = "{\"kind\":\"simulated\",\"provider_id\":\"aether-agent-runtime\"}";

/// Who appended an automatic recovery audit row.
const AUTOMATIC_ACTOR: &str = "automatic";

/// Operator recorded for an automatic decision.
const AUTOMATIC_OPERATOR: &str = "system:startup_recovery";

/// Audit decision names, mirroring the CHECK constraint in migration 0007.
pub const DECISION_MARKED_UNKNOWN: &str = "auto_marked_unknown";
pub const DECISION_LEGACY_MARKED: &str = "auto_legacy_marked";
pub const DECISION_REVERIFIED_COMPLETED: &str = "auto_reverified_completed";
pub const DECISION_REVERIFY_FAILED: &str = "auto_reverify_failed";

/// What the scan decided for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryClass {
    /// `running` with an attempt: execution started, outcome unknown.
    RunningWithAttempt,
    /// `running` without an attempt: pre-recovery-schema residue.
    RunningLegacy,
    /// `verifying` with an attempt and a result that revalidated.
    VerifyingReverified,
    /// `verifying` with a result that did not revalidate.
    VerifyingRejected,
    /// `verifying` with no committed result at all.
    VerifyingWithoutResult,
    /// `paused` with an attempt still attached.
    PausedWithAttempt,
}

impl RecoveryClass {
    /// The audit decision this class records.
    #[must_use]
    pub fn decision(self) -> &'static str {
        match self {
            Self::RunningWithAttempt
            | Self::VerifyingWithoutResult
            | Self::PausedWithAttempt => DECISION_MARKED_UNKNOWN,
            Self::RunningLegacy => DECISION_LEGACY_MARKED,
            Self::VerifyingReverified => DECISION_REVERIFIED_COMPLETED,
            Self::VerifyingRejected => DECISION_REVERIFY_FAILED,
        }
    }

    /// Whether this class leaves the run parked rather than completing it.
    #[must_use]
    pub fn parks(self) -> bool {
        !matches!(self, Self::VerifyingReverified)
    }
}

/// P1-2E-B2-3-R1: what automatic recovery may do with a run's existing marker.
///
/// Automatic recovery owns the "nobody has looked at this yet" case. It does
/// **not** own a marker that already records a human decision: overwriting
/// `retry_authorized` with `outcome_unknown` would erase an authorization a
/// person granted, and nothing in the automatic path is entitled to do that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerGuard {
    /// No marker yet: normal classification and recovery apply.
    Unmarked,
    /// Already parked as uncertain: only audit completeness is repaired.
    AlreadyUnknown,
    /// A person authorized a retry: leave the row exactly as it is.
    HumanAuthorized,
    /// A value this build does not understand: leave the row alone and report it.
    Unrecognized,
}

/// P1-2E-B2-3-R1: decide what automatic recovery may do, from the marker alone.
///
/// A `None` marker and an unrecognized string are deliberately different
/// outcomes: treating an unknown value as "no marker" is how a future marker
/// would be silently destroyed.
#[must_use]
pub fn marker_guard(recovery_state: Option<&str>) -> MarkerGuard {
    match recovery_state {
        None => MarkerGuard::Unmarked,
        Some("outcome_unknown") => MarkerGuard::AlreadyUnknown,
        Some("retry_authorized") => MarkerGuard::HumanAuthorized,
        Some(_) => MarkerGuard::Unrecognized,
    }
}

/// Result of one startup recovery pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// How many unsettled runs the scan looked at.
    pub scanned: usize,
    /// How many runs were parked as `outcome_unknown`.
    pub parked: usize,
    /// How many runs were completed from a revalidated result.
    pub reverified: usize,
    /// How many audit rows were appended, including backfilled ones.
    pub audits_written: usize,
    /// How many runs needed no work because their audit was already complete.
    pub already_settled: usize,
    /// Per-run failures. A failure never aborts the pass.
    /// P1-2E-B2-3-R1: runs left untouched because a person already
    /// authorized their retry.
    pub human_authorized: usize,
    /// P1-2E-B2-3-R1: runs left untouched because their marker value is
    /// not one this build understands.
    pub unrecognized_marker: usize,
    pub failures: Vec<(String, String)>,
}

/// Classify one scanned row without touching the store.
///
/// `None` means the row is a legitimate resting state this pass leaves alone: a
/// `paused` run with no attempt has nothing in flight.
#[must_use]
pub fn classify(row: &AgentRunRecoveryRow) -> Option<RecoveryClass> {
    match row.status.as_str() {
        "running" => Some(if row.attempt_id.is_some() {
            RecoveryClass::RunningWithAttempt
        } else {
            RecoveryClass::RunningLegacy
        }),
        "verifying" => Some(if row.result_json.is_some() {
            // Provisional: revalidation decides between reverified and rejected.
            RecoveryClass::VerifyingRejected
        } else {
            RecoveryClass::VerifyingWithoutResult
        }),
        "paused" => {
            if row.attempt_id.is_some() {
                Some(RecoveryClass::PausedWithAttempt)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Revalidate a persisted result against the attempt that produced it.
///
/// Delegates to the codec, so schema version, digest, attempt identity and stage
/// order are checked by exactly the rules that wrote the document.
///
/// A run with no attempt identity is *unverifiable*: the codec requires an
/// expected attempt id, and inventing one would turn a guess into evidence.
pub fn revalidate_persisted_result(row: &AgentRunRecoveryRow) -> std::result::Result<(), String> {
    let Some(attempt_id) = row.attempt_id.as_deref() else {
        return Err("no attempt identity to attribute the result to".to_owned());
    };
    let Some(raw) = row.result_json.as_deref() else {
        return Err("no committed result".to_owned());
    };
    let record =
        agent_result_codec::decode(raw, attempt_id).map_err(|error| error.to_string())?;
    if !agent_result_codec::is_verified_completion(&record) {
        return Err("result does not verify as a completion".to_owned());
    }
    Ok(())
}

/// Deterministic id for one recovery audit row.
///
/// The same recovery condition on the same attempt always yields the same id, so
/// a retried pass cannot create a second record for it. A new attempt yields a
/// new id, which keeps a fresh condition from being mistaken for an old decision.
#[must_use]
pub fn recovery_identity(row: &AgentRunRecoveryRow, class: RecoveryClass) -> String {
    format!(
        "rec:{}:{}:{}",
        row.agent_run_id,
        class.decision(),
        row.attempt_id.as_deref().unwrap_or("no-attempt")
    )
}

/// Whether the audit for this exact recovery condition is already recorded.
#[must_use]
fn audit_present(
    audits: &[RecoveryAuditRecord],
    row: &AgentRunRecoveryRow,
    class: RecoveryClass,
) -> bool {
    let decision = class.decision();
    audits.iter().any(|record| {
        record.decision == decision
            && record.attempt_id.as_deref() == row.attempt_id.as_deref()
            && record.from_status == row.status
    })
}

/// Build the `RecoveryDecisionDraft` for one class.
fn decision_draft(
    row: &AgentRunRecoveryRow,
    class: RecoveryClass,
    to_status: &str,
    reason: &str,
    now_ms: u64,
) -> RecoveryDecisionDraft {
    RecoveryDecisionDraft {
        recovery_id: recovery_identity(row, class),
        agent_run_id: row.agent_run_id.clone(),
        attempt_id: row.attempt_id.clone(),
        from_status: row.status.clone(),
        to_status: to_status.to_owned(),
        actor: AUTOMATIC_ACTOR.to_owned(),
        decision: class.decision().to_owned(),
        reason: reason.to_owned(),
        evidence_json: None,
        operator: AUTOMATIC_OPERATOR.to_owned(),
        from_revision: row.revision,
        decided_at_ms: now_ms,
    }
}

/// The lifecycle event for a recovery decision.
fn recovery_event(row: &AgentRunRecoveryRow, class: RecoveryClass, to_status: &str, now_ms: u64) -> EventDraft {
    EventDraft::new(
        AGENT_RUN_AGGREGATE_TYPE,
        &row.agent_run_id,
        "agent_run.recovery_reconciled",
        AGENT_RUN_EVENT_SCHEMA_VERSION,
        serde_json::json!({
            "agent_run_id": row.agent_run_id,
            "task_id": row.task_id,
            "class": format!("{class:?}"),
            "decision": class.decision(),
            "from_status": row.status,
            "to_status": to_status,
            "attempt_id": row.attempt_id,
            "from_revision": row.revision,
        })
        .to_string(),
        AGENT_PROVENANCE,
        now_ms,
    )
}

/// Human-readable reason recorded with a parked run.
fn park_reason(class: RecoveryClass) -> &'static str {
    match class {
        RecoveryClass::RunningWithAttempt => {
            "startup scan: running with an unresolved attempt; outcome unknown"
        }
        RecoveryClass::RunningLegacy => {
            "startup scan: running with no attempt identity (pre-recovery data); outcome unknown"
        }
        RecoveryClass::VerifyingWithoutResult => {
            "startup scan: verifying with no committed result; outcome unknown"
        }
        RecoveryClass::VerifyingRejected => {
            "startup scan: persisted result failed revalidation; outcome unknown"
        }
        RecoveryClass::PausedWithAttempt => {
            "startup scan: paused run still holds an unresolved attempt; outcome unknown"
        }
        RecoveryClass::VerifyingReverified => "startup scan: persisted result revalidated",
    }
}

/// Park one run: keep its status and attempt, set `outcome_unknown`, record why.
///
/// Returns `true` when the transaction wrote something. Both the marker and the
/// audit are handled in the same plan, so "marker present, audit missing" is
/// repaired in one commit.
fn park_run(
    store: &mut Store,
    row: &AgentRunRecoveryRow,
    class: RecoveryClass,
    audits: &[RecoveryAuditRecord],
    now_ms: u64,
) -> Result<bool> {
    // P1-2E-B2-3-R1: defence in depth. The scan loop already refuses to reach
    // here for a human-authorized or unrecognized marker, but this function must
    // not depend on its caller for that: parking is only ever allowed to *add*
    // the uncertainty marker, never to replace one that is already set.
    match marker_guard(row.recovery_state.as_deref()) {
        MarkerGuard::HumanAuthorized | MarkerGuard::Unrecognized => return Ok(false),
        MarkerGuard::Unmarked | MarkerGuard::AlreadyUnknown => {}
    }
    let marker_missing = row.recovery_state.is_none();
    let audit_missing = !audit_present(audits, row, class);
    if !marker_missing && !audit_missing {
        return Ok(false);
    }

    let mut plan = MutationPlan::new()
        .bump_aggregate_revision(AGENT_RUN_AGGREGATE_TYPE, &row.agent_run_id, row.revision, now_ms)
        .push_agent_run(AgentRunStateDraft {
            agent_run_id: row.agent_run_id.clone(),
            task_id: row.task_id.clone(),
            // The status is restated, not changed: no transition is claimed.
            status: row.status.clone(),
            revision: row.revision + 1,
            // Everything below is carried through unchanged: the row upsert
            // overwrites these columns, so a blank value would destroy data.
            cancel_requested: row.cancel_requested,
            started_at_ms: row.started_at_ms,
            finished_at_ms: None,
            failure_code: None,
            metadata_json: row.metadata_json.clone(),
            provenance_json: row.provenance_json.clone(),
            created_at_ms: row.created_at_ms,
            updated_at_ms: now_ms,
            attempt: AttemptDirective::Preserve,
            result_json: row.result_json.clone(),
            recovery_state: Some("outcome_unknown".to_owned()),
        })
        .insert_recovery_decision(decision_draft(
            row,
            class,
            &row.status,
            park_reason(class),
            now_ms,
        ))
        .append_event(recovery_event(row, class, &row.status, now_ms));
    store.apply_plan(&mut plan)?;
    Ok(true)
}

/// Complete one run from its revalidated result.
///
/// The status change goes through the ordinary `AgentRunProcessor` command path,
/// so the transition matrix, the terminal contract (attempt cleared) and the
/// lifecycle event are what a live run would produce. The audit row rides in the
/// same plan.
fn complete_run(
    store: &mut Store,
    row: &AgentRunRecoveryRow,
    class: RecoveryClass,
    audits: &[RecoveryAuditRecord],
    now_ms: u64,
) -> Result<bool> {
    // P1-2E-B2-3-R1: defence in depth, mirroring `park_run`. Completing a run is
    // a state change, so it is only allowed when no marker has been set at all:
    // a human authorization, or a marker this build does not understand, must
    // not be turned into a completion by the automatic path.
    match marker_guard(row.recovery_state.as_deref()) {
        MarkerGuard::HumanAuthorized | MarkerGuard::Unrecognized => return Ok(false),
        MarkerGuard::Unmarked => {}
        MarkerGuard::AlreadyUnknown => return Ok(false),
    }
    if audit_present(audits, row, class) {
        // The decision is already recorded and the database still shows the run
        // as verifying, so the last attempt failed to commit its completion.
        // Re-deriving the same transition would be safe, but re-deciding a
        // recorded decision is not this module's job.
        return Ok(false);
    }
    // The transition and its audit must commit together, so the plan is built
    // here rather than through the processor's own execute helper: the
    // processor's `execute` returns before any caller could add an audit row.
    let plan = MutationPlan::new()
        .bump_aggregate_revision(AGENT_RUN_AGGREGATE_TYPE, &row.agent_run_id, row.revision, now_ms)
        .push_agent_run(AgentRunStateDraft {
            agent_run_id: row.agent_run_id.clone(),
            task_id: row.task_id.clone(),
            status: AgentRunStatus::Completed.as_str().to_owned(),
            revision: row.revision + 1,
            cancel_requested: row.cancel_requested,
            started_at_ms: row.started_at_ms,
            finished_at_ms: Some(now_ms),
            failure_code: None,
            metadata_json: row.metadata_json.clone(),
            provenance_json: row.provenance_json.clone(),
            created_at_ms: row.created_at_ms,
            updated_at_ms: now_ms,
            attempt: AttemptDirective::Clear,
            result_json: row.result_json.clone(),
            recovery_state: None,
        })
        .insert_recovery_decision(decision_draft(
            row,
            class,
            AgentRunStatus::Completed.as_str(),
            park_reason(class),
            now_ms,
        ))
        .append_event(recovery_event(row, class, AgentRunStatus::Completed.as_str(), now_ms));
    let mut plan = plan;
    store.apply_plan(&mut plan)?;
    Ok(true)
}

/// Run one startup recovery pass over every unsettled AgentRun.
///
/// A failure on one run is recorded and the pass continues: one damaged record
/// must not stop the others from being reconciled. The caller decides whether a
/// reported failure is fatal for startup.
pub fn recover_unsettled_agent_runs(store: &mut Store, now_ms: u64) -> Result<RecoveryReport> {
    let rows = store.scan_unsettled_agent_runs()?;
    let mut report = RecoveryReport {
        scanned: rows.len(),
        ..RecoveryReport::default()
    };

    for row in rows {
        // P1-2E-B2-3-R1: the marker decides first. Automatic recovery only owns
        // the "no decision yet" case; a human authorization is not ours to
        // rewrite, and an unknown value is not ours to reinterpret.
        match marker_guard(row.recovery_state.as_deref()) {
            MarkerGuard::HumanAuthorized => {
                // A person authorized a retry. Preserve the row exactly: no
                // marker change, no completion, no audit that would contradict
                // the authorization.
                report.human_authorized += 1;
                continue;
            }
            MarkerGuard::Unrecognized => {
                // Fail closed for this record only. The value is preserved and
                // the anomaly is reported; other runs are still scanned.
                report.unrecognized_marker += 1;
                report.failures.push((
                    row.agent_run_id.clone(),
                    format!(
                        "unrecognized recovery_state {:?}; left untouched",
                        row.recovery_state.as_deref().unwrap_or_default()
                    ),
                ));
                continue;
            }
            MarkerGuard::Unmarked | MarkerGuard::AlreadyUnknown => {}
        }

        let Some(class) = classify(&row) else {
            continue;
        };
        let audits = match store.recovery_audits_for_run(&row.agent_run_id) {
            Ok(audits) => audits,
            Err(error) => {
                report
                    .failures
                    .push((row.agent_run_id.clone(), error.to_string()));
                continue;
            }
        };

        // A `verifying` row with a result is either provably complete or must be
        // parked; revalidation decides which.
        let class = if class == RecoveryClass::VerifyingRejected {
            match revalidate_persisted_result(&row) {
                Ok(()) => RecoveryClass::VerifyingReverified,
                Err(reason) => {
                    let _ = reason;
                    RecoveryClass::VerifyingRejected
                }
            }
        } else {
            class
        };

        let outcome = if class.parks() {
            park_run(store, &row, class, &audits, now_ms)
                .map(|wrote| (wrote, true))
        } else {
            complete_run(store, &row, class, &audits, now_ms).map(|wrote| (wrote, false))
        };

        match outcome {
            Ok((wrote, parked)) => {
                if parked {
                    if wrote {
                        report.parked += 1;
                    } else {
                        // The marker and the audit were both already present.
                        report.already_settled += 1;
                    }
                } else if wrote {
                    report.reverified += 1;
                } else {
                    report.already_settled += 1;
                }
                if wrote {
                    report.audits_written += 1;
                }
            }
            Err(error) => {
                report
                    .failures
                    .push((row.agent_run_id.clone(), error.to_string()));
            }
        }
    }

    Ok(report)
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-4B: human recovery decisions                                     */
/* -------------------------------------------------------------------------- */

/// The four decisions a person may record about an unsettled AgentRun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HumanDecision {
    /// Confirm the run finished successfully, from a result that revalidates.
    ConfirmedCompleted,
    /// Confirm the run must end as failed.
    ConfirmedFailed,
    /// Record that a retry is authorized. Never executes anything.
    RetryAuthorized,
    /// Record that the outcome stays unresolved.
    KeptUnresolved,
}

impl HumanDecision {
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

    /// The `recovery_state` this decision leaves behind.
    #[must_use]
    fn recovery_state(self) -> Option<&'static str> {
        match self {
            // Terminal decisions settle the run: no recovery is pending.
            Self::ConfirmedCompleted | Self::ConfirmedFailed => None,
            Self::RetryAuthorized => Some("retry_authorized"),
            Self::KeptUnresolved => Some("outcome_unknown"),
        }
    }
}

/// Operator recorded for a human decision when the caller supplied no name.
///
/// # This is not an identity
///
/// The host authenticates a *session*, not a person: one OS-CSPRNG token per
/// process, no subject, no roles. Every caller who holds the token is the same
/// `local-session`. The string exists so the audit trail can say "a person
/// decided this, at this time, for this reason" — it cannot say *who*. Callers
/// must not treat it as a user identity, and the value is filled in by the
/// server, never accepted from the request body.
///
/// P1-2E-B2-8.1: a caller MAY supply a self-described display name, which the
/// Host records as `local:<name>`. That is a *self-description*, not a verified
/// identity: nothing authenticates it, and a reader must never treat the suffix
/// as proof of who acted. This constant remains the value used when no name is
/// supplied, so an anonymous decision stays indistinguishable from the old
/// behaviour.
pub const LOCAL_OPERATOR: &str = "local-session";

/// Longest operator string the audit column accepts from a caller.
///
/// Mirrors the Host's own cap so a value that reaches the Core is bounded even
/// if it bypassed Host cleaning. Includes the `local:` prefix.
pub const MAX_OPERATOR_CHARS: usize = 80;

/// Whether an operator string is acceptable for the audit column.
///
/// Rejects: empty/whitespace-only, control characters (which could forge audit
/// layout or break a log line), and over-long values. It deliberately does NOT
/// check for authenticity — there is nothing to check it against.
#[must_use]
pub fn operator_is_acceptable(operator: &str) -> bool {
    if operator.trim().is_empty() {
        return false;
    }
    if operator.chars().any(char::is_control) {
        return false;
    }
    operator.chars().count() <= MAX_OPERATOR_CHARS
}

/// Why a human decision was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HumanRecoveryRejection {
    /// The AgentRun does not exist.
    NotFound,
    /// The revision the caller observed is not the stored one.
    RevisionConflict { expected: u64, actual: u64 },
    /// The worker currently holds this attempt, so its record must not be
    /// rewritten while it is still executing.
    WorkerActive,
    /// The run's status does not allow this decision.
    NotRecoverable { status: String, decision: &'static str },
    /// The evidence does not establish what the decision claims.
    EvidenceInsufficient(String),
    /// The decision is already recorded; the call is a no-op.
    AlreadyDecided,
    /// Persistence refused the write.
    Persistence(String),
}

impl std::fmt::Display for HumanRecoveryRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("agent run not found"),
            Self::RevisionConflict { expected, actual } => write!(
                formatter,
                "agent run revision conflict: expected {expected}, actual {actual}"
            ),
            Self::WorkerActive => {
                formatter.write_str("the worker is still executing this agent run")
            }
            Self::NotRecoverable { status, decision } => write!(
                formatter,
                "agent run in {status} cannot be decided as {decision}"
            ),
            Self::EvidenceInsufficient(reason) => {
                write!(formatter, "insufficient evidence: {reason}")
            }
            Self::AlreadyDecided => formatter.write_str("this decision is already recorded"),
            Self::Persistence(reason) => write!(formatter, "persistence failure: {reason}"),
        }
    }
}

impl std::error::Error for HumanRecoveryRejection {}

/// Maximum size of a caller-supplied evidence document.
pub const MAX_HUMAN_EVIDENCE_BYTES: usize = 1_048_576;

/// Reject an evidence document that is not a JSON object or is too large.
fn validate_evidence(evidence_json: Option<&str>) -> std::result::Result<(), HumanRecoveryRejection> {
    let Some(raw) = evidence_json else {
        return Ok(());
    };
    if raw.len() > MAX_HUMAN_EVIDENCE_BYTES {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(format!(
            "evidence_json is {} bytes, over the {MAX_HUMAN_EVIDENCE_BYTES} limit",
            raw.len()
        )));
    }
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|_| {
        HumanRecoveryRejection::EvidenceInsufficient("evidence_json is not valid JSON".to_owned())
    })?;
    if !value.is_object() {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(
            "evidence_json must be a JSON object".to_owned(),
        ));
    }
    Ok(())
}

/// Whether this decision may be applied to a run in `status`.
fn decision_allows(decision: HumanDecision, status: &str) -> bool {
    match decision {
        // Completion requires a settled result, which only `verifying` holds.
        // `running` is deliberately excluded: the attempt may still be live.
        // `paused -> completed` is not in the transition matrix, so it is out.
        HumanDecision::ConfirmedCompleted => status == "verifying",
        // A person may end any unsettled run as failed. The transition matrix
        // allows `running`, `verifying` and `paused` to reach `failed`.
        HumanDecision::ConfirmedFailed => matches!(status, "running" | "verifying" | "paused"),
        // Recording an authorization or a note changes no status, so it applies
        // to every unsettled run the scan would look at.
        HumanDecision::RetryAuthorized | HumanDecision::KeptUnresolved => {
            matches!(status, "running" | "verifying" | "paused")
        }
    }
}


/// P1-2E-B2-4B-R1: whether a persisted outcome is *determinate failure evidence*.
///
/// `confirmed_failed` used to be accepted on a non-empty reason alone, which let a
/// person end a run they could not actually account for. Ending a run as `failed`
/// is a claim that the attempt failed; it must be backed by what the executor
/// recorded, not by a human's willingness to say so.
///
/// Only outcomes that describe the *runtime's own* refusal or refusal-to-continue
/// qualify. They are decided by the executor before any external effect is
/// attempted, so their evidence does not depend on observing the outside world:
///
/// * `PolicyRefused` — the plan was never authorized, so no action ran.
/// * `Failed` — the executor reports an explicit failure code.
/// * `BudgetExhausted` — the attempt ran out of its own budget.
///
/// Deliberately excluded:
///
/// * `Completed` — success is not failure evidence.
/// * `Cancelled` — a stop was requested; that says nothing about whether the
///   attempt had already acted.
///
/// A run with **no** persisted outcome fails closed and keeps `outcome_unknown`:
/// the system cannot say whether an external side effect occurred, and guessing
/// would launder that uncertainty into a terminal claim.
#[must_use]
pub(crate) fn is_determinate_failure_outcome(outcome: &AgentExecutionOutcome) -> bool {
    matches!(
        outcome,
        AgentExecutionOutcome::PolicyRefused { .. }
            | AgentExecutionOutcome::Failed { .. }
            | AgentExecutionOutcome::BudgetExhausted
    )
}

/// The evidence contract for `confirmed_failed`.
///
/// Requires a persisted result that decodes under the codec's own rules (schema
/// version, attempt identity, digest, stage sequence) **and** whose outcome is a
/// determinate failure. A reason is still required, but only as the audit note
/// explaining the decision; it is never the evidence for it.
fn failed_evidence_contract(
    row: &AgentRunRecoveryRow,
    reason: &str,
) -> std::result::Result<(), HumanRecoveryRejection> {
    if reason.trim().is_empty() {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(
            "reason must not be empty".to_owned(),
        ));
    }
    let Some(attempt_id) = row.attempt_id.as_deref() else {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(
            "no attempt identity: the stored result cannot be attributed".to_owned(),
        ));
    };
    let Some(raw) = row.result_json.as_deref() else {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(
            "no committed result: failure cannot be established".to_owned(),
        ));
    };
    // The codec re-checks schema version, attempt identity, digest and stage
    // order, so a mismatched or tampered document never reaches the outcome test.
    let record = agent_result_codec::decode(raw, attempt_id)
        .map_err(|error| HumanRecoveryRejection::EvidenceInsufficient(error.to_string()))?;
    if !is_determinate_failure_outcome(&record.outcome) {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(format!(
            "outcome {:?} is not determinate failure evidence",
            record.outcome
        )));
    }
    Ok(())
}

/// Apply one human recovery decision, atomically.
///
/// The write is a single `MutationPlan`, so the revision fence, the row update,
/// the audit row and the lifecycle event commit or roll back together.
pub fn decide_agent_run_recovery(
    store: &mut Store,
    agent_run_id: &str,
    decision: HumanDecision,
    expected_revision: u64,
    reason: &str,
    evidence_json: Option<&str>,
    operator: &str,
    now_ms: u64,
) -> std::result::Result<(), HumanRecoveryRejection> {
    if reason.trim().is_empty() {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(
            "reason must not be empty".to_owned(),
        ));
    }
    // P1-2E-B2-8.1: the operator may now be a caller-supplied self-description,
    // so it is bounded and control-character-filtered here as well as at the
    // Host. This is still NOT an identity check.
    if !operator_is_acceptable(operator) {
        return Err(HumanRecoveryRejection::EvidenceInsufficient(
            "operator must be a non-empty, control-free label of bounded length".to_owned(),
        ));
    }
    validate_evidence(evidence_json)?;

    let row = store
        .scan_unsettled_agent_runs()
        .map_err(|error| HumanRecoveryRejection::Persistence(error.to_string()))?
        .into_iter()
        .find(|row| row.agent_run_id == agent_run_id);
    let Some(row) = row else {
        // Either it does not exist, or it is not unsettled. The caller
        // distinguishes those by reading the run first.
        return Err(HumanRecoveryRejection::NotRecoverable {
            status: "settled".to_owned(),
            decision: decision.as_str(),
        });
    };
    if row.revision != expected_revision {
        return Err(HumanRecoveryRejection::RevisionConflict {
            expected: expected_revision,
            actual: row.revision,
        });
    }
    if !decision_allows(decision, &row.status) {
        return Err(HumanRecoveryRejection::NotRecoverable {
            status: row.status.clone(),
            decision: decision.as_str(),
        });
    }

    // The evidence contract: completion needs a result that revalidates.
    if decision == HumanDecision::ConfirmedCompleted {
        if let Err(reason) = revalidate_persisted_result(&row) {
            return Err(HumanRecoveryRejection::EvidenceInsufficient(reason));
        }
    }
    if decision == HumanDecision::ConfirmedFailed {
        failed_evidence_contract(&row, reason)?;
    }

    // A repeated request for the same decision is a no-op, not a second write.
    let audits = store
        .recovery_audits_for_run(agent_run_id)
        .map_err(|error| HumanRecoveryRejection::Persistence(error.to_string()))?;
    let already = audits.iter().any(|record| {
        record.decision == decision.as_str()
            && record.attempt_id.as_deref() == row.attempt_id.as_deref()
            && record.from_status == row.status
    });
    if already {
        return Err(HumanRecoveryRejection::AlreadyDecided);
    }

    let (target_status, attempt, finished_at_ms, failure_code) = match decision {
        HumanDecision::ConfirmedCompleted => (
            AgentRunStatus::Completed.as_str().to_owned(),
            AttemptDirective::Clear,
            Some(now_ms),
            None,
        ),
        HumanDecision::ConfirmedFailed => (
            AgentRunStatus::Failed.as_str().to_owned(),
            AttemptDirective::Clear,
            Some(now_ms),
            Some("agent.recovery_confirmed_failed".to_owned()),
        ),
        // Neither of these changes the lifecycle status.
        HumanDecision::RetryAuthorized | HumanDecision::KeptUnresolved => (
            row.status.clone(),
            AttemptDirective::Preserve,
            None,
            None,
        ),
    };

    let target_status_for_event = target_status.clone();
    let mut plan = MutationPlan::new()
        .bump_aggregate_revision(AGENT_RUN_AGGREGATE_TYPE, agent_run_id, row.revision, now_ms)
        .push_agent_run(AgentRunStateDraft {
            agent_run_id: row.agent_run_id.clone(),
            task_id: row.task_id.clone(),
            status: target_status.clone(),
            revision: row.revision + 1,
            cancel_requested: row.cancel_requested,
            started_at_ms: row.started_at_ms,
            finished_at_ms,
            failure_code,
            metadata_json: row.metadata_json.clone(),
            provenance_json: row.provenance_json.clone(),
            created_at_ms: row.created_at_ms,
            updated_at_ms: now_ms,
            attempt,
            result_json: row.result_json.clone(),
            recovery_state: decision.recovery_state().map(str::to_owned),
        })
        .insert_recovery_decision(RecoveryDecisionDraft {
            recovery_id: format!(
                "rec:{}:{}:{}:human",
                row.agent_run_id,
                decision.as_str(),
                row.attempt_id.as_deref().unwrap_or("no-attempt")
            ),
            agent_run_id: row.agent_run_id.clone(),
            attempt_id: row.attempt_id.clone(),
            from_status: row.status.clone(),
            to_status: target_status,
            actor: "human".to_owned(),
            decision: decision.as_str().to_owned(),
            reason: reason.to_owned(),
            evidence_json: evidence_json.map(str::to_owned),
            operator: operator.to_owned(),
            from_revision: row.revision,
            decided_at_ms: now_ms,
        })
        .append_event(EventDraft::new(
            AGENT_RUN_AGGREGATE_TYPE,
            &row.agent_run_id,
            "agent_run.recovery_decided",
            AGENT_RUN_EVENT_SCHEMA_VERSION,
            serde_json::json!({
                "agent_run_id": row.agent_run_id,
                "task_id": row.task_id,
                "decision": decision.as_str(),
                "from_status": row.status,
                "to_status": target_status_for_event.clone(),
                "attempt_id": row.attempt_id,
                "from_revision": row.revision,
            })
            .to_string(),
            AGENT_PROVENANCE,
            now_ms,
        ));
    store
        .apply_plan(&mut plan)
        .map_err(|error| HumanRecoveryRejection::Persistence(error.to_string()))?;
    Ok(())
}
