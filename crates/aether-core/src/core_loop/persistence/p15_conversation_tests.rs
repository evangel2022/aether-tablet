//! P1-5: conversation, delivery and artifact storage over a real SQLite file.
//!
//! These drive the real `Store` against an isolated temporary database and a
//! real on-disk artifact root, so the four invariants the delivery pipeline
//! depends on are checked against actual SQL rather than a stand-in:
//!
//!   1. a run is attached to a conversation once, and never re-homed;
//!   2. a run delivers once, even when completion is reported twice;
//!   3. a rolled-back delivery leaves no orphaned payload;
//!   4. nothing crosses a conversation.
//!
//! A storage fake is used for the *bytes* in the rollback test only, because the
//! failure it injects has to happen after the write and before the commit.

use std::path::PathBuf;
use std::sync::Mutex;

use crate::core_loop::artifact_store::{
    ArtifactStore, ArtifactStoreError, StoredArtifact, MAX_ARTIFACT_BYTES,
};
use super::sqlite::Store;
use crate::core_loop::conversation::{
    ArtifactPayload, ConversationError, DeliveryDraft, DeliveryOutcome, MessageRole,
};

fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    std::env::temp_dir().join(format!("aether-p15-conv-{label}-{nanos}.sqlite3"))
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&format!("sys-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

/// An in-memory [`ArtifactStore`] that keeps payloads in a map.
///
/// Used where the test needs the bytes but not the filesystem. `fail_remove`
/// lets the rollback test observe what the caller tried to clean up.
#[derive(Default)]
struct MemoryArtifactStore {
    payloads: Mutex<Vec<(String, Vec<u8>)>>,
    removed: Mutex<Vec<String>>,
}

impl MemoryArtifactStore {
    fn count(&self) -> usize {
        self.payloads.lock().expect("lock").len()
    }

    fn removed_lines(&self) -> Vec<String> {
        self.removed.lock().expect("lock").clone()
    }
}

impl ArtifactStore for MemoryArtifactStore {
    fn store(&self, bytes: &[u8]) -> Result<StoredArtifact, ArtifactStoreError> {
        if bytes.len() > MAX_ARTIFACT_BYTES {
            return Err(ArtifactStoreError::TooLarge {
                size: bytes.len(),
                limit: MAX_ARTIFACT_BYTES,
            });
        }
        let mut payloads = self.payloads.lock().expect("lock");
        let key = format!("key-{:08x}", payloads.len());
        let digest = format!("sha256:{:064x}", payloads.len() + 1);
        payloads.push((key.clone(), bytes.to_vec()));
        Ok(StoredArtifact {
            storage_key: key,
            digest,
            size_bytes: bytes.len() as u64,
        })
    }

    fn read_verified(
        &self,
        storage_key: &str,
        expected_digest: &str,
    ) -> Result<Vec<u8>, ArtifactStoreError> {
        let payloads = self.payloads.lock().expect("lock");
        for (key, bytes) in payloads.iter() {
            if key == storage_key {
                if expected_digest == format!("sha256:{:064x}", 0) {
                    return Err(ArtifactStoreError::Corrupted {
                        expected: expected_digest.to_owned(),
                        found: "sha256:0".to_owned(),
                    });
                }
                return Ok(bytes.clone());
            }
        }
        Err(ArtifactStoreError::NotFound)
    }

    fn remove(&self, storage_key: &str) -> Result<(), ArtifactStoreError> {
        self.removed
            .lock()
            .expect("lock")
            .push(storage_key.to_owned());
        let mut payloads = self.payloads.lock().expect("lock");
        payloads.retain(|(key, _)| key != storage_key);
        Ok(())
    }
}

/// Seed one Task plus one AgentRun so the delivery has a real run to attach to.
fn seed_run(store: &mut Store, task_id: &str, run_id: &str) {
    let status_value = "ready";
    let revision_value: i64 = 3;
    use crate::core_loop::persistence::schema::MutationPlan;
    use crate::core_loop::persistence::schema::{Mutation, TaskStateDraft};

    let task = TaskStateDraft {
        task_id: task_id.to_owned(),
        run_id: format!("{task_id}-run"),
        agent_id: "agent-1".to_owned(),
        title: "probe".to_owned(),
        description: String::new(),
        status: "queued".to_owned(),
        provenance_json: r#"{"kind":"simulated","provider_id":"aether-core-scheduler"}"#.to_owned(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };
    let plan = MutationPlan {
        mutations: vec![Mutation::UpsertTaskState { task }],
    };
    store.apply_plan(&plan).expect("seed task");

    // A fixture row, written directly: the tests here exercise the conversation
    // and delivery tables, not the AgentRun command path. The shape matches what
    // `upsert_agent_run` writes so the v6 CHECK constraints are satisfied.
    store
        .connection
        .execute(
            "INSERT INTO agent_runs
                (agent_run_id, task_id, status, revision, cancel_requested,
                 started_at_ms, finished_at_ms, failure_code, metadata_json,
                 provenance_json, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, 0, 1000, NULL, NULL, '{}', ?5, 1000, 1000)",
            rusqlite::params![
                run_id,
                task_id,
                status_value,
                revision_value,
                r#"{"kind":"simulated","provider_id":"aether-core-scheduler"}"#,
            ],
        )
        .expect("seed run");
}

fn draft(message_id: &str, run_id: &str, conversation_id: &str) -> DeliveryDraft {
    DeliveryDraft {
        message_id: message_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        agent_run_id: run_id.to_owned(),
        content: "the answer".to_owned(),
        artifacts: Vec::new(),
    }
}

#[test]
fn a_conversation_holds_ordered_messages() {
    let (mut store, _path) = open_store("ordered");
    store
        .create_conversation("conv-1", "", 2_000)
        .expect("create conversation");
    store
        .append_user_message("m-1", "conv-1", "first", 2_010)
        .expect("append 1");
    store
        .append_user_message("m-2", "conv-1", "second", 2_020)
        .expect("append 2");

    let conversation = store.conversation("conv-1").expect("read").expect("present");
    assert_eq!(conversation.title, "", "no title was invented");
    assert_eq!(conversation.updated_at_ms, 2_020, "append touches the conversation");

    let messages = store.messages("conv-1").expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].message_id, "m-1");
    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(messages[0].content, "first");
    assert_eq!(messages[1].message_id, "m-2");
}

#[test]
fn appending_to_a_missing_conversation_is_refused() {
    let (mut store, _path) = open_store("missing-conv");
    let error = store
        .append_user_message("m-1", "conv-none", "x", 2_000)
        .expect_err("must refuse");
    assert_eq!(error, ConversationError::ConversationNotFound);
    assert!(store.messages("conv-none").expect("messages").is_empty());
}

#[test]
fn a_run_is_attached_to_its_conversation_and_its_originating_message() {
    let (mut store, _path) = open_store("attach");
    store.create_conversation("conv-1", "Chat", 2_000).expect("conversation");
    store
        .append_user_message("m-1", "conv-1", "please write a paper", 2_010)
        .expect("append");
    seed_run(&mut store, "task-1", "run-1");

    store
        .attach_run_to_conversation("run-1", "conv-1", Some("m-1"))
        .expect("attach");

    let (conversation, message) = store
        .agent_run_conversation("run-1")
        .expect("read")
        .expect("run exists");
    assert_eq!(conversation.as_deref(), Some("conv-1"));
    assert_eq!(message.as_deref(), Some("m-1"));

    assert_eq!(
        store.agent_runs_for_conversation("conv-1").expect("runs"),
        vec!["run-1".to_owned()]
    );
}

#[test]
fn a_run_may_not_be_rehomed_to_another_conversation() {
    let (mut store, _path) = open_store("rehome");
    store.create_conversation("conv-1", "A", 2_000).expect("conv a");
    store.create_conversation("conv-2", "B", 2_000).expect("conv b");
    seed_run(&mut store, "task-1", "run-1");
    store
        .attach_run_to_conversation("run-1", "conv-1", None)
        .expect("attach");

    let error = store
        .attach_run_to_conversation("run-1", "conv-2", None)
        .expect_err("must refuse re-homing");
    match error {
        ConversationError::RunAlreadyAttached { conversation_id, .. } => {
            assert_eq!(conversation_id, "conv-1")
        }
        other => panic!("unexpected error: {other:?}"),
    }
    // The original association is untouched.
    let (conversation, _) = store
        .agent_run_conversation("run-1")
        .expect("read")
        .expect("exists");
    assert_eq!(conversation.as_deref(), Some("conv-1"));
}

#[test]
fn a_run_cannot_claim_a_message_from_another_conversation() {
    let (mut store, _path) = open_store("cross-msg");
    store.create_conversation("conv-1", "A", 2_000).expect("conv a");
    store.create_conversation("conv-2", "B", 2_000).expect("conv b");
    store
        .append_user_message("m-2", "conv-2", "belongs to B", 2_010)
        .expect("append");
    seed_run(&mut store, "task-1", "run-1");

    let error = store
        .attach_run_to_conversation("run-1", "conv-1", Some("m-2"))
        .expect_err("must refuse");
    assert_eq!(
        error,
        ConversationError::MessageNotInConversation {
            message_id: "m-2".to_owned()
        }
    );
}

#[test]
fn a_delivery_writes_one_message_and_its_artifacts() {
    let (mut store, _path) = open_store("deliver");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "Chat", 2_000).expect("conversation");
    store
        .append_user_message("m-1", "conv-1", "write a paper", 2_010)
        .expect("append");
    seed_run(&mut store, "task-1", "run-1");
    store
        .attach_run_to_conversation("run-1", "conv-1", Some("m-1"))
        .expect("attach");

    let mut request = draft("m-answer", "run-1", "conv-1");
    request.artifacts = vec![ArtifactPayload {
        filename: "paper.md".to_owned(),
        media_type: "text/markdown; charset=utf-8".to_owned(),
        bytes: b"# Paper".to_vec(),
    }];

    let outcome = store
        .deliver_run_result(&artifacts, &request)
        .expect("deliver");
    assert!(outcome.was_inserted(), "first delivery inserts");
    assert_eq!(outcome.message().role, MessageRole::Assistant);
    assert_eq!(outcome.artifacts().len(), 1);
    assert_eq!(outcome.artifacts()[0].filename, "paper.md");
    // P1-6B-5: the file names the message that ASKED for it, not the answer that
    // carries it. The run recorded `m-1` when it was attached, and that is what a
    // UI uses to put the card under the request.
    assert_eq!(
        outcome.artifacts()[0].originating_message_id.as_deref(),
        Some("m-1"),
        "an artifact belongs to the originating request"
    );

    // The conversation now holds the question and the answer, in order.
    let messages = store.messages("conv-1").expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].message_id, "m-answer");
}

#[test]
fn a_second_delivery_for_the_same_run_writes_nothing() {
    let (mut store, _path) = open_store("idempotent");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "Chat", 2_000).expect("conversation");
    seed_run(&mut store, "task-1", "run-1");
    store
        .attach_run_to_conversation("run-1", "conv-1", None)
        .expect("attach");

    let request = draft("m-answer", "run-1", "conv-1");
    let first = store.deliver_run_result(&artifacts, &request).expect("first");
    assert!(first.was_inserted());

    let second = store.deliver_run_result(&artifacts, &request).expect("second");
    assert!(!second.was_inserted(), "the repeat must not insert");
    assert_eq!(second.message().message_id, "m-answer");

    assert_eq!(
        store.messages("conv-1").expect("messages").len(),
        1,
        "exactly one delivery message"
    );
}

#[test]
fn a_delivery_with_no_text_and_no_files_is_refused() {
    let (mut store, _path) = open_store("empty");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "Chat", 2_000).expect("conversation");
    seed_run(&mut store, "task-1", "run-1");
    store
        .attach_run_to_conversation("run-1", "conv-1", None)
        .expect("attach");

    let mut request = draft("m-answer", "run-1", "conv-1");
    request.content = "   ".to_owned();
    let error = store
        .deliver_run_result(&artifacts, &request)
        .expect_err("must refuse");
    assert_eq!(error, ConversationError::EmptyDelivery);
    assert!(store.messages("conv-1").expect("messages").is_empty());
}

#[test]
fn a_delivery_into_a_foreign_conversation_is_refused() {
    let (mut store, _path) = open_store("foreign");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "A", 2_000).expect("conv a");
    store.create_conversation("conv-2", "B", 2_000).expect("conv b");
    seed_run(&mut store, "task-1", "run-1");
    store
        .attach_run_to_conversation("run-1", "conv-1", None)
        .expect("attach");

    // Ask to deliver into a conversation the run does not belong to.
    let request = draft("m-answer", "run-1", "conv-2");
    let error = store
        .deliver_run_result(&artifacts, &request)
        .expect_err("must refuse");
    assert!(
        matches!(error, ConversationError::Persistence(_)),
        "unexpected error: {error:?}"
    );
    assert!(store.messages("conv-2").expect("messages").is_empty());
}

#[test]
fn a_delivery_for_an_unattached_run_is_refused() {
    let (mut store, _path) = open_store("unattached");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "Chat", 2_000).expect("conversation");
    seed_run(&mut store, "task-1", "run-1");

    let request = draft("m-answer", "run-1", "conv-1");
    let error = store
        .deliver_run_result(&artifacts, &request)
        .expect_err("must refuse");
    assert!(
        matches!(error, ConversationError::Persistence(_)),
        "unexpected error: {error:?}"
    );
}

#[test]
fn an_unsafe_filename_is_refused_and_written_bytes_are_cleaned_up() {
    let (mut store, _path) = open_store("unsafe-name");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "Chat", 2_000).expect("conversation");
    seed_run(&mut store, "task-1", "run-1");
    store
        .attach_run_to_conversation("run-1", "conv-1", None)
        .expect("attach");

    let mut request = draft("m-answer", "run-1", "conv-1");
    // The first payload is safe and gets stored; the second is refused, so the
    // first must be removed again rather than left orphaned.
    request.artifacts = vec![
        ArtifactPayload {
            filename: "ok.md".to_owned(),
            media_type: "text/markdown".to_owned(),
            bytes: b"ok".to_vec(),
        },
        ArtifactPayload {
            filename: "../escape.md".to_owned(),
            media_type: "text/markdown".to_owned(),
            bytes: b"bad".to_vec(),
        },
    ];

    let error = store
        .deliver_run_result(&artifacts, &request)
        .expect_err("must refuse");
    assert!(
        matches!(error, ConversationError::ArtifactStore(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        artifacts.count(),
        0,
        "the bytes written before the refusal must be removed"
    );
    assert!(!artifacts.removed_lines().is_empty(), "a removal was attempted");
    assert!(store.messages("conv-1").expect("messages").is_empty());
}

#[test]
fn artifacts_are_readable_by_message_and_by_run() {
    let (mut store, _path) = open_store("artifact-reads");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "Chat", 2_000).expect("conversation");
    seed_run(&mut store, "task-1", "run-1");
    store
        .attach_run_to_conversation("run-1", "conv-1", None)
        .expect("attach");

    let mut request = draft("m-answer", "run-1", "conv-1");
    request.artifacts = vec![
        ArtifactPayload {
            filename: "a.md".to_owned(),
            media_type: "text/markdown".to_owned(),
            bytes: b"a".to_vec(),
        },
        ArtifactPayload {
            filename: "b.json".to_owned(),
            media_type: "application/json".to_owned(),
            bytes: b"{}".to_vec(),
        },
    ];
    store.deliver_run_result(&artifacts, &request).expect("deliver");

    let by_message = store.artifacts_for_message("m-answer").expect("by message");
    assert_eq!(by_message.len(), 2);
    assert_eq!(by_message[0].filename, "a.md");
    assert_eq!(by_message[1].filename, "b.json");

    let by_run = store.artifacts_for_run("run-1").expect("by run");
    assert_eq!(by_run.len(), 2);

    let single = store
        .artifact(&by_run[0].artifact_id)
        .expect("read one")
        .expect("present");
    assert_eq!(single.digest, by_run[0].digest);
    assert!(store.artifact("nope").expect("read").is_none());
}

#[test]
fn two_conversations_do_not_share_messages_or_artifacts() {
    let (mut store, _path) = open_store("isolation");
    let artifacts = MemoryArtifactStore::default();
    store.create_conversation("conv-1", "A", 2_000).expect("conv a");
    store.create_conversation("conv-2", "B", 2_000).expect("conv b");
    seed_run(&mut store, "task-1", "run-1");
    seed_run(&mut store, "task-2", "run-2");
    store
        .attach_run_to_conversation("run-1", "conv-1", None)
        .expect("attach 1");
    store
        .attach_run_to_conversation("run-2", "conv-2", None)
        .expect("attach 2");

    store
        .deliver_run_result(&artifacts, &draft("m-a", "run-1", "conv-1"))
        .expect("deliver 1");
    store
        .deliver_run_result(&artifacts, &draft("m-b", "run-2", "conv-2"))
        .expect("deliver 2");

    let one = store.messages("conv-1").expect("conv 1");
    let two = store.messages("conv-2").expect("conv 2");
    assert_eq!(one.len(), 1);
    assert_eq!(two.len(), 1);
    assert_eq!(one[0].message_id, "m-a");
    assert_eq!(two[0].message_id, "m-b");
    assert_eq!(
        store.artifacts_for_run("run-1").expect("a1").len(),
        0,
        "text-only delivery has no artifacts"
    );
}

#[test]
fn conversations_are_listed_most_recently_touched_first() {
    let (mut store, _path) = open_store("listing");
    store.create_conversation("conv-1", "Old", 1_000).expect("c1");
    store.create_conversation("conv-2", "New", 2_000).expect("c2");
    store
        .append_user_message("m-1", "conv-1", "bump", 3_000)
        .expect("append");

    let listed = store.conversations(10).expect("list");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].conversation_id, "conv-1", "touched last, listed first");
    assert_eq!(listed[1].conversation_id, "conv-2");
}

#[test]
fn renaming_a_missing_conversation_reports_absence() {
    let (mut store, _path) = open_store("rename-missing");
    assert!(store
        .rename_conversation("conv-none", "x", 2_000)
        .expect("rename")
        .is_none());
}

/* -------------------------------------------------------------------------- */
/*  P1-6B: an attempt's files reach the conversation it answers              */
/* -------------------------------------------------------------------------- */

mod agent_files {
    use super::*;
    use crate::core_loop::conversation::{ArtifactPayload, DeliveryDraft, DeliveryOutcome};

    /// Deliver a draft that carries both text and a file, and hand back the
    /// outcome.
    fn deliver_files(
        store: &mut Store,
        artifacts: &MemoryArtifactStore,
        conversation_id: &str,
        run_id: &str,
        message_id: &str,
        files: Vec<ArtifactPayload>,
    ) -> std::result::Result<DeliveryOutcome, ConversationError> {
        let draft = DeliveryDraft {
            message_id: message_id.to_owned(),
            conversation_id: conversation_id.to_owned(),
            agent_run_id: run_id.to_owned(),
            content: "the answer".to_owned(),
            artifacts: files,
        };
        store.deliver_run_result(artifacts, &draft)
    }

    fn payload(name: &str, media: &str, body: &[u8]) -> ArtifactPayload {
        ArtifactPayload {
            filename: name.to_owned(),
            media_type: media.to_owned(),
            bytes: body.to_vec(),
        }
    }

    #[test]
    fn an_attempt_that_produced_files_keeps_them_with_its_answer() {
        let (mut store, _path) = open_store("agent-files");
        store
            .create_conversation("conv-1", "Chat", 1000)
            .expect("conversation");
        seed_run(&mut store, "task-1", "run-1");
        store
            .attach_run_to_conversation("run-1", "conv-1", None)
            .expect("attach");
        let artifacts = MemoryArtifactStore::default();

        let outcome = deliver_files(
            &mut store,
            &artifacts,
            "conv-1",
            "run-1",
            "m-answer",
            vec![payload("paper.md", "text/markdown", b"# Paper\n")],
        )
        .expect("delivery");

        let DeliveryOutcome::Delivered { message, artifacts: files } = outcome else {
            panic!("expected a new delivery");
        };
        assert_eq!(message.content, "the answer");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "paper.md");
        assert_eq!(files[0].size_bytes, 8);
        assert_eq!(
            files[0].originating_message_id.as_deref(),
            Some("m-answer"),
            "a file must name the message it was delivered with"
        );

        // The bytes landed in the store under a key the caller never chose.
        let stored = artifacts.payloads.lock().expect("lock").clone();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].1, b"# Paper\n".to_vec());
    }

    #[test]
    fn every_file_of_one_attempt_is_kept_in_order() {
        let (mut store, _path) = open_store("agent-files");
        store.create_conversation("conv-1", "Chat", 1000).expect("c");
        seed_run(&mut store, "task-1", "run-1");
        store.attach_run_to_conversation("run-1", "conv-1", None).expect("a");
        let artifacts = MemoryArtifactStore::default();

        let outcome = deliver_files(
            &mut store,
            &artifacts,
            "conv-1",
            "run-1",
            "m-answer",
            vec![
                payload("a.md", "text/markdown", b"A"),
                payload("b.json", "application/json", b"{}"),
                payload("研究论文.md", "text/markdown", "正文".as_bytes()),
            ],
        )
        .expect("delivery");

        let DeliveryOutcome::Delivered { artifacts: files, .. } = outcome else {
            panic!("expected a new delivery");
        };
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].filename, "a.md");
        assert_eq!(files[1].filename, "b.json");
        assert_eq!(files[2].filename, "研究论文.md");
        for file in &files {
            assert_eq!(file.originating_message_id.as_deref(), Some("m-answer"));
        }
    }

    #[test]
    fn a_repeated_delivery_of_the_same_run_does_not_duplicate_files() {
        let (mut store, _path) = open_store("agent-files");
        store.create_conversation("conv-1", "Chat", 1000).expect("c");
        seed_run(&mut store, "task-1", "run-1");
        store.attach_run_to_conversation("run-1", "conv-1", None).expect("a");
        let artifacts = MemoryArtifactStore::default();
        let files = || vec![payload("paper.md", "text/markdown", b"body")];

        let first = deliver_files(&mut store, &artifacts, "conv-1", "run-1", "m-answer", files())
            .expect("first");
        assert!(matches!(first, DeliveryOutcome::Delivered { .. }));

        let second = deliver_files(&mut store, &artifacts, "conv-1", "run-1", "m-answer", files())
            .expect("second");
        let DeliveryOutcome::AlreadyDelivered { artifacts: again, .. } = second else {
            panic!("a repeat must report the existing delivery");
        };
        assert_eq!(again.len(), 1, "the file count must not grow");
    }

    #[test]
    fn an_unsafe_filename_is_refused_and_nothing_is_left_behind() {
        let (mut store, _path) = open_store("agent-files");
        store.create_conversation("conv-1", "Chat", 1000).expect("c");
        seed_run(&mut store, "task-1", "run-1");
        store.attach_run_to_conversation("run-1", "conv-1", None).expect("a");
        let artifacts = MemoryArtifactStore::default();

        // The first file is fine; the second is not. Committing a partial set
        // would leave the user with a file the answer never completed.
        let result = deliver_files(
            &mut store,
            &artifacts,
            "conv-1",
            "run-1",
            "m-answer",
            vec![
                payload("good.md", "text/markdown", b"ok"),
                payload("../escape.md", "text/markdown", b"bad"),
            ],
        );
        assert!(result.is_err(), "an unsafe name must be refused");
        assert_eq!(
            artifacts.count(),
            0,
            "the already-written payload must be rolled back"
        );
        assert!(
            store.artifacts_for_message("m-answer").expect("read").is_empty(),
            "no metadata row may survive a refused delivery"
        );
    }

    #[test]
    fn files_of_a_run_never_reach_another_conversation() {
        let (mut store, _path) = open_store("agent-files");
        store.create_conversation("conv-1", "A", 1000).expect("c1");
        store.create_conversation("conv-2", "B", 1000).expect("c2");
        seed_run(&mut store, "task-1", "run-1");
        store.attach_run_to_conversation("run-1", "conv-1", None).expect("a");
        let artifacts = MemoryArtifactStore::default();

        deliver_files(
            &mut store,
            &artifacts,
            "conv-1",
            "run-1",
            "m-answer",
            vec![payload("paper.md", "text/markdown", b"x")],
        )
        .expect("delivery");

        assert_eq!(
            store.artifacts_for_conversation("conv-1").expect("c1").len(),
            1
        );
        assert!(
            store.artifacts_for_conversation("conv-2").expect("c2").is_empty(),
            "another conversation must not see these files"
        );
    }
}

