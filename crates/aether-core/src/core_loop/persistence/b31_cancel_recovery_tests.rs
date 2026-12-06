//! BATCH-3.1 (H2): the cancellation crash window, over a real SQLite file.
//!
//! Batch 3 writes a cancellation request on every run of a Task the moment that
//! Task commits as `cancelled`. A process that dies between those two writes
//! leaves a shape nothing else repairs:
//!
//! ```text
//! task_state.status         = cancelled
//! agent_runs.status         = running | created | ready
//! agent_runs.cancel_requested = 0
//! ```
//!
//! `recover_unsettled_agent_runs` skips it (the run is not `running`/`verifying`
//! in the sense that pass means) and `reconcile_orphan_settles` skips it (the run
//! is not terminal). The start-up pass under test here is what closes it.
//!
//! # What is real here
//!
//! REAL: the rows, the command processor, the revision fences and the
//! `cancel_requested` flag. Every test builds its own database under the OS temp
//! directory and reads the result back out of SQLite.

use std::path::PathBuf;

use super::sqlite::Store;
use crate::core_loop::agent_run::{
    AgentRunCommand, AgentRunProcessor, AgentRunTransition, AttemptDirective,
};
use crate::core_loop::persistence::schema::{
    MutationPlan, TaskStateDraft,
};
use aether_agent::AgentRunStatus;
use crate::core_loop::task_command::{CommandOrigin, TaskCommand, TaskCommandProcessor};
use crate::persistent_core::reconcile_cancelled_tasks_on_for_test;

fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    std::env::temp_dir().join(format!("aether-b31-h2-{label}-{nanos}.sqlite3"))
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&format!("sys-b31-h2-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

/// Seed a Task row at `status` directly, bypassing the command path.
fn seed_task(store: &mut Store, task_id: &str, status: &str) {
    let plan = MutationPlan::new()
        .allocate_sequences("task", task_id, 1_000)
        .bump_aggregate_revision("task", task_id, 0, 1_000)
        .upsert_task_state(TaskStateDraft {
            task_id: task_id.to_owned(),
            run_id: format!("{task_id}-run"),
            agent_id: "agent-1".to_owned(),
            title: task_id.to_owned(),
            description: String::new(),
            status: status.to_owned(),
            provenance_json: r#"{"kind":"simulated","provider_id":"aether.core.test"}"#
                .to_owned(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        });
    store.apply_plan(&plan).expect("seed task");
}

/// Create a run through the real processor, then walk it to `target`.
fn seed_run_at(store: &mut Store, task_id: &str, run_id: &str, targets: &[AgentRunStatus]) {
    AgentRunProcessor
        .execute(
            store,
            &AgentRunCommand::Create {
                agent_run_id: run_id.to_owned(),
                task_id: task_id.to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json:
                    r#"{"kind":"simulated","provider_id":"aether.core.test"}"#.to_owned(),
            },
        )
        .expect("create run");
    for target in targets {
        let revision = store
            .agent_run(run_id)
            .expect("read")
            .expect("exists")
            .revision;
        AgentRunProcessor
            .execute(
                store,
                &AgentRunCommand::Transition(AgentRunTransition {
                    agent_run_id: run_id.to_owned(),
                    expected_revision: revision,
                    target: *target,
                    failure_code: (*target == AgentRunStatus::Failed)
                        .then(|| "b31.failed".to_owned()),
                    cancel_requested: *target == AgentRunStatus::Cancelled,
                    now_ms: 3_000,
                    provenance_json:
                        r#"{"kind":"simulated","provider_id":"aether.core.test"}"#.to_owned(),
                    attempt: AttemptDirective::Preserve,
                    result_json: None,
                    recovery_state: None,
                }),
            )
            .expect("transition");
    }
}

fn run_state(store: &mut Store, run_id: &str) -> (String, bool, u64) {
    let run = store.agent_run(run_id).expect("read").expect("exists");
    (run.status.as_str().to_owned(), run.cancel_requested, run.revision)
}

fn task_status(store: &mut Store, task_id: &str) -> String {
    store
        .task_state(task_id)
        .expect("read")
        .map_or_else(|| "<missing>".to_owned(), |s| s.status)
}

/// Move a Task to `cancelled` through the ordinary command path, without any
/// agent-run propagation -- the exact shape a crash between the two writes leaves.
fn cancel_task_directly(store: &mut Store, task_id: &str) {
    use aether_domain::RuntimeProvenance;
    let revision = store.aggregate_revision("task", task_id).expect("revision");
    TaskCommandProcessor
        .execute(
            store,
            &TaskCommand::TransitionTask {
                origin: CommandOrigin::LocalHost,
                request_id: format!("cancel-{task_id}"),
                idempotency_key: format!("cancel-{task_id}"),
                task_id: task_id.to_owned(),
                target_status: aether_domain::TaskStatus::Cancelled,
                expected_revision: revision,
                provenance: RuntimeProvenance::simulated("aether.core.test")
                    .expect("provenance"),
            },
            5_000,
        )
        .expect("cancel task");
}

/* -------------------------------------------------------------------------- */
/*  A. The window: cancelled Task, live run, intent never written             */
/* -------------------------------------------------------------------------- */

#[test]
fn a_cancelled_task_with_a_running_run_gets_the_cancellation_reissued() {
    let (mut store, path) = open_store("reissue");
    seed_task(&mut store, "t-a", "running");
    seed_run_at(
        &mut store,
        "t-a",
        "run-a",
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    cancel_task_directly(&mut store, "t-a");

    let (status, requested, _) = run_state(&mut store, "run-a");
    assert_eq!(status, "running", "the run was left in flight");
    assert!(!requested, "and was never told to stop -- the window under test");

    reconcile_cancelled_tasks_on_for_test(&mut store, 7_000);

    let (status, requested, _) = run_state(&mut store, "run-a");
    assert_eq!(
        status, "running",
        "recording the intent does not itself finish the run"
    );
    assert!(
        requested,
        "recovery must reissue the cancellation the crash dropped"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_reissue_is_idempotent_across_restarts() {
    let (mut store, path) = open_store("idempotent");
    seed_task(&mut store, "t-b", "running");
    seed_run_at(
        &mut store,
        "t-b",
        "run-b",
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    cancel_task_directly(&mut store, "t-b");

    reconcile_cancelled_tasks_on_for_test(&mut store, 7_000);
    let (_, requested_first, revision_first) = run_state(&mut store, "run-b");
    assert!(requested_first);

    // A second startup: nothing may be written again.
    reconcile_cancelled_tasks_on_for_test(&mut store, 8_000);
    let (_, requested_second, revision_second) = run_state(&mut store, "run-b");
    assert!(requested_second);
    assert_eq!(
        revision_first, revision_second,
        "a repeated pass must not bump the revision"
    );

    let _ = std::fs::remove_file(&path);
}

/* -------------------------------------------------------------------------- */
/*  B. What must NOT be touched                                               */
/* -------------------------------------------------------------------------- */

#[test]
fn a_terminal_run_is_never_re_cancelled() {
    let (mut store, path) = open_store("terminal");
    seed_task(&mut store, "t-c", "running");
    seed_run_at(
        &mut store,
        "t-c",
        "run-c",
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
            AgentRunStatus::Failed,
        ],
    );
    cancel_task_directly(&mut store, "t-c");

    reconcile_cancelled_tasks_on_for_test(&mut store, 7_000);

    let (status, requested, _) = run_state(&mut store, "run-c");
    assert_eq!(status, "failed", "the run keeps the status it earned");
    assert!(!requested, "and is not re-flagged as cancelled");

    let _ = std::fs::remove_file(&path);
}

// A `completed` run needs a persisted result to get there, which only a real
// attempt can produce. The property under test -- "a terminal run is never
// re-cancelled" -- is the same for `failed`, so that is the terminal status this
// file exercises; `a_completed_run_is_never_re_cancelled` in the runtime tests
// covers the completed end of it with a real result.
#[test]
fn a_cancelled_task_does_not_disturb_a_terminal_run() {
    let (mut store, path) = open_store("terminal-2");
    seed_task(&mut store, "t-d", "running");
    seed_run_at(
        &mut store,
        "t-d",
        "run-d",
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
            AgentRunStatus::Failed,
        ],
    );
    cancel_task_directly(&mut store, "t-d");

    reconcile_cancelled_tasks_on_for_test(&mut store, 7_000);

    let (status, requested, _) = run_state(&mut store, "run-d");
    assert_eq!(status, "failed");
    assert!(!requested);

    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_running_task_does_not_trigger_the_pass() {
    let (mut store, path) = open_store("not-cancelled");
    seed_task(&mut store, "t-e", "running");
    seed_run_at(
        &mut store,
        "t-e",
        "run-e",
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );

    reconcile_cancelled_tasks_on_for_test(&mut store, 7_000);

    let (_, requested, _) = run_state(&mut store, "run-e");
    assert!(
        !requested,
        "a live Task's run must not be cancelled by recovery"
    );
    assert_eq!(task_status(&mut store, "t-e"), "running");

    let _ = std::fs::remove_file(&path);
}

/* -------------------------------------------------------------------------- */
/*  C. Several runs on one Task                                               */
/* -------------------------------------------------------------------------- */

/// The single-active-run invariant means a Task has one live run, but a retried
/// Task leaves earlier terminal runs behind. The pass must reach the live one and
/// leave the finished ones exactly as they are.
#[test]
fn only_the_live_run_is_flagged_when_a_task_was_retried() {
    let (mut store, path) = open_store("retry");
    seed_task(&mut store, "t-f", "running");
    // An earlier attempt that failed.
    seed_run_at(
        &mut store,
        "t-f",
        "run-f1",
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
            AgentRunStatus::Failed,
        ],
    );
    // The live attempt.
    seed_run_at(
        &mut store,
        "t-f",
        "run-f2",
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    cancel_task_directly(&mut store, "t-f");

    reconcile_cancelled_tasks_on_for_test(&mut store, 7_000);

    let (status_first, requested_first, _) = run_state(&mut store, "run-f1");
    assert_eq!(status_first, "failed");
    assert!(!requested_first, "the finished attempt is untouched");

    let (status_second, requested_second, _) = run_state(&mut store, "run-f2");
    assert_eq!(status_second, "running");
    assert!(requested_second, "the live attempt is cancelled");

    let _ = std::fs::remove_file(&path);
}
