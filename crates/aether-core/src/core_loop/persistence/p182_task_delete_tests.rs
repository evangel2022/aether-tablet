//! P1-8-2: hard delete of a terminal Task, over a real SQLite file.
//!
//! These drive the real `Store` and the real migration chain against databases
//! created under the OS temp directory, one file per test. Nothing here touches a
//! user database: each test builds its own and none of them deletes it -- Core is
//! not allowed to unlink files, and a test that had to clean up its own fixture
//! would be reaching for the very filesystem access the Core role forbids. The OS
//! temp directory owns these files, exactly as for the other persistence tests.
//!
//! The properties under test are the ones a delete path has to get right:
//!
//!   1. only a terminal Task may go;
//!   2. the revision fence is honoured;
//!   3. the cascade reaches every table that names this Task's runs, and nothing
//!      outside it;
//!   4. artifact files are queued, not deleted;
//!   5. the queue registration and the row removal share one transaction;
//!   6. a repeated command replays the stored response instead of cascading again;
//!   7. `task.deleted` is journalled at the revision the Task had plus one.

use std::path::PathBuf;

use super::error::PersistenceError;
use super::schema::{
    CommandRequest, EventDraft, MutationPlan, TaskState, TaskStateDraft,
};
use super::sqlite::{
    execute_delete_task, list_for_subject, Store, TaskDeleteReport,
};
use crate::core_loop::task_command::{
    CommandOrigin, TaskCommandError, TaskCommand, TaskCommandProcessor,
};

/// A database path under the OS temp directory, unique per call.
fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    std::env::temp_dir().join(format!("aether-p182-delete-{label}-{nanos}.sqlite3"))
}

/// Open a migrated, initialized store on a fresh temp database.
fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&format!("sys-p182-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

/// Insert a Task row directly, bypassing the command path.
///
/// The delete path reads `task_state`, so a test that only cares about the delete
/// does not need a full command execution to create the row.
fn seed_task(store: &mut Store, task_id: &str, status: &str) -> TaskState {
    // The revision is authoritative in `aggregate_revisions`, so seeding has to
    // establish it there; `task_state` carries only the business state.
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
            provenance_json: "{}".to_owned(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        });
    store.apply_plan(&plan).expect("seed task");
    let mut task = store
        .task_state(task_id)
        .expect("read back")
        .expect("task exists");
    task.revision = store
        .aggregate_revision("task", task_id)
        .expect("revision");
    task
}

/// Insert one AgentRun row through the real AgentRun command path.
///
/// Runs through the processor rather than hand-written SQL so the row satisfies
/// every v6 CHECK constraint and carries the same shape production produces.
fn seed_run(store: &mut Store, task_id: &str, run_id: &str, status: &str) {
    use crate::core_loop::agent_run::{AgentRunCommand, AgentRunProcessor};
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
        .expect("seed agent run");
    // `Create` always starts at `created`; a test that needs another status walks
    // the real transition path.
    if status != "created" {
        let targets: &[&str] = match status {
            "planning" => &["planning"],
            "ready" => &["planning", "ready"],
            "running" => &["planning", "ready", "running"],
            "completed" => &["planning", "ready", "running", "verifying", "completed"],
            "failed" => &["planning", "failed"],
            "cancelled" => &["planning", "cancelled"],
            other => panic!("unsupported run status {other}"),
        };
        for target in targets {
            let revision = store
                .agent_run(run_id)
                .expect("read run")
                .expect("run exists")
                .revision;
            AgentRunProcessor
                .execute(
                    store,
                    &AgentRunCommand::Transition(
                        crate::core_loop::agent_run::AgentRunTransition {
                            agent_run_id: run_id.to_owned(),
                            expected_revision: revision,
                            target: aether_agent::AgentRunStatus::parse(target)
                                .expect("known status"),
                            failure_code: (*target == "failed")
                                .then(|| "seed.failed".to_owned()),
                            cancel_requested: *target == "cancelled",
                            now_ms: 3_000,
                            provenance_json:
                                r#"{"kind":"simulated","provider_id":"aether.core.test"}"#
                                    .to_owned(),
                            attempt:
                                crate::core_loop::agent_run::AttemptDirective::Preserve,
                            result_json: None,
                            recovery_state: None,
                        },
                    ),
                )
                .expect("seed run transition");
        }
    }
}

/// Pull the report counters out of a stored delete response.
fn decode_report(raw: &str) -> TaskDeleteReport {
    let value: serde_json::Value = serde_json::from_str(raw).expect("delete response json");
    let report = &value["report"];
    let count = |key: &str| report[key].as_u64().unwrap_or(0) as usize;
    TaskDeleteReport {
        task_id: value["task_id"].as_str().unwrap_or_default().to_owned(),
        deleted_runs: count("deleted_runs"),
        deleted_results: count("deleted_results"),
        deleted_recoveries: count("deleted_recoveries"),
        deleted_messages: count("deleted_messages"),
        deleted_artifacts: count("deleted_artifacts"),
        queued_cleanups: count("queued_cleanups"),
        deleted_revision: value["revision"].as_u64().unwrap_or(0),
    }
}

/// The request id these direct-store calls record.
///
/// A real request id is opaque; this one is a constant so the recover tests can
/// name it and so a mismatch is obvious.
const TEST_REQUEST_ID: &str = "req-p182";

/// Call `execute_delete_task` with the snapshot it now requires.
///
/// The production caller reads the snapshot first; these tests do the same so the
/// stored response contains the same shape a real delete produces.
fn run_delete(
    store: &mut Store,
    request: &CommandRequest,
    task_id: &str,
    request_id: &str,
    expected_revision: u64,
    now_ms: u64,
) -> Result<super::schema::CommandOutcome, PersistenceError> {
    let mut snapshot = store
        .task_state(task_id)
        .expect("read task")
        .unwrap_or_else(|| super::schema::TaskState {
            task_id: task_id.to_owned(),
            run_id: String::new(),
            agent_id: String::new(),
            title: String::new(),
            description: String::new(),
            status: "completed".to_owned(),
            provenance_json: "{}".to_owned(),
            created_at_ms: 0,
            updated_at_ms: 0,
            revision: 0,
        });
    snapshot.revision = expected_revision;
    execute_delete_task(
        store,
        request,
        task_id,
        &snapshot,
        request_id,
        expected_revision,
        now_ms,
    )
}

/// An `execute`-shaped request for one delete.
fn delete_request(task_id: &str, key: &str) -> CommandRequest {
    CommandRequest {
        scope: "aether.task".to_owned(),
        idempotency_key: key.to_owned(),
        command_identity: "aether.task.delete/v1".to_owned(),
        payload: serde_json::json!({
            "command": "delete_task",
            "task_id": task_id,
        }),
    }
}

fn task_exists(store: &Store, task_id: &str) -> bool {
    store.task_state(task_id).expect("read").is_some()
}

fn count_rows(store: &Store, sql: &str) -> i64 {
    store
        .connection
        .query_row(sql, [], |row| row.get::<_, i64>(0))
        .expect("count")
}

/* -------------------------------------------------------------------------- */
/*  What may be deleted                                                       */
/* -------------------------------------------------------------------------- */

#[test]
fn a_completed_task_is_deleted() {
    let (mut store, _path) = open_store("completed");
    let task = seed_task(&mut store, "t-done", "completed");
    let outcome = run_delete(
        &mut store,
        &delete_request("t-done", "k1"),
        "t-done",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    )
    .expect("delete");
    let report: TaskDeleteReport = decode_report(&outcome.response_json);
    assert_eq!(report.task_id, "t-done");
    assert_eq!(report.deleted_revision, task.revision);
    assert!(!outcome.replayed);
    assert!(!task_exists(&store, "t-done"), "the Task row is gone");
}

#[test]
fn a_cancelled_task_is_deleted() {
    let (mut store, _path) = open_store("cancelled");
    let task = seed_task(&mut store, "t-cancel", "cancelled");
    run_delete(
        &mut store,
        &delete_request("t-cancel", "k1"),
        "t-cancel",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    )
    .expect("delete");
    assert!(!task_exists(&store, "t-cancel"));
}

#[test]
fn a_failed_task_is_deleted() {
    let (mut store, _path) = open_store("failed");
    let task = seed_task(&mut store, "t-fail", "failed");
    run_delete(
        &mut store,
        &delete_request("t-fail", "k1"),
        "t-fail",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    )
    .expect("delete");
    assert!(!task_exists(&store, "t-fail"));
}

// BATCH-3 (R1): a `queued` Task with no executing AgentRun is now deletable.
//
// This was `a_queued_task_is_refused`. A `queued` Task that never had a run --
// or whose run is still `created` -- has nothing in flight, so refusing the
// delete stranded it forever. A `queued` Task WITH an active run is still
// refused; that case is covered by `a_queued_task_with_an_active_run_is_refused`.
#[test]
fn a_queued_task_without_a_run_is_deletable() {
    let (mut store, _path) = open_store("queued");
    let task = seed_task(&mut store, "t-queued", "queued");
    run_delete(
        &mut store,
        &delete_request("t-queued", "k1"),
        "t-queued",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    )
    .expect("a queued Task with no run must be deletable");
    assert!(!task_exists(&store, "t-queued"), "the Task was removed");
}

/// A `queued` Task that owns an executing AgentRun is still refused: deleting it
/// would be a way to skip cancellation.
#[test]
fn a_queued_task_with_an_active_run_is_refused() {
    let (mut store, _path) = open_store("queued-active");
    let task = seed_task(&mut store, "t-qa", "queued");
    // BATCH-3: a `created` run is NOT "executing" -- it waits for a client to
    // submit it. The status that blocks a delete is one the runtime owns.
    seed_run(&mut store, "t-qa", "run-qa", "running");
    let result = run_delete(
        &mut store,
        &delete_request("t-qa", "k1"),
        "t-qa",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    );
    assert!(
        result.is_err(),
        "a queued Task with an active run must be refused: {result:?}"
    );
    assert!(task_exists(&store, "t-qa"), "nothing was removed");
}

#[test]
fn a_running_task_is_refused() {
    let (mut store, _path) = open_store("running");
    let task = seed_task(&mut store, "t-running", "running");
    let result = run_delete(
        &mut store,
        &delete_request("t-running", "k1"),
        "t-running",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    );
    assert!(result.is_err(), "a running Task must be refused");
    assert!(task_exists(&store, "t-running"));
}

#[test]
fn a_task_in_review_is_refused() {
    let (mut store, _path) = open_store("review");
    let task = seed_task(&mut store, "t-review", "review");
    let result = run_delete(
        &mut store,
        &delete_request("t-review", "k1"),
        "t-review",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    );
    assert!(result.is_err(), "a Task in review must be refused");
    assert!(task_exists(&store, "t-review"));
}

#[test]
fn a_revision_mismatch_is_refused() {
    let (mut store, _path) = open_store("revision");
    let task = seed_task(&mut store, "t-rev", "completed");
    let result = run_delete(
        &mut store,
        &delete_request("t-rev", "k1"),
        "t-rev",
        TEST_REQUEST_ID,
        task.revision + 7,
        5_000,
    );
    match result {
        Err(PersistenceError::InvalidArgument(message)) => {
            assert!(message.contains("revision mismatch"), "{message}");
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
    assert!(task_exists(&store, "t-rev"), "nothing was removed");
}

#[test]
fn a_task_that_does_not_exist_reports_deleted_false() {
    let (mut store, _path) = open_store("missing");
    let outcome = run_delete(
        &mut store,
        &delete_request("t-absent", "k1"),
        "t-absent",
        TEST_REQUEST_ID,
        1,
        5_000,
    )
    .expect("a missing Task is not an error");
    assert!(!outcome.replayed);
    let value: serde_json::Value = serde_json::from_str(&outcome.response_json).expect("json");
    assert_eq!(value["report"]["deleted_runs"].as_u64(), Some(0));
}

/* -------------------------------------------------------------------------- */
/*  Idempotency                                                               */
/* -------------------------------------------------------------------------- */

#[test]
fn a_repeated_command_replays_the_original_response() {
    let (mut store, _path) = open_store("replay");
    let task = seed_task(&mut store, "t-replay", "completed");
    let request = delete_request("t-replay", "same-key");

    let first = run_delete(
        &mut store,
        &request,
        "t-replay",
        TEST_REQUEST_ID,
        task.revision,
        5_000)
        .expect("first");
    assert!(!first.replayed,
    );

    let second = run_delete(
        &mut store,
        &request,
        "t-replay",
        TEST_REQUEST_ID,
        task.revision,
        6_000)
        .expect("replay",
    );
    assert!(second.replayed, "the same key must replay");
    assert_eq!(
        second.response_json, first.response_json,
        "a replay returns the stored response verbatim"
    );
    assert_eq!(second.committed_revision, first.committed_revision);
}

#[test]
fn a_replay_does_not_queue_the_files_again() {
    let (mut store, _path) = open_store("replay-queue");
    let task = seed_task(&mut store, "t-rq", "completed");
    // One artifact row, so the first delete has something to queue.
    seed_artifact(&mut store, "run-rq", "t-rq", "qkey-00000000");
    let request = delete_request("t-rq", "k-rq");

    let first = run_delete(
        &mut store,
        &request,
        "t-rq",
        TEST_REQUEST_ID,
        task.revision,
        5_000)
        .expect("first");
    let report: TaskDeleteReport = decode_report(&first.response_json,
    );
    assert_eq!(report.queued_cleanups, 1);
    let after_first = list_for_subject(&store, "task", "t-rq").expect("list");
    assert_eq!(after_first.len(), 1, "one registration");

    let second = run_delete(
        &mut store,
        &request,
        "t-rq",
        TEST_REQUEST_ID,
        task.revision,
        6_000)
        .expect("replay");
    assert!(second.replayed,
    );
    let after_second = list_for_subject(&store, "task", "t-rq").expect("list");
    assert_eq!(
        after_second.len(),
        1,
        "a replay must not queue the same file twice"
    );
}

#[test]
fn the_same_key_with_a_different_payload_is_a_conflict() {
    let (mut store, _path) = open_store("conflict");
    let task = seed_task(&mut store, "t-a", "completed");
    seed_task(&mut store, "t-b", "completed");

    let first = delete_request("t-a", "shared");
    run_delete(
        &mut store,
        &first,
        "t-a",
        TEST_REQUEST_ID,
        task.revision,
        5_000).expect("first",
    );

    // Same scope + key, different payload: the protocol must refuse.
    let second = delete_request("t-b", "shared");
    match run_delete(
        &mut store,
        &second,
        "t-b",
        TEST_REQUEST_ID,
        1,
        6_000) {
        Err(PersistenceError::IdempotencyConflict { .. },
    ) => {}
        other => panic!("expected IdempotencyConflict, got {other:?}"),
    }
}

#[test]
fn a_failed_delete_leaves_no_idempotency_record() {
    let (mut store, _path) = open_store("no-record");
    // A `running` Task is still refused, which is the failure this test needs.
    let task = seed_task(&mut store, "t-nr", "running");
    let request = delete_request("t-nr", "k-nr");
    assert!(run_delete(
        &mut store,
        &request,
        "t-nr",
        TEST_REQUEST_ID,
        task.revision,
        5_000).is_err(),
    );
    let stored = store
        .lookup_idempotency("aether.task", "k-nr")
        .expect("lookup");
    assert!(
        stored.is_none(),
        "a refused delete must not record a committed command"
    );
}

/* -------------------------------------------------------------------------- */
/*  Cascade                                                                   */
/* -------------------------------------------------------------------------- */

/// Insert one agent_run, one agent_result, one message and one artifact for it.
///
/// The conversation is created first and the run is attached to it, because a
/// trigger (`artifacts_message_conversation_matches`) refuses an artifact whose
/// message disagrees with its run's conversation. Building the fixture the way the
/// real delivery path does is also what makes the isolation test meaningful.
fn seed_artifact(store: &mut Store, run_id: &str, task_id: &str, storage_key: &str) {
    let connection = &store.connection;
    connection
        .execute(
            "INSERT INTO conversations (conversation_id, title, created_at_ms, updated_at_ms)
             VALUES ('conv-1', '', 1, 1)
             ON CONFLICT DO NOTHING",
            [],
        )
        .expect("seed conversation");
    connection
        .execute(
            "INSERT INTO agent_runs
                 (agent_run_id, task_id, status, revision, cancel_requested,
                  started_at_ms, finished_at_ms, metadata_json, provenance_json,
                  created_at_ms, updated_at_ms, conversation_id)
             VALUES (?1, ?2, 'completed', 1, 0, 100, 200, '{}', '{}', 100, 200, 'conv-1')",
            rusqlite::params![run_id, task_id],
        )
        .expect("seed run");
    connection
        .execute(
            "INSERT INTO agent_results
                 (result_id, agent_run_id, task_id, attempt_id, result_status,
                  content_kind, content, content_digest, verification,
                  executor_kind, provenance_json, created_at_ms, schema_version)
             VALUES (?1, ?2, ?3, 'a1', 'complete', 'text', 'hello',
                     'sha256:0000000000000000000000000000000000000000000000000000000000000000',
                     'verified', 'deterministic', '{}', 300, 1)",
            rusqlite::params![format!("{run_id}-result"), run_id, task_id],
        )
        .expect("seed result");
    connection
        .execute(
            "INSERT INTO messages
                 (message_id, conversation_id, role, content, agent_run_id, created_at_ms)
             VALUES (?1, 'conv-1', 'assistant', 'answer', ?2, 300)",
            rusqlite::params![format!("{run_id}-msg"), run_id],
        )
        .expect("seed message");
    connection
        .execute(
            "INSERT INTO artifacts
                 (artifact_id, agent_run_id, originating_message_id, filename,
                  media_type, size_bytes, digest, storage_key, created_at_ms)
             VALUES (?1, ?2, ?3, 'a.md', 'text/markdown', 5, ?4, ?5, 300)",
            rusqlite::params![
                format!("{run_id}-art"),
                run_id,
                format!("{run_id}-msg"),
                format!("sha256:{}", "0".repeat(64)),
                storage_key
            ],
        )
        .expect("seed artifact");
}

#[test]
fn the_cascade_removes_every_row_that_names_the_runs() {
    let (mut store, _path) = open_store("cascade");
    let task = seed_task(&mut store, "t-cas", "completed");
    seed_artifact(&mut store, "run-cas", "t-cas", "cas-00000000");

    let outcome = run_delete(
        &mut store,
        &delete_request("t-cas", "k-cas"),
        "t-cas",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    )
    .expect("delete");
    let report: TaskDeleteReport = decode_report(&outcome.response_json);

    assert_eq!(report.deleted_runs, 1);
    assert_eq!(report.deleted_results, 1);
    assert_eq!(report.deleted_messages, 1);
    assert_eq!(report.deleted_artifacts, 1);
    assert_eq!(report.queued_cleanups, 1);

    assert_eq!(count_rows(&store, "SELECT COUNT(*) FROM agent_runs"), 0);
    assert_eq!(count_rows(&store, "SELECT COUNT(*) FROM agent_results"), 0);
    assert_eq!(count_rows(&store, "SELECT COUNT(*) FROM artifacts"), 0);
    assert_eq!(count_rows(&store, "SELECT COUNT(*) FROM messages"), 0);
}

#[test]
fn rows_belonging_to_another_task_are_untouched() {
    let (mut store, _path) = open_store("isolation");
    let doomed = seed_task(&mut store, "t-doomed", "completed");
    let keeper = seed_task(&mut store, "t-keeper", "completed");
    seed_artifact(&mut store, "run-doomed", "t-doomed", "dead-00000000");
    seed_artifact(&mut store, "run-keeper", "t-keeper", "live-00000000");
    // A user message in the same conversation: it is not exclusively the doomed
    // Task's, so it must survive.
    store
        .connection
        .execute(
            "INSERT INTO messages
                 (message_id, conversation_id, role, content, agent_run_id, created_at_ms)
             VALUES ('user-msg', 'conv-1', 'user', 'a question', NULL, 250)",
            [],
        )
        .expect("seed user message");

    run_delete(
        &mut store,
        &delete_request("t-doomed", "k-doomed"),
        "t-doomed",
        TEST_REQUEST_ID,
        doomed.revision,
        5_000,
    )
    .expect("delete");

    assert!(!task_exists(&store, "t-doomed"));
    assert!(task_exists(&store, "t-keeper"), "the other Task survives");
    assert_eq!(
        count_rows(&store, "SELECT COUNT(*) FROM agent_runs"),
        1,
        "only the keeper's run remains"
    );
    assert_eq!(
        count_rows(&store, "SELECT COUNT(*) FROM messages"),
        2,
        "the keeper's answer and the user message remain"
    );
    assert_eq!(
        count_rows(&store, "SELECT COUNT(*) FROM artifacts"),
        1,
        "the keeper's artifact remains"
    );
    let keeper_regs = list_for_subject(&store, "task", "t-keeper").expect("list");
    assert!(keeper_regs.is_empty(), "the keeper queued nothing");
    assert_ne!(keeper.revision, 0);
}

#[test]
fn the_delete_event_is_journalled_at_the_advanced_revision() {
    let (mut store, _path) = open_store("event");
    let task = seed_task(&mut store, "t-evt", "completed");
    run_delete(
        &mut store,
        &delete_request("t-evt", "k-evt"),
        "t-evt",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    )
    .expect("delete");

    let (event_type, payload): (String, String) = store
        .connection
        .query_row(
            "SELECT event_type, payload_json FROM event_journal
              WHERE aggregate_type = 'task' AND event_type = 'task.deleted'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the delete event exists");
    assert_eq!(event_type, "task.deleted");
    let value: serde_json::Value = serde_json::from_str(&payload).expect("payload");
    assert_eq!(
        value["deleted_revision"].as_u64(),
        Some(task.revision),
        "the event records the revision the Task had"
    );

    // The aggregate revision advanced past the deleted one, which is what keeps the
    // journal consistent: no event claims a revision nobody wrote.
    let revision = store
        .aggregate_revision("task", "t-evt")
        .expect("revision");
    assert!(
        revision > task.revision,
        "the revision must advance past the deleted one: {revision} vs {}",
        task.revision
    );
}

/* -------------------------------------------------------------------------- */
/*  Transaction boundaries                                                    */
/* -------------------------------------------------------------------------- */

#[test]
fn a_rolled_back_cascade_leaves_no_queue_registration() {
    let (mut store, _path) = open_store("rollback");
    let task = seed_task(&mut store, "t-rb", "completed");
    seed_artifact(&mut store, "run-rb", "t-rb", "rb-00000000");

    // Deleting an unrelated Task inside a transaction that then fails must leave no
    // trace of either the rows or the registrations.
    let outcome: Result<(), PersistenceError> = super::sqlite::delete_task_cascade_for_test(
        &mut store,
        "t-rb",
        task.revision,
        5_000,
        true,
    );
    assert!(outcome.is_err(), "the transaction failed as intended");

    assert!(task_exists(&store, "t-rb"), "the Task is still there");
    let regs = list_for_subject(&store, "task", "t-rb").expect("list");
    assert!(
        regs.is_empty(),
        "a rolled-back delete must leave no registration: {regs:?}"
    );
}

/* -------------------------------------------------------------------------- */
/*  Command layer                                                             */
/* -------------------------------------------------------------------------- */

#[test]
fn the_command_returns_the_pre_delete_snapshot() {
    let (mut store, _path) = open_store("snapshot");
    let task = seed_task(&mut store, "t-snap", "completed");
    let command = TaskCommand::DeleteTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-snap".to_owned(),
        idempotency_key: "key-snap".to_owned(),
        task_id: "t-snap".to_owned(),
        expected_revision: task.revision,
        provenance: test_provenance(),
    };
    let success = TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("execute");

    // The snapshot describes the row that was removed; it is not a live Task.
    assert_eq!(success.task.task_id, "t-snap");
    assert_eq!(success.task.status, "completed");
    assert!(!task_exists(&store, "t-snap"));
}

#[test]
fn a_replayed_command_reports_replayed() {
    let (mut store, _path) = open_store("snapshot-replay");
    let task = seed_task(&mut store, "t-sr", "completed");
    let command = TaskCommand::DeleteTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-sr".to_owned(),
        idempotency_key: "key-sr".to_owned(),
        task_id: "t-sr".to_owned(),
        expected_revision: task.revision,
        provenance: test_provenance(),
    };
    let first = TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("first");
    assert!(!first.replayed);
    let second = TaskCommandProcessor
        .execute(&mut store, &command, 6_000)
        .expect("replay");
    assert!(second.replayed, "the same idempotency key replays");
    assert_eq!(second.response_json, first.response_json);
}

#[test]
fn deleting_a_missing_task_through_the_command_is_an_error_not_a_panic() {
    let (mut store, _path) = open_store("cmd-missing");
    let command = TaskCommand::DeleteTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-miss".to_owned(),
        idempotency_key: "key-miss".to_owned(),
        task_id: "t-never".to_owned(),
        expected_revision: 1,
        provenance: test_provenance(),
    };
    match TaskCommandProcessor.execute(&mut store, &command, 5_000) {
        Err(TaskCommandError::TaskNotFound { task_id }) => assert_eq!(task_id, "t-never"),
        other => panic!("expected TaskNotFound, got {other:?}"),
    }
}

/* -------------------------------------------------------------------------- */
/*  Recovery                                                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn recover_returns_the_delete_result_after_the_row_is_gone() {
    let (mut store, _path) = open_store("recover");
    let task = seed_task(&mut store, "t-rec", "completed");
    let command = TaskCommand::DeleteTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-rec".to_owned(),
        idempotency_key: "key-rec".to_owned(),
        task_id: "t-rec".to_owned(),
        expected_revision: task.revision,
        provenance: test_provenance(),
    };
    let committed = TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");
    assert!(!committed.replayed);
    assert!(!task_exists(&store, "t-rec"));

    // Recovery reads the stored response, not the (now absent) row.
    let id = crate::core_loop::CommandId::of(&command);
    let recovered = TaskCommandProcessor
        .recover(&store, &id)
        .expect("recover")
        .expect("a stored delete");
    assert!(recovered.replayed);
    assert_eq!(recovered.response_json, committed.response_json);
    // The Task is not recreated by being recovered.
    assert!(!task_exists(&store, "t-rec"), "recovery must not resurrect the row");
}

#[test]
fn recover_of_an_absent_command_is_none() {
    let (store, _path) = open_store("recover-none");
    let id = crate::core_loop::CommandId::of(&TaskCommand::DeleteTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-none".to_owned(),
        idempotency_key: "key-none".to_owned(),
        task_id: "t-none".to_owned(),
        expected_revision: 1,
        provenance: test_provenance(),
    });
    assert!(TaskCommandProcessor.recover(&store, &id).expect("recover").is_none());
}

#[test]
fn a_delete_response_with_an_unsupported_version_is_refused() {
    // A stored response this build cannot read must fail loudly rather than being
    // decoded as something older.
    let (mut store, _path) = open_store("recover-version");
    let task = seed_task(&mut store, "t-ver", "completed");
    let command = TaskCommand::DeleteTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-ver".to_owned(),
        idempotency_key: "key-ver".to_owned(),
        task_id: "t-ver".to_owned(),
        expected_revision: task.revision,
        provenance: test_provenance(),
    };
    let committed = TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");

    // Rewrite the stored version to something this build does not know.
    let mut value: serde_json::Value =
        serde_json::from_str(&committed.response_json).expect("json");
    value["schema_version"] = serde_json::json!(99);
    store
        .connection
        .execute(
            "UPDATE command_idempotency SET response_json = ?1
              WHERE scope = 'aether.task' AND idempotency_key = 'key-ver'",
            rusqlite::params![value.to_string()],
        )
        .expect("tamper");

    let id = crate::core_loop::CommandId::of(&command);
    match TaskCommandProcessor.recover(&store, &id) {
        Err(TaskCommandError::Persistence(message)) => {
            assert!(message.contains("unsupported"), "{message}");
        }
        other => panic!("expected a version error, got {other:?}"),
    }
}

#[test]
fn the_journal_keeps_the_event_after_the_row_is_gone() {
    // `event_journal` has no foreign key to `task_state`, which is what lets the
    // audit trail outlive the row it describes.
    let (mut store, _path) = open_store("journal-survives");
    let task = seed_task(&mut store, "t-js", "completed");
    run_delete(
        &mut store,
        &delete_request("t-js", "k-js"),
        "t-js",
        TEST_REQUEST_ID,
        task.revision,
        5_000,
    )
    .expect("delete");
    assert!(!task_exists(&store, "t-js"));
    let events = count_rows(
        &store,
        "SELECT COUNT(*) FROM event_journal WHERE event_type = 'task.deleted'",
    );
    assert_eq!(events, 1, "the audit event survived the row");
}

/// A minimal provenance value for the command layer.
fn test_provenance() -> aether_domain::RuntimeProvenance {
    serde_json::from_str(r#"{"kind":"simulated","provider_id":"test"}"#)
        .expect("test provenance")
}

/* -------------------------------------------------------------------------- */
/*  P1-8-2-R1: request_id strictness for DeleteTask responses                 */
/* -------------------------------------------------------------------------- */
//
// A delete response is the only record of what was removed, so the request id it
// carries is the only thing tying it back to the command that produced it. These
// tests pin that down: the stored value must be the real one, recovery must compare
// it exactly, and a response whose envelope disagrees with its own snapshot must be
// refused rather than handed back as if it described a Task.
//
// The helpers below are prefixed `r1_` because the earlier tests in this file
// already define `open_store`, `seed_task`, `delete_request` and `run_delete` with
// different signatures; sharing them would either change those tests or blur what
// each one is checking.

/// The revision a Task is at after `seed_task`, read the way the delete path does.
fn r1_revision(store: &Store, task_id: &str) -> u64 {
    store.aggregate_revision("task", task_id).expect("revision")
}

/// Call `execute_delete_task` for one direct-store delete.
fn r1_run_delete(
    store: &mut Store,
    request: &CommandRequest,
    task_id: &str,
    request_id: &str,
    expected_revision: u64,
    now_ms: u64,
) -> Result<super::schema::CommandOutcome, PersistenceError> {
    let mut snapshot = store
        .task_state(task_id)
        .expect("read task")
        .expect("task exists");
    snapshot.revision = expected_revision;
    execute_delete_task(
        store,
        request,
        task_id,
        &snapshot,
        request_id,
        expected_revision,
        now_ms,
    )
}

/// A `DeleteTask` command as the command layer builds it.
fn r1_delete_command(task_id: &str, key: &str, request_id: &str, revision: u64) -> TaskCommand {
    TaskCommand::DeleteTask {
        origin: CommandOrigin::LocalHost,
        request_id: request_id.to_owned(),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        expected_revision: revision,
        provenance: test_provenance(),
    }
}

/// Overwrite the stored response for one idempotency key.
///
/// Used to simulate a response that was assembled wrong. The tampering goes through
/// the same table recovery reads, so what the tests observe is exactly what a bad
/// stored row would produce.
fn r1_tamper_response(store: &Store, key: &str, value: &serde_json::Value) {
    store
        .connection
        .execute(
            "UPDATE command_idempotency SET response_json = ?1
              WHERE scope = 'aether.task' AND idempotency_key = ?2",
            rusqlite::params![value.to_string(), key],
        )
        .expect("tamper");
}

fn r1_stored_response(store: &Store, key: &str) -> serde_json::Value {
    let record = store
        .lookup_idempotency("aether.task", key)
        .expect("lookup")
        .expect("stored");
    serde_json::from_str(&record.response_json).expect("json")
}

/* -------------------------------------------------------------------------- */
/*  The stored request id is the real one                                     */
/* -------------------------------------------------------------------------- */

#[test]
fn the_stored_response_carries_the_real_request_id() {
    let (mut store, _path) = open_store("r1-real-id");
    let task = seed_task(&mut store, "t-id", "completed");
    let revision = r1_revision(&store, "t-id");
    r1_run_delete(
        &mut store,
        &delete_request("t-id", "k-id"),
        "t-id",
        "req-the-real-one",
        revision,
        5_000,
    )
    .expect("delete");
    assert_eq!(task.task_id, "t-id");

    let value = r1_stored_response(&store, "k-id");
    assert_eq!(
        value["request_id"].as_str(),
        Some("req-the-real-one"),
        "the stored response must carry the caller's request id, not an empty placeholder"
    );
}

#[test]
fn an_empty_request_id_is_never_stored() {
    // The R1 defect was an empty placeholder. A real command always supplies one,
    // so a stored response must never carry an empty id.
    let (mut store, _path) = open_store("r1-no-empty");
    seed_task(&mut store, "t-ne", "completed");
    let revision = r1_revision(&store, "t-ne");
    r1_run_delete(
        &mut store,
        &delete_request("t-ne", "k-ne"),
        "t-ne",
        "req-ne",
        revision,
        5_000,
    )
    .expect("delete");
    let value = r1_stored_response(&store, "k-ne");
    assert!(
        !value["request_id"].as_str().unwrap_or_default().is_empty(),
        "a real request id was supplied, so the stored one must not be empty"
    );
    assert_eq!(value["request_id"].as_str(), Some("req-ne"));
}

/* -------------------------------------------------------------------------- */
/*  Recovery compares it exactly                                              */
/* -------------------------------------------------------------------------- */

#[test]
fn recovery_with_the_matching_request_id_succeeds() {
    let (mut store, _path) = open_store("r1-recover-ok");
    seed_task(&mut store, "t-ok", "completed");
    let revision = r1_revision(&store, "t-ok");
    let command = r1_delete_command("t-ok", "k-ok", "req-ok", revision);
    TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");

    let id = crate::core_loop::CommandId::of(&command);
    let recovered = TaskCommandProcessor
        .recover(&store, &id)
        .expect("recover")
        .expect("stored delete");
    assert!(recovered.replayed);
    assert_eq!(recovered.task.task_id, "t-ok");
    assert!(!task_exists(&store, "t-ok"), "recovery must not resurrect the row");
}

#[test]
fn recovery_with_a_different_request_id_is_refused() {
    let (mut store, _path) = open_store("r1-recover-wrong");
    seed_task(&mut store, "t-wrong", "completed");
    let revision = r1_revision(&store, "t-wrong");
    let command = r1_delete_command("t-wrong", "k-wrong", "req-original", revision);
    TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");

    // Same key, different request id: a different command, not a replay.
    let other =
        crate::core_loop::CommandId::of(&r1_delete_command("t-wrong", "k-wrong", "req-elsewhere", revision));
    match TaskCommandProcessor.recover(&store, &other) {
        Err(TaskCommandError::Persistence(message)) => {
            assert!(
                message.contains("belongs to request"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected a request-id mismatch, got {other:?}"),
    }
}

#[test]
fn recovery_of_a_response_with_an_empty_request_id_is_refused() {
    // The R1 defect in one test: before the fix an empty stored id was accepted as
    // a wildcard. It must now be refused, because it matches nothing.
    let (mut store, _path) = open_store("r1-recover-empty");
    seed_task(&mut store, "t-re", "completed");
    let revision = r1_revision(&store, "t-re");
    let command = r1_delete_command("t-re", "k-re", "req-re", revision);
    TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");

    let mut value = r1_stored_response(&store, "k-re");
    value["request_id"] = serde_json::json!("");
    r1_tamper_response(&store, "k-re", &value);

    let id = crate::core_loop::CommandId::of(&command);
    match TaskCommandProcessor.recover(&store, &id) {
        Err(TaskCommandError::Persistence(message)) => {
            assert!(
                message.contains("belongs to request"),
                "unexpected message: {message}"
            );
        }
        other => panic!("an empty request id must not be accepted, got {other:?}"),
    }
}

/* -------------------------------------------------------------------------- */
/*  The envelope must agree with the snapshot it carries                      */
/* -------------------------------------------------------------------------- */

#[test]
fn a_response_whose_snapshot_names_another_task_is_refused() {
    let (mut store, _path) = open_store("r1-snap-task");
    seed_task(&mut store, "t-st", "completed");
    let revision = r1_revision(&store, "t-st");
    let command = r1_delete_command("t-st", "k-st", "req-st", revision);
    TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");

    let mut value = r1_stored_response(&store, "k-st");
    value["snapshot"]["task_id"] = serde_json::json!("t-somewhere-else");
    r1_tamper_response(&store, "k-st", &value);

    let id = crate::core_loop::CommandId::of(&command);
    match TaskCommandProcessor.recover(&store, &id) {
        Err(TaskCommandError::Persistence(message)) => {
            assert!(
                message.contains("internally inconsistent"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected an inconsistency error, got {other:?}"),
    }
}

#[test]
fn a_response_whose_snapshot_disagrees_on_status_is_refused() {
    let (mut store, _path) = open_store("r1-snap-status");
    seed_task(&mut store, "t-ss", "completed");
    let revision = r1_revision(&store, "t-ss");
    let command = r1_delete_command("t-ss", "k-ss", "req-ss", revision);
    TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");

    let mut value = r1_stored_response(&store, "k-ss");
    value["snapshot"]["status"] = serde_json::json!("failed");
    r1_tamper_response(&store, "k-ss", &value);

    let id = crate::core_loop::CommandId::of(&command);
    match TaskCommandProcessor.recover(&store, &id) {
        Err(TaskCommandError::Persistence(message)) => {
            assert!(
                message.contains("internally inconsistent"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected an inconsistency error, got {other:?}"),
    }
}

#[test]
fn a_response_whose_snapshot_disagrees_on_revision_is_refused() {
    let (mut store, _path) = open_store("r1-snap-rev");
    seed_task(&mut store, "t-sr", "completed");
    let revision = r1_revision(&store, "t-sr");
    let command = r1_delete_command("t-sr", "k-sr", "req-sr", revision);
    TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("delete");

    let mut value = r1_stored_response(&store, "k-sr");
    value["snapshot"]["revision"] = serde_json::json!(999_u64);
    r1_tamper_response(&store, "k-sr", &value);

    let id = crate::core_loop::CommandId::of(&command);
    match TaskCommandProcessor.recover(&store, &id) {
        Err(TaskCommandError::Persistence(message)) => {
            assert!(
                message.contains("internally inconsistent"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected an inconsistency error, got {other:?}"),
    }
}

/* -------------------------------------------------------------------------- */
/*  Replay and conflict rules are unchanged                                   */
/* -------------------------------------------------------------------------- */

#[test]
fn a_replay_returns_the_original_snapshot_and_queues_nothing_again() {
    let (mut store, _path) = open_store("r1-replay-still");
    seed_task(&mut store, "t-rs", "completed");
    let revision = r1_revision(&store, "t-rs");
    let command = r1_delete_command("t-rs", "k-rs", "req-rs", revision);
    let first = TaskCommandProcessor
        .execute(&mut store, &command, 5_000)
        .expect("first");
    let queued_before = list_for_subject(&store, "task", "t-rs").expect("list").len();

    let second = TaskCommandProcessor
        .execute(&mut store, &command, 6_000)
        .expect("replay");
    assert!(second.replayed);
    assert_eq!(second.response_json, first.response_json);
    assert_eq!(second.task.task_id, "t-rs");
    assert_eq!(
        list_for_subject(&store, "task", "t-rs").expect("list").len(),
        queued_before,
        "a replay must not queue anything again"
    );
}

#[test]
fn the_same_key_with_another_task_still_conflicts() {
    let (mut store, _path) = open_store("r1-conflict-still");
    seed_task(&mut store, "t-c1", "completed");
    seed_task(&mut store, "t-c2", "completed");
    let revision = r1_revision(&store, "t-c1");
    TaskCommandProcessor
        .execute(
            &mut store,
            &r1_delete_command("t-c1", "shared", "req-c1", revision),
            5_000,
        )
        .expect("first");

    let second = r1_delete_command("t-c2", "shared", "req-c2", 1);
    match TaskCommandProcessor.execute(&mut store, &second, 6_000) {
        Err(TaskCommandError::IdempotencyConflict { .. }) => {}
        other => panic!("expected a conflict, got {other:?}"),
    }
}

/* -------------------------------------------------------------------------- */
/*  The ordinary response path is untouched                                   */
/* -------------------------------------------------------------------------- */

#[test]
fn an_ordinary_task_response_still_recovers_through_the_shared_path() {
    // `TaskResponseV1` is a different shape and must keep working exactly as before:
    // the delete branch is chosen by command identity, never by a decode failing.
    let (mut store, _path) = open_store("r1-ordinary");
    let created = TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-ord".to_owned(),
        idempotency_key: "k-ord".to_owned(),
        task_id: "t-ord2".to_owned(),
        run_id: "run-ord2".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "ordinary".to_owned(),
        description: String::new(),
        provenance: test_provenance(),
    };
    let committed = TaskCommandProcessor
        .execute(&mut store, &created, 5_000)
        .expect("create");
    assert!(!committed.replayed);

    let id = crate::core_loop::CommandId::of(&created);
    let recovered = TaskCommandProcessor
        .recover(&store, &id)
        .expect("recover")
        .expect("stored create");
    assert!(recovered.replayed);
    assert_eq!(recovered.task.task_id, "t-ord2");
    assert_eq!(recovered.response_json, committed.response_json);
}

/* -------------------------------------------------------------------------- */
/*  Sequence allocation after a delete                                        */
/* -------------------------------------------------------------------------- */
//
// A delete appends to the same journal every other command writes to. If it
// allocated its sequence independently from `MAX(global_sequence)` rather than
// through `allocate_sequences`, it would mint a number a `MutationPlan` had already
// reserved, and the *next* command to insert would collide. The tests below run
// the full "delete, then keep working" loop, because checking the delete event on
// its own cannot see that.

#[test]
fn a_task_can_be_created_after_one_is_deleted() {
    let (mut store, _path) = open_store("create-after-delete");
    let task = seed_task(&mut store, "t-first", "completed");
    run_delete(
        &mut store,
        &delete_request("t-first", "k-first"),
        "t-first",
        "req-first",
        task.revision,
        5_000,
    )
    .expect("delete");

    // The next create must not collide on the journal sequence.
    let command = TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-after".to_owned(),
        idempotency_key: "k-after".to_owned(),
        task_id: "t-after".to_owned(),
        run_id: "run-after".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "after".to_owned(),
        description: String::new(),
        provenance: test_provenance(),
    };
    let created = TaskCommandProcessor
        .execute(&mut store, &command, 6_000)
        .expect("a Task must be creatable after a delete");
    assert_eq!(created.task.task_id, "t-after");
    assert!(!created.replayed);
}

#[test]
fn many_deletes_and_creates_keep_the_sequence_unique() {
    let (mut store, _path) = open_store("interleaved");
    for n in 1_u64..=5 {
        let id = format!("t-i{n}");
        let task = seed_task(&mut store, &id, "completed");
        run_delete(
            &mut store,
            &delete_request(&id, &format!("kd{n}")),
            &id,
            &format!("rd{n}"),
            task.revision,
            5_000 + n,
        )
        .expect("delete");

        let command = TaskCommand::CreateTask {
            origin: CommandOrigin::LocalHost,
            request_id: format!("req-c{n}"),
            idempotency_key: format!("kc{n}"),
            task_id: format!("t-c{n}"),
            run_id: format!("run-c{n}"),
            agent_id: "agent-1".to_owned(),
            title: format!("created {n}"),
            description: String::new(),
            provenance: test_provenance(),
        };
        TaskCommandProcessor
            .execute(&mut store, &command, 6_000 + n)
            .unwrap_or_else(|error| panic!("create {n} after delete {n}: {error:?}"));
    }

    // Every journal row still has a unique global sequence -- a collision would have
    // aborted the insert above, so reaching here with all five proves it. The check
    // below makes the property explicit rather than incidental.
    let rows: Vec<(i64, i64)> = {
        let mut statement = store
            .connection
            .prepare("SELECT global_sequence, aggregate_sequence FROM event_journal")
            .expect("prepare");
        let mapped = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query");
        mapped.map(|row| row.expect("row")).collect()
    };
    let mut globals: Vec<i64> = rows.iter().map(|(g, _)| *g).collect();
    globals.sort_unstable();
    globals.dedup();
    assert_eq!(globals.len(), rows.len(), "global sequences must be unique");
}

#[test]
fn a_rolled_back_delete_does_not_consume_a_sequence() {
    let (mut store, _path) = open_store("rollback-seq");
    let task = seed_task(&mut store, "t-rb", "completed");
    let before = global_counter(&store);

    // Fail the transaction after the cascade wrote its event.
    let failed = super::sqlite::delete_task_cascade_for_test(&mut store, "t-rb", task.revision, 5_000, true);
    assert!(failed.is_err());
    assert!(task_exists(&store, "t-rb"), "the Task is still there");
    assert_eq!(
        global_counter(&store),
        before,
        "a rolled-back transaction must restore the sequence counter"
    );

    // And the counter is still usable.
    let command = TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: "req-rb".to_owned(),
        idempotency_key: "k-rb".to_owned(),
        task_id: "t-rb2".to_owned(),
        run_id: "run-rb2".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "after rollback".to_owned(),
        description: String::new(),
        provenance: test_provenance(),
    };
    TaskCommandProcessor
        .execute(&mut store, &command, 7_000)
        .expect("create after a rolled-back delete");
    assert_eq!(task.revision, 1);
}

#[test]
fn a_replay_does_not_append_a_second_event() {
    let (mut store, _path) = open_store("replay-event");
    let task = seed_task(&mut store, "t-rev", "completed");
    let request = delete_request("t-rev", "k-rev");

    let first = run_delete(&mut store, &request, "t-rev", "req-rev", task.revision, 5_000)
        .expect("first");
    assert!(!first.replayed);
    let after_first = event_count(&store, "task.deleted");
    assert_eq!(after_first, 1, "one delete event");

    let second = run_delete(&mut store, &request, "t-rev", "req-rev", task.revision, 6_000)
        .expect("replay");
    assert!(second.replayed);
    assert_eq!(
        event_count(&store, "task.deleted"),
        after_first,
        "a replay must not append a second delete event"
    );
    assert_eq!(second.response_json, first.response_json);
}

/// The stored next global sequence.
fn global_counter(store: &Store) -> i64 {
    store
        .connection
        .query_row(
            "SELECT next_global_sequence FROM global_sequence WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .expect("global counter")
}

fn event_count(store: &Store, event_type: &str) -> i64 {
    store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM event_journal WHERE event_type = ?1",
            rusqlite::params![event_type],
            |row| row.get(0),
        )
        .expect("event count")
}
