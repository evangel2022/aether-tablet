//! P2.3-R1: command completion and failure semantics (real SQLite).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

use super::persistence::test_platform::TestPlatform;
use super::runtime_loop::{
    CommandId, RuntimeHandle, RuntimeLoop, RuntimeRejection, RuntimeReport, RuntimeState,
    TaskSubmitOutcome,
};
use super::task_command::{CommandOrigin, TaskCommand, TaskCommandError, TaskCommandProcessor};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::core_loop::persistence::Store;
use crate::persistent_core::PersistentCore;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p23r1-{label}-{nanos}-{suffix}.sqlite"))
}

fn provenance() -> aether_domain::RuntimeProvenance {
    aether_domain::RuntimeProvenance::simulated("simulator").expect("provenance")
}

fn create_command(task_id: &str, key: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: format!("task {task_id}"),
        description: String::new(),
        provenance: provenance(),
    }
}

fn admitted_core(label: &str) -> PersistentCore {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");
    PersistentCore::open(&platform, &path, "system-a", true).expect("admitted core")
}

fn spawn_loop(core: PersistentCore) -> (RuntimeHandle, std::thread::JoinHandle<RuntimeReport>) {
    let runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    let join = std::thread::spawn(move || runtime.run_with_report());
    let start = std::time::Instant::now();
    while handle.status().state != RuntimeState::Running {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "runtime never reached Running"
        );
        std::thread::yield_now();
    }
    (handle, join)
}

#[test]
fn p23r1_command_id_is_stable_and_idempotency_bound() {
    let command = create_command("task-id", "key-id");
    let first = CommandId::of(&command);
    let second = CommandId::of(&command);
    assert_eq!(first, second);
    assert_eq!(first.scope(), "aether.task");
    assert_eq!(first.idempotency_key(), "key-id");
    assert_eq!(first.request_id(), "req-task-id");
    // Same idempotency identity from a different command instance maps to the
    // same persisted idempotency record.
    let again = create_command("task-id", "key-id");
    assert_eq!(CommandId::of(&again), first);
}

#[test]
fn p23r1_timeout_is_not_failure_and_result_is_recoverable() {
    let (handle, join) = spawn_loop(admitted_core("r1-timeout"));
    // Occupy the loop with a command, then submit a second one with a zero
    // timeout so the caller stops waiting while the command is still queued.
    let command = create_command("task-timeout", "key-timeout");
    let id = CommandId::of(&command);
    let outcome = handle
        .submit_task(command, StdDuration::from_nanos(1))
        .expect("submit");
    match outcome {
        TaskSubmitOutcome::AcceptedPending(pending) => assert_eq!(pending, id),
        // A very fast loop may already have committed it; both are valid but the
        // timeout must never be reported as failure.
        TaskSubmitOutcome::Committed(_) => {}
        other => panic!("timeout must not be failure: {other:?}"),
    }

    // Whatever happened, the final result must be recoverable through the stable
    // command id once the loop has processed it.
    let start = std::time::Instant::now();
    let recovered = loop {
        let result = handle
            .recover_task(&id, StdDuration::from_secs(5))
            .expect("recover");
        if let Some(result) = result {
            break result;
        }
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "command never committed"
        );
        std::thread::yield_now();
    };
    assert_eq!(recovered.task.task_id, "task-timeout");
    assert_eq!(recovered.task.status, "queued");
    assert_eq!(recovered.task.revision, 1);

    // Retry with the same idempotency identity must not duplicate state/events.
    let replay = handle
        .submit_task(
            create_command("task-timeout", "key-timeout"),
            StdDuration::from_secs(10),
        )
        .expect("retry");
    match replay {
        TaskSubmitOutcome::Committed(success) => {
            assert!(success.replayed);
            assert_eq!(success.task.revision, 1);
        }
        other => panic!("replay failed: {other:?}"),
    }

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);
}

#[test]
fn p23r1_committed_result_is_recoverable_by_command_id() {
    let (handle, join) = spawn_loop(admitted_core("r1-recover"));
    let command = create_command("task-recover", "key-recover");
    let id = CommandId::of(&command);
    let outcome = handle
        .submit_task(command, StdDuration::from_secs(10))
        .expect("submit");
    assert!(matches!(outcome, TaskSubmitOutcome::Committed(_)));

    let recovered = handle
        .recover_task(&id, StdDuration::from_secs(5))
        .expect("recover")
        .expect("committed result present");
    assert_eq!(recovered.task.task_id, "task-recover");
    assert_eq!(recovered.task.revision, 1);
    assert!(recovered.replayed);

    // An unknown id yields no result, never a fabricated success.
    let missing = CommandId::of(&create_command("task-other", "key-other"));
    assert!(handle
        .recover_task(&missing, StdDuration::from_secs(5))
        .expect("recover")
        .is_none());

    assert!(handle.request_shutdown("done").is_ok());
    let _ = join.join();
}

#[test]
fn p23r1_disconnected_receiver_executes_at_most_once() {
    let path = unique_db_path("r1-disconnect");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    let command = create_command("task-drop", "key-drop");
    let id = CommandId::of(&command);
    let (sender, receiver) = std::sync::mpsc::channel();
    drop(receiver);
    handle
        .submit(super::runtime_loop::RuntimeCommand::Task {
            command: Box::new(command),
            response: sender,
        })
        .expect("submit");

    // Process the command once; the send to the dropped receiver must fail
    // without undoing the commit.
    assert_eq!(runtime.process_one_dequeue(), None);

    let store_reader = TestPlatform::new();
    let _ = store_reader;
    let recovered = runtime
        .core()
        .recover_task_command(&TaskCommandProcessor, &id)
        .expect("recover")
        .expect("commit persisted despite dropped receiver");
    assert_eq!(recovered.task.task_id, "task-drop");

    // Exactly one execution: a second identical command is a replay.
    let replay = runtime
        .core_mut()
        .execute_task_command(
            &TaskCommandProcessor,
            &create_command("task-drop", "key-drop"),
            9_000,
        )
        .expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.task.revision, 1);
    assert!(handle.request_shutdown("done").is_ok());
    let _ = runtime.run_with_report();
}

#[test]
fn p23r1_persistence_failure_is_typed_and_leaves_no_state() {
    let path = unique_db_path("r1-persist-fail");
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    store
        .initialize_system("system-a", "0.1.0", 1, 1)
        .expect("init");
    let processor = TaskCommandProcessor;

    // Deterministic pre-commit failure: an empty idempotency key is rejected by
    // persistence validation inside `execute_idempotent`.
    let invalid = TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-bad".to_owned(),
        idempotency_key: String::new(),
        task_id: "task-bad".to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "bad".to_owned(),
        description: String::new(),
        provenance: provenance(),
    };
    let error = processor
        .execute(&mut store, &invalid, 1_000)
        .expect_err("must fail");
    assert!(
        matches!(
            error,
            TaskCommandError::InvalidCommand(_) | TaskCommandError::Persistence(_)
        ),
        "{error:?}"
    );
    assert!(store.task_state("task-bad").expect("read").is_none());
    assert!(store.journal_events().expect("events").is_empty());
    assert!(store.outbox_entries().expect("outbox").is_empty());
    assert!(store
        .lookup_idempotency("aether.task", "")
        .expect("lookup")
        .is_none());
}

#[test]
fn p23r1_rejected_before_admission_is_distinguishable_from_pending() {
    let (handle, join) = spawn_loop(admitted_core("r1-distinguish"));
    assert!(handle.request_shutdown("stop").is_ok());
    let rejected = handle.submit_task(
        create_command("task-late", "key-late"),
        StdDuration::from_secs(1),
    );
    // Rejected before admission: explicit RuntimeRejection, not a pending outcome.
    assert_eq!(rejected, Err(RuntimeRejection::ShuttingDown));
    let _ = join.join();
}
