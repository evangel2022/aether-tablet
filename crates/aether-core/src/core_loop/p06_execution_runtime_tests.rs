//! P0-6: backend execution runtime — step trail, persistence and restart.
//!
//! These tests prove the parts of P0-6 that live in the Core:
//!
//! - the deterministic executor produces a real, ordered step trail
//! - success and mid-plan failure both produce the expected step records
//! - step records are committed atomically with the terminal Task state
//! - the steps survive closing and reopening the SQLite database
//! - the terminal state is never faked: an interrupted run stays `running`
//!
//! `Store` is the real SQLite store; nothing here is mocked.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::execution::{
    dispatch_pending, DeterministicLocalExecutor, ExecutionOutcome, ExecutionRequest,
    ExecutionStepStatus, Executor,
};
use super::persistence::test_platform::TestPlatform;
use super::persistence::{Store, TASK_EXECUTION_STEP_EVENT};
use super::task_command::{
    CommandOrigin, TaskCommand, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p06-{label}-{nanos}-{suffix}.sqlite"))
}

fn provenance() -> RuntimeProvenance {
    RuntimeProvenance::simulated("simulator").expect("provenance")
}

fn open_store(path: &std::path::Path, platform: &TestPlatform) -> Store {
    let owner = ProcessWriterOwner::acquire(platform, path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("store");
    store
        .initialize_system("system-a", "0.1.0", 1, 1)
        .expect("init");
    std::mem::forget(owner);
    store
}

/// Reopen an already-initialised store at `path`, modelling a Host restart.
///
/// `Store::open` performs the same migration check as a fresh startup without
/// re-acquiring the process writer lock (which the previous `Store` still owns
/// until it is dropped), so this is the correct way to model "close and reopen".
fn reopen_store(path: &std::path::Path) -> Store {
    Store::open(path).expect("reopen store")
}

fn new_store(label: &str) -> (Store, TestPlatform, PathBuf) {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    let store = open_store(&path, &platform);
    (store, platform, path)
}

fn create(task_id: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}"),
        idempotency_key: format!("key-{task_id}"),
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: task_id.to_owned(),
        description: String::new(),
        provenance: provenance(),
    }
}

fn start(task_id: &str, revision: u64) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}-start"),
        idempotency_key: format!("key-{task_id}-start"),
        task_id: task_id.to_owned(),
        target_status: TaskStatus::Running,
        expected_revision: revision,
        provenance: provenance(),
    }
}

/// Drive a task from creation to `running` and return the current revision.
fn admit_running(store: &mut Store, task_id: &str) -> u64 {
    let processor = TaskCommandProcessor;
    processor
        .execute(store, &create(task_id), 1_000)
        .expect("create");
    processor
        .execute(store, &start(task_id, 1), 2_000)
        .expect("start");
    store
        .task_state(task_id)
        .expect("task")
        .expect("present")
        .revision
}

fn request(task_id: &str, revision: u64) -> ExecutionRequest {
    ExecutionRequest {
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        expected_task_revision: revision,
        outbox_id: 1,
        event_id: "evt-1".to_owned(),
        lease_generation: 1,
        deadline: StdDuration::from_millis(2_000),
        started_at_ms: 3_000,
    }
}

fn step_events(store: &Store) -> Vec<String> {
    store
        .journal_events()
        .expect("journal")
        .into_iter()
        .filter(|event| event.event_type == TASK_EXECUTION_STEP_EVENT)
        .map(|event| event.payload_json)
        .collect()
}

/* ------------------------------------------------------------------ */
/*  Executor: real ordered step trail                                  */
/* ------------------------------------------------------------------ */

#[test]
fn p06_executor_produces_ordered_step_trail() {
    let executor = DeterministicLocalExecutor;
    let record = executor
        .execute_with_steps(&request("task-ok", 2))
        .expect("execute");

    assert_eq!(record.outcome, ExecutionOutcome::Succeeded);
    assert_eq!(record.result_summary, "3/3:succeeded");
    assert_eq!(record.steps.len(), 3, "the plan always has three steps");

    // Steps are ordered 1..=3 with stable names.
    let names: Vec<&str> = record.steps.iter().map(|s| s.step_name.as_str()).collect();
    assert_eq!(names, vec!["validate_input", "compute_plan", "apply_result"]);
    for (index, step) in record.steps.iter().enumerate() {
        assert_eq!(step.step_order as usize, index + 1);
        assert_eq!(step.task_id, "task-ok");
        assert_eq!(step.status, ExecutionStepStatus::Succeeded);
        assert!(step.completed_at_ms.is_some());
        assert!(step.error.is_none());
        assert_eq!(step.step_id, format!("task-ok-step-{}", index + 1));
    }
}

#[test]
fn p06_executor_is_deterministic_for_steps() {
    let executor = DeterministicLocalExecutor;
    let first = executor
        .execute_with_steps(&request("task-ok", 2))
        .expect("execute");
    let second = executor
        .execute_with_steps(&request("task-ok", 2))
        .expect("execute");
    assert_eq!(first, second, "step trail must be deterministic");
}

#[test]
fn p06_executor_mid_plan_failure_stops_at_failing_step() {
    let executor = DeterministicLocalExecutor;
    let record = executor
        .execute_with_steps(&request("task-fail", 2))
        .expect("execute");

    assert!(matches!(record.outcome, ExecutionOutcome::Failed { .. }));
    assert_eq!(record.result_summary, "1/3:failed");
    assert_eq!(record.steps.len(), 2, "step 3 never runs after a failure");
    assert_eq!(record.steps[0].status, ExecutionStepStatus::Succeeded);
    assert_eq!(record.steps[1].status, ExecutionStepStatus::Failed);
    assert!(record.steps[1].error.is_some());
}

#[test]
fn p06_step_payload_is_valid_json_shape() {
    let executor = DeterministicLocalExecutor;
    let record = executor
        .execute_with_steps(&request("task-ok", 2))
        .expect("execute");
    let payload = record.steps[0].to_payload_json();
    // Every required step field is present in the serialised record.
    for key in [
        "\"step_id\"",
        "\"task_id\"",
        "\"step_order\"",
        "\"step_name\"",
        "\"input_summary\"",
        "\"status\"",
        "\"started_at_ms\"",
        "\"completed_at_ms\"",
        "\"output_summary\"",
        "\"error\"",
    ] {
        assert!(payload.contains(key), "payload missing {key}: {payload}");
    }
    assert!(payload.contains("\"status\":\"succeeded\""));
}

/* ------------------------------------------------------------------ */
/*  Persistence across close / reopen                                  */
/* ------------------------------------------------------------------ */

#[test]
fn p06_steps_persist_across_store_reopen() {
    let (mut store, _platform, path) = new_store("reopen");
    let revision = admit_running(&mut store, "task-ok");

    // Dispatch the real execution intent, which commits the step events.
    let report = dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        4_000,
        StdDuration::from_millis(2_000),
    )
    .expect("dispatch");
    assert_eq!(report.executed, 1, "one intent executed");
    assert_eq!(report.committed, 1, "one result committed");

    let task = store.task_state("task-ok").expect("task").expect("present");
    assert_eq!(task.status, "completed");
    assert!(task.revision > revision, "revision advanced");

    let before = step_events(&store);
    assert_eq!(before.len(), 3, "three step events durable");

    // --- close and reopen, exactly like a Host restart ---
    drop(store);
    let reopened = reopen_store(&path);

    let task_after = reopened
        .task_state("task-ok")
        .expect("task")
        .expect("present");
    assert_eq!(task_after.status, "completed");
    assert_eq!(task_after.revision, task.revision);

    let after = step_events(&reopened);
    assert_eq!(after, before, "step events survive reopen byte for byte");
    assert_eq!(after.len(), 3);
    // Ordering is preserved by aggregate_sequence.
    assert!(after[0].contains("validate_input"));
    assert!(after[2].contains("apply_result"));
}

#[test]
fn p06_failed_execution_persists_failure_and_steps() {
    let (mut store, _platform, path) = new_store("failed");
    admit_running(&mut store, "task-fail");

    let report = dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        4_000,
        StdDuration::from_millis(2_000),
    )
    .expect("dispatch");
    assert_eq!(report.committed, 1);

    let task = store.task_state("task-fail").expect("task").expect("present");
    assert_eq!(task.status, "failed");

    let steps = step_events(&store);
    assert_eq!(steps.len(), 2, "only the steps before the failure");
    assert!(steps[1].contains("\"status\":\"failed\""));

    drop(store);
    let reopened = reopen_store(&path);
    let task_after = reopened
        .task_state("task-fail")
        .expect("task")
        .expect("present");
    assert_eq!(task_after.status, "failed");
    assert_eq!(step_events(&reopened), steps);
}

/* ------------------------------------------------------------------ */
/*  No fake success                                                    */
/* ------------------------------------------------------------------ */

#[test]
fn p06_unfinished_task_is_never_marked_completed_by_reopen() {
    let (mut store, _platform, path) = new_store("interrupted");
    admit_running(&mut store, "task-pending");
    // Deliberately do NOT dispatch: the intent stays in flight.

    let steps_before = step_events(&store);
    assert!(steps_before.is_empty(), "nothing executed yet");

    drop(store);
    let mut reopened = reopen_store(&path);
    let task = reopened
        .task_state("task-pending")
        .expect("task")
        .expect("present");
    assert_eq!(
        task.status, "running",
        "an interrupted run must stay running, never completed"
    );
    assert!(step_events(&reopened).is_empty());
}

#[test]
fn p06_repeated_dispatch_does_not_duplicate_steps() {
    let (mut store, _platform, _path) = new_store("repeat");
    admit_running(&mut store, "task-ok");

    dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        4_000,
        StdDuration::from_millis(2_000),
    )
    .expect("first dispatch");
    let after_first = step_events(&store).len();
    assert_eq!(after_first, 3);

    // A second dispatch over an already-delivered intent must do nothing.
    let second = dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        5_000,
        StdDuration::from_millis(2_000),
    )
    .expect("second dispatch");
    assert_eq!(second.executed, 0, "delivered intent is not re-executed");
    assert_eq!(step_events(&store).len(), after_first, "no duplicate steps");
}

#[test]
fn p06_execution_destination_outbox_is_clean_after_commit() {
    let (mut store, _platform, _path) = new_store("outbox");
    admit_running(&mut store, "task-ok");
    dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        4_000,
        StdDuration::from_millis(2_000),
    )
    .expect("dispatch");

    let statuses: Vec<String> = store
        .outbox_entries()
        .expect("outbox")
        .into_iter()
        .filter(|entry| entry.destination == TASK_EXECUTION_DESTINATION)
        .map(|entry| entry.delivery_status)
        .collect();
    assert_eq!(statuses, vec!["delivered".to_owned()]);
}
