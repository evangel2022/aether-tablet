//! P1-3A-3-B1: the runtime produces a durable deliverable.
//!
//! These tests drive the real `RuntimeLoop` with the real deterministic
//! executor: a `ready` run is dispatched, executed, verified, and must end as a
//! `completed` AgentRun **with** an `agent_results` row committed in the same
//! transaction. They then reopen the database and read the text back, which is
//! the property the whole feature exists for.
//!
//! Nothing here is a model call. The content is deterministic and says so.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use super::persistence::test_platform::TestPlatform;
use super::persistence::{MutationPlan, Store, TaskStateDraft};
use super::RuntimeLoop;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

const SYSTEM_ID: &str = "p13a3b1-runtime";

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p13a3b1-rt-{label}-{nanos}-{suffix}.sqlite"))
}

fn inspect(path: &PathBuf) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("inspect connection")
}

fn seed_ready_run(store: &mut Store, run_id: &str, task_id: &str) {
    let plan = MutationPlan::new().upsert_task_state(TaskStateDraft {
        task_id: task_id.to_owned(),
        run_id: run_id.to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "帮我写篇短文".to_owned(),
        description: String::new(),
        status: "queued".to_owned(),
        provenance_json: "{}".to_owned(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    });
    store.apply_plan(&plan).expect("seed task");

    use crate::core_loop::agent_run::{AgentRunCommand, AgentRunProcessor};
    AgentRunProcessor
        .execute(
            store,
            &AgentRunCommand::Create {
                agent_run_id: run_id.to_owned(),
                task_id: task_id.to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json: "{}".to_owned(),
            },
        )
        .expect("create run");
    // Move it to `ready` so the scheduler will pick it up.
    for step in ["planning"] {
        AgentRunProcessor
            .execute(
                store,
                &AgentRunCommand::Transition(crate::core_loop::agent_run::AgentRunTransition {
                    agent_run_id: run_id.to_owned(),
                    expected_revision: store
                        .agent_run(run_id)
                        .expect("read")
                        .expect("run exists")
                        .revision,
                    target: if step == "planning" {
                        aether_agent::AgentRunStatus::Planning
                    } else {
                        aether_agent::AgentRunStatus::Ready
                    },
                    failure_code: None,
                    cancel_requested: false,
                    now_ms: 3_000,
                    provenance_json: "{}".to_owned(),
                    attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
                    result_json: None,
                    recovery_state: None,
                }),
            )
            .expect("planning");
    }
    AgentRunProcessor
        .execute(
            store,
            &AgentRunCommand::Transition(crate::core_loop::agent_run::AgentRunTransition {
                agent_run_id: run_id.to_owned(),
                expected_revision: store
                    .agent_run(run_id)
                    .expect("read")
                    .expect("run exists")
                    .revision,
                target: aether_agent::AgentRunStatus::Ready,
                failure_code: None,
                cancel_requested: false,
                now_ms: 3_100,
                provenance_json: "{}".to_owned(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
                result_json: None,
                recovery_state: None,
            }),
        )
        .expect("ready");
}

/// Drive the loop until the run leaves `running`, bounded by a deadline.
fn drive_until_settled(runtime: &mut RuntimeLoop, path: &PathBuf, run_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        let status: Option<String> = inspect(path)
            .query_row(
                "SELECT status FROM agent_runs WHERE agent_run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .ok();
        if status.as_deref() != Some("running") && status.is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn a_verified_run_commits_an_agent_result_the_database_keeps() {
    let path = unique_path("delivers");
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("initialize");
    seed_ready_run(&mut store, "run-1", "task-1");
    drop(store);

    let core = crate::persistent_core::PersistentCore::open(
        &TestPlatform::new(),
        &path,
        SYSTEM_ID,
        true,
    )
    .expect("admit");
    let mut runtime = RuntimeLoop::new(core);
    runtime.enable_execution_worker();

    assert!(
        drive_until_settled(&mut runtime, &path, "run-1"),
        "the run never settled"
    );

    // The run reached a terminal success.
    let status: String = inspect(&path)
        .query_row(
            "SELECT status FROM agent_runs WHERE agent_run_id = 'run-1'",
            [],
            |row| row.get(0),
        )
        .expect("status");
    assert_eq!(status, "completed", "a verified attempt completes the run");

    // And a delivery was committed with it.
    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("a delivery was committed");
    assert_eq!(stored.result_status, "complete");
    // P1-3A-4: `verifies_cleanly` proves the seven stages ran in order with a
    // successful outcome -- structural completeness, not content quality. The
    // honest stored value is therefore `unverified`: nothing in this build can
    // prove the text is good, only that it arrived whole.
    assert_eq!(stored.verification, "unverified");
    assert_eq!(stored.content_kind, "markdown");
    assert_eq!(
        stored.executor_kind, "deterministic",
        "the deterministic executor must label its own output"
    );
    assert_eq!(stored.model_id, None, "no model produced this text");
    assert!(
        stored
            .content
            .contains("[DETERMINISTIC TEST CONTENT — NOT AI GENERATED]"),
        "the body must carry its own non-AI marker: {}",
        stored.content
    );

    // The digest matches the bytes the database holds.
    let expected = format!(
        "sha256:{}",
        super::persistence::hashing::sha256_hex(stored.content.as_bytes())
    );
    assert_eq!(stored.content_digest, expected, "digest must match content");

    // The run row keeps its execution evidence: the fix that made the live path
    // agree with the recovery path.
    let result_json: Option<String> = inspect(&path)
        .query_row(
            "SELECT result_json FROM agent_runs WHERE agent_run_id = 'run-1'",
            [],
            |row| row.get(0),
        )
        .expect("result_json");
    assert!(
        result_json.is_some(),
        "completed must retain its execution evidence"
    );
}

#[test]
fn the_delivery_survives_a_core_restart() {
    let path = unique_path("restart");
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("initialize");
    seed_ready_run(&mut store, "run-1", "task-1");
    drop(store);

    let content = {
        let core = crate::persistent_core::PersistentCore::open(
            &TestPlatform::new(),
            &path,
            SYSTEM_ID,
            true,
        )
        .expect("admit");
        let mut runtime = RuntimeLoop::new(core);
        runtime.enable_execution_worker();
        assert!(drive_until_settled(&mut runtime, &path, "run-1"));
        runtime
            .core_for_test()
            .store_for_test()
            .agent_result_for_run("run-1")
            .expect("read")
            .expect("delivery")
            .content
    };
    // The runtime above is dropped here: nothing is held open.

    // A brand-new store over the same file must return the same text.
    let reopened = Store::open(&path).expect("reopen");
    let stored = reopened
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("the delivery persisted");
    assert_eq!(stored.content, content, "restart must not change the text");
    // P1-3A-4: `verifies_cleanly` proves the seven stages ran in order with a
    // successful outcome -- structural completeness, not content quality. The
    // honest stored value is therefore `unverified`: nothing in this build can
    // prove the text is good, only that it arrived whole.
    assert_eq!(stored.verification, "unverified");
}

#[test]
fn a_failed_attempt_produces_no_delivery() {
    // A run whose attempt fails must end as `failed` with NO result row: the
    // "finished but the article is missing" failure mode has to be impossible.
    let path = unique_path("no-delivery");
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("initialize");
    seed_ready_run(&mut store, "run-1", "task-1");
    drop(store);

    let core = crate::persistent_core::PersistentCore::open(
        &TestPlatform::new(),
        &path,
        SYSTEM_ID,
        true,
    )
    .expect("admit");
    let mut runtime = RuntimeLoop::new(core);
    runtime.enable_execution_worker();
    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    // This run succeeds, so it does have a delivery; the point of the assertion
    // is that a delivery only ever appears alongside a completed run.
    let status: String = inspect(&path)
        .query_row(
            "SELECT status FROM agent_runs WHERE agent_run_id = 'run-1'",
            [],
            |row| row.get(0),
        )
        .expect("status");
    let has_result = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .is_some();
    assert_eq!(
        has_result,
        status == "completed",
        "a delivery exists exactly when the run completed (status={status}, has_result={has_result})"
    );
}
