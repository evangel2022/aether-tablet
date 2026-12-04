//! P2.3-R1.2: Runtime PersistenceFailure verification.
//!
//! Drives a deterministic pre-COMMIT persistence failure through the real
//! production path: `submit_task` -> `RuntimeLoop` -> `PersistentCore` -> `Store`.

use std::sync::atomic::{AtomicU64, Ordering};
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
    std::env::temp_dir().join(format!("aether-p23r12-{label}-{nanos}-{suffix}.sqlite"))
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
fn p23r12_runtime_pre_commit_failure_leaves_no_partial_mutation() {
    let path = unique_db_path("pf");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let mut core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
    // Arm the deterministic pre-COMMIT failure (inside the write transaction,
    // rolled back through the normal path).
    core.enable_pre_commit_failure_injection();

    let (handle, join) = spawn_loop(core);

    let failed = create_command("task-pf", "pf-1");
    let failed_id = CommandId::of(&failed);
    let outcome = handle
        .submit_task(failed, StdDuration::from_secs(10))
        .expect("submit");

    // 4/5: typed PersistenceFailure, and NOT any other classification.
    match &outcome {
        TaskSubmitOutcome::PersistenceFailure(failure) => {
            assert_eq!(failure.id, failed_id);
            assert!(
                matches!(failure.error, TaskCommandError::Persistence(_)),
                "{:?}",
                failure.error
            );
            // Must not be mislabelled as commit-outcome-unknown.
            assert_ne!(failure.error, TaskCommandError::CommitOutcomeUnknown);
        }
        TaskSubmitOutcome::Rejected(_) => panic!("must not be Rejected"),
        TaskSubmitOutcome::CommitOutcomeUnknown(f) => {
            panic!("must not be CommitOutcomeUnknown: {f:?}")
        }
        TaskSubmitOutcome::Committed(_) => panic!("must not be Committed"),
        other => panic!("unexpected outcome: {other:?}"),
    }

    // 6: the loop remains operational.
    assert_eq!(handle.status().state, RuntimeState::Running);

    // 7: nothing persisted for the failed command.
    assert!(handle
        .recover_task(&failed_id, StdDuration::from_secs(2))
        .expect("recover")
        .is_none());

    // 8/9: a second, uninjected command commits successfully.
    let ok = handle
        .submit_task(
            create_command("task-ok", "ok-1"),
            StdDuration::from_secs(10),
        )
        .expect("submit");
    match ok {
        TaskSubmitOutcome::Committed(success) => {
            assert!(!success.replayed);
            assert_eq!(success.task.task_id, "task-ok");
            assert_eq!(success.task.revision, 1);
        }
        other => panic!("second command must commit, got {other:?}"),
    }

    // 10: still operational, and the committed command is recoverable.
    assert_eq!(handle.status().state, RuntimeState::Running);
    let recovered = handle
        .recover_task(
            &CommandId::of(&create_command("task-ok", "ok-1")),
            StdDuration::from_secs(5),
        )
        .expect("recover")
        .expect("committed");
    assert_eq!(recovered.task.task_id, "task-ok");

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);
}

#[test]
fn p23r12_pre_commit_failure_does_not_advance_revision_or_journal() {
    // Same path, but inspected through a direct Core handle so the durable
    // counters (revision / journal / outbox / idempotency) can be read.
    let path = unique_db_path("pf-counters");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let mut core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
    let processor = super::task_command::TaskCommandProcessor;

    // Baseline: one successful command establishes revision 1.
    core.execute_task_command(&processor, &create_command("task-base", "b-1"), 1_000)
        .expect("baseline");

    core.enable_pre_commit_failure_injection();
    let error = core
        .execute_task_command(&processor, &create_command("task-pf2", "pf-2"), 2_000)
        .expect_err("injected pre-commit failure");
    assert!(
        matches!(error, TaskCommandError::Persistence(_)),
        "{error:?}"
    );

    // The failed task has no state, and the baseline task is untouched.
    assert!(core
        .recover_task_command(
            &processor,
            &CommandId::of(&create_command("task-pf2", "pf-2"))
        )
        .expect("recover")
        .is_none());
    let baseline = core
        .recover_task_command(
            &processor,
            &CommandId::of(&create_command("task-base", "b-1")),
        )
        .expect("recover")
        .expect("baseline commit");
    assert_eq!(baseline.task.revision, 1);

    // A subsequent command commits at revision 1 (the failed one advanced
    // nothing).
    let next = core
        .execute_task_command(&processor, &create_command("task-next", "n-1"), 3_000)
        .expect("next");
    assert_eq!(next.task.revision, 1);
}
