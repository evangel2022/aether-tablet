//! P2.3-R1: CommitOutcomeUnknown fail-closed propagation.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::persistence::test_platform::TestPlatform;
use super::task_command::{CommandOrigin, TaskCommand, TaskCommandError};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::core_loop::persistence::Store;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p23r1c-{label}-{nanos}-{suffix}.sqlite"))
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

fn transition_command(task_id: &str, target: TaskStatus, revision: u64, key: &str) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: target,
        expected_revision: revision,
        provenance: provenance(),
    }
}

#[test]
fn p23r1_commit_outcome_unknown_fails_closed_and_never_retries() {
    let path = unique_db_path("commit-unknown");
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    store
        .initialize_system("system-a", "0.1.0", 1, 1)
        .expect("initialize");
    // Drain the startup epoch write so the next transaction is a Task command.
    let processor = super::task_command::TaskCommandProcessor;
    processor
        .execute(&mut store, &create_command("task-cu", "k1"), 1_000)
        .expect("create");

    // Real injected commit uncertainty (test-only switch inside Store).
    store.set_simulate_commit_unknown(true);
    let error = processor
        .execute(
            &mut store,
            &transition_command("task-cu", TaskStatus::Running, 1, "k2"),
            2_000,
        )
        .expect_err("commit outcome unknown");
    assert!(
        matches!(error, TaskCommandError::CommitOutcomeUnknown),
        "{error:?}"
    );
    // Store is quarantined and refuses further business writes.
    assert!(store.is_quarantined());
    let blocked = processor.execute(
        &mut store,
        &transition_command("task-cu", TaskStatus::Running, 1, "k3"),
        3_000,
    );
    assert!(blocked.is_err(), "quarantined store must reject writes");
    // The quarantined store also refuses reads, so there is no blind retry or
    // recovery path until the Core is reopened.
    assert!(store.lookup_idempotency("aether.task", "k2").is_err());
}
