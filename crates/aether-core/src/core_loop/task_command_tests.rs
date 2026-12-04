//! P2.3.1/P2.3.2 Task command processor tests (real SQLite).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::persistence::test_platform::TestPlatform;
use super::persistence::{Store, TaskState};
use super::task_command::{
    is_valid_transition, CommandOrigin, TaskCommand, TaskCommandError, TaskCommandProcessor,
    TASK_OUTBOX_DESTINATION,
};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p23-{label}-{nanos}-{suffix}.sqlite"))
}

fn fixture(label: &str) -> (Store, TaskCommandProcessor, TestPlatform) {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    store
        .initialize_system("system-a", "0.1.0", 1, 1)
        .expect("initialize");
    // Keep the process owner alive past the Store for the test scope.
    std::mem::forget(owner);
    (store, TaskCommandProcessor, platform)
}

fn provenance() -> RuntimeProvenance {
    RuntimeProvenance::simulated("simulator").expect("simulated provenance")
}

fn create_command(task_id: &str, idempotency_key: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}"),
        idempotency_key: idempotency_key.to_owned(),
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: format!("task {task_id}"),
        description: String::new(),
        provenance: provenance(),
    }
}

fn transition_command(
    task_id: &str,
    target: TaskStatus,
    expected_revision: u64,
    idempotency_key: &str,
) -> TaskCommand {
    transition_command_with_origin(
        CommandOrigin::LocalHost,
        task_id,
        target,
        expected_revision,
        idempotency_key,
    )
}

fn transition_command_with_origin(
    origin: CommandOrigin,
    task_id: &str,
    target: TaskStatus,
    expected_revision: u64,
    idempotency_key: &str,
) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin,
        request_id: format!("req-{task_id}-{idempotency_key}"),
        idempotency_key: idempotency_key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: target,
        expected_revision,
        provenance: provenance(),
    }
}

#[test]
fn p23_creation_succeeds_and_is_readable() {
    let (mut store, processor, _platform) = fixture("create");
    let result = processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    assert!(!result.replayed);
    assert_eq!(result.task.status, "queued");
    assert_eq!(result.task.revision, 1);
    assert_eq!(result.task.title, "task task-1");

    let read = store.task_state("task-1").expect("read").expect("present");
    assert_eq!(read.status, "queued");
    assert_eq!(read.revision, 1);
    assert_eq!(read.run_id, "run-1");
    assert_eq!(read.agent_id, "agent-1");
}

#[test]
fn p23_creation_emits_one_event_and_no_outbox_row() {
    let (mut store, processor, _platform) = fixture("create-event");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    // The domain fact is persisted…
    let events = store.journal_events().expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "task.created");
    assert_eq!(events[0].aggregate_type, "task");
    assert_eq!(events[0].aggregate_id, "task-1");
    // …but it is NOT dispatchable, so it creates no delivery obligation.
    let outbox = store.outbox_entries().expect("outbox");
    assert!(
        outbox.is_empty(),
        "a non-dispatchable task.created event must not create an outbox row, got {outbox:?}"
    );
}

#[test]
fn p23_transition_succeeds_and_increments_revision() {
    let (mut store, processor, _platform) = fixture("transition");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    let result = processor
        .execute(
            &mut store,
            &transition_command("task-1", TaskStatus::Running, 1, "k2"),
            2_000,
        )
        .expect("transition");
    assert_eq!(result.task.status, "running");
    assert_eq!(result.task.revision, 2);
    let events = store.journal_events().expect("events");
    // create + transitioned + execution_requested (P2.5.1)
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].event_type, "task.transitioned");
    assert_eq!(events[2].event_type, "task.execution_requested");
}

#[test]
fn p23_invalid_transition_rejected_without_mutation() {
    let (mut store, processor, _platform) = fixture("invalid");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    // queued -> review is not a valid transition.
    let error = processor
        .execute(
            &mut store,
            &transition_command("task-1", TaskStatus::Review, 1, "k2"),
            2_000,
        )
        .expect_err("invalid transition");
    assert!(matches!(error, TaskCommandError::InvalidTransition { .. }));
    let task = store.task_state("task-1").expect("read").expect("present");
    assert_eq!(task.status, "queued");
    assert_eq!(task.revision, 1);
    assert_eq!(store.journal_events().expect("events").len(), 1);
    assert!(store.outbox_entries().expect("outbox").is_empty());
    assert!(store
        .lookup_idempotency("aether.task", "k2")
        .expect("lookup")
        .is_none());
}

#[test]
fn p23_stale_revision_rejected_without_mutation() {
    let (mut store, processor, _platform) = fixture("stale");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition_command("task-1", TaskStatus::Running, 1, "k2"),
            2_000,
        )
        .expect("first transition");
    let error = processor
        .execute(
            &mut store,
            &transition_command("task-1", TaskStatus::Review, 1, "k3"),
            3_000,
        )
        .expect_err("stale");
    assert!(matches!(
        error,
        TaskCommandError::StaleRevision {
            expected: 1,
            actual: 2,
            ..
        }
    ));
    let task = store.task_state("task-1").expect("read").expect("present");
    assert_eq!(task.status, "running");
    assert_eq!(task.revision, 2);
    // create + transitioned + execution_requested (the stale command adds none).
    assert_eq!(store.journal_events().expect("events").len(), 3);
    assert!(store
        .lookup_idempotency("aether.task", "k3")
        .expect("lookup")
        .is_none());
}

#[test]
fn p23_invalid_input_rejected_before_mutation() {
    let (mut store, processor, _platform) = fixture("invalid-input");
    let mut command = create_command("task-1", "k1");
    if let TaskCommand::CreateTask { title, .. } = &mut command {
        *title = String::new();
    }
    let error = processor
        .execute(&mut store, &command, 1_000)
        .expect_err("empty title");
    assert!(matches!(error, TaskCommandError::InvalidCommand(_)));
    assert!(store.task_state("task-1").expect("read").is_none());
    assert!(store.journal_events().expect("events").is_empty());
}

#[test]
fn p23_identical_create_replay_returns_original_response() {
    let (mut store, processor, _platform) = fixture("replay-create");
    let command = create_command("task-1", "k1");
    let first = processor
        .execute(&mut store, &command, 1_000)
        .expect("first");
    let second = processor
        .execute(&mut store, &command, 5_000)
        .expect("second");
    assert!(second.replayed);
    assert_eq!(second.response_json, first.response_json);
    assert_eq!(second.revision, first.revision);
    assert_eq!(store.journal_events().expect("events").len(), 1);
    assert!(
        store.outbox_entries().expect("outbox").is_empty(),
        "replay must not create a delivery intent either"
    );
}

#[test]
fn p23_identical_transition_replay_returns_original_response() {
    let (mut store, processor, _platform) = fixture("replay-transition");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    let command = transition_command("task-1", TaskStatus::Running, 1, "k2");
    let first = processor
        .execute(&mut store, &command, 2_000)
        .expect("first");
    let second = processor
        .execute(&mut store, &command, 9_000)
        .expect("second");
    assert!(second.replayed);
    assert_eq!(second.response_json, first.response_json);
    // create + transitioned + execution_requested must not grow on replay.
    assert_eq!(store.journal_events().expect("events").len(), 3);
    // Only the execution intent carries an obligation; the two journal-only
    // events (created, transitioned) must not.
    let outbox = store.outbox_entries().expect("outbox");
    assert_eq!(
        outbox.len(),
        1,
        "only task.execution should be dispatchable, got {outbox:?}"
    );
    assert!(outbox.iter().all(|row| row.destination != TASK_OUTBOX_DESTINATION));
}

#[test]
fn p23_conflicting_payload_same_key_rejected() {
    let (mut store, processor, _platform) = fixture("conflict");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    // Same key, different payload.
    let mut conflicting = create_command("task-1", "k1");
    if let TaskCommand::CreateTask { title, .. } = &mut conflicting {
        *title = "different title".to_owned();
    }
    let error = processor
        .execute(&mut store, &conflicting, 2_000)
        .expect_err("conflict");
    assert!(matches!(
        error,
        TaskCommandError::IdempotencyConflict { .. }
    ));
    assert_eq!(store.journal_events().expect("events").len(), 1);
}

#[test]
fn p23_state_survives_reopen_and_replay() {
    let path = unique_db_path("reopen");
    let platform = TestPlatform::new();
    {
        let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
        let gate = CoreQuarantineGate::new();
        let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
        store
            .initialize_system("system-a", "0.1.0", 1, 1)
            .expect("init");
        let processor = TaskCommandProcessor;
        processor
            .execute(&mut store, &create_command("task-1", "k1"), 1_000)
            .expect("create");
        processor
            .execute(
                &mut store,
                &transition_command("task-1", TaskStatus::Running, 1, "k2"),
                2_000,
            )
            .expect("transition");
        let receipt = store.close().expect("clean close");
        let _ = receipt;
    }
    // Reopen through a fresh owner after the previous owner was dropped.
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner2");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("reopen");
    let task = store.task_state("task-1").expect("read").expect("present");
    assert_eq!(task.status, "running");
    assert_eq!(task.revision, 2);
    let processor = TaskCommandProcessor;
    let replay = processor
        .execute(&mut store, &create_command("task-1", "k1"), 8_000)
        .expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.revision, 1);
}

#[test]
fn p23_transition_matrix_is_deterministic() {
    let all = [
        TaskStatus::Queued,
        TaskStatus::Running,
        TaskStatus::Review,
        TaskStatus::Completed,
        TaskStatus::Cancelled,
        TaskStatus::Failed,
    ];
    for from in all {
        for to in all {
            let allowed = is_valid_transition(from, to);
            if matches!(
                from,
                TaskStatus::Completed | TaskStatus::Cancelled | TaskStatus::Failed
            ) {
                assert!(!allowed, "{from:?} is terminal but allowed -> {to:?}");
            }
        }
    }
    assert!(is_valid_transition(TaskStatus::Queued, TaskStatus::Running));
    assert!(is_valid_transition(TaskStatus::Running, TaskStatus::Review));
    assert!(is_valid_transition(
        TaskStatus::Review,
        TaskStatus::Completed
    ));
    assert!(!is_valid_transition(
        TaskStatus::Queued,
        TaskStatus::Completed
    ));
    assert!(!is_valid_transition(
        TaskStatus::Completed,
        TaskStatus::Running
    ));
}

#[test]
fn p23_terminal_state_cannot_be_reactivated() {
    let (mut store, processor, _platform) = fixture("terminal");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition_command("task-1", TaskStatus::Running, 1, "k2"),
            2_000,
        )
        .expect("running");
    processor
        .execute(
            &mut store,
            // Execution outcomes require the internal execution-result origin;
            // LocalHost may not fabricate them (P2.5.2 authorization).
            &transition_command_with_origin(
                CommandOrigin::ExecutionResult,
                "task-1",
                TaskStatus::Completed,
                2,
                "k3",
            ),
            3_000,
        )
        .expect("completed");
    let error = processor
        .execute(
            &mut store,
            &transition_command("task-1", TaskStatus::Running, 3, "k4"),
            4_000,
        )
        .expect_err("terminal");
    assert!(matches!(error, TaskCommandError::InvalidTransition { .. }));
    let task: TaskState = store.task_state("task-1").expect("read").expect("present");
    assert_eq!(task.status, "completed");
    assert_eq!(task.revision, 3);
}

#[test]
fn p23_duplicate_create_is_rejected() {
    let (mut store, processor, _platform) = fixture("duplicate");
    processor
        .execute(&mut store, &create_command("task-1", "k1"), 1_000)
        .expect("create");
    let error = processor
        .execute(&mut store, &create_command("task-1", "k2"), 2_000)
        .expect_err("duplicate");
    // A second distinct key for an existing Task is rejected: the creation
    // mutation requires aggregate revision 0, which no longer holds.
    assert!(
        matches!(
            error,
            TaskCommandError::StaleRevision { expected: 0, .. }
                | TaskCommandError::InvalidCommand(_)
        ),
        "{error:?}"
    );
    assert_eq!(store.journal_events().expect("events").len(), 1);
}

#[test]
fn p23_unknown_task_transition_returns_not_found() {
    let (mut store, processor, _platform) = fixture("not-found");
    let error = processor
        .execute(
            &mut store,
            &transition_command("missing", TaskStatus::Running, 0, "k1"),
            1_000,
        )
        .expect_err("not found");
    assert!(matches!(error, TaskCommandError::TaskNotFound { .. }));
}

// ---------------------------------------------------------------------------
// P2.3.3: RuntimeLoop business integration (real PersistentCore + SQLite).
//
// The loop owns the Core, so it runs on a dedicated thread while the test
// thread submits commands through the handle (the production Host pattern).
// ---------------------------------------------------------------------------

use std::sync::Arc;
use std::sync::Barrier;
use std::time::Duration as StdDuration;

use super::runtime_loop::RuntimeRejection;
use super::runtime_loop::TaskSubmitOutcome;

fn admitted_core(label: &str) -> crate::persistent_core::PersistentCore {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    crate::persistent_core::PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1)
        .expect("initialize");
    crate::persistent_core::PersistentCore::open(&platform, &path, "system-a", true)
        .expect("admitted core")
}

fn spawn_loop(
    core: crate::persistent_core::PersistentCore,
) -> (
    super::runtime_loop::RuntimeHandle,
    std::thread::JoinHandle<super::runtime_loop::RuntimeReport>,
) {
    let runtime = super::runtime_loop::RuntimeLoop::new(core);
    let handle = runtime.handle();
    let join = std::thread::spawn(move || runtime.run_with_report());
    // Deterministic readiness: spin on the observable state, no sleep guessing.
    let start = std::time::Instant::now();
    while handle.status().state != super::runtime_loop::RuntimeState::Running {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "runtime never reached Running"
        );
        std::thread::yield_now();
    }
    (handle, join)
}

#[test]
fn p233_runtime_executes_create_task_command() {
    let (handle, join) = spawn_loop(admitted_core("rt-create"));
    let outcome = handle
        .submit_task(
            create_command("task-rt-1", "rk1"),
            StdDuration::from_secs(10),
        )
        .expect("submit");
    match outcome {
        TaskSubmitOutcome::Committed(success) => {
            assert_eq!(success.task.status, "queued");
            assert_eq!(success.task.revision, 1);
            assert!(!success.replayed);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, super::runtime_loop::RuntimeState::Stopped);
    assert!(!report.drain.incomplete);
}

#[test]
fn p233_runtime_executes_transition_after_create() {
    let (handle, join) = spawn_loop(admitted_core("rt-transition"));
    let created = handle
        .submit_task(
            create_command("task-rt-2", "rk1"),
            StdDuration::from_secs(10),
        )
        .expect("submit create");
    let revision = match created {
        TaskSubmitOutcome::Committed(success) => success.revision,
        other => panic!("create failed: {other:?}"),
    };
    let transitioned = handle
        .submit_task(
            transition_command("task-rt-2", TaskStatus::Running, revision, "rk2"),
            StdDuration::from_secs(10),
        )
        .expect("submit transition");
    match transitioned {
        TaskSubmitOutcome::Committed(success) => {
            assert_eq!(success.task.status, "running");
            assert_eq!(success.task.revision, revision + 1);
        }
        other => panic!("transition failed: {other:?}"),
    }
    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, super::runtime_loop::RuntimeState::Stopped);
}

#[test]
fn p233_runtime_rejects_invalid_transition_without_mutation() {
    let (handle, join) = spawn_loop(admitted_core("rt-invalid"));
    let created = handle
        .submit_task(
            create_command("task-rt-3", "rk1"),
            StdDuration::from_secs(10),
        )
        .expect("submit create");
    assert!(matches!(created, TaskSubmitOutcome::Committed(_)));

    let rejected = handle
        .submit_task(
            transition_command("task-rt-3", TaskStatus::Review, 1, "rk2"),
            StdDuration::from_secs(10),
        )
        .expect("submit invalid");
    assert!(
        matches!(
            rejected,
            TaskSubmitOutcome::Rejected(TaskCommandError::InvalidTransition { .. })
        ),
        "{rejected:?}"
    );

    let replay = handle
        .submit_task(
            create_command("task-rt-3", "rk1"),
            StdDuration::from_secs(10),
        )
        .expect("replay create");
    match replay {
        TaskSubmitOutcome::Committed(success) => {
            assert!(success.replayed);
            assert_eq!(success.task.revision, 1);
            assert_eq!(success.task.status, "queued");
        }
        other => panic!("{other:?}"),
    }
    assert!(handle.request_shutdown("done").is_ok());
    let _ = join.join();
}

#[test]
fn p233_shutdown_admission_closure_rejects_task_commands() {
    let (handle, join) = spawn_loop(admitted_core("rt-closed"));
    assert!(handle.request_shutdown("stop").is_ok());
    let result = handle.submit_task(
        create_command("task-rt-4", "rk1"),
        StdDuration::from_secs(5),
    );
    assert_eq!(result, Err(RuntimeRejection::ShuttingDown));
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, super::runtime_loop::RuntimeState::Stopped);
}

#[test]
fn p233_concurrent_task_submissions_preserve_revision_chain() {
    let (handle, join) = spawn_loop(admitted_core("rt-concurrent"));
    let created = handle
        .submit_task(
            create_command("task-rt-5", "rk1"),
            StdDuration::from_secs(10),
        )
        .expect("create");
    assert!(matches!(created, TaskSubmitOutcome::Committed(_)));

    let barrier = Arc::new(Barrier::new(5));
    let mut threads = Vec::new();
    for index in 0..4 {
        let handle = handle.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            handle
                .submit_task(
                    transition_command(
                        "task-rt-5",
                        TaskStatus::Running,
                        1,
                        &format!("race-{index}"),
                    ),
                    StdDuration::from_secs(10),
                )
                .expect("submit")
        }));
    }
    barrier.wait();
    let outcomes: Vec<_> = threads
        .into_iter()
        .map(|thread| thread.join().expect("thread"))
        .collect();
    let committed = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, TaskSubmitOutcome::Committed(_)))
        .count();
    // Exactly one racing transition wins the revision-1 precondition.
    assert_eq!(committed, 1, "{outcomes:?}");

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, super::runtime_loop::RuntimeState::Stopped);
    assert!(!report.drain.incomplete);
}
