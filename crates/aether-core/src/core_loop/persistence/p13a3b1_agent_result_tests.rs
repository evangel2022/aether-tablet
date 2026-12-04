//! P1-3A-3-B1: the `agent_results` delivery table.
//!
//! These tests own the storage contract only: the schema is additive, the
//! identity is stable, an attempt cannot produce two results, and the delivery
//! stays separate from the execution record on `agent_runs`. Everything here
//! drives the real `Store` in the temporary directory; the real Preview database
//! is never opened.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use super::hashing::sha256_hex;
use super::schema::{AgentResultDraft, MutationPlan, TaskStateDraft};
use super::Store;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn namespace(label: &str) -> String {
    format!("p13a3b1-{label}")
}

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p13a3b1-{label}-{nanos}-{suffix}.sqlite"))
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&namespace(label), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

/// Read-only connection used for inspection only.
fn inspect(path: &PathBuf) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("inspect connection")
}

fn seed_task(store: &mut Store, task_id: &str) {
    let plan = MutationPlan::new().upsert_task_state(TaskStateDraft {
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: task_id.to_owned(),
        description: String::new(),
        status: "queued".to_owned(),
        provenance_json: "{}".to_owned(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    });
    store.apply_plan(&plan).expect("seed task");
}

fn create_run(store: &mut Store, run_id: &str, task_id: &str) {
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
        .expect("create agent run");
}

fn digest_of(content: &str) -> String {
    format!("sha256:{}", sha256_hex(content.as_bytes()))
}

fn result_draft(
    result_id: &str,
    run_id: &str,
    attempt_id: &str,
    content: &str,
    created_at_ms: u64,
) -> AgentResultDraft {
    AgentResultDraft {
        result_id: result_id.to_owned(),
        agent_run_id: run_id.to_owned(),
        task_id: "task-1".to_owned(),
        attempt_id: attempt_id.to_owned(),
        result_status: "complete".to_owned(),
        content_kind: "markdown".to_owned(),
        content: content.to_owned(),
        content_digest: digest_of(content),
        verification: "verified".to_owned(),
        executor_kind: "deterministic".to_owned(),
        model_id: None,
        provenance_json: r#"{"provider":"deterministic-test"}"#.to_owned(),
        created_at_ms,
        schema_version: 1,
    }
}

fn insert(store: &mut Store, draft: AgentResultDraft) {
    let plan = MutationPlan::new().insert_agent_result(draft);
    store.apply_plan(&plan).expect("insert agent result");
}

fn try_insert(store: &mut Store, draft: AgentResultDraft) -> bool {
    store
        .apply_plan(&MutationPlan::new().insert_agent_result(draft))
        .is_ok()
}

/* -------------------------------------------------------------------------- */
/*  Schema                                                                    */
/* -------------------------------------------------------------------------- */

#[test]
fn a_fresh_database_has_the_agent_results_table() {
    let (store, path) = open_store("fresh-table");
    drop(store);

    let connection = inspect(&path);
    let columns: Vec<String> = connection
        .prepare("SELECT name FROM pragma_table_info('agent_results') ORDER BY cid")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .filter_map(std::result::Result::ok)
        .collect();

    for required in [
        "result_id",
        "agent_run_id",
        "task_id",
        "attempt_id",
        "result_status",
        "content_kind",
        "content",
        "content_digest",
        "verification",
        "executor_kind",
        "model_id",
        "provenance_json",
        "created_at_ms",
        "schema_version",
    ] {
        assert!(
            columns.iter().any(|column| column == required),
            "agent_results is missing the {required} column: {columns:?}"
        );
    }
}

#[test]
fn the_delivery_lives_beside_the_execution_record_not_inside_it() {
    // `agent_runs.result_json` stays the execution evidence; the delivery has its
    // own table so a text body can never be confused with stage evidence.
    let (store, path) = open_store("separate");
    drop(store);

    let connection = inspect(&path);
    let tables: Vec<String> = connection
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .filter_map(std::result::Result::ok)
        .collect();

    assert!(tables.iter().any(|table| table == "agent_results"));
    assert!(tables.iter().any(|table| table == "agent_runs"));
}

/* -------------------------------------------------------------------------- */
/*  Insert and read                                                           */
/* -------------------------------------------------------------------------- */

#[test]
fn a_result_round_trips_with_its_digest() {
    let (mut store, _path) = open_store("roundtrip");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let content = "[DETERMINISTIC TEST CONTENT — NOT AI GENERATED]\n\nbody";
    insert(
        &mut store,
        result_draft("res-1", "run-1", "run-1:1", content, 3_000),
    );

    let stored = store
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("a result is stored");

    assert_eq!(stored.result_id, "res-1");
    assert_eq!(stored.content, content);
    assert_eq!(stored.content_digest, digest_of(content));
    assert_eq!(stored.executor_kind, "deterministic");
    assert_eq!(
        stored.model_id, None,
        "deterministic content names no model"
    );
}

#[test]
fn a_run_with_no_result_reads_back_as_none() {
    let (mut store, _path) = open_store("none");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    assert_eq!(store.agent_result_for_run("run-1").expect("read"), None);
}

#[test]
fn the_newest_verified_result_wins_over_an_older_one() {
    // A retry leaves two rows. The reader must get the newer attempt, not
    // whatever SQLite happened to return first.
    let (mut store, _path) = open_store("newest");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    insert(
        &mut store,
        result_draft("res-old", "run-1", "run-1:1", "older text", 3_000),
    );
    insert(
        &mut store,
        result_draft("res-new", "run-1", "run-1:2", "newer text", 4_000),
    );

    let stored = store
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("a result is stored");
    assert_eq!(stored.result_id, "res-new");
    assert_eq!(stored.content, "newer text");
}

#[test]
fn a_verified_result_outranks_a_newer_unverified_one() {
    // Ordering is verification first, recency second: an unverified draft must
    // not displace a verified delivery just by being written later.
    let (mut store, _path) = open_store("verified-first");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    insert(
        &mut store,
        result_draft("res-verified", "run-1", "run-1:1", "verified text", 3_000),
    );

    let mut unverified =
        result_draft("res-unverified", "run-1", "run-1:2", "unverified text", 9_000);
    unverified.verification = "unverified".to_owned();
    insert(&mut store, unverified);

    let stored = store
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("a result is stored");
    assert_eq!(
        stored.result_id, "res-verified",
        "a later unverified row must not outrank a verified one"
    );
}

/* -------------------------------------------------------------------------- */
/*  Constraints                                                               */
/* -------------------------------------------------------------------------- */

#[test]
fn a_second_result_for_the_same_attempt_is_refused() {
    // The unique index is what makes a retry idempotent: writing the same attempt
    // twice must fail loudly instead of producing two deliverables.
    let (mut store, _path) = open_store("duplicate");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    insert(
        &mut store,
        result_draft("res-1", "run-1", "run-1:1", "first", 3_000),
    );

    assert!(
        !try_insert(
            &mut store,
            result_draft("res-2", "run-1", "run-1:1", "second", 4_000)
        ),
        "the same attempt must not produce a second result"
    );

    let stored = store
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("a result is stored");
    assert_eq!(stored.result_id, "res-1");
    assert_eq!(stored.content, "first");
}

#[test]
fn an_unknown_result_status_is_refused() {
    let (mut store, _path) = open_store("bad-status");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let mut draft = result_draft("res-1", "run-1", "run-1:1", "text", 3_000);
    draft.result_status = "succeeded".to_owned();

    assert!(!try_insert(&mut store, draft));
}

#[test]
fn a_deterministic_result_may_not_name_a_model() {
    // A deterministic provider must never be able to look like a model call.
    let (mut store, _path) = open_store("model-id");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let mut draft = result_draft("res-1", "run-1", "run-1:1", "text", 3_000);
    draft.model_id = Some("some-model".to_owned());

    assert!(
        !try_insert(&mut store, draft),
        "deterministic content must not carry a model id"
    );
}

#[test]
fn an_oversized_content_is_refused() {
    let (mut store, _path) = open_store("oversize");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let huge = "x".repeat(1_048_577);
    let draft = result_draft("res-1", "run-1", "run-1:1", &huge, 3_000);

    assert!(!try_insert(&mut store, draft));
}

/* -------------------------------------------------------------------------- */
/*  Transaction behaviour                                                     */
/* -------------------------------------------------------------------------- */

#[test]
fn a_failing_plan_rolls_the_result_back() {
    // The result rides in the same plan as the run write, so a plan that fails
    // later must leave no orphaned deliverable behind.
    let (mut store, _path) = open_store("rollback");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let plan = MutationPlan::new()
        .insert_agent_result(result_draft("res-1", "run-1", "run-1:1", "text", 3_000))
        // A deliberate conflict: the aggregate revision does not match.
        .bump_aggregate_revision("agent_run", "run-1", 999, 4_000);

    assert!(store.apply_plan(&plan).is_err(), "the plan must fail");
    assert_eq!(
        store.agent_result_for_run("run-1").expect("read"),
        None,
        "a failed plan must not leave a result behind"
    );
}

#[test]
fn a_result_survives_reopening_the_store() {
    let (mut store, path) = open_store("survive");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    insert(
        &mut store,
        result_draft("res-1", "run-1", "run-1:1", "persisted text", 3_000),
    );
    drop(store);

    let reopened = Store::open(&path).expect("reopen");
    let stored = reopened
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("the result survived the restart");
    assert_eq!(stored.content, "persisted text");
    assert_eq!(stored.content_digest, digest_of("persisted text"));
}
