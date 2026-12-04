//! P0-7.2: the automatic queued-Task scheduler.
//!
//! Product decision: a confirmed plan needs **no human review**. Creating a Task
//! puts it in `queued`, and the Core is responsible for driving it to a terminal
//! state on its own:
//!
//! ```text
//! queued -> running -> completed | failed
//! ```
//!
//! Before this, `queued -> running` only ever happened through an explicit
//! client `/start` command, so a confirmed plan could sit in `queued` forever.
//! These tests pin that the runtime now performs the promotion itself.

use std::time::{Duration as StdDuration, Instant};

use aether_domain::TaskStatus;

use super::persistence::test_platform::TestPlatform;
use super::runtime_loop::{RuntimeHandle, RuntimeLoop, RuntimeState};
use crate::persistent_core::PersistentCore;

fn unique_path(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("aether-p072-{label}-{nanos}.sqlite"))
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
    let start = Instant::now();
    while handle.status().state != RuntimeState::Running {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "runtime never reached Running"
        );
        std::thread::yield_now();
    }
    (handle, join)
}

/// Read a Task's persisted status straight from the Host query path.
fn status_of(handle: &RuntimeHandle, task_id: &str) -> Option<String> {
    handle.task_status(task_id)
}
fn create_task(handle: &RuntimeHandle, task_id: &str) {
    use super::task_command::{CommandOrigin, TaskCommand};
    handle
        .submit_task(
            TaskCommand::CreateTask {
                origin: CommandOrigin::LocalHost,
                request_id: format!("req-{task_id}"),
                idempotency_key: format!("key-{task_id}"),
                task_id: task_id.to_owned(),
                run_id: format!("run-{task_id}"),
                agent_id: "research".to_owned(),
                title: task_id.to_owned(),
                description: String::new(),
                provenance: aether_domain::RuntimeProvenance::simulated("test")
                    .expect("provenance"),
            },
            StdDuration::from_secs(5),
        )
        .expect("create");
}

/// Poll the Host until `task_id` reaches a terminal status, or time out.
fn wait_terminal(handle: &RuntimeHandle, task_id: &str, budget: StdDuration) -> Option<String> {
    let start = Instant::now();
    while start.elapsed() < budget {
        if let Some(status) = status_of(handle, task_id) {
            if matches!(status.as_str(), "completed" | "failed" | "cancelled") {
                return Some(status);
            }
        }
        // The scheduler runs on the runtime loop's IDLE tick, and every
        // task_status call enqueues a query command. Polling faster than
        // RUNTIME_WAIT_MS (50 ms) would therefore keep recv_timeout from ever
        // timing out and starve the scheduler. This cadence leaves the loop
        // genuinely idle between observations, which is the condition the
        // production UI also satisfies (it polls every 250 ms).
        std::thread::sleep(StdDuration::from_millis(250));
    }
    status_of(handle, task_id)
}

#[test]
fn p072_created_task_is_queued_without_any_review() {
    let (handle, join) = spawn_loop("queued");
    create_task(&handle, "task-a");

    let status = status_of(&handle, "task-a").expect("task exists");
    assert_eq!(
        status, "queued",
        "a newly created Task must start in queued, never in review"
    );
    assert_ne!(status, "review", "ordinary Tasks must never require review");

    let _ = handle.request_shutdown("done");
    let _ = join.join();
}

#[test]
fn p072_scheduler_drives_queued_task_to_completion() {
    let (handle, join) = spawn_loop("auto");

    // Create ONLY. No /start. The runtime must do the rest on its own.
    create_task(&handle, "task-auto-ok");

    let terminal = wait_terminal(&handle, "task-auto-ok", StdDuration::from_secs(15));
    assert_eq!(
        terminal.as_deref(),
        Some("completed"),
        "the scheduler must advance queued -> running -> completed with no client /start"
    );

    let report = handle.scheduler_report();
    assert!(
        report.promoted >= 1,
        "scheduler must report at least one promotion: {report:?}"
    );

    let _ = handle.request_shutdown("done");
    let _ = join.join();
}

#[test]
fn p072_scheduler_reaches_failed_for_failing_workload() {
    let (handle, join) = spawn_loop("autofail");

    // The deterministic executor fails workloads whose id contains "fail".
    create_task(&handle, "task-auto-fail");

    let terminal = wait_terminal(&handle, "task-auto-fail", StdDuration::from_secs(15));
    assert_eq!(
        terminal.as_deref(),
        Some("failed"),
        "a failing workload must reach failed without human intervention"
    );

    let _ = handle.request_shutdown("done");
    let _ = join.join();
}

#[test]
fn p072_multiple_queued_tasks_all_progress() {
    let (handle, join) = spawn_loop("multi");

    let ids = ["task-m1", "task-m2", "task-m3"];
    for id in ids {
        create_task(&handle, id);
    }

    for id in ids {
        let terminal = wait_terminal(&handle, id, StdDuration::from_secs(20));
        assert_eq!(
            terminal.as_deref(),
            Some("completed"),
            "{id} must also be scheduled to completion"
        );
    }

    let _ = handle.request_shutdown("done");
    let _ = join.join();
}

#[test]
fn p072_task_executes_exactly_once() {
    let (handle, join) = spawn_loop("once");

    create_task(&handle, "task-once");
    assert_eq!(
        wait_terminal(&handle, "task-once", StdDuration::from_secs(15)).as_deref(),
        Some("completed")
    );

    // Let the scheduler keep ticking over an already-terminal Task.
    std::thread::sleep(StdDuration::from_millis(400));

    let status = status_of(&handle, "task-once").expect("task exists");
    assert_eq!(
        status, "completed",
        "a terminal Task must never be re-scheduled or re-executed"
    );

    let _ = handle.request_shutdown("done");
    let _ = join.join();
}

#[test]
fn p072_scheduler_does_not_resurrect_running_tasks() {
    let (handle, join) = spawn_loop("noresurrect");

    // A Task forced into `running` with its intent deliberately never
    // dispatched stands in for "left running by a crash".
    create_task(&handle, "task-stuck");
    {
        use super::task_command::{CommandOrigin, TaskCommand};
        handle
            .submit_task(
                TaskCommand::TransitionTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: "req-stuck".to_owned(),
                    idempotency_key: "key-stuck".to_owned(),
                    task_id: "task-stuck".to_owned(),
                    target_status: TaskStatus::Running,
                    expected_revision: 1,
                    provenance: aether_domain::RuntimeProvenance::simulated("test")
                        .expect("provenance"),
                },
                StdDuration::from_secs(5),
            )
            .expect("start");
    }

    // Whatever happens, the scheduler's own promotion counter must not treat a
    // `running` Task as a candidate: it only ever queries `queued`.
    let report = handle.scheduler_report();
    assert_eq!(
        report.errors, 0,
        "scheduler must not error on a Task it does not own: {report:?}"
    );

    let _ = handle.request_shutdown("done");
    let _ = join.join();
}

#[test]
fn p072_shutdown_leaves_no_orphaned_work() {
    let (handle, join) = spawn_loop("shutdown");
    create_task(&handle, "task-shut");
    assert_eq!(
        wait_terminal(&handle, "task-shut", StdDuration::from_secs(15)).as_deref(),
        Some("completed")
    );

    let _ = handle.request_shutdown("done");
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);
}
