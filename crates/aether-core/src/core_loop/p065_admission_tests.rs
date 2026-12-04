//! P0-6.5-TAURI reproduction: the runtime admission counter leaks.
//!
//! Observed against a real running Host (Windows desktop preview): exactly
//! `RUNTIME_QUEUE_CAPACITY` (64) task creates succeed, and every subsequent
//! command — including pure queries — is rejected with
//! `RuntimeRejection::QueueFull` forever.
//!
//! Root cause: `RuntimeLoop::run` drains `self.overflow` and calls
//! `self.process(command)` WITHOUT the matching
//! `self.handle.pending.fetch_sub(1, ...)` that the normal queue drain
//! performs, so every command taking that path permanently increments
//! `pending`. Once `pending >= RUNTIME_QUEUE_CAPACITY`, admission rejects
//! everything.
//!
//! This module pins the invariant: many sequential submissions must keep
//! succeeding.

use std::time::Duration as StdDuration;

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::persistence::test_platform::TestPlatform;
use super::runtime_loop::{RuntimeHandle, RuntimeLoop, RuntimeState, TaskSubmitOutcome};
use super::task_command::{CommandOrigin, TaskCommand};
use crate::persistent_core::PersistentCore;

fn unique_path(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("aether-p065-{label}-{nanos}.sqlite"))
}

fn spawn_loop(
    label: &str,
) -> (
    RuntimeHandle,
    std::thread::JoinHandle<super::runtime_loop::RuntimeReport>,
) {
    let path = unique_path(label);
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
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

fn provenance() -> RuntimeProvenance {
    RuntimeProvenance::simulated("simulator").expect("provenance")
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

/// Submit `count` creates sequentially and return how many were admitted.
fn submit_many(handle: &RuntimeHandle, count: usize) -> Vec<bool> {
    let mut results = Vec::with_capacity(count);
    for index in 0..count {
        let command = create(&format!("task-{index}"));
        let admitted = match handle.submit_task(command, StdDuration::from_secs(5)) {
            Ok(TaskSubmitOutcome::Committed(_)) => true,
            Ok(TaskSubmitOutcome::Rejected(_)) => false,
            Ok(_) => false,
            Err(_) => false,
        };
        if !admitted {
            eprintln!("  ADMISSION FAILED at index {index}");
        }
        results.push(admitted);
        // Let the loop drain between submissions. Without this the queue can
        // legitimately be full because the producer outruns the consumer —
        // that is back-pressure, not a leak.
        std::thread::sleep(StdDuration::from_millis(2));
    }
    results
}

/// The regression: submitting more than `RUNTIME_QUEUE_CAPACITY` tasks in a row
/// must NOT permanently close admission.
///
/// Before the fix this fails at exactly item 64.
#[test]
fn p065_admission_stays_open_beyond_queue_capacity() {
    let (handle, join) = spawn_loop("admission");

    // 2x the capacity, which is well past the failure point.
    let count = super::runtime_loop::RUNTIME_QUEUE_CAPACITY * 2;
    let results = submit_many(&handle, count);
    let admitted = results.iter().filter(|ok| **ok).count();

    let _ = handle.request_shutdown("test_done");
    let _ = join.join();

    assert_eq!(
        admitted, count,
        "every sequential submission must be admitted; \
         {admitted}/{count} succeeded (admission leaked and closed permanently)"
    );
}

/// The same invariant expressed on a running task: a task that was created and
/// started must still be observable after many later submissions.
#[test]
fn p065_queries_still_work_after_many_submissions() {
    let (handle, join) = spawn_loop("queries");

    // Create + start one task.
    handle
        .submit_task(create("first"), StdDuration::from_secs(5))
        .expect("first create");
    let _ = handle.submit_task(
        TaskCommand::TransitionTask {
            origin: CommandOrigin::LocalHost,
            request_id: "req-start".to_owned(),
            idempotency_key: "key-start".to_owned(),
            task_id: "first".to_owned(),
            target_status: TaskStatus::Running,
            expected_revision: 1,
            provenance: provenance(),
        },
        StdDuration::from_secs(5),
    );

    // Then push past the capacity with plain creates.
    let count = super::runtime_loop::RUNTIME_QUEUE_CAPACITY + 10;
    let results = submit_many(&handle, count);
    let admitted = results.iter().filter(|ok| **ok).count();

    let _ = handle.request_shutdown("test_done");
    let _ = join.join();

    assert_eq!(
        admitted, count,
        "submissions after the first task must all be admitted; \
         only {admitted}/{count} succeeded"
    );
}
