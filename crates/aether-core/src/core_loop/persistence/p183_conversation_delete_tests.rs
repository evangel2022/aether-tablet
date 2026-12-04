//! P1-8-3: hard delete of a conversation, over a real SQLite file.
//!
//! These drive the real `Store`, the real migration chain and the real cascade
//! against databases created under the OS temp directory, one file per test.
//! Nothing here touches a user database: each test builds its own and none of them
//! deletes it -- Core is not allowed to unlink files, and a test that cleaned up its
//! own fixture would be reaching for the very filesystem access the Core role
//! forbids. The OS temp directory owns these files, exactly as for the other
//! persistence tests.
//!
//! # What is covered here, and what is not
//!
//! Everything about the *database* is tested for real: ownership, terminals, the
//! cascade, the cleanup queue, the audit event and the idempotency record.
//!
//! The *worker-slot* check is not: `agent_in_flight` is an in-memory field of the
//! runtime loop, and no amount of SQLite can put an attempt in it. The tests below
//! stand in for it by exercising the same refusal path through the cascade's own
//! re-validation, which is what actually protects a caller that skipped the check.
//! The concurrency argument itself is stated in `apply_conversation_delete` and is
//! INFERENCE from three facts (one loop thread, `agent_in_flight` written only by
//! it, worker never writes the Store), not something these tests measure.

use std::path::PathBuf;

use super::error::PersistenceError;
use super::schema::{MutationPlan, TaskStateDraft};
use super::sqlite::Store;
use crate::core_loop::persistence::conversation_store::ConversationDeleteError;
use crate::core_loop::persistence::ConversationDeleteOutcome;

/// A database path under the OS temp directory, unique per call.
fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    std::env::temp_dir().join(format!("aether-p183-convdel-{label}-{nanos}.sqlite3"))
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&format!("sys-p183-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

fn seed_conversation(store: &mut Store, conversation_id: &str, title: &str) {
    store
        .connection
        .execute(
            "INSERT INTO conversations (conversation_id, title, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, 1000, 1000)",
            rusqlite::params![conversation_id, title],
        )
        .expect("seed conversation");
}

fn seed_task(store: &mut Store, task_id: &str, status: &str) {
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
}

/// Insert one run, one result and one recovery row for it.
///
/// `conversation` is optional so a Task can be seeded with a run that belongs to no
/// chat -- the case that makes a Task "not provably ours".
fn seed_run(
    store: &mut Store,
    run_id: &str,
    task_id: &str,
    conversation: Option<&str>,
    status: &str,
) {
    // The schema requires `finished_at_ms` exactly for terminal statuses and
    // `failure_code` exactly for `failed`, so the fixture derives them from the
    // status rather than pinning both.
    let terminal = matches!(status, "completed" | "failed" | "cancelled");
    let finished: Option<i64> = if terminal { Some(200) } else { None };
    let failure: Option<&str> = if status == "failed" { Some("seeded") } else { None };
    store
        .connection
        .execute(
            "INSERT INTO agent_runs
                 (agent_run_id, task_id, status, revision, cancel_requested,
                  started_at_ms, finished_at_ms, failure_code, metadata_json,
                  provenance_json, created_at_ms, updated_at_ms, conversation_id)
             VALUES (?1, ?2, ?3, 1, 0, 100, ?4, ?5, '{}', '{}', 100, 200, ?6)",
            rusqlite::params![run_id, task_id, status, finished, failure, conversation],
        )
        .expect("seed run");
    store
        .connection
        .execute(
            "INSERT INTO agent_results
                 (result_id, agent_run_id, task_id, attempt_id, result_status,
                  content_kind, content, content_digest, verification,
                  executor_kind, provenance_json, created_at_ms, schema_version)
             VALUES (?1, ?2, ?3, 'a1', 'complete', 'text', 'answer',
                     'sha256:0000000000000000000000000000000000000000000000000000000000000000',
                     'verified', 'deterministic', '{}', 300, 1)",
            rusqlite::params![format!("{run_id}-result"), run_id, task_id],
        )
        .expect("seed result");
    store
        .connection
        .execute(
            "INSERT INTO agent_run_recovery
                 (recovery_id, agent_run_id, attempt_id, from_status, to_status,
                  actor, decision, reason, operator, from_revision, decided_at_ms)
             VALUES (?1, ?2, 'a1', 'running', 'completed', 'automatic',
                     'auto_marked_unknown', 'seed', 'test', 1, 400)",
            rusqlite::params![format!("{run_id}-recovery"), run_id],
        )
        .expect("seed recovery");
    store
        .connection
        .execute(
            "INSERT INTO aggregate_revisions
                 (aggregate_type, aggregate_id, revision, updated_at_ms)
             VALUES ('agent_run', ?1, 1, 100)",
            [run_id],
        )
        .expect("seed run revision");
    store
        .connection
        .execute(
            "INSERT INTO aggregate_sequences
                 (aggregate_type, aggregate_id, next_sequence, updated_at_ms)
             VALUES ('agent_run', ?1, 2, 100)",
            [run_id],
        )
        .expect("seed run sequence");
}

/// Insert one assistant message for a run, plus an artifact hanging off it.
fn seed_delivery(store: &mut Store, run_id: &str, conversation_id: &str, storage_key: &str) {
    let message_id = format!("{run_id}-msg");
    store
        .connection
        .execute(
            "INSERT INTO messages
                 (message_id, conversation_id, role, content, agent_run_id, created_at_ms)
             VALUES (?1, ?2, 'assistant', 'the answer', ?3, 300)",
            rusqlite::params![message_id, conversation_id, run_id],
        )
        .expect("seed message");
    store
        .connection
        .execute(
            "INSERT INTO artifacts
                 (artifact_id, agent_run_id, originating_message_id, filename,
                  media_type, size_bytes, digest, storage_key, created_at_ms)
             VALUES (?1, ?2, ?3, 'a.md', 'text/markdown', 5, ?4, ?5, 300)",
            rusqlite::params![
                format!("{run_id}-art"),
                run_id,
                message_id,
                format!("sha256:{}", "0".repeat(64)),
                storage_key
            ],
        )
        .expect("seed artifact");
}

fn seed_user_message(store: &mut Store, message_id: &str, conversation_id: &str) {
    store
        .connection
        .execute(
            "INSERT INTO messages
                 (message_id, conversation_id, role, content, agent_run_id, created_at_ms)
             VALUES (?1, ?2, 'user', 'a question', NULL, 250)",
            rusqlite::params![message_id, conversation_id],
        )
        .expect("seed user message");
}

fn count(store: &Store, sql: &str) -> i64 {
    store
        .connection
        .query_row(sql, [], |row| row.get::<_, i64>(0))
        .expect("count")
}

/// Run the cascade in its own transaction, as the runtime does.
fn run_delete(
    store: &mut Store,
    conversation_id: &str,
    now_ms: i64,
) -> Result<Option<ConversationDeleteOutcome>, ConversationDeleteError> {
    let conversation = conversation_id.to_owned();
    store.with_write_transaction(|writable| {
        Store::delete_conversation_cascade(writable, &conversation, now_ms).map_err(|error| {
            match error {
                ConversationDeleteError::TaskNotTerminal { task_id, status } => {
                    PersistenceError::InvalidArgument(format!(
                        "p183:task_not_terminal|{task_id}|{status}"
                    ))
                }
                ConversationDeleteError::TaskNotExclusivelyOwned { task_id } => {
                    PersistenceError::InvalidArgument(format!("p183:task_not_owned|{task_id}"))
                }
                ConversationDeleteError::Persistence(error) => error,
            }
        })
    })
    .map_err(|error| ConversationDeleteError::Persistence(error))
}

/// A typed view of whatever `run_delete` returned, so a test can assert on it.
/// A stable, human-readable verdict for a delete attempt.
///
/// The transaction closure can only return a `PersistenceError`, so the two typed
/// refusals arrive here as marked strings. This collapses them back to the words a
/// test can assert on without depending on a particular enum's `Display`.
fn classify(result: Result<Option<ConversationDeleteOutcome>, ConversationDeleteError>) -> String {
    match result {
        Ok(Some(outcome)) => format!("deleted:{}", outcome.conversation_id),
        Ok(None) => "absent".to_owned(),
        Err(ConversationDeleteError::Persistence(error)) => {
            let text = error.to_string();
            if text.contains("p183:task_not_terminal|") {
                "not terminal".to_owned()
            } else if text.contains("p183:task_not_owned|") {
                "not exclusively owned".to_owned()
            } else {
                text
            }
        }
        Err(other) => other.to_string(),
    }
}

fn conversation_exists(store: &Store, conversation_id: &str) -> bool {
    store
        .connection
        .query_row(
            "SELECT 1 FROM conversations WHERE conversation_id = ?1",
            [conversation_id],
            |_| Ok(()),
        )
        .is_ok()
}

fn task_exists(store: &Store, task_id: &str) -> bool {
    store.task_state(task_id).expect("read").is_some()
}

/* -------------------------------------------------------------------------- */
/*  Basic deletion                                                            */
/* -------------------------------------------------------------------------- */

#[test]
fn an_empty_conversation_is_deleted() {
    let (mut store, _path) = open_store("empty");
    seed_conversation(&mut store, "conv-empty", "nothing here");

    let outcome = run_delete(&mut store, "conv-empty", 5_000)
        .expect("delete")
        .expect("the conversation existed");
    assert_eq!(outcome.conversation_id, "conv-empty");
    assert_eq!(outcome.deleted_runs, 0);
    assert_eq!(outcome.deleted_messages, 0);
    assert_eq!(outcome.queued_cleanups, 0);
    assert!(!conversation_exists(&store, "conv-empty"));
}

#[test]
fn a_conversation_with_only_a_user_message_is_deleted() {
    let (mut store, _path) = open_store("user-only");
    seed_conversation(&mut store, "conv-user", "just a question");
    seed_user_message(&mut store, "m1", "conv-user");

    let outcome = run_delete(&mut store, "conv-user", 5_000)
        .expect("delete")
        .expect("the conversation existed");
    assert_eq!(outcome.deleted_messages, 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM messages"), 0);
    assert!(!conversation_exists(&store, "conv-user"));
}

#[test]
fn a_single_task_conversation_is_deleted() {
    let (mut store, _path) = open_store("single-task");
    seed_conversation(&mut store, "conv-1", "one task");
    seed_task(&mut store, "t-1", "completed");
    seed_run(&mut store, "run-1", "t-1", Some("conv-1"), "completed");
    seed_delivery(&mut store, "run-1", "conv-1", "k1-00000000");

    let outcome = run_delete(&mut store, "conv-1", 5_000)
        .expect("delete")
        .expect("existed");
    assert_eq!(outcome.deleted_task_ids, vec!["t-1".to_owned()]);
    assert_eq!(outcome.deleted_runs, 1);
    assert_eq!(outcome.queued_cleanups, 1);
    assert!(!task_exists(&store, "t-1"));
    assert!(!conversation_exists(&store, "conv-1"));
}

#[test]
fn a_multi_task_conversation_is_deleted() {
    let (mut store, _path) = open_store("multi-task");
    seed_conversation(&mut store, "conv-m", "three tasks");
    for n in 1..=3 {
        let task = format!("t-{n}");
        let run = format!("run-{n}");
        seed_task(&mut store, &task, "completed");
        seed_run(&mut store, &run, &task, Some("conv-m"), "completed");
    }

    let outcome = run_delete(&mut store, "conv-m", 5_000)
        .expect("delete")
        .expect("existed");
    assert_eq!(outcome.deleted_task_ids.len(), 3);
    assert_eq!(outcome.deleted_runs, 3);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM task_state"), 0);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM agent_runs"), 0);
}

#[test]
fn a_multi_run_conversation_is_deleted() {
    // One Task, two runs: the run that was superseded and the one that finished.
    let (mut store, _path) = open_store("multi-run");
    seed_conversation(&mut store, "conv-r", "retried");
    seed_task(&mut store, "t-r", "completed");
    seed_run(&mut store, "run-a", "t-r", Some("conv-r"), "failed");
    seed_run(&mut store, "run-b", "t-r", Some("conv-r"), "completed");

    let outcome = run_delete(&mut store, "conv-r", 5_000)
        .expect("delete")
        .expect("existed");
    assert_eq!(outcome.deleted_runs, 2);
    assert_eq!(outcome.deleted_results, 2);
    assert_eq!(outcome.deleted_recoveries, 2);
    assert_eq!(outcome.deleted_task_ids, vec!["t-r".to_owned()]);
    assert!(!task_exists(&store, "t-r"));
}

/* -------------------------------------------------------------------------- */
/*  Ownership and isolation                                                   */
/* -------------------------------------------------------------------------- */

#[test]
fn a_task_shared_with_another_conversation_is_refused() {
    // The Task has one run here and one run in another chat. Deleting this chat
    // would take the other chat's Task with it, so the whole delete is refused.
    let (mut store, _path) = open_store("shared");
    seed_conversation(&mut store, "conv-a", "mine");
    seed_conversation(&mut store, "conv-b", "theirs");
    seed_task(&mut store, "t-shared", "completed");
    seed_run(&mut store, "run-a", "t-shared", Some("conv-a"), "completed");
    seed_run(&mut store, "run-b", "t-shared", Some("conv-b"), "completed");

    let verdict = classify(run_delete(&mut store, "conv-a", 5_000));
    assert!(
        verdict.contains("not exclusively owned"),
        "unexpected verdict: {verdict}"
    );
    assert!(conversation_exists(&store, "conv-a"), "nothing was removed");
    assert!(task_exists(&store, "t-shared"));
    assert_eq!(count(&store, "SELECT COUNT(*) FROM agent_runs"), 2);
}

#[test]
fn a_task_with_a_run_that_belongs_to_no_conversation_is_refused() {
    // A run from the Task screen names no chat. The Task is therefore not
    // provably this chat's, and sweeping it away would delete work the user made
    // elsewhere.
    let (mut store, _path) = open_store("unowned");
    seed_conversation(&mut store, "conv-u", "partial");
    seed_task(&mut store, "t-u", "completed");
    seed_run(&mut store, "run-ui", "t-u", None, "completed");
    seed_run(&mut store, "run-u", "t-u", Some("conv-u"), "completed");

    let verdict = classify(run_delete(&mut store, "conv-u", 5_000));
    assert!(
        verdict.contains("not exclusively owned"),
        "unexpected verdict: {verdict}"
    );
    assert!(task_exists(&store, "t-u"));
}

#[test]
fn another_conversations_data_survives() {
    let (mut store, _path) = open_store("isolation");
    seed_conversation(&mut store, "conv-gone", "doomed");
    seed_conversation(&mut store, "conv-keep", "safe");
    seed_task(&mut store, "t-gone", "completed");
    seed_task(&mut store, "t-keep", "completed");
    seed_run(&mut store, "run-gone", "t-gone", Some("conv-gone"), "completed");
    seed_run(&mut store, "run-keep", "t-keep", Some("conv-keep"), "completed");
    seed_delivery(&mut store, "run-gone", "conv-gone", "gone-0000000");
    seed_delivery(&mut store, "run-keep", "conv-keep", "keep-0000000");
    seed_user_message(&mut store, "m-keep", "conv-keep");

    run_delete(&mut store, "conv-gone", 5_000)
        .expect("delete")
        .expect("existed");

    assert!(!conversation_exists(&store, "conv-gone"));
    assert!(conversation_exists(&store, "conv-keep"));
    assert!(task_exists(&store, "t-keep"));
    assert_eq!(count(&store, "SELECT COUNT(*) FROM agent_runs"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM artifacts"), 1);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM messages"),
        2,
        "the keeper's answer and user message remain"
    );
    let keep_regs = super::sqlite::list_for_subject(&store, "conversation", "conv-keep")
        .expect("list");
    assert!(keep_regs.is_empty(), "the keeper queued nothing");
}

#[test]
fn a_task_with_no_runs_is_never_deleted() {
    // There is no way to prove such a Task belongs to any conversation, so it is
    // not in the deletion set at all.
    let (mut store, _path) = open_store("orphan-task");
    seed_conversation(&mut store, "conv-o", "empty chat");
    seed_task(&mut store, "t-orphan", "completed");

    let outcome = run_delete(&mut store, "conv-o", 5_000)
        .expect("delete")
        .expect("existed");
    assert!(outcome.deleted_task_ids.is_empty());
    assert!(
        task_exists(&store, "t-orphan"),
        "a Task with no run here is not ours to delete"
    );
}

#[test]
fn another_conversations_artifact_is_never_queued() {
    let (mut store, _path) = open_store("artifact-isolation");
    seed_conversation(&mut store, "conv-x", "doomed");
    seed_conversation(&mut store, "conv-y", "safe");
    seed_task(&mut store, "t-x", "completed");
    seed_task(&mut store, "t-y", "completed");
    seed_run(&mut store, "run-x", "t-x", Some("conv-x"), "completed");
    seed_run(&mut store, "run-y", "t-y", Some("conv-y"), "completed");
    seed_delivery(&mut store, "run-x", "conv-x", "xkey-0000000");
    seed_delivery(&mut store, "run-y", "conv-y", "ykey-0000000");

    run_delete(&mut store, "conv-x", 5_000)
        .expect("delete")
        .expect("existed");

    let y = super::sqlite::list_for_subject(&store, "conversation", "conv-y").expect("list");
    assert!(y.is_empty(), "the other chat's file was not queued: {y:?}");
    let all = count(&store, "SELECT COUNT(*) FROM artifact_cleanup_queue");
    assert_eq!(all, 1, "only the deleted chat's file is queued");
}

/* -------------------------------------------------------------------------- */
/*  Execution safety                                                          */
/* -------------------------------------------------------------------------- */

#[test]
fn a_queued_task_refuses_the_delete() {
    let (mut store, _path) = open_store("queued");
    seed_conversation(&mut store, "conv-q", "has queued work");
    seed_task(&mut store, "t-q", "queued");
    seed_run(&mut store, "run-q", "t-q", Some("conv-q"), "ready");

    let verdict = classify(run_delete(&mut store, "conv-q", 5_000));
    assert!(verdict.contains("not terminal"), "unexpected verdict: {verdict}");
    assert!(conversation_exists(&store, "conv-q"));
}

#[test]
fn a_running_task_refuses_the_delete() {
    let (mut store, _path) = open_store("running");
    seed_conversation(&mut store, "conv-run", "busy");
    seed_task(&mut store, "t-run", "running");
    seed_run(&mut store, "run-run", "t-run", Some("conv-run"), "running");

    let verdict = classify(run_delete(&mut store, "conv-run", 5_000));
    assert!(verdict.contains("not terminal"), "unexpected verdict: {verdict}");
    assert!(task_exists(&store, "t-run"));
}

#[test]
fn a_review_task_refuses_the_delete() {
    let (mut store, _path) = open_store("review");
    seed_conversation(&mut store, "conv-rev", "waiting on a human");
    seed_task(&mut store, "t-rev", "review");
    seed_run(&mut store, "run-rev", "t-rev", Some("conv-rev"), "verifying");

    let verdict = classify(run_delete(&mut store, "conv-rev", 5_000));
    assert!(verdict.contains("not terminal"), "unexpected verdict: {verdict}");
    assert!(task_exists(&store, "t-rev"));
}

#[test]
fn one_non_terminal_task_refuses_the_whole_conversation() {
    // Three Tasks, one of them still running: nothing is removed, so the caller
    // never sees a half-deleted chat.
    let (mut store, _path) = open_store("mixed");
    seed_conversation(&mut store, "conv-mix", "mostly done");
    for (task, status) in [("t-a", "completed"), ("t-b", "running"), ("t-c", "completed")] {
        seed_task(&mut store, task, status);
        seed_run(&mut store, &format!("{task}-run"), task, Some("conv-mix"), "completed");
    }

    let verdict = classify(run_delete(&mut store, "conv-mix", 5_000));
    assert!(verdict.contains("not terminal"), "unexpected verdict: {verdict}");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM task_state"), 3, "nothing removed");
    assert!(conversation_exists(&store, "conv-mix"));
}

/* -------------------------------------------------------------------------- */
/*  Persistence and transactions                                              */
/* -------------------------------------------------------------------------- */

#[test]
fn every_artifact_is_queued() {
    let (mut store, _path) = open_store("queue-all");
    seed_conversation(&mut store, "conv-q3", "three files");
    seed_task(&mut store, "t-q3", "completed");
    // Three delivered runs on one Task, each with its own file.
    for n in 1..=3 {
        let run = format!("run-q3-{n}");
        seed_run(&mut store, &run, "t-q3", Some("conv-q3"), "completed");
        seed_delivery(&mut store, &run, "conv-q3", &format!("q3key{n}-000000"));
    }

    let outcome = run_delete(&mut store, "conv-q3", 5_000)
        .expect("delete")
        .expect("existed");
    assert_eq!(outcome.queued_cleanups, 3);
    let regs = super::sqlite::list_for_subject(&store, "conversation", "conv-q3").expect("list");
    assert_eq!(regs.len(), 3, "every artifact was queued");
}

#[test]
fn multiple_artifacts_are_all_queued() {
    let (mut store, _path) = open_store("multi-artifact");
    seed_conversation(&mut store, "conv-ma", "many files");
    seed_task(&mut store, "t-ma", "completed");
    seed_run(&mut store, "run-ma", "t-ma", Some("conv-ma"), "completed");
    seed_delivery(&mut store, "run-ma", "conv-ma", "ak1-0000000");
    // A second artifact on the same run needs its own unique storage key.
    store
        .connection
        .execute(
            "INSERT INTO artifacts
                 (artifact_id, agent_run_id, originating_message_id, filename,
                  media_type, size_bytes, digest, storage_key, created_at_ms)
             VALUES ('second', 'run-ma', 'run-ma-msg', 'b.txt', 'text/plain', 3, ?1, 'ak2-0000000', 301)",
            rusqlite::params![format!("sha256:{}", "1".repeat(64))],
        )
        .expect("seed second artifact");

    let outcome = run_delete(&mut store, "conv-ma", 5_000)
        .expect("delete")
        .expect("existed");
    assert_eq!(outcome.queued_cleanups, 2);
    let regs = super::sqlite::list_for_subject(&store, "conversation", "conv-ma").expect("list");
    assert_eq!(regs.len(), 2);
}

#[test]
fn a_rolled_back_delete_leaves_everything() {
    let (mut store, _path) = open_store("rollback");
    seed_conversation(&mut store, "conv-rb", "keep me");
    seed_task(&mut store, "t-rb", "completed");
    seed_run(&mut store, "run-rb", "t-rb", Some("conv-rb"), "completed");
    seed_delivery(&mut store, "run-rb", "conv-rb", "rbk-0000000");

    // Run the cascade and then fail the transaction.
    let conversation = "conv-rb".to_owned();
    let failed: Result<(), PersistenceError> = store.with_write_transaction(|writable| {
        Store::delete_conversation_cascade(writable, &conversation, 5_000)
            .map_err(|error| PersistenceError::InvalidArgument(error.to_string()))?;
        Err(PersistenceError::InvalidArgument("deliberate".to_owned()))
    });
    assert!(failed.is_err());

    assert!(conversation_exists(&store, "conv-rb"), "the row is still there");
    assert!(task_exists(&store, "t-rb"));
    assert_eq!(count(&store, "SELECT COUNT(*) FROM agent_runs"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM artifacts"), 1);
    let regs = super::sqlite::list_for_subject(&store, "conversation", "conv-rb").expect("list");
    assert!(regs.is_empty(), "a rolled-back delete queues nothing: {regs:?}");
}

#[test]
fn the_cascade_would_fail_if_the_order_were_wrong() {
    // A guard on the ordering itself: the run still references the Task
    // (RESTRICT), the recovery row still references the run (RESTRICT), and the
    // message is still referenced by the run (NO ACTION). If the cascade deleted
    // any parent first, SQLite would refuse and this delete would fail.
    let (mut store, _path) = open_store("order");
    seed_conversation(&mut store, "conv-ord", "ordering");
    seed_task(&mut store, "t-ord", "completed");
    seed_run(&mut store, "run-ord", "t-ord", Some("conv-ord"), "completed");
    seed_delivery(&mut store, "run-ord", "conv-ord", "ordkey-0000");

    let outcome = run_delete(&mut store, "conv-ord", 5_000)
        .expect("the cascade must satisfy every foreign key")
        .expect("existed");
    assert_eq!(outcome.deleted_runs, 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM agent_runs"), 0);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM agent_run_recovery"), 0);
}

#[test]
fn the_delete_event_is_journalled() {
    let (mut store, _path) = open_store("event");
    seed_conversation(&mut store, "conv-evt", "audited");
    seed_task(&mut store, "t-evt", "completed");
    seed_run(&mut store, "run-evt", "t-evt", Some("conv-evt"), "completed");

    run_delete(&mut store, "conv-evt", 5_000)
        .expect("delete")
        .expect("existed");

    let (event_type, payload): (String, String) = store
        .connection
        .query_row(
            "SELECT event_type, payload_json FROM event_journal
              WHERE aggregate_type = 'conversation' AND event_type = 'conversation.deleted'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the delete event exists");
    assert_eq!(event_type, "conversation.deleted");
    let value: serde_json::Value = serde_json::from_str(&payload).expect("payload");
    assert_eq!(value["conversation_id"].as_str(), Some("conv-evt"));
    assert_eq!(value["deleted_runs"].as_u64(), Some(1));
    assert_eq!(
        value["deleted_task_ids"].as_array().map(Vec::len),
        Some(1)
    );
    // The event must not carry the user's content.
    assert!(
        !payload.contains("the answer"),
        "the audit event must not copy message bodies"
    );
}

#[test]
fn existing_journal_events_are_never_removed() {
    let (mut store, _path) = open_store("journal-kept");
    seed_conversation(&mut store, "conv-jk", "history");
    seed_task(&mut store, "t-jk", "completed");
    seed_run(&mut store, "run-jk", "t-jk", Some("conv-jk"), "completed");
    let before = count(&store, "SELECT COUNT(*) FROM event_journal");

    run_delete(&mut store, "conv-jk", 5_000)
        .expect("delete")
        .expect("existed");

    let after = count(&store, "SELECT COUNT(*) FROM event_journal");
    assert!(
        after > before,
        "the journal only grows: {after} vs {before}"
    );
    // And the append-only trigger still holds.
    let denied = store
        .connection
        .execute("DELETE FROM event_journal", []);
    assert!(denied.is_err(), "event_journal must refuse deletes");
}

#[test]
fn no_orphan_rows_survive() {
    let (mut store, _path) = open_store("orphans");
    seed_conversation(&mut store, "conv-orph", "everything tied to it");
    seed_task(&mut store, "t-orph", "completed");
    seed_run(&mut store, "run-orph", "t-orph", Some("conv-orph"), "completed");
    seed_delivery(&mut store, "run-orph", "conv-orph", "orphkey-0000");

    run_delete(&mut store, "conv-orph", 5_000)
        .expect("delete")
        .expect("existed");

    for (table, label) in [
        ("agent_runs", "runs"),
        ("agent_results", "results"),
        ("agent_run_recovery", "recoveries"),
        ("artifacts", "artifacts"),
        ("task_state", "tasks"),
        ("messages", "messages"),
    ] {
        assert_eq!(
            count(&store, &format!("SELECT COUNT(*) FROM {table}")),
            0,
            "{label} were not cleaned up"
        );
    }
    // `event_journal` is the one table that keeps rows, by design.
    assert!(count(&store, "SELECT COUNT(*) FROM event_journal") > 0);
}

/* -------------------------------------------------------------------------- */
/*  Error propagation                                                         */
/* -------------------------------------------------------------------------- */

/// A failed existence check is a failure, not "no such conversation".
///
/// P1-8-3-2 defect 2: the existence read used `.ok()`, which turns every SQL error
/// into `None`, and `None` means "already gone -- nothing to do". A real database
/// fault would therefore be reported as a successful delete. This test removes the
/// table the read depends on and asserts the cascade reports a persistence error
/// instead of claiming the conversation was absent.
#[test]
fn a_broken_existence_check_is_an_error_not_absent() {
    let (mut store, _path) = open_store("broken-existence");
    seed_conversation(&mut store, "conv-brk", "cannot be read");

    // Drop the column the read selects, so the query itself fails while the table
    // still exists. A missing row is not what is being simulated here.
    store
        .connection
        .execute("ALTER TABLE conversations RENAME COLUMN title TO title_renamed", [])
        .expect("break the column the read selects");

    let result = run_delete(&mut store, "conv-brk", 5_000);
    match result {
        Err(ConversationDeleteError::Persistence(_)) => {}
        Ok(other) => panic!(
            "a failed existence read must not be reported as absent/ok: {other:?}"
        ),
        Err(other) => panic!("expected a persistence error, got {other:?}"),
    }
}

/// A conversation that genuinely does not exist is still `None`, not an error.
#[test]
fn an_absent_conversation_is_still_none() {
    let (mut store, _path) = open_store("absent-still");
    let result = run_delete(&mut store, "conv-missing", 5_000);
    assert!(
        matches!(result, Ok(None)),
        "an absent conversation is not an error: {result:?}"
    );
}

/* -------------------------------------------------------------------------- */
/*  Idempotency                                                               */
/* -------------------------------------------------------------------------- */

#[test]
fn a_second_delete_reports_the_conversation_as_absent() {
    let (mut store, _path) = open_store("redelete");
    seed_conversation(&mut store, "conv-re", "gone once");
    run_delete(&mut store, "conv-re", 5_000).expect("delete").expect("existed");

    let again = run_delete(&mut store, "conv-re", 6_000).expect("a missing row is not an error");
    assert!(again.is_none(), "already gone");
}
