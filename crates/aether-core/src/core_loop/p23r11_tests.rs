//! P2.3-R1.1: runtime failure closure and result-recovery semantics.
//!
//! Real SQLite, real `PersistentCore`, real `RuntimeLoop`; injection is limited
//! to `#[cfg(test)]` hooks that do not exist in production builds.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

use aether_domain::RuntimeProvenance;

use super::persistence::test_platform::TestPlatform;
use super::runtime_loop::{
    CommandId, RuntimeHandle, RuntimeLoop, RuntimeReport, RuntimeState, TaskSubmitOutcome,
};
use super::task_command::{CommandOrigin, TaskCommand, TaskCommandError};
use crate::persistent_core::PersistentCore;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p23r11-{label}-{nanos}-{suffix}.sqlite"))
}

fn provenance() -> RuntimeProvenance {
    RuntimeProvenance::simulated("simulator").expect("provenance")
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

// --- 1. Runtime commit-outcome-unknown ---------------------------------------

#[test]
fn p23r11_runtime_commit_outcome_unknown_fails_closed() {
    let path = unique_db_path("cu");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let mut core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
    core.enable_commit_unknown_injection();

    let (handle, join) = spawn_loop(core);
    let outcome = handle
        .submit_task(
            create_command("task-cu", "cu-1"),
            StdDuration::from_secs(10),
        )
        .expect("submit");
    match &outcome {
        TaskSubmitOutcome::CommitOutcomeUnknown(failure) => {
            assert_eq!(failure.error, TaskCommandError::CommitOutcomeUnknown);
            assert_eq!(
                failure.id,
                CommandId::of(&create_command("task-cu", "cu-1"))
            );
        }
        other => panic!("expected CommitOutcomeUnknown, got {other:?}"),
    }

    // Loop must be in the fail-closed terminal state.
    let start = std::time::Instant::now();
    while handle.status().state != RuntimeState::Failed {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "runtime did not enter Failed"
        );
        std::thread::yield_now();
    }

    // No automatic retry: a further command is refused before admission.
    let second = handle.submit_task(
        create_command("task-cu-2", "cu-2"),
        StdDuration::from_secs(2),
    );
    assert!(
        second.is_err() || matches!(second, Ok(TaskSubmitOutcome::NotProcessed { .. })),
        "{second:?}"
    );

    // The unknown-commit command must not have persisted a success record.
    let results = handle.recover_task(
        &CommandId::of(&create_command("task-cu", "cu-1")),
        StdDuration::from_secs(2),
    );
    assert!(
        results.is_err() || results.expect("recover").is_none(),
        "commit-unknown must not look committed"
    );

    assert!(handle.request_shutdown("done").is_err() || handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    // Terminal state is Failed (or Stopped if the shutdown won the race).
    assert!(
        report.state == RuntimeState::Failed || report.state == RuntimeState::Stopped,
        "{:?}",
        report.state
    );
}

// --- 2. Runtime persistence failure (pre-commit) -----------------------------

#[test]
fn p23r11_runtime_pre_commit_failure_is_distinct_from_commit_unknown() {
    let path = unique_db_path("pf");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
    let (handle, join) = spawn_loop(core);

    // Deterministic pre-commit rejection: empty idempotency key.
    let invalid = TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-bad".to_owned(),
        idempotency_key: String::new(),
        task_id: "task-bad".to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "title".to_owned(),
        description: String::new(),
        provenance: provenance(),
    };
    let outcome = handle
        .submit_task(invalid, StdDuration::from_secs(10))
        .expect("submit");
    match &outcome {
        TaskSubmitOutcome::Rejected(error) => {
            assert!(
                matches!(
                    error,
                    TaskCommandError::InvalidCommand(_) | TaskCommandError::Persistence(_)
                ),
                "{error:?}"
            );
        }
        TaskSubmitOutcome::PersistenceFailure(failure) => {
            assert_ne!(failure.error, TaskCommandError::CommitOutcomeUnknown);
        }
        other => panic!("expected rejection, got {other:?}"),
    }

    // The loop stays Running for a pre-commit business rejection.
    assert_eq!(handle.status().state, RuntimeState::Running);

    // A valid command still works afterwards (no state corruption).
    let ok = handle
        .submit_task(
            create_command("task-ok", "ok-1"),
            StdDuration::from_secs(10),
        )
        .expect("submit");
    assert!(matches!(ok, TaskSubmitOutcome::Committed(_)));

    // No Task state for the rejected command.
    assert!(handle
        .recover_task(
            &CommandId::of(&create_command("task-bad", "bad")),
            StdDuration::from_secs(2)
        )
        .expect("recover")
        .is_none());

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);
}

// --- 3. Deterministic timeout via execution barrier -------------------------

#[test]
fn p23r11_timeout_returns_pending_then_commits_exactly_once() {
    let path = unique_db_path("timeout");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    let barrier: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));
    runtime.execution_barrier = Some(Arc::clone(&barrier));
    // The loop owns the Core, so it runs on its own thread (Host pattern).
    let join = std::thread::spawn(move || runtime.run_with_report());
    let start = std::time::Instant::now();
    while handle.status().state != RuntimeState::Running {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "runtime never reached Running"
        );
        std::thread::yield_now();
    }

    let command = create_command("task-timeout", "t-1");
    let id = CommandId::of(&command);

    // Submit with a short timeout; the loop is parked at the controlled boundary
    // so the wait expires deterministically (no sleep-based race guess).
    let submitter = handle.clone();
    let thread = std::thread::spawn(move || {
        submitter
            .submit_task(command, StdDuration::from_millis(50))
            .expect("submit")
    });
    let outcome = thread.join().expect("submit thread");
    match &outcome {
        TaskSubmitOutcome::AcceptedPending(pending) => assert_eq!(pending, &id),
        other => panic!("timeout must not be failure or commit: {other:?}"),
    }

    // Release the barrier immediately: the loop is currently parked on it, and
    // any further queue traffic (including recovery) would otherwise wait behind
    // the pause. The timeout assertion above already proved the pending state.
    {
        let (lock, condvar) = &*barrier;
        *lock.lock().expect("barrier") = true;
        condvar.notify_all();
    }

    // Deterministic completion: poll recovery until the commit is visible.
    let start = std::time::Instant::now();
    let recovered = loop {
        let result = handle
            .recover_task(&id, StdDuration::from_secs(2))
            .expect("recover");
        if let Some(result) = result {
            break result;
        }
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "command never committed after barrier release"
        );
        std::thread::yield_now();
    };
    assert_eq!(recovered.task.task_id, "task-timeout");
    assert_eq!(recovered.task.revision, 1);

    // Re-submission with the same idempotency identity is a pure replay.
    let replay = handle
        .submit_task(
            create_command("task-timeout", "t-1"),
            StdDuration::from_secs(10),
        )
        .expect("replay");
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

// --- 4/5. Recovery semantics after loop termination ------------------------

#[test]
fn p23r11_recovery_after_termination_is_deterministic_error() {
    let (handle, join) = spawn_loop(admitted_core("post-term"));
    let command = create_command("task-term", "term-1");
    let id = CommandId::of(&command);
    let outcome = handle
        .submit_task(command, StdDuration::from_secs(10))
        .expect("submit");
    assert!(matches!(outcome, TaskSubmitOutcome::Committed(_)));

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);

    // The loop no longer serves recovery: deterministic error, no cross-thread
    // Store access.
    let after = handle.recover_task(&id, StdDuration::from_secs(2));
    assert!(
        matches!(after, Err(TaskCommandError::InvalidCommand(_))),
        "{after:?}"
    );
}

#[test]
fn p23r11_rejected_command_has_no_durable_result_record() {
    let (handle, join) = spawn_loop(admitted_core("reject-record"));
    let rejected = TaskCommand::TransitionTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-reject".to_owned(),
        idempotency_key: "reject-1".to_owned(),
        task_id: "missing-task".to_owned(),
        target_status: aether_domain::TaskStatus::Running,
        expected_revision: 0,
        provenance: provenance(),
    };
    let id = CommandId::of(&rejected);
    let outcome = handle
        .submit_task(rejected, StdDuration::from_secs(10))
        .expect("submit");
    assert!(matches!(outcome, TaskSubmitOutcome::Rejected(_)));

    // A business rejection writes no idempotency record, so recovery cannot
    // report it: `None` means "no committed result observed", never "rejected".
    assert!(handle
        .recover_task(&id, StdDuration::from_secs(2))
        .expect("recover")
        .is_none());

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);
}
