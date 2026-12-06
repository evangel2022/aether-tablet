//! BATCH-4.1 (H1/H2): the delivery crash window, over a real SQLite file.
//!
//! Batch 4 made a terminal AgentRun write its answer into the chat. That write
//! happens after the run's terminal commit, so a process that dies in between
//! leaves a finished run and a silent chat. `reconcile_undelivered_results` is the
//! start-up pass that closes it; these tests pin its decisions against the rows.
//!
//! # What is real here
//!
//! REAL: the Task/AgentRun/conversation/message rows, the delivery path
//! (`deliver_run_result`), the `messages_one_delivery_per_run` unique index and
//! every association. Each test builds its own database under the OS temp
//! directory.
//!
//! SIMULATED: the artifact store, which records what it was handed and touches no
//! disk (`aether-core` is a `core` role crate and may not use filesystem APIs).
//! The files themselves are proven end-to-end in `aether-host` tests, which is
//! where the real `FileArtifactStore` runs.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::sqlite::Store;
use crate::core_loop::artifact_store::{
    ArtifactStore, ArtifactStoreError, StoredArtifact,
};
use crate::core_loop::persistence::schema::{
    AgentResultDraft, MutationPlan, TaskStateDraft,
};
use crate::persistent_core::reconcile_undelivered_results_for_test;

/// A store that hands back a deterministic key and remembers what it saw.
#[derive(Debug, Default)]
struct RecordingStore {
    stored: AtomicUsize,
}

impl ArtifactStore for RecordingStore {
    fn store(&self, bytes: &[u8]) -> Result<StoredArtifact, ArtifactStoreError> {
        let n = self.stored.fetch_add(1, Ordering::SeqCst);
        Ok(StoredArtifact {
            storage_key: format!("key-{n}"),
            digest: format!(
                "sha256:{}",
                crate::core_loop::persistence::hashing::sha256_hex(bytes)
            ),
            size_bytes: bytes.len() as u64,
        })
    }

    fn read_verified(
        &self,
        _storage_key: &str,
        _expected_digest: &str,
    ) -> Result<Vec<u8>, ArtifactStoreError> {
        Err(ArtifactStoreError::NotFound)
    }

    fn remove(&self, _key: &str) -> Result<(), ArtifactStoreError> {
        Ok(())
    }
}

fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    std::env::temp_dir().join(format!("aether-b41-{label}-{nanos}.sqlite3"))
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&format!("sys-b41-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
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
            provenance_json: r#"{"kind":"simulated","provider_id":"aether.core.test"}"#
                .to_owned(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        });
    store.apply_plan(&plan).expect("seed task");
}

fn seed_conversation(store: &mut Store, conversation_id: &str) {
    store
        .create_conversation(conversation_id, conversation_id, 1_000)
        .expect("seed conversation");
}

/// Create a terminal AgentRun at `status`, attached to `conversation_id`.
fn seed_terminal_run(
    store: &mut Store,
    task_id: &str,
    run_id: &str,
    conversation_id: &str,
    status: &str,
    failure_code: Option<&str>,
) {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition, AttemptDirective,
    };
    use aether_agent::AgentRunStatus;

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
        .expect("create run");
    store
        .attach_run_to_conversation(run_id, conversation_id, None)
        .expect("attach");

    let walk: &[AgentRunStatus] = match status {
        "completed" => &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
            AgentRunStatus::Verifying,
            AgentRunStatus::Completed,
        ],
        "failed" => &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
            AgentRunStatus::Failed,
        ],
        _ => &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
            AgentRunStatus::Cancelled,
        ],
    };
    let attempt_id = format!("{run_id}:attempt");
    for target in walk {
        let revision = store
            .agent_run(run_id)
            .expect("read")
            .expect("exists")
            .revision;
        // The real runtime stamps an attempt when it dispatches (`running`) and
        // keeps it across `verifying`, which is the state that requires one.
        // The real runtime owns this lifecycle: an attempt is stamped on
        // dispatch, kept through `verifying`, and cleared by the terminal move
        // (a terminal run may not keep one).
        let attempt = match *target {
            AgentRunStatus::Running => AttemptDirective::Set {
                attempt_id: attempt_id.clone(),
                reserved_at_ms: 3_000,
            },
            AgentRunStatus::Verifying => AttemptDirective::Preserve,
            _ => AttemptDirective::Clear,
        };
        let result_json = if *target == AgentRunStatus::Verifying {
            Some(encoded_result(&attempt_id))
        } else {
            None
        };
        AgentRunProcessor
            .execute(
                store,
                &AgentRunCommand::Transition(AgentRunTransition {
                    agent_run_id: run_id.to_owned(),
                    expected_revision: revision,
                    target: *target,
                    failure_code: if *target == AgentRunStatus::Failed {
                        failure_code.map(str::to_owned)
                    } else {
                        None
                    },
                    cancel_requested: *target == AgentRunStatus::Cancelled,
                    now_ms: 3_000,
                    provenance_json:
                        r#"{"kind":"simulated","provider_id":"aether.core.test"}"#.to_owned(),
                    attempt,
                    result_json,
                    recovery_state: None,
                }),
            )
            .expect("transition");
    }
}

/// The encoded attempt record `verifying` requires.
fn encoded_result(attempt_id: &str) -> String {
    use crate::core_loop::execution::{
        AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
    };
    let stages: Vec<AgentStageEvidence> = AgentStage::ALL
        .iter()
        .map(|stage| AgentStageEvidence::new(*stage, true, "ok"))
        .collect();
    let record = AgentExecutionRecord::new(AgentExecutionOutcome::Completed, stages, "1/1");
    crate::core_loop::agent_result_codec::encode(attempt_id, &record).expect("encode")
}

fn seed_result(store: &mut Store, run_id: &str, task_id: &str, status: &str, content: &str) {
    let digest = format!(
        "sha256:{}",
        crate::core_loop::persistence::hashing::sha256_hex(content.as_bytes())
    );
    let draft = AgentResultDraft {
        result_id: format!("result:{run_id}"),
        agent_run_id: run_id.to_owned(),
        task_id: task_id.to_owned(),
        attempt_id: format!("{run_id}:4"),
        result_status: status.to_owned(),
        content_kind: "text".to_owned(),
        content: content.to_owned(),
        content_digest: digest,
        verification: "unverified".to_owned(),
        executor_kind: "llm".to_owned(),
        model_id: Some("deepseek-flash".to_owned()),
        provenance_json:
            r#"{"provider":"deepseek","model":"deepseek-flash","executor":"llm"}"#.to_owned(),
        created_at_ms: 5_000,
        schema_version: 1,
    };
    let plan = MutationPlan::new().insert_agent_result(draft);
    store.apply_plan(&plan).expect("seed result");
}

/// Count the messages in one conversation, through the public read path.
fn message_count(store: &Store, conversation_id: &str) -> i64 {
    store
        .messages(conversation_id)
        .map_or(-1, |items| items.len() as i64)
}

/* -------------------------------------------------------------------------- */
/*  A. The window: a terminal run whose answer never reached the chat          */
/* -------------------------------------------------------------------------- */

#[test]
fn a_finished_run_with_no_message_gets_one_on_recovery() {
    let (mut store, path) = open_store("h1-deliver");
    seed_conversation(&mut store, "conv-a");
    seed_task(&mut store, "t-a", "completed");
    seed_terminal_run(&mut store, "t-a", "run-a", "conv-a", "completed", None);
    seed_result(&mut store, "run-a", "t-a", "complete", "the model answered");

    // The window under test: finished run, no message.
    assert!(matches!(store.delivered_message("run-a"), Ok(None)));
    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);

    let message = store
        .delivered_message("run-a")
        .expect("read")
        .expect("the crash window was repaired");
    assert_eq!(message.content, "the model answered");
    assert_eq!(message.conversation_id, "conv-a");
    assert_eq!(message.agent_run_id.as_deref(), Some("run-a"));
    assert_eq!(
        message.role,
        crate::core_loop::conversation::MessageRole::Assistant
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_capped_answer_is_prefixed_when_recovered() {
    let (mut store, path) = open_store("h1-partial");
    seed_conversation(&mut store, "conv-b");
    seed_task(&mut store, "t-b", "completed");
    seed_terminal_run(&mut store, "t-b", "run-b", "conv-b", "completed", None);
    seed_result(&mut store, "run-b", "t-b", "partial", "truncated body");

    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);

    let message = store
        .delivered_message("run-b")
        .expect("read")
        .expect("delivered");
    assert!(
        message.content.contains("not complete"),
        "a partial result must say so: {}",
        message.content
    );
    assert!(message.content.ends_with("truncated body"));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_failed_run_delivers_the_stored_failure_code() {
    let (mut store, path) = open_store("h1-failed");
    seed_conversation(&mut store, "conv-c");
    seed_task(&mut store, "t-c", "failed");
    seed_terminal_run(
        &mut store,
        "t-c",
        "run-c",
        "conv-c",
        "failed",
        Some("agent.llm.provider_unavailable"),
    );

    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);

    let message = store
        .delivered_message("run-c")
        .expect("read")
        .expect("delivered");
    assert!(message.content.contains("could not finish"));
    assert!(message.content.contains("agent.llm.provider_unavailable"));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_cancelled_run_delivers_the_cancellation_notice() {
    let (mut store, path) = open_store("h1-cancelled");
    seed_conversation(&mut store, "conv-d");
    seed_task(&mut store, "t-d", "cancelled");
    seed_terminal_run(&mut store, "t-d", "run-d", "conv-d", "cancelled", None);

    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);

    let message = store
        .delivered_message("run-d")
        .expect("read")
        .expect("delivered");
    assert!(message.content.contains("cancelled"));

    let _ = std::fs::remove_file(&path);
}

/* -------------------------------------------------------------------------- */
/*  B. Idempotency: a second pass changes nothing                              */
/* -------------------------------------------------------------------------- */

#[test]
fn a_second_recovery_pass_writes_no_second_message() {
    let (mut store, path) = open_store("h1-idempotent");
    seed_conversation(&mut store, "conv-e");
    seed_task(&mut store, "t-e", "completed");
    seed_terminal_run(&mut store, "t-e", "run-e", "conv-e", "completed", None);
    seed_result(&mut store, "run-e", "t-e", "complete", "once");

    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);
    let first = message_count(&store, "conv-e");

    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 10_000);
    assert_eq!(
        message_count(&store, "conv-e"),
        first,
        "a repeated pass must not add a message"
    );
    assert_eq!(first, 1);

    let _ = std::fs::remove_file(&path);
}

/// A run that already delivered (the normal path) is skipped entirely.
#[test]
fn an_already_delivered_run_is_left_alone() {
    let (mut store, path) = open_store("h1-already");
    seed_conversation(&mut store, "conv-f");
    seed_task(&mut store, "t-f", "completed");
    seed_terminal_run(&mut store, "t-f", "run-f", "conv-f", "completed", None);
    seed_result(&mut store, "run-f", "t-f", "complete", "live path wrote this");

    // Pretend the live path already delivered it.
    let store_handle = Arc::new(RecordingStore::default());
    store
        .deliver_run_result(
            store_handle.as_ref(),
            &crate::core_loop::conversation::DeliveryDraft {
                message_id: "msg-run-run-f".to_owned(),
                conversation_id: "conv-f".to_owned(),
                agent_run_id: "run-f".to_owned(),
                content: "live path wrote this".to_owned(),
                artifacts: Vec::new(),
            },
        )
        .expect("live delivery");
    assert_eq!(
        message_count(&store, "conv-f"),
        1,
        "the live path wrote exactly one message"
    );

    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);
    assert_eq!(
        message_count(&store, "conv-f"),
        1,
        "recovery must not add a second message for a run that already delivered"
    );

    let _ = std::fs::remove_file(&path);
}

/* -------------------------------------------------------------------------- */
/*  C. Refusals: nothing is resurrected                                       */
/* -------------------------------------------------------------------------- */

/// A run never attached to a chat has nowhere to deliver into.
#[test]
fn an_unattached_run_is_skipped() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition, AttemptDirective,
    };
    use aether_agent::AgentRunStatus;

    let (mut store, path) = open_store("h1-unattached");
    seed_task(&mut store, "t-g", "cancelled");
    AgentRunProcessor
        .execute(
            &mut store,
            &AgentRunCommand::Create {
                agent_run_id: "run-g".to_owned(),
                task_id: "t-g".to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json:
                    r#"{"kind":"simulated","provider_id":"aether.core.test"}"#.to_owned(),
            },
        )
        .expect("create");
    for target in [
        AgentRunStatus::Planning,
        AgentRunStatus::Cancelled,
    ] {
        let revision = store
            .agent_run("run-g")
            .expect("read")
            .expect("exists")
            .revision;
        AgentRunProcessor
            .execute(
                &mut store,
                &AgentRunCommand::Transition(AgentRunTransition {
                    agent_run_id: "run-g".to_owned(),
                    expected_revision: revision,
                    target,
                    failure_code: None,
                    cancel_requested: target == AgentRunStatus::Cancelled,
                    now_ms: 3_000,
                    provenance_json:
                        r#"{"kind":"simulated","provider_id":"aether.core.test"}"#.to_owned(),
                    attempt: AttemptDirective::Preserve,
                    result_json: None,
                    recovery_state: None,
                }),
            )
            .expect("transition");
    }

    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);

    assert!(
        matches!(store.delivered_message("run-g"), Ok(None)),
        "a run with no conversation must not be delivered anywhere"
    );
    assert_eq!(message_count(&store, "conv-g"), 0);

    let _ = std::fs::remove_file(&path);
}

/// A conversation deleted between the crash and the pass stays deleted.
#[test]
fn a_deleted_conversation_is_not_resurrected() {
    let (mut store, path) = open_store("h1-deleted-conv");
    seed_conversation(&mut store, "conv-h");
    seed_task(&mut store, "t-h", "cancelled");
    seed_terminal_run(&mut store, "t-h", "run-h", "conv-h", "cancelled", None);
    // Detach the run, then delete the conversation. This is the state a real
    // conversation delete leaves for a run it no longer owns: the cascade clears
    // the binding before the row goes, and a hand-written DELETE has to issue the
    // two statements in the same order or the FK refuses it.
    store
        .with_write_transaction(|writable| {
            writable
                .execute_raw(
                    "UPDATE agent_runs
                        SET conversation_id = NULL, originating_message_id = NULL
                      WHERE agent_run_id = ?1",
                    rusqlite::params!["run-h"],
                )
                ?;
            writable
                .execute_raw(
                    "DELETE FROM conversations WHERE conversation_id = ?1",
                    rusqlite::params!["conv-h"],
                )
                ?;
            Ok(())
        })
        .expect("delete conversation");

    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);

    assert!(
        matches!(store.conversation("conv-h"), Ok(None)),
        "the conversation must stay gone"
    );
    assert_eq!(
        message_count(&store, "conv-h"),
        0,
        "no message may be written into the deleted conversation"
    );

    let _ = std::fs::remove_file(&path);
}

/* -------------------------------------------------------------------------- */
/*  D. Several runs on different conversations                                */
/* -------------------------------------------------------------------------- */

#[test]
fn each_run_delivers_into_its_own_conversation() {
    let (mut store, path) = open_store("h1-multi");
    seed_conversation(&mut store, "conv-i");
    seed_conversation(&mut store, "conv-j");
    seed_task(&mut store, "t-i", "completed");
    seed_task(&mut store, "t-j", "completed");
    seed_terminal_run(&mut store, "t-i", "run-i", "conv-i", "completed", None);
    seed_result(&mut store, "run-i", "t-i", "complete", "answer for i");
    seed_terminal_run(&mut store, "t-j", "run-j", "conv-j", "completed", None);
    seed_result(&mut store, "run-j", "t-j", "complete", "answer for j");

    let store_handle = Arc::new(RecordingStore::default());
    reconcile_undelivered_results_for_test(&mut store, store_handle.as_ref(), 9_000);

    let a = store
        .delivered_message("run-i")
        .expect("read")
        .expect("delivered");
    let b = store
        .delivered_message("run-j")
        .expect("read")
        .expect("delivered");
    assert_eq!(a.conversation_id, "conv-i");
    assert_eq!(a.content, "answer for i");
    assert_eq!(b.conversation_id, "conv-j");
    assert_eq!(b.content, "answer for j");

    let _ = std::fs::remove_file(&path);
}
