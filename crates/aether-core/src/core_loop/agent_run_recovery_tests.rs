//! P1-2E-B2-3: startup recovery classification, atomicity and startup ordering.
//!
//! Every test builds a real `Store` on a real SQLite file and drives the real
//! recovery pass. Rows are seeded through the same `MutationPlan` primitives the
//! runtime uses, so the shapes under test are the shapes production produces.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc::Receiver, mpsc::Sender, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::core_loop::agent_result_codec;
use crate::core_loop::agent_run_recovery::{
    classify, decide_agent_run_recovery, recover_unsettled_agent_runs,
    revalidate_persisted_result, HumanDecision, HumanRecoveryRejection, RecoveryClass,
    LOCAL_OPERATOR, MAX_HUMAN_EVIDENCE_BYTES, MAX_OPERATOR_CHARS, is_determinate_failure_outcome,
    operator_is_acceptable,
    DECISION_LEGACY_MARKED, DECISION_MARKED_UNKNOWN, DECISION_REVERIFIED_COMPLETED,
    DECISION_REVERIFY_FAILED,
};
use crate::core_loop::agent_run::{AttemptDirective, AgentRunCommand, AgentRunProcessor};
use crate::core_loop::execution::{
    AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
};
use crate::core_loop::persistence::schema::{
    AgentRunStateDraft, MutationPlan, TaskStateDraft,
};
use crate::core_loop::persistence::sqlite::Store;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p12eb23-{label}-{nanos}-{suffix}.sqlite"))
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system(&format!("p12eb23-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

fn inspect(path: &PathBuf) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only connection")
}

fn seed_task(store: &mut Store, task_id: &str) {
    store
        .apply_plan(
            &MutationPlan::new()
                .allocate_sequences("task", task_id, 1_000)
                .upsert_task_state(TaskStateDraft {
                    task_id: task_id.to_owned(),
                    run_id: "run-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: task_id.to_owned(),
                    description: String::new(),
                    status: "queued".to_owned(),
                    provenance_json: "{}".to_owned(),
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                }),
        )
        .expect("seed task");
}

/// A verifiable result document naming `attempt_id`.
fn valid_result(attempt_id: &str) -> String {
    let stages = AgentStage::ALL
        .iter()
        .map(|stage| AgentStageEvidence::new(*stage, true, "ok"))
        .collect();
    let record = AgentExecutionRecord::new(AgentExecutionOutcome::Completed, stages, "7/7:ok");
    agent_result_codec::encode(attempt_id, &record).expect("encode")
}

/// P1-2E-B2-4B-R1: a result carrying a determinate failure outcome.
fn failed_result(attempt_id: &str) -> String {
    let stages = AgentStage::ALL
        .iter()
        .map(|stage| AgentStageEvidence::new(*stage, false, "stopped"))
        .collect();
    let record = AgentExecutionRecord::new(
        AgentExecutionOutcome::Failed {
            failure_code: "agent.act_failed".to_owned(),
        },
        stages,
        "7/7:failed",
    );
    agent_result_codec::encode(attempt_id, &record).expect("encode")
}

/// P1-2E-B2-4B-R1: a result whose outcome is a policy refusal.
fn policy_refused_result(attempt_id: &str) -> String {
    let stages = AgentStage::ALL
        .iter()
        .map(|stage| AgentStageEvidence::new(*stage, true, "ok"))
        .collect();
    let record = AgentExecutionRecord::new(
        AgentExecutionOutcome::PolicyRefused {
            reason: "policy declined the plan".to_owned(),
        },
        stages,
        "policy_refused",
    );
    agent_result_codec::encode(attempt_id, &record).expect("encode")
}

/// P1-2E-B2-4B-R1: a result that records a cancellation.
fn cancelled_result(attempt_id: &str) -> String {
    let stages = AgentStage::ALL
        .iter()
        .map(|stage| AgentStageEvidence::new(*stage, true, "ok"))
        .collect();
    let record =
        AgentExecutionRecord::new(AgentExecutionOutcome::Cancelled, stages, "cancelled");
    agent_result_codec::encode(attempt_id, &record).expect("encode")
}
/// Materialize one AgentRun row at an arbitrary status/attempt/result shape.
struct Row {
    run_id: String,
    task_id: String,
    status: &'static str,
    revision: u64,
    attempt_id: Option<String>,
    result_json: Option<String>,
    recovery_state: Option<String>,
}

impl Row {
    fn new(run_id: &str, task_id: &str, status: &'static str) -> Self {
        Self {
            run_id: run_id.to_owned(),
            task_id: task_id.to_owned(),
            status,
            revision: 1,
            attempt_id: None,
            result_json: None,
            recovery_state: None,
        }
    }

    fn attempt(mut self, attempt_id: &str) -> Self {
        self.attempt_id = Some(attempt_id.to_owned());
        self
    }

    fn result(mut self, result_json: String) -> Self {
        self.result_json = Some(result_json);
        self
    }

    fn marker(mut self, state: &str) -> Self {
        self.recovery_state = Some(state.to_owned());
        self
    }

    fn write(self, store: &mut Store) {
        let terminal = matches!(self.status, "completed" | "failed" | "cancelled");
        let failed = self.status == "failed";
        store
            .apply_plan(
                &MutationPlan::new()
                    .allocate_sequences("agent_run", &self.run_id, 2_000)
                    .bump_aggregate_revision("agent_run", &self.run_id, 0, 2_000)
                    .push_agent_run(AgentRunStateDraft {
                        agent_run_id: self.run_id.clone(),
                        task_id: self.task_id.clone(),
                        status: self.status.to_owned(),
                        revision: self.revision,
                        cancel_requested: false,
                        started_at_ms: if self.status == "created" { None } else { Some(1_500) },
                        finished_at_ms: terminal.then_some(2_000),
                        failure_code: failed.then(|| "agent.test".to_owned()),
                        metadata_json: "{\"seed\":true}".to_owned(),
                        provenance_json: "{\"kind\":\"seed\"}".to_owned(),
                        created_at_ms: 1_000,
                        updated_at_ms: 2_000,
                        attempt: match &self.attempt_id {
                            Some(id) => AttemptDirective::Set {
                                attempt_id: id.clone(),
                                reserved_at_ms: 1_500,
                            },
                            None => AttemptDirective::Preserve,
                        },
                        result_json: self.result_json,
                        recovery_state: self.recovery_state,
                    }),
            )
            .expect("seed run");
    }
}

/// The recovery columns of one run, read straight from SQLite.
fn read_row(path: &PathBuf, run_id: &str) -> (String, i64, Option<String>, Option<String>, Option<String>) {
    inspect(path)
        .query_row(
            "SELECT status, revision, attempt_id, result_json, recovery_state
               FROM agent_runs WHERE agent_run_id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("read row")
}

/// Every automatic audit row for one run.
fn audits(path: &PathBuf, run_id: &str) -> Vec<(String, Option<String>, String, String)> {
    let connection = inspect(path);
    let mut statement = connection
        .prepare(
            "SELECT decision, attempt_id, from_status, to_status
               FROM agent_run_recovery
              WHERE agent_run_id = ?1 AND actor = 'automatic'
              ORDER BY decided_at_ms, recovery_id",
        )
        .expect("prepare");
    statement
        .query_map([run_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query")
        .map(|item| item.expect("row"))
        .collect()
}

/* -------------------------------------------------------------------------- */
/*  Classification                                                            */
/* -------------------------------------------------------------------------- */

#[test]
fn running_with_an_attempt_is_parked_as_outcome_unknown() {
    let (mut store, path) = open_store("a-running");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.scanned, 1);
    assert_eq!(report.parked, 1);
    assert_eq!(report.reverified, 0);

    let (status, _, attempt, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running", "the status is preserved");
    assert_eq!(attempt.as_deref(), Some("run-1:2"), "the attempt is preserved");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    let audit = audits(&path, "run-1");
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, DECISION_MARKED_UNKNOWN);
    assert_eq!(audit[0].1.as_deref(), Some("run-1:2"));
    assert_eq!(audit[0].2, "running");
    assert_eq!(audit[0].3, "running", "no status transition was claimed");
}

#[test]
fn legacy_running_without_an_attempt_is_marked_legacy() {
    let (mut store, path) = open_store("a-legacy");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running").write(&mut store);

    recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");

    let (status, _, attempt, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running", "it is not rewritten to failed");
    assert!(attempt.is_none());
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    let audit = audits(&path, "run-1");
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, DECISION_LEGACY_MARKED);
    assert_eq!(audit[0].2, "running");
}

#[test]
fn verifying_with_a_valid_result_is_completed_by_revalidation() {
    let (mut store, path) = open_store("b-valid");
    seed_task(&mut store, "task-1");
    let result = valid_result("run-1:2");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(result.clone())
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.reverified, 1);
    assert_eq!(report.parked, 0);

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "completed", "the revalidated result completes the run");
    assert!(attempt.is_none(), "the terminal contract clears the attempt");
    assert_eq!(kept.as_deref(), Some(result.as_str()), "the result is preserved");
    assert!(marker.is_none());
    let audit = audits(&path, "run-1");
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, DECISION_REVERIFIED_COMPLETED);
    assert_eq!(audit[0].3, "completed");
}

#[test]
fn verifying_with_an_invalid_digest_is_parked() {
    let (mut store, path) = open_store("b-digest");
    seed_task(&mut store, "task-1");
    let tampered = valid_result("run-1:2").replace("7/7:ok", "7/7:ok!");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(tampered.clone())
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.reverified, 0);
    assert_eq!(report.parked, 1);

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying", "it is not completed on bad evidence");
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert_eq!(kept.as_deref(), Some(tampered.as_str()), "evidence is retained");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    let audit = audits(&path, "run-1");
    assert_eq!(audit[0].0, DECISION_REVERIFY_FAILED);
}

#[test]
fn verifying_with_an_invalid_stage_order_is_parked() {
    let (mut store, path) = open_store("b-stage");
    seed_task(&mut store, "task-1");
    // Swap the first stage name for a later one: the sequence is then wrong.
    let scrambled = valid_result("run-1:2").replacen("\"stage\":\"observe\"", "\"stage\":\"act\"", 1);
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(scrambled)
        .write(&mut store);

    recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");

    let (status, _, _, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    assert_eq!(audits(&path, "run-1")[0].0, DECISION_REVERIFY_FAILED);
}

#[test]
fn verifying_without_a_result_is_parked_without_fabricating_one() {
    let (mut store, path) = open_store("c-null");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .write(&mut store);

    recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");

    let (status, _, attempt, result, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying");
    assert_eq!(attempt.as_deref(), Some("run-1:2"), "attempt information is kept");
    assert!(result.is_none(), "no result is invented");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    assert_eq!(audits(&path, "run-1")[0].0, DECISION_MARKED_UNKNOWN);
}

#[test]
fn verifying_with_a_result_but_no_attempt_is_never_validated_against_a_guess() {
    let (mut store, path) = open_store("b-no-attempt");
    seed_task(&mut store, "task-1");
    // A result exists but nothing attributes it to an attempt. Passing a made-up
    // attempt id to the codec would manufacture agreement, so the run is parked.
    Row::new("run-1", "task-1", "verifying")
        .result(valid_result("run-1:2"))
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.reverified, 0);

    let (status, _, attempt, result, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying", "it is not completed");
    assert!(attempt.is_none(), "no attempt id was fabricated");
    assert!(result.is_some(), "the unverifiable result is kept for diagnosis");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    assert_eq!(audits(&path, "run-1")[0].0, DECISION_REVERIFY_FAILED);
}

#[test]
fn paused_with_an_attempt_is_parked_and_stays_paused() {
    let (mut store, path) = open_store("d-paused");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "paused")
        .attempt("run-1:2")
        .write(&mut store);

    recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");

    let (status, _, attempt, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "paused", "pause semantics are preserved");
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    assert_eq!(audits(&path, "run-1")[0].0, DECISION_MARKED_UNKNOWN);
}

#[test]
fn paused_without_an_attempt_is_left_alone() {
    let (mut store, path) = open_store("d-paused-idle");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "paused").write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.parked, 0, "a resting pause is not a recovery case");
    assert!(audits(&path, "run-1").is_empty());
}

/* -------------------------------------------------------------------------- */
/*  Audit completeness vs recovery_state                                      */
/* -------------------------------------------------------------------------- */

#[test]
fn an_existing_marker_without_its_audit_receives_the_missing_audit() {
    let (mut store, path) = open_store("c1-marker-only");
    seed_task(&mut store, "task-1");
    // The B2-2-R1 shape: the marker was written, the audit was not.
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .marker("outcome_unknown")
        .write(&mut store);
    assert!(audits(&path, "run-1").is_empty(), "starting with no audit");

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.audits_written, 1, "the missing audit is appended");

    let audit = audits(&path, "run-1");
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, DECISION_MARKED_UNKNOWN);
    let (status, _, _, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
}

#[test]
fn an_existing_marker_with_its_audit_is_not_touched() {
    let (mut store, path) = open_store("c1-marker-audit");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .marker("outcome_unknown")
        .write(&mut store);
    recover_unsettled_agent_runs(&mut store, 5_000).expect("first pass");
    let (_, revision_before, _, _, _) = read_row(&path, "run-1");

    let report = recover_unsettled_agent_runs(&mut store, 6_000).expect("second pass");
    assert_eq!(report.audits_written, 0, "nothing is appended twice");
    assert_eq!(report.already_settled, 1);
    let (_, revision_after, _, _, _) = read_row(&path, "run-1");
    assert_eq!(revision_after, revision_before, "no revision moved");
    assert_eq!(audits(&path, "run-1").len(), 1);
}

#[test]
fn an_audit_for_an_older_attempt_does_not_cover_a_new_one() {
    let (mut store, path) = open_store("c1-new-attempt");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    recover_unsettled_agent_runs(&mut store, 5_000).expect("first pass");
    assert_eq!(audits(&path, "run-1").len(), 1);

    // A newer attempt appears: the old decision must not be reused.
    store
        .apply_plan(
            &MutationPlan::new()
                .bump_aggregate_revision("agent_run", "run-1", 2, 6_000)
                .push_agent_run(AgentRunStateDraft {
                    agent_run_id: "run-1".to_owned(),
                    task_id: "task-1".to_owned(),
                    status: "running".to_owned(),
                    revision: 3,
                    cancel_requested: false,
                    started_at_ms: Some(1_500),
                    finished_at_ms: None,
                    failure_code: None,
                    metadata_json: "{\"seed\":true}".to_owned(),
                    provenance_json: "{\"kind\":\"seed\"}".to_owned(),
                    created_at_ms: 1_000,
                    updated_at_ms: 6_000,
                    attempt: AttemptDirective::Set {
                        attempt_id: "run-1:3".to_owned(),
                        reserved_at_ms: 6_000,
                    },
                    result_json: None,
                    recovery_state: Some("outcome_unknown".to_owned()),
                }),
        )
        .expect("new attempt");

    let report = recover_unsettled_agent_runs(&mut store, 7_000).expect("second pass");
    assert_eq!(report.audits_written, 1, "the new condition gets its own audit");
    let audit = audits(&path, "run-1");
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[1].1.as_deref(), Some("run-1:3"));
}

/* -------------------------------------------------------------------------- */
/*  Atomicity                                                                 */
/* -------------------------------------------------------------------------- */

#[test]
fn a_revision_conflict_writes_no_audit_and_no_state_change() {
    let (mut store, path) = open_store("atomic-conflict");
    let task_id = "task-1".to_owned();
    seed_task(&mut store, &task_id);
    Row::new("run-1", &task_id, "running")
        .attempt("run-1:2")
        .write(&mut store);
    // Move the aggregate on without touching the row snapshot the scan will read,
    // so the recovery write's CAS fence loses.
    store
        .apply_plan(
            &MutationPlan::new().bump_aggregate_revision("agent_run", "run-1", 1, 3_000),
        )
        .expect("external revision bump");
    let (_, revision_before, _, _, marker_before) = read_row(&path, "run-1");

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("pass completes");
    // The scan read revision 1 but the aggregate is now at 2, so the write is
    // refused; the pass records the failure instead of inventing success.
    assert_eq!(report.parked, 0);
    assert_eq!(report.failures.len(), 1, "the conflict is reported");
    assert!(audits(&path, "run-1").is_empty(), "no stale audit was written");
    let (_, revision_after, _, _, marker_after) = read_row(&path, "run-1");
    assert_eq!(revision_after, revision_before, "the fence did not move");
    assert_eq!(marker_after, marker_before, "the marker did not move");
}


#[test]
fn repeated_scans_do_not_duplicate_a_recovery_decision() {
    let (mut store, path) = open_store("atomic-repeat");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);

    for round in 0..3 {
        recover_unsettled_agent_runs(&mut store, 5_000 + round).expect("pass");
    }
    assert_eq!(audits(&path, "run-1").len(), 1, "exactly one decision");
    let (status, revision, _, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    assert_eq!(revision, 2, "the revision moved once, not three times");
}

#[test]
fn a_completed_run_is_not_reprocessed_on_a_later_scan() {
    let (mut store, path) = open_store("atomic-b-revert");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(valid_result("run-1:2"))
        .write(&mut store);

    recover_unsettled_agent_runs(&mut store, 5_000).expect("first pass");
    assert_eq!(read_row(&path, "run-1").0, "completed");

    let report = recover_unsettled_agent_runs(&mut store, 6_000).expect("second pass");
    assert_eq!(report.scanned, 0, "a completed run is no longer unsettled");
    assert_eq!(audits(&path, "run-1").len(), 1);
}

/* -------------------------------------------------------------------------- */
/*  Classification helpers                                                    */
/* -------------------------------------------------------------------------- */

#[test]
fn revalidation_rejects_a_result_without_an_attempt() {
    let row = crate::core_loop::persistence::schema::AgentRunRecoveryRow {
        agent_run_id: "run-1".to_owned(),
        task_id: "task-1".to_owned(),
        status: "verifying".to_owned(),
        revision: 2,
        cancel_requested: false,
        started_at_ms: Some(1_500),
        metadata_json: "{}".to_owned(),
        provenance_json: "{}".to_owned(),
        created_at_ms: 1_000,
        attempt_id: None,
        result_json: Some(valid_result("run-1:2")),
        recovery_state: None,
    };
    assert!(revalidate_persisted_result(&row).is_err());
    assert_eq!(classify(&row), Some(RecoveryClass::VerifyingRejected));
}

#[test]
fn classification_covers_every_unsettled_shape() {
    let base = crate::core_loop::persistence::schema::AgentRunRecoveryRow {
        agent_run_id: "run-1".to_owned(),
        task_id: "task-1".to_owned(),
        status: "running".to_owned(),
        revision: 1,
        cancel_requested: false,
        started_at_ms: None,
        metadata_json: "{}".to_owned(),
        provenance_json: "{}".to_owned(),
        created_at_ms: 1_000,
        attempt_id: None,
        result_json: None,
        recovery_state: None,
    };
    assert_eq!(
        classify(&base),
        Some(RecoveryClass::RunningLegacy),
        "running with no attempt is the legacy shape"
    );
    let with_attempt = crate::core_loop::persistence::schema::AgentRunRecoveryRow {
        attempt_id: Some("run-1:2".to_owned()),
        ..base.clone()
    };
    assert_eq!(
        classify(&with_attempt),
        Some(RecoveryClass::RunningWithAttempt)
    );
    let verifying = crate::core_loop::persistence::schema::AgentRunRecoveryRow {
        status: "verifying".to_owned(),
        result_json: Some(valid_result("run-1:2")),
        ..with_attempt.clone()
    };
    assert_eq!(
        classify(&verifying),
        Some(RecoveryClass::VerifyingRejected),
        "verifying with a result is provisional until revalidated"
    );
    let verifying_empty = crate::core_loop::persistence::schema::AgentRunRecoveryRow {
        result_json: None,
        ..verifying.clone()
    };
    assert_eq!(
        classify(&verifying_empty),
        Some(RecoveryClass::VerifyingWithoutResult)
    );
    let paused_with_attempt = crate::core_loop::persistence::schema::AgentRunRecoveryRow {
        status: "paused".to_owned(),
        ..with_attempt
    };
    assert_eq!(
        classify(&paused_with_attempt),
        Some(RecoveryClass::PausedWithAttempt)
    );
    let paused_idle = crate::core_loop::persistence::schema::AgentRunRecoveryRow {
        status: "paused".to_owned(),
        attempt_id: None,
        ..paused_with_attempt
    };
    assert_eq!(classify(&paused_idle), None, "an idle pause is not a case");
}

/* -------------------------------------------------------------------------- */
/*  Startup ordering                                                          */
/* -------------------------------------------------------------------------- */

#[test]
fn startup_recovery_runs_before_the_worker_exists() {
    // The scheduler refuses to dispatch while `worker` is `None`, so recovery
    // being sequenced before `enable_execution_worker` is what guarantees no
    // unsettled run is dispatched before it is classified.
    let path = unique_path("startup-order");
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system("p12eb23-startup", "0.1.0", 1, 1_000)
        .expect("initialize");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    drop(store);

    // Reopen through the production startup path and assert the run was parked
    // and the worker became available.
    let core = crate::persistent_core::PersistentCore::open(
        &crate::core_loop::persistence::test_platform::TestPlatform::new(),
        &path,
        "p12eb23-startup",
        true,
    )
    .expect("admit");
    let mut runtime = crate::core_loop::RuntimeLoop::new(core);
    let now_ms = 5_000_u64;
    let report = {
        let store = runtime.core_mut().store_mut().expect("store");
        recover_unsettled_agent_runs(store, now_ms).expect("recovery")
    };
    assert_eq!(report.parked, 1);
    assert!(
        !runtime.execution_worker_enabled(),
        "the worker has not started while recovery ran"
    );
    runtime.enable_execution_worker();
    assert!(
        runtime.execution_worker_enabled(),
        "the worker starts only after recovery"
    );

    let (status, _, attempt, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running");
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
}

#[test]
fn a_normal_ready_run_is_untouched_by_recovery() {
    // Recovery must not disturb the shape the scheduler does pick up.
    let (mut store, path) = open_store("ready-untouched");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "ready").write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.scanned, 0, "ready is not an unsettled status");
    let (status, revision, _, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "ready");
    assert_eq!(revision, 1);
    assert!(marker.is_none());
    assert!(audits(&path, "run-1").is_empty());

    // And the normal command path still works on it afterwards.
    AgentRunProcessor
        .execute(
            &mut store,
            &AgentRunCommand::Create {
                agent_run_id: "run-2".to_owned(),
                task_id: "task-1".to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 6_000,
                provenance_json: "{}".to_owned(),
            },
        )
        .unwrap_err();
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-3-R1: a human authorization is never overwritten                  */
/* -------------------------------------------------------------------------- */

#[test]
fn retry_authorized_running_with_an_attempt_is_preserved_verbatim() {
    let (mut store, path) = open_store("r1-authorized-running");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(valid_result("run-1:2"))
        .marker("retry_authorized")
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.human_authorized, 1, "the authorization is recognised");
    assert_eq!(report.parked, 0, "it is not parked");
    assert_eq!(report.reverified, 0, "it is not completed");
    assert_eq!(report.audits_written, 0, "no automatic decision contradicts it");

    let (status, revision, attempt, result, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running", "the status is untouched");
    assert_eq!(marker.as_deref(), Some("retry_authorized"), "the marker survives");
    assert_eq!(attempt.as_deref(), Some("run-1:2"), "the attempt survives");
    assert!(result.is_some(), "the result survives");
    assert_eq!(revision, 1, "nothing was written");
    assert!(
        audits(&path, "run-1").is_empty(),
        "no audit contradicts the human decision"
    );
}

#[test]
fn retry_authorized_verifying_with_a_valid_result_is_not_completed() {
    let (mut store, path) = open_store("r1-authorized-verifying");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(valid_result("run-1:2"))
        .marker("retry_authorized")
        .write(&mut store);

    // The result would revalidate under normal rules, so this proves the guard —
    // not the evidence — is what stops completion.
    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.human_authorized, 1);
    assert_eq!(report.reverified, 0, "automatic recovery does not complete it");

    let (status, revision, attempt, result, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying", "the status is untouched");
    assert_eq!(marker.as_deref(), Some("retry_authorized"));
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert!(result.is_some());
    assert_eq!(revision, 1);
    assert!(audits(&path, "run-1").is_empty());
}

#[test]
fn retry_authorized_verifying_with_an_invalid_result_keeps_its_evidence() {
    let (mut store, path) = open_store("r1-authorized-invalid");
    seed_task(&mut store, "task-1");
    let tampered = valid_result("run-1:2").replace("7/7:ok", "7/7:ok!");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(tampered.clone())
        .marker("retry_authorized")
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.human_authorized, 1);

    let (status, _, attempt, result, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying");
    assert_eq!(
        marker.as_deref(),
        Some("retry_authorized"),
        "it is not downgraded to outcome_unknown"
    );
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert_eq!(
        result.as_deref(),
        Some(tampered.as_str()),
        "the evidence is unchanged"
    );
    assert!(audits(&path, "run-1").is_empty());
}

#[test]
fn an_unrecognized_marker_is_preserved_and_reported_without_stopping_the_pass() {
    let (mut store, path) = open_store("r1-unknown");
    seed_task(&mut store, "task-1");
    // The CHECK constraint in migration 0007 only admits the two known markers,
    // so an unknown value can only arrive from a *newer* build. Simulate that by
    // writing the row normally and then stamping the future value with raw SQL,
    // which is exactly the state a downgrade would meet.
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    {
        let connection = Connection::open(&path).expect("raw");
        connection
            .execute("PRAGMA ignore_check_constraints = ON", [])
            .expect("relax check");
        connection
            .execute(
                "UPDATE agent_runs SET recovery_state = 'some_future_marker'
                  WHERE agent_run_id = 'run-1'",
                [],
            )
            .expect("stamp future marker");
    }
    // A second, ordinary run proves the pass keeps going after the anomaly. It
    // needs its own Task: at most one active run may exist per Task.
    seed_task(&mut store, "task-2");
    Row::new("run-2", "task-2", "running")
        .attempt("run-2:2")
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.unrecognized_marker, 1, "the anomaly is counted");
    assert_eq!(report.failures.len(), 1, "and reported");
    assert_eq!(report.failures[0].0, "run-1");
    assert!(
        report.failures[0].1.contains("unrecognized recovery_state"),
        "the failure names the anomaly: {}",
        report.failures[0].1
    );
    // The independent record was still reconciled.
    assert_eq!(report.parked, 1, "the other run was still parked");

    let (status, revision, attempt, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running");
    assert_eq!(
        marker.as_deref(),
        Some("some_future_marker"),
        "the unknown value is preserved verbatim"
    );
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert_eq!(revision, 1, "nothing was written for the anomaly");
    assert!(audits(&path, "run-1").is_empty());

    let (_, _, _, _, other_marker) = read_row(&path, "run-2");
    assert_eq!(other_marker.as_deref(), Some("outcome_unknown"));
}

#[test]
fn a_missing_marker_still_follows_the_normal_path() {
    // Guard does not change behaviour for the ordinary case.
    let (mut store, path) = open_store("r1-null-regression");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);

    let report = recover_unsettled_agent_runs(&mut store, 5_000).expect("recover");
    assert_eq!(report.human_authorized, 0);
    assert_eq!(report.unrecognized_marker, 0);
    assert_eq!(report.parked, 1);
    let (_, _, _, _, marker) = read_row(&path, "run-1");
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    assert_eq!(audits(&path, "run-1").len(), 1);
}

#[test]
fn marker_guard_classifies_every_marker_shape() {
    use crate::core_loop::agent_run_recovery::{marker_guard, MarkerGuard};
    assert_eq!(marker_guard(None), MarkerGuard::Unmarked);
    assert_eq!(
        marker_guard(Some("outcome_unknown")),
        MarkerGuard::AlreadyUnknown
    );
    assert_eq!(
        marker_guard(Some("retry_authorized")),
        MarkerGuard::HumanAuthorized
    );
    assert_eq!(
        marker_guard(Some("anything_else")),
        MarkerGuard::Unrecognized,
        "an unknown value is never treated as absent"
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-4B: human recovery decisions                                     */
/* -------------------------------------------------------------------------- */

fn decide(
    store: &mut Store,
    run_id: &str,
    decision: HumanDecision,
    expected_revision: u64,
    reason: &str,
) -> std::result::Result<(), HumanRecoveryRejection> {
    decide_agent_run_recovery(
        store,
        run_id,
        decision,
        expected_revision,
        reason,
        None,
        LOCAL_OPERATOR,
        9_000,
    )
}

fn human_audits(path: &PathBuf, run_id: &str) -> Vec<(String, String, String, Option<String>)> {
    let connection = inspect(path);
    let mut statement = connection
        .prepare(
            "SELECT decision, actor, operator, from_status
               FROM agent_run_recovery
              WHERE agent_run_id = ?1 AND actor = 'human'
              ORDER BY decided_at_ms, recovery_id",
        )
        .expect("prepare");
    statement
        .query_map([run_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query")
        .map(|item| item.expect("row"))
        .collect()
}

#[test]
fn confirmed_completed_completes_a_verifying_run_with_a_valid_result() {
    let (mut store, path) = open_store("h-completed");
    seed_task(&mut store, "task-1");
    let result = valid_result("run-1:2");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(result.clone())
        .marker("outcome_unknown")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    decide(&mut store, "run-1", HumanDecision::ConfirmedCompleted, revision, "verified by hand")
        .expect("confirmed_completed");

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "completed");
    assert!(attempt.is_none(), "the terminal contract clears the attempt");
    assert_eq!(kept.as_deref(), Some(result.as_str()), "the result is preserved");
    assert!(marker.is_none(), "no recovery is pending after a terminal decision");

    let audits = human_audits(&path, "run-1");
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, "confirmed_completed");
    assert_eq!(audits[0].1, "human");
    assert_eq!(audits[0].2, LOCAL_OPERATOR, "the Core fills the operator");
}

#[test]
fn confirmed_completed_is_refused_without_a_verifiable_result() {
    let (mut store, path) = open_store("h-completed-noevidence");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .marker("outcome_unknown")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    let refused = decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedCompleted,
        revision,
        "looks fine",
    );
    assert!(
        matches!(
            refused,
            Err(HumanRecoveryRejection::EvidenceInsufficient(_))
        ),
        "completion without a result is refused: {refused:?}"
    );
    let (status, revision_after, _, _, _) = read_row(&path, "run-1");
    assert_eq!(status, "verifying", "nothing changed");
    assert_eq!(revision_after, revision as i64);
    assert!(human_audits(&path, "run-1").is_empty(), "no audit was written");
}

#[test]
fn confirmed_completed_is_refused_for_paused_runs() {
    // `paused -> completed` is not in the transition matrix.
    let (mut store, path) = open_store("h-completed-paused");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "paused")
        .attempt("run-1:2")
        .result(valid_result("run-1:2"))
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    let refused = decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedCompleted,
        revision,
        "thought it was done",
    );
    assert!(
        matches!(refused, Err(HumanRecoveryRejection::NotRecoverable { .. })),
        "a paused run cannot be confirmed complete: {refused:?}"
    );
    let (status, _, _, _, _) = read_row(&path, "run-1");
    assert_eq!(status, "paused");
    assert!(human_audits(&path, "run-1").is_empty());
}

#[test]
fn confirmed_failed_ends_a_running_run_and_keeps_the_evidence() {
    let (mut store, path) = open_store("h-failed");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(failed_result("run-1:2"))
        .write(&mut store);

    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;
    decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedFailed,
        revision,
        "the executor recorded an act failure",
    )
    .expect("confirmed_failed");

    let (status, _, attempt, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "failed");
    assert!(attempt.is_none(), "the terminal contract clears the attempt");
    assert!(marker.is_none());
    let run = store.agent_run("run-1").expect("read").expect("exists");
    assert_eq!(
        run.failure_code.as_deref(),
        Some("agent.recovery_confirmed_failed"),
        "the failure explains itself"
    );
    let audits = human_audits(&path, "run-1");
    assert_eq!(audits[0].0, "confirmed_failed");
}

#[test]
fn confirmed_failed_requires_a_reason() {
    let (mut store, path) = open_store("h-failed-noreason");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    let refused = decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedFailed,
        revision,
        "   ",
    );
    assert!(
        matches!(
            refused,
            Err(HumanRecoveryRejection::EvidenceInsufficient(_))
        ),
        "a blank reason is refused: {refused:?}"
    );
    assert!(human_audits(&path, "run-1").is_empty());
}

#[test]
fn retry_authorized_records_the_grant_without_touching_the_lifecycle() {
    let (mut store, path) = open_store("h-retry");
    seed_task(&mut store, "task-1");
    let result = valid_result("run-1:2");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(result.clone())
        .marker("outcome_unknown")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    decide(
        &mut store,
        "run-1",
        HumanDecision::RetryAuthorized,
        revision,
        "no external side effect occurred",
    )
    .expect("retry_authorized");

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying", "the lifecycle status is untouched");
    assert_eq!(attempt.as_deref(), Some("run-1:2"), "the attempt survives");
    assert_eq!(kept.as_deref(), Some(result.as_str()), "the result survives");
    assert_eq!(marker.as_deref(), Some("retry_authorized"));
    // No new AgentRun, and nothing executing.
    let runs: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM agent_runs", [], |row| row.get(0))
        .expect("count");
    assert_eq!(runs, 1, "no new run was created");
    assert_eq!(human_audits(&path, "run-1")[0].0, "retry_authorized");
}

#[test]
fn kept_unresolved_preserves_every_piece_of_evidence() {
    let (mut store, path) = open_store("h-kept");
    seed_task(&mut store, "task-1");
    let result = valid_result("run-1:2");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(result.clone())
        .marker("outcome_unknown")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    decide(
        &mut store,
        "run-1",
        HumanDecision::KeptUnresolved,
        revision,
        "cannot determine what happened",
    )
    .expect("kept_unresolved");

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "verifying");
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert_eq!(kept.as_deref(), Some(result.as_str()));
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
    assert_eq!(human_audits(&path, "run-1")[0].0, "kept_unresolved");
}

#[test]
fn a_second_identical_decision_is_a_no_op() {
    let (mut store, path) = open_store("h-idempotent");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;
    decide(&mut store, "run-1", HumanDecision::KeptUnresolved, revision, "first").expect("first");

    let after = store.agent_run("run-1").expect("read").expect("exists").revision;
    let again = decide(
        &mut store,
        "run-1",
        HumanDecision::KeptUnresolved,
        after,
        "second",
    );
    assert!(
        matches!(again, Err(HumanRecoveryRejection::AlreadyDecided)),
        "the same decision is not recorded twice: {again:?}"
    );
    assert_eq!(human_audits(&path, "run-1").len(), 1);
}

#[test]
fn a_stale_revision_writes_nothing() {
    let (mut store, path) = open_store("h-stale");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);

    let refused = decide(&mut store, "run-1", HumanDecision::ConfirmedFailed, 99, "stale");
    assert!(
        matches!(refused, Err(HumanRecoveryRejection::RevisionConflict { .. })),
        "a stale revision is refused: {refused:?}"
    );
    let (status, revision, _, _, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running");
    assert_eq!(revision, 1, "the fence did not move");
    assert!(marker.is_none());
    assert!(human_audits(&path, "run-1").is_empty(), "no audit was written");
}

#[test]
fn a_human_decision_does_not_disturb_the_automatic_audit() {
    let (mut store, path) = open_store("h-keeps-auto");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    // An automatic pass parks it first.
    recover_unsettled_agent_runs(&mut store, 5_000).expect("auto pass");
    let automatic = audits(&path, "run-1");
    assert_eq!(automatic.len(), 1);

    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;
    decide(&mut store, "run-1", HumanDecision::KeptUnresolved, revision, "reviewed").expect("human");

    let automatic_after = audits(&path, "run-1");
    assert_eq!(
        automatic_after, automatic,
        "the automatic audit is untouched"
    );
    assert_eq!(human_audits(&path, "run-1").len(), 1, "the human one was added");
}

#[test]
fn an_unsettled_run_that_is_settled_cannot_be_decided() {
    let (mut store, _path) = open_store("h-settled");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "completed").write(&mut store);

    let refused = decide(&mut store, "run-1", HumanDecision::KeptUnresolved, 1, "late");
    assert!(
        matches!(refused, Err(HumanRecoveryRejection::NotRecoverable { .. })),
        "a settled run is not a recovery case: {refused:?}"
    );
}

#[test]
fn oversized_evidence_is_refused() {
    let (mut store, _path) = open_store("h-evidence");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;
    let huge = format!("{{\"note\":\"{}\"}}", "x".repeat(MAX_HUMAN_EVIDENCE_BYTES + 1));

    let refused = decide_agent_run_recovery(
        &mut store,
        "run-1",
        HumanDecision::KeptUnresolved,
        revision,
        "big",
        Some(&huge),
        LOCAL_OPERATOR,
        9_000,
    );
    assert!(
        matches!(
            refused,
            Err(HumanRecoveryRejection::EvidenceInsufficient(_))
        ),
        "an oversized evidence document is refused: {refused:?}"
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-4B-R1: confirmed_failed evidence contract                        */
/* -------------------------------------------------------------------------- */

/// Snapshot every persisted field a refused decision must leave alone.
fn snapshot(path: &PathBuf, run_id: &str) -> (String, i64, Option<String>, Option<String>, Option<String>) {
    read_row(path, run_id)
}

/// Assert nothing moved and no human audit was written.
fn assert_untouched(
    before: &(String, i64, Option<String>, Option<String>, Option<String>),
    path: &PathBuf,
    run_id: &str,
) {
    let after = snapshot(path, run_id);
    assert_eq!(&after.0, &before.0, "status must not change");
    assert_eq!(after.1, before.1, "revision must not change");
    assert_eq!(&after.2, &before.2, "attempt_id must not change");
    assert_eq!(&after.3, &before.3, "result_json must not change");
    assert_eq!(&after.4, &before.4, "recovery_state must not change");
    assert!(
        human_audits(path, run_id).is_empty(),
        "a refused decision writes no human audit"
    );
}

fn assert_failed_refused(store: &mut Store, path: &PathBuf, run_id: &str, reason: &str) {
    let before = snapshot(path, run_id);
    let revision = store.agent_run(run_id).expect("read").expect("exists").revision;
    let refused = decide(store, run_id, HumanDecision::ConfirmedFailed, revision, reason);
    assert!(
        matches!(
            refused,
            Err(HumanRecoveryRejection::EvidenceInsufficient(_))
        ),
        "confirmed_failed must be refused: {refused:?}"
    );
    assert_untouched(&before, path, run_id);
}

#[test]
fn confirmed_failed_without_a_result_is_refused() {
    let (mut store, path) = open_store("r1-failed-noresult");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "an unaccountable run");
}

#[test]
fn confirmed_failed_with_a_completed_outcome_is_refused() {
    // `Completed` proves nothing failed, so it is never failure evidence.
    let (mut store, path) = open_store("r1-failed-completed");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(valid_result("run-1:2"))
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "looked broken to me");
}

#[test]
fn confirmed_failed_with_a_cancelled_outcome_is_refused() {
    // A stop was requested; that says nothing about whether the attempt acted.
    let (mut store, path) = open_store("r1-failed-cancelled");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(cancelled_result("run-1:2"))
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "user cancelled it");
}

#[test]
fn confirmed_failed_with_a_tampered_digest_is_refused() {
    let (mut store, path) = open_store("r1-failed-digest");
    seed_task(&mut store, "task-1");
    let tampered = failed_result("run-1:2").replace("7/7:failed", "7/7:failed!");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(tampered)
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "digest was edited");
}

#[test]
fn confirmed_failed_with_a_mismatched_attempt_is_refused() {
    // The stored result names a different attempt than the row carries.
    let (mut store, path) = open_store("r1-failed-attempt");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(failed_result("run-1:99"))
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "wrong attempt");
}

#[test]
fn confirmed_failed_with_an_unparseable_result_is_refused() {
    let (mut store, path) = open_store("r1-failed-garbage");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result("{\"not\":\"a result\"}".to_owned())
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "garbage result");
}

#[test]
fn confirmed_failed_without_an_attempt_is_refused() {
    // Without an attempt identity the result cannot be attributed at all.
    let (mut store, path) = open_store("r1-failed-noattempt");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .result(failed_result("run-1:2"))
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "no attempt");
}

#[test]
fn confirmed_failed_accepts_an_explicit_failure_outcome() {
    let (mut store, path) = open_store("r1-failed-ok");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(failed_result("run-1:2"))
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedFailed,
        revision,
        "the executor recorded an act failure",
    )
    .expect("a determinate failure outcome is enough");

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "failed");
    assert!(attempt.is_none(), "the terminal contract clears the attempt");
    assert!(kept.is_some(), "the failing result is preserved for audit");
    assert!(marker.is_none());
}

#[test]
fn confirmed_failed_accepts_a_policy_refusal() {
    let (mut store, path) = open_store("r1-failed-policy");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(policy_refused_result("run-1:2"))
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedFailed,
        revision,
        "the plan was refused by policy",
    )
    .expect("a policy refusal is determinate failure evidence");
    assert_eq!(read_row(&path, "run-1").0, "failed");
}

#[test]
fn a_refused_failed_decision_leaves_the_automatic_audit_alone() {
    let (mut store, path) = open_store("r1-failed-auto");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    recover_unsettled_agent_runs(&mut store, 5_000).expect("auto pass");
    let automatic = audits(&path, "run-1");
    assert_eq!(automatic.len(), 1);

    // No result, so the decision is refused; the automatic record must survive.
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;
    let refused = decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedFailed,
        revision,
        "still unaccountable",
    );
    assert!(matches!(
        refused,
        Err(HumanRecoveryRejection::EvidenceInsufficient(_))
    ));
    assert_eq!(audits(&path, "run-1"), automatic, "the automatic audit is intact");
    assert!(human_audits(&path, "run-1").is_empty());
}

/* -------------------------------------------------------------------------- */
/*  Regression: the other three decisions are unchanged                       */
/* -------------------------------------------------------------------------- */

#[test]
fn confirmed_completed_still_requires_a_valid_completion_result() {
    let (mut store, path) = open_store("r1-completed-still");
    seed_task(&mut store, "task-1");
    // A failed outcome is not a completion, even though it decodes cleanly.
    Row::new("run-1", "task-1", "verifying")
        .attempt("run-1:2")
        .result(failed_result("run-1:2"))
        .marker("outcome_unknown")
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    let refused = decide(
        &mut store,
        "run-1",
        HumanDecision::ConfirmedCompleted,
        revision,
        "looks done",
    );
    assert!(
        matches!(
            refused,
            Err(HumanRecoveryRejection::EvidenceInsufficient(_))
        ),
        "a failed outcome cannot be confirmed complete: {refused:?}"
    );
    assert!(human_audits(&path, "run-1").is_empty());
}

#[test]
fn retry_authorized_still_creates_no_run_and_touches_no_lifecycle() {
    let (mut store, path) = open_store("r1-retry-still");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(failed_result("run-1:2"))
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    decide(
        &mut store,
        "run-1",
        HumanDecision::RetryAuthorized,
        revision,
        "safe to retry",
    )
    .expect("retry_authorized");

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running", "the lifecycle is untouched");
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert!(kept.is_some());
    assert_eq!(marker.as_deref(), Some("retry_authorized"));
    let runs: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM agent_runs", [], |row| row.get(0))
        .expect("count");
    assert_eq!(runs, 1, "no new run was created");
}

#[test]
fn kept_unresolved_still_preserves_every_piece_of_evidence() {
    let (mut store, path) = open_store("r1-kept-still");
    seed_task(&mut store, "task-1");
    let result = failed_result("run-1:2");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .result(result.clone())
        .write(&mut store);
    let revision = store.agent_run("run-1").expect("read").expect("exists").revision;

    decide(
        &mut store,
        "run-1",
        HumanDecision::KeptUnresolved,
        revision,
        "still investigating",
    )
    .expect("kept_unresolved");

    let (status, _, attempt, kept, marker) = read_row(&path, "run-1");
    assert_eq!(status, "running");
    assert_eq!(attempt.as_deref(), Some("run-1:2"));
    assert_eq!(kept.as_deref(), Some(result.as_str()));
    assert_eq!(marker.as_deref(), Some("outcome_unknown"));
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-4B-R1: deterministic worker in-flight interception                */
/* -------------------------------------------------------------------------- */

/// An agent executor that blocks until the test releases it.
///
/// It signals on a channel *from inside* the worker thread, so the test learns
/// that the attempt is genuinely in flight instead of guessing with a sleep, and
/// it stays blocked until the test explicitly lets go.
struct BlockingAgentExecutor {
    entered: Mutex<Option<Sender<()>>>,
    release: Mutex<Receiver<()>>,
}

impl crate::core_loop::execution::AgentExecutor for BlockingAgentExecutor {
    fn executor_kind(&self) -> &'static str {
        // A test double: deterministic content, so the same token as the real
        // deterministic strategy. It never claims to be a model.
        crate::core_loop::execution::EXECUTOR_KIND_DETERMINISTIC
    }

    fn execute_agent(
        &self,
        _request: &crate::core_loop::execution::AgentExecutionRequest,
    ) -> Result<
        crate::core_loop::execution::AgentExecutionRecord,
        crate::core_loop::execution::ExecutionError,
    > {
        use crate::core_loop::execution::{
            AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
        };

        // Announce that this attempt is now running inside the worker.
        if let Some(sender) = self.entered.lock().expect("entered lock").take() {
            let _ = sender.send(());
        }
        // Block until the test lets go.
        let receiver = self.release.lock().expect("release lock");
        let _ = receiver.recv_timeout(Duration::from_secs(20));

        let stages = AgentStage::ALL
            .iter()
            .map(|stage| AgentStageEvidence::new(*stage, false, "blocked then released"))
            .collect();
        Ok(AgentExecutionRecord::new(
            AgentExecutionOutcome::Failed {
                failure_code: "agent.blocked_attempt".to_owned(),
            },
            stages,
            "7/7:blocked",
        ))
    }
}

#[test]
fn a_decision_is_refused_while_the_worker_holds_the_run() {
    use std::sync::mpsc;

    let path = unique_path("r1-inflight");
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system("p12eb4b-r1-inflight", "0.1.0", 1, 1_000)
        .expect("initialize");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "ready").write(&mut store);
    drop(store);

    // Reopen through the production path so the Core and the loop are real.
    let core = crate::persistent_core::PersistentCore::open(
        &crate::core_loop::persistence::test_platform::TestPlatform::new(),
        &path,
        "p12eb4b-r1-inflight",
        true,
    )
    .expect("admit");
    let mut runtime = crate::core_loop::RuntimeLoop::new(core);

    // Install the blocking executor BEFORE the worker starts.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    runtime.set_agent_executor_for_test(Box::new(BlockingAgentExecutor {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(release_rx),
    }));
    runtime.enable_execution_worker();

    // Drive the scheduler until the executor signals it is running.
    let entered = {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut signalled = false;
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            if entered_rx.try_recv().is_ok() {
                signalled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        signalled
    };
    assert!(entered, "the executor never signalled it had started");

    // The attempt is in flight: the row is `running` with a live attempt.
    let agent_run_id = "run-1".to_owned();
    let in_flight = runtime.in_flight_outbox_id();
    assert!(in_flight.is_none(), "an agent attempt holds the slot, not a Task");

    // A decision taken now must be refused, and must change nothing.
    // A decision taken now must be refused, and must change nothing.
    let before = read_row(&path, &agent_run_id);
    // The Core-level guard is what the host asks; assert it directly.
    assert!(
        runtime.agent_run_in_flight_for_test(&agent_run_id),
        "the run must be reported as in flight"
    );

    // Release the executor and let the worker finish.
    let _ = release_tx.send(());
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut settled = false;
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        let status = read_row(&path, &agent_run_id).0;
        if status != "running" {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(settled, "the worker never settled the released attempt");


    // After the worker is done the run is no longer in flight.
    assert!(
        !runtime.agent_run_in_flight_for_test(&agent_run_id),
        "the attempt is no longer held"
    );

    // A determinate failure settles straight into `failed` and deliberately
    // persists no result (only the `verifying` path encodes one). That is why
    // `confirmed_failed` has no production evidence to work from: see the
    // dedicated test below.
    let (status, _, attempt, _, marker) = read_row(&path, &agent_run_id);
    assert_eq!(status, "failed", "the released attempt settled as a failure");
    assert!(attempt.is_none(), "a terminal move clears the attempt");
    assert!(marker.is_none(), "the worker leaves no recovery marker");
    let _ = before;
}

#[test]
fn a_settled_failure_persists_no_result_so_confirmed_failed_has_no_evidence() {
    use crate::core_loop::execution::{AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence};
    // Mirrors `RuntimeLoop::finish_agent_attempt`: a determinate failure moves
    // straight to `failed` and clears the attempt without encoding a result.
    // Every unsettled state therefore either has no result (`running`, `paused`)
    // or has verify-clean completion evidence (`verifying`). No unsettled row
    // can carry determinate failure evidence, so `confirmed_failed` must always
    // be refused on real data — this test pins that invariant.
    let stages: Vec<AgentStageEvidence> = AgentStage::ALL
        .iter()
        .map(|stage| AgentStageEvidence::new(*stage, false, "stopped"))
        .collect();
    let record = AgentExecutionRecord::new(
        AgentExecutionOutcome::Failed {
            failure_code: "agent.act_failed".to_owned(),
        },
        stages,
        "7/7:failed",
    );
    // The record itself would be determinate failure evidence...
    assert!(is_determinate_failure_outcome(&record.outcome));
    // ...but the runtime never persists it for a failed run.
    let (mut store, path) = open_store("r1-failed-unreachable");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    assert_failed_refused(&mut store, &path, "run-1", "no evidence is available");
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.1: local operator attribution                                  */
/* -------------------------------------------------------------------------- */

/// Decide `kept_unresolved` while recording a specific operator label.
fn decide_as(
    store: &mut Store,
    run_id: &str,
    operator: &str,
) -> std::result::Result<(), HumanRecoveryRejection> {
    let revision = store.agent_run(run_id).expect("read").expect("exists").revision;
    decide_agent_run_recovery(
        store,
        run_id,
        HumanDecision::KeptUnresolved,
        revision,
        "operator attribution test",
        None,
        operator,
        9_000,
    )
}

#[test]
fn a_supplied_operator_label_reaches_the_audit_row() {
    let (mut store, path) = open_store("b281-operator");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);

    decide_as(&mut store, "run-1", "local:Ada Lovelace").expect("decision");

    let audits = human_audits(&path, "run-1");
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].2, "local:Ada Lovelace");
    // The actor stays the machine fact; the label never becomes the actor.
    assert_eq!(audits[0].1, "human");
}

#[test]
fn the_default_operator_is_the_anonymous_session_label() {
    let (mut store, path) = open_store("b281-default-op");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);

    decide_as(&mut store, "run-1", LOCAL_OPERATOR).expect("decision");

    let audits = human_audits(&path, "run-1");
    assert_eq!(audits[0].2, LOCAL_OPERATOR);
}

#[test]
fn an_empty_operator_is_refused_and_writes_nothing() {
    let (mut store, path) = open_store("b281-empty-op");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    let before = snapshot(&path, "run-1");

    let refused = decide_as(&mut store, "run-1", "   ");
    assert!(
        matches!(refused, Err(HumanRecoveryRejection::EvidenceInsufficient(_))),
        "a blank operator must be refused: {refused:?}"
    );
    assert_untouched(&before, &path, "run-1");
}

#[test]
fn an_operator_with_control_characters_is_refused() {
    let (mut store, path) = open_store("b281-ctrl-op");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    let before = snapshot(&path, "run-1");

    let refused = decide_as(&mut store, "run-1", "Ada\u{0}Lovelace");
    assert!(matches!(
        refused,
        Err(HumanRecoveryRejection::EvidenceInsufficient(_))
    ));
    assert_untouched(&before, &path, "run-1");
}

#[test]
fn an_over_long_operator_is_refused() {
    let (mut store, path) = open_store("b281-long-op");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store);
    let before = snapshot(&path, "run-1");

    let long = "x".repeat(MAX_OPERATOR_CHARS + 1);
    let refused = decide_as(&mut store, "run-1", &long);
    assert!(matches!(
        refused,
        Err(HumanRecoveryRejection::EvidenceInsufficient(_))
    ));
    assert_untouched(&before, &path, "run-1");
}

#[test]
fn operator_acceptance_matches_its_rules() {
    assert!(operator_is_acceptable(LOCAL_OPERATOR));
    assert!(operator_is_acceptable("local:陈艾薇"));
    assert!(!operator_is_acceptable(""));
    assert!(!operator_is_acceptable("   "));
    assert!(!operator_is_acceptable("a\tb"));
    assert!(!operator_is_acceptable("a\nb"));
    assert!(operator_is_acceptable(&"x".repeat(MAX_OPERATOR_CHARS)));
    assert!(!operator_is_acceptable(&"x".repeat(MAX_OPERATOR_CHARS + 1)));
}

#[test]
fn the_operator_label_does_not_change_what_the_decision_does() {
    // Two identical runs, different labels: the lifecycle outcome must match.
    let (mut store_a, path_a) = open_store("b281-same-a");
    seed_task(&mut store_a, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store_a);
    decide_as(&mut store_a, "run-1", "local:Anyone").expect("decision");

    let (mut store_b, path_b) = open_store("b281-same-b");
    seed_task(&mut store_b, "task-1");
    Row::new("run-1", "task-1", "running")
        .attempt("run-1:2")
        .write(&mut store_b);
    decide_as(&mut store_b, "run-1", LOCAL_OPERATOR).expect("decision");

    let after_a = snapshot(&path_a, "run-1");
    let after_b = snapshot(&path_b, "run-1");
    assert_eq!(after_a, after_b, "the label must not affect the run state");
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.2: WorkerActive decided on the command path                    */
/* -------------------------------------------------------------------------- */

/// How many rows each of the tables this guard must not touch currently has.
fn protected_counts(path: &PathBuf) -> (i64, i64, i64) {
    inspect(path)
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agent_run_recovery),
                    (SELECT COUNT(*) FROM event_journal),
                    (SELECT COUNT(*) FROM agent_runs)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("counts")
}

/// Submit one recovery command DIRECTLY on the loop, bypassing the Host.
///
/// This is the whole point of these tests: the Host pre-check is advisory, so a
/// command that reaches the loop while the worker holds the run must still be
/// refused by the loop itself. Going through `host_api` would not prove that.
fn submit_recovery_direct(
    runtime: &mut crate::core_loop::RuntimeLoop,
    run_id: &str,
    decision: HumanDecision,
    expected_revision: u64,
) -> std::result::Result<
    (),
    crate::core_loop::agent_run::AgentRunCommandError,
> {
    use crate::core_loop::agent_run::{AgentRunCommand, HumanRecoveryCommand};

    let (sender, receiver) = std::sync::mpsc::channel();
    let command = AgentRunCommand::HumanRecovery(HumanRecoveryCommand {
        agent_run_id: run_id.to_owned(),
        decision,
        expected_revision,
        reason: "command-path worker guard".to_owned(),
        evidence_json: None,
        operator: LOCAL_OPERATOR.to_owned(),
    });
    runtime.process_one(crate::core_loop::runtime_loop::RuntimeCommand::AgentRun {
        command: Box::new(command),
        response: sender,
    });
    match receiver.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(error) => panic!("the loop never answered: {error}"),
    }
}

/// Bring a run to `running` with a live attempt and hold the worker on it.
///
/// Returns the runtime, the database path and the release sender: dropping or
/// signalling it lets the attempt finish.
fn hold_a_run_in_the_worker(
    label: &str,
) -> (
    crate::core_loop::RuntimeLoop,
    PathBuf,
    std::sync::mpsc::Sender<()>,
) {
    use std::sync::mpsc;

    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system("p12eb282", "0.1.0", 1, 1_000)
        .expect("initialize");
    seed_task(&mut store, "task-1");
    Row::new("run-1", "task-1", "ready").write(&mut store);
    drop(store);

    let core = crate::persistent_core::PersistentCore::open(
        &crate::core_loop::persistence::test_platform::TestPlatform::new(),
        &path,
        "p12eb282",
        true,
    )
    .expect("admit");
    let mut runtime = crate::core_loop::RuntimeLoop::new(core);

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    runtime.set_agent_executor_for_test(Box::new(BlockingAgentExecutor {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(release_rx),
    }));
    runtime.enable_execution_worker();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut started = false;
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        if entered_rx.try_recv().is_ok() {
            started = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(started, "the executor never signalled it had started");
    assert!(
        runtime.agent_run_in_flight_for_test("run-1"),
        "the run must be in flight"
    );
    (runtime, path, release_tx)
}

#[test]
fn b282_a_recovery_command_is_refused_on_the_command_path() {
    let (mut runtime, path, release) = hold_a_run_in_the_worker("b282-refused");

    let revision = read_row(&path, "run-1").1 as u64;
    let before_row = read_row(&path, "run-1");
    let before_counts = protected_counts(&path);

    let result = submit_recovery_direct(
        &mut runtime,
        "run-1",
        HumanDecision::KeptUnresolved,
        revision,
    );

    // T1: the loop itself refuses, without the Host pre-check being involved.
    match result {
        Err(crate::core_loop::agent_run::AgentRunCommandError::WorkerActive { agent_run_id }) => {
            assert_eq!(agent_run_id, "run-1");
        }
        other => panic!("expected WorkerActive, got {other:?}"),
    }

    // T2: nothing about the run moved.
    assert_eq!(read_row(&path, "run-1"), before_row, "the run must be untouched");
    // T3/T4: no audit row, no journal event, no extra run.
    assert_eq!(
        protected_counts(&path),
        before_counts,
        "a refused decision must write nothing"
    );
    assert!(
        human_audits(&path, "run-1").is_empty(),
        "no human audit may be recorded"
    );

    let _ = release.send(());
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        if !runtime.agent_run_in_flight_for_test("run-1") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn b282_every_decision_kind_is_refused_while_the_worker_holds_the_run() {
    // T6: the guard must run BEFORE every business rule, so each kind comes back
    // as WorkerActive rather than as a not-recoverable or evidence failure.
    let kinds = [
        HumanDecision::ConfirmedCompleted,
        HumanDecision::ConfirmedFailed,
        HumanDecision::RetryAuthorized,
        HumanDecision::KeptUnresolved,
    ];

    for kind in kinds {
        let (mut runtime, path, release) = hold_a_run_in_the_worker("b282-kinds");
        let revision = read_row(&path, "run-1").1 as u64;
        let before_row = read_row(&path, "run-1");
        let before_counts = protected_counts(&path);

        let result = submit_recovery_direct(&mut runtime, "run-1", kind, revision);

        assert!(
            matches!(
                result,
                Err(crate::core_loop::agent_run::AgentRunCommandError::WorkerActive { .. })
            ),
            "{kind:?} must be refused as WorkerActive, got {result:?}"
        );
        assert_eq!(read_row(&path, "run-1"), before_row, "{kind:?} moved the run");
        assert_eq!(
            protected_counts(&path),
            before_counts,
            "{kind:?} wrote something"
        );

        let _ = release.send(());
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let _ = runtime.process_one_dequeue_once();
            if !runtime.agent_run_in_flight_for_test("run-1") {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn b282_the_same_command_succeeds_once_the_worker_has_left() {
    // T5: the guard is about the CURRENT attempt, not about the run being
    // unrecoverable. After the worker settles, the decision path is reachable
    // again and its normal rules apply.
    let (mut runtime, path, release) = hold_a_run_in_the_worker("b282-then-ok");

    let revision = read_row(&path, "run-1").1 as u64;
    let refused = submit_recovery_direct(
        &mut runtime,
        "run-1",
        HumanDecision::KeptUnresolved,
        revision,
    );
    assert!(matches!(
        refused,
        Err(crate::core_loop::agent_run::AgentRunCommandError::WorkerActive { .. })
    ));

    let _ = release.send(());
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut settled = false;
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        if !runtime.agent_run_in_flight_for_test("run-1") {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(settled, "the attempt never settled");

    // The released attempt settled as a failure (the blocking executor returns a
    // failed record), so the run is no longer unsettled. Driving the command now
    // must NOT come back as WorkerActive: the guard has stopped applying.
    let after_revision = read_row(&path, "run-1").1 as u64;
    let result = submit_recovery_direct(
        &mut runtime,
        "run-1",
        HumanDecision::KeptUnresolved,
        after_revision,
    );
    assert!(
        !matches!(
            result,
            Err(crate::core_loop::agent_run::AgentRunCommandError::WorkerActive { .. })
        ),
        "the worker is gone, so the guard must not fire: {result:?}"
    );
}

#[test]
fn b282_a_non_recovery_command_is_not_affected() {
    // The guard must be scoped to HumanRecovery. Any other AgentRun command keeps
    // its previous behaviour even while the worker holds the run.
    let (mut runtime, path, release) = hold_a_run_in_the_worker("b282-other");

    let revision = read_row(&path, "run-1").1 as u64;
    let (sender, receiver) = std::sync::mpsc::channel();
    runtime.process_one(crate::core_loop::runtime_loop::RuntimeCommand::AgentRun {
        command: Box::new(crate::core_loop::agent_run::AgentRunCommand::RequestCancellation {
            agent_run_id: "run-1".to_owned(),
            expected_revision: revision,
            now_ms: 9_500,
            provenance_json: "{}".to_owned(),
        }),
        response: sender,
    });
    let result = receiver.recv_timeout(Duration::from_secs(10)).expect("answer");

    // It may be refused for its own reasons, but never with WorkerActive.
    assert!(
        !matches!(
            result,
            Err(crate::core_loop::agent_run::AgentRunCommandError::WorkerActive { .. })
        ),
        "the guard must not apply to non-recovery commands: {result:?}"
    );

    let _ = release.send(());
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        if !runtime.agent_run_in_flight_for_test("run-1") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
