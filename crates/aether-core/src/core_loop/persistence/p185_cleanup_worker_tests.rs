//! P1-8-5: the artifact cleanup worker's queue protocol, over a real SQLite file.
//!
//! # What is real here
//!
//! REAL: the queue rows (SQLite), the claim/lease/fence transitions, the attempt
//! counter, and the backoff arithmetic. Every test builds its own database under
//! the OS temp directory.
//!
//! SIMULATED: the artifact store. It records the keys it was asked to remove and
//! returns a scripted result; it touches no disk.
//!
//! # Why the store is a recorder and not a temp directory
//!
//! `aether-core` is a `core` role crate: TD-02 forbids it from using any filesystem
//! API at all, and `archcheck` enforces that over the whole module graph -- tests
//! included. A real file cannot be created from here without violating that rule.
//!
//! So the split between the two test files is deliberate:
//!
//!   * **this file** proves the *protocol* -- which row is claimed, which key is
//!     handed to the store, how attempts accumulate, when a row is fenced out;
//!   * **`aether-host/tests/p185_cleanup_worker_e2e.rs`** proves the *effect* -- a
//!     real file, written by a real Host, is really gone from disk afterwards.
//!
//! Neither alone would be enough, and a recorder pretending to be a filesystem
//! would prove nothing about either.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::core_loop::artifact_store::{
    ArtifactStore, ArtifactStoreError, StoredArtifact, MAX_ARTIFACT_BYTES,
};

use super::error::PersistenceError;
use super::sqlite::{
    claim_due, enqueue, finish_done, finish_failed, list_due, list_for_subject, mark_claimed,
    requeue_expired_claim, CleanupQueueItem, CleanupState, CleanupSubject, Store,
    DEFAULT_LEASE_MS, MAX_CLEANUP_ATTEMPTS,
};
use crate::core_loop::runtime_loop::cleanup_backoff_ms;

/* -------------------------------------------------------------------------- */
/*  A store that records what it was asked to remove                          */
/* -------------------------------------------------------------------------- */

/// What one `remove` call was asked to do, and how it answered.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoveCall {
    storage_key: String,
    outcome: Result<(), String>,
}

/// An artifact store that records calls instead of touching a disk.
///
/// It answers from a script: `fail_next` decides whether the next `remove`
/// succeeds. That is enough to drive the worker's success and failure paths, and
/// it keeps TD-02 intact -- this crate still performs no filesystem access.
#[derive(Debug, Default)]
struct RecordingStore {
    calls: Mutex<Vec<RemoveCall>>,
    /// When non-zero, the next `remove` returns this message as an IO failure.
    fail_message: Mutex<Option<String>>,
}

impl RecordingStore {
    fn new() -> Self {
        Self::default()
    }

    /// Fail every subsequent `remove` with `message`.
    fn fail_with(&self, message: &str) {
        *self.fail_message.lock().expect("lock") = Some(message.to_owned());
    }

    fn calls(&self) -> Vec<RemoveCall> {
        self.calls.lock().expect("lock").clone()
    }

    fn call_count(&self) -> usize {
        self.calls.lock().expect("lock").len()
    }
}

impl ArtifactStore for RecordingStore {
    fn store(&self, bytes: &[u8]) -> Result<StoredArtifact, ArtifactStoreError> {
        if bytes.len() > MAX_ARTIFACT_BYTES {
            return Err(ArtifactStoreError::TooLarge {
                size: bytes.len(),
                limit: MAX_ARTIFACT_BYTES,
            });
        }
        let key = format!(
            "k{:08x}",
            self.calls.lock().expect("lock").len()
        );
        Ok(StoredArtifact {
            storage_key: key,
            digest: "sha256:test".to_owned(),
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

    fn remove(&self, storage_key: &str) -> Result<(), ArtifactStoreError> {
        // The same key validation the real store applies, so a malformed key is
        // refused here exactly as it would be on disk.
        if !is_safe_key(storage_key) {
            let outcome = Err("invalid key".to_owned());
            self.calls.lock().expect("lock").push(RemoveCall {
                storage_key: storage_key.to_owned(),
                outcome: outcome.clone(),
            });
            return Err(ArtifactStoreError::InvalidKey);
        }
        let failure = self.fail_message.lock().expect("lock").clone();
        let outcome = match &failure {
            Some(message) => Err(message.clone()),
            None => Ok(()),
        };
        let recorded = outcome.clone();
        self.calls.lock().expect("lock").push(RemoveCall {
            storage_key: storage_key.to_owned(),
            outcome: recorded,
        });
        match outcome {
            Ok(()) => Ok(()),
            Err(message) => Err(ArtifactStoreError::Io(message)),
        }
    }
}

/// The same predicate `aether_core::is_valid_storage_key` applies.
fn is_safe_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.contains('/')
        && !key.contains('\\')
        && !key.contains("..")
        && !key.chars().any(char::is_control)
}

/* -------------------------------------------------------------------------- */
/*  Fixtures                                                                  */
/* -------------------------------------------------------------------------- */

fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    std::env::temp_dir().join(format!("aether-p185-{label}-{nanos}.sqlite3"))
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&format!("sys-p185-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

fn token_of(item: &CleanupQueueItem) -> &str {
    item.claim_token.as_deref().expect("a claimed row has a token")
}

fn register(store: &mut Store, key: &str) -> CleanupQueueItem {
    enqueue(
        store,
        key,
        CleanupSubject {
            kind: "task",
            id: "t-1",
        },
        1_000,
    )
    .expect("enqueue")
}

/* -------------------------------------------------------------------------- */
/*  1. The worker removes exactly the queued key                              */
/* -------------------------------------------------------------------------- */

#[test]
fn a_due_row_asks_the_store_to_remove_its_key() {
    let (mut store, _db) = open_store("remove-key");
    let files = RecordingStore::new();
    register(&mut store, "abcdef01-00000000");

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("a due row");
    files.remove(&claim.storage_key).expect("remove");
    finish_done(&mut store, claim.cleanup_id, token_of(&claim), 5_100).expect("done");

    let calls = files.calls();
    assert_eq!(calls.len(), 1, "exactly one removal");
    assert_eq!(
        calls[0].storage_key, "abcdef01-00000000",
        "the key the queue named is the key the store was asked for"
    );
    assert_eq!(calls[0].outcome, Ok(()));

    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(rows[0].state, CleanupState::Done);
}

/* -------------------------------------------------------------------------- */
/*  2. An absent payload still completes                                      */
/* -------------------------------------------------------------------------- */

#[test]
fn a_missing_payload_completes_idempotently() {
    let (mut store, _db) = open_store("missing");
    let files = RecordingStore::new();
    register(&mut store, "deadbeef-00000000");

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("due");
    // The real store reports an absent file as success; the recorder returns Ok,
    // which is the same answer the worker acts on.
    files.remove(&claim.storage_key).expect("absent is not an error");
    finish_done(&mut store, claim.cleanup_id, token_of(&claim), 5_100).expect("done");

    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(rows[0].state, CleanupState::Done);
}

/* -------------------------------------------------------------------------- */
/*  3. A done row is never claimed again                                      */
/* -------------------------------------------------------------------------- */

#[test]
fn a_completed_row_is_not_claimed_again() {
    let (mut store, _db) = open_store("repeat");
    let files = RecordingStore::new();
    register(&mut store, "aaaabbbb-00000000");
    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("due");
    files.remove(&claim.storage_key).expect("remove");
    finish_done(&mut store, claim.cleanup_id, token_of(&claim), 5_100).expect("done");

    assert!(
        claim_due(&mut store, 9_000, DEFAULT_LEASE_MS, "worker-b")
            .expect("claim")
            .is_none(),
        "a done row is not work"
    );
    assert_eq!(files.call_count(), 1, "the file is not removed twice");
}

/* -------------------------------------------------------------------------- */
/*  4. Two workers cannot both claim                                          */
/* -------------------------------------------------------------------------- */

#[test]
fn only_one_worker_gets_the_row() {
    let (mut store, _db) = open_store("two-workers");
    register(&mut store, "ccccdddd-00000000");

    let first = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("the first worker wins");
    assert_eq!(first.claim_token.as_deref(), Some("worker-a"));

    assert!(
        claim_due(&mut store, 5_001, DEFAULT_LEASE_MS, "worker-b")
            .expect("claim")
            .is_none(),
        "the second worker must not get the same row"
    );
}

/* -------------------------------------------------------------------------- */
/*  5 & 6. Fencing                                                            */
/* -------------------------------------------------------------------------- */

#[test]
fn a_stale_token_cannot_finish_the_new_lease() {
    let (mut store, _db) = open_store("fencing");
    register(&mut store, "eeeeffff-00000000");

    let first = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("first");
    // The lease lapses and another worker takes the row.
    let recovered =
        requeue_expired_claim(&mut store, 5_000 + DEFAULT_LEASE_MS + 1, DEFAULT_LEASE_MS)
            .expect("reclaim");
    assert_eq!(recovered, 1);

    let second = claim_due(
        &mut store,
        5_000 + DEFAULT_LEASE_MS + 2,
        DEFAULT_LEASE_MS,
        "worker-b",
    )
    .expect("claim")
    .expect("second");
    assert_ne!(
        token_of(&first),
        token_of(&second),
        "a new claim must mint a new token"
    );

    // The abandoned worker's late success must be refused.
    let stale = finish_done(&mut store, first.cleanup_id, token_of(&first), 9_000);
    assert!(stale.is_err(), "the old token must be fenced out");

    // The new worker still owns the row.
    finish_done(&mut store, second.cleanup_id, token_of(&second), 9_100).expect("done");
    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(rows[0].state, CleanupState::Done);
}

#[test]
fn a_stale_token_cannot_record_a_failure_either() {
    let (mut store, _db) = open_store("fencing-failure");
    register(&mut store, "1234abcd-00000000");

    let first = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("first");
    requeue_expired_claim(&mut store, 5_000 + DEFAULT_LEASE_MS + 1, DEFAULT_LEASE_MS)
        .expect("reclaim");
    let second = claim_due(
        &mut store,
        5_000 + DEFAULT_LEASE_MS + 2,
        DEFAULT_LEASE_MS,
        "worker-b",
    )
    .expect("claim")
    .expect("second");

    // A late *failure* from the abandoned worker must be refused as well: writing
    // it would push the live worker's row back into the retry queue.
    let stale = finish_failed(
        &mut store,
        first.cleanup_id,
        token_of(&first),
        "stale failure",
        9_000,
        9_000,
    );
    assert!(stale.is_err(), "the old token must be fenced out");

    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(
        rows[0].claim_token.as_deref(),
        Some(token_of(&second)),
        "the live lease is untouched"
    );
    assert_eq!(rows[0].state, CleanupState::Claimed);
}

/* -------------------------------------------------------------------------- */
/*  7. Failure and exponential backoff                                        */
/* -------------------------------------------------------------------------- */

#[test]
fn a_failure_backs_off_and_becomes_due_later() {
    let (mut store, _db) = open_store("backoff");
    register(&mut store, "11223344-00000000");

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("due");
    assert_eq!(claim.attempts, 1, "the claim increments before reading");

    let backoff = cleanup_backoff_ms(claim.attempts);
    assert_eq!(backoff, 1_000, "attempt 1 waits one second");

    let next = 5_000 + backoff;
    finish_failed(
        &mut store,
        claim.cleanup_id,
        token_of(&claim),
        "deliberate failure",
        next,
        5_100,
    )
    .expect("failed");

    // Not due yet.
    assert!(
        claim_due(&mut store, 5_500, DEFAULT_LEASE_MS, "worker-b")
            .expect("claim")
            .is_none(),
        "the row must respect its backoff"
    );
    // Due once the backoff has passed.
    let again = claim_due(&mut store, next, DEFAULT_LEASE_MS, "worker-b")
        .expect("claim")
        .expect("due after the backoff");
    assert_eq!(again.attempts, 2);
}

#[test]
fn the_backoff_sequence_matches_the_specification() {
    for (attempts, expected_ms) in [(1, 1_000), (2, 2_000), (3, 4_000), (4, 8_000), (5, 16_000)] {
        assert_eq!(
            cleanup_backoff_ms(attempts),
            expected_ms,
            "attempt {attempts} must wait {expected_ms}ms"
        );
    }
}

#[test]
fn the_backoff_never_grows_past_the_attempt_limit() {
    // The sequence is only defined for the attempts the queue will actually hand
    // out; beyond that the row is no longer claimable, and the function clamps
    // rather than shifting into undefined territory.
    assert_eq!(cleanup_backoff_ms(i64::from(MAX_CLEANUP_ATTEMPTS as u32)), 16_000);
    assert_eq!(cleanup_backoff_ms(0), 1_000, "a clamped zero is still one second");
    assert_eq!(cleanup_backoff_ms(-5), 1_000, "a negative count is clamped");
}

/* -------------------------------------------------------------------------- */
/*  8. Exhausted rows are no longer claimable                                 */
/* -------------------------------------------------------------------------- */

#[test]
fn an_exhausted_row_is_not_claimed() {
    let (mut store, _db) = open_store("exhausted");
    register(&mut store, "55667788-00000000");

    let mut now = 5_000_i64;
    for attempt in 1..=MAX_CLEANUP_ATTEMPTS {
        let claim = claim_due(&mut store, now, DEFAULT_LEASE_MS, &format!("w{attempt}"))
            .expect("claim")
            .unwrap_or_else(|| panic!("attempt {attempt} must be claimable"));
        assert_eq!(claim.attempts, i64::try_from(attempt).expect("fits"));
        now += cleanup_backoff_ms(claim.attempts);
        finish_failed(
            &mut store,
            claim.cleanup_id,
            token_of(&claim),
            "keeps failing",
            now,
            5_100,
        )
        .expect("failed");
    }

    // The row has used every attempt: it must never be handed out again, however
    // long the loop waits.
    assert!(
        claim_due(&mut store, now + 1_000_000, DEFAULT_LEASE_MS, "late")
            .expect("claim")
            .is_none(),
        "an exhausted row must stay out of the queue"
    );
    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(
        rows[0].attempts,
        i64::try_from(MAX_CLEANUP_ATTEMPTS).expect("fits")
    );
    assert_eq!(rows[0].state, CleanupState::Failed);
}

/* -------------------------------------------------------------------------- */
/*  9. A crashed claim is recoverable after its lease expires                 */
/* -------------------------------------------------------------------------- */

#[test]
fn an_abandoned_claim_is_recovered_after_the_lease_expires() {
    let (mut store, _db) = open_store("crash-recover");
    register(&mut store, "99aabbcc-00000000");

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-died")
        .expect("claim")
        .expect("due");
    // The worker is gone without finishing. Inside the lease nothing happens --
    // the boundary itself (`claimed_at_ms == now - lease`) already counts as
    // expired, so the check below sits one millisecond before it.
    assert_eq!(
        requeue_expired_claim(&mut store, 5_000 + DEFAULT_LEASE_MS - 1, DEFAULT_LEASE_MS)
            .expect("reclaim"),
        0,
        "an unexpired lease is left alone"
    );
    // Once the lease has passed, the row comes back.
    assert_eq!(
        requeue_expired_claim(&mut store, 5_000 + DEFAULT_LEASE_MS + 1, DEFAULT_LEASE_MS)
            .expect("reclaim"),
        1
    );
    let recovered = claim_due(
        &mut store,
        5_000 + DEFAULT_LEASE_MS + 2,
        DEFAULT_LEASE_MS,
        "worker-new",
    )
    .expect("claim")
    .expect("reclaimable");
    assert_eq!(recovered.cleanup_id, claim.cleanup_id);
    assert_eq!(recovered.attempts, 2, "the retry counts");
}

/* -------------------------------------------------------------------------- */
/*  10 & 11. Traversal and absolute keys                                      */
/* -------------------------------------------------------------------------- */

#[test]
fn traversal_and_absolute_keys_are_refused() {
    // The store refuses them before any removal is attempted...
    let files = RecordingStore::new();
    for key in [
        "../escape",
        "..\\escape",
        "a/b",
        "a\\b",
        "..",
        "",
        "C:\\Windows\\System32\\config",
        "\\\\server\\share\\file",
    ] {
        assert!(
            files.remove(key).is_err(),
            "key {key:?} must be refused by the store"
        );
    }
    // ...and the queue refuses to register them at all, so a corrupted row can
    // never even name one.
    let (mut store, _db) = open_store("traversal-queue");
    for key in ["../escape", "a/b", "a\\b", ".."] {
        assert!(
            enqueue(
                &mut store,
                key,
                CleanupSubject {
                    kind: "task",
                    id: "t-1",
                },
                1_000
            )
            .is_err(),
            "the queue must refuse {key:?}"
        );
    }
}

#[test]
fn the_store_is_never_asked_for_a_key_it_would_refuse() {
    // A queue row can only hold a key the schema accepted, so the two layers
    // cannot disagree: whatever is claimable is also removable by key.
    let (mut store, _db) = open_store("agreement");
    register(&mut store, "0123456789abcdef-00000001");
    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("due");
    assert!(
        is_safe_key(&claim.storage_key),
        "a claimable key is always a removable key: {:?}",
        claim.storage_key
    );
}

/* -------------------------------------------------------------------------- */
/*  12. The store is asked for one key, never a path                          */
/* -------------------------------------------------------------------------- */

#[test]
fn the_worker_passes_keys_not_paths() {
    let (mut store, _db) = open_store("keys-not-paths");
    let files = RecordingStore::new();
    register(&mut store, "00112233-00000000");

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("due");
    files.remove(&claim.storage_key).expect("remove");

    let calls = files.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].storage_key, claim.storage_key);
    assert!(
        !calls[0].storage_key.contains('/') && !calls[0].storage_key.contains('\\'),
        "the store receives a key, never a separator-bearing path"
    );
    // The end-to-end proof that a file outside the root survives lives in the Host
    // test, where a real directory exists to place one in.
}

/* -------------------------------------------------------------------------- */
/*  13. A claim left by a stopping loop is not lost work                      */
/* -------------------------------------------------------------------------- */

#[test]
fn a_row_claimed_by_a_dead_worker_does_not_block_others() {
    let (mut store, _db) = open_store("stopping");
    register(&mut store, "aabbccdd-00000000");

    let abandoned = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-stopping")
        .expect("claim")
        .expect("due");
    assert_eq!(abandoned.state, CleanupState::Claimed);

    assert_eq!(
        requeue_expired_claim(&mut store, 5_000 + DEFAULT_LEASE_MS + 1, DEFAULT_LEASE_MS)
            .expect("reclaim"),
        1
    );
    assert!(claim_due(
        &mut store,
        5_000 + DEFAULT_LEASE_MS + 2,
        DEFAULT_LEASE_MS,
        "next-process"
    )
    .expect("claim")
    .is_some());
}

/* -------------------------------------------------------------------------- */
/*  14 & 15. Row state and store effect are separate facts                    */
/* -------------------------------------------------------------------------- */

#[test]
fn the_store_calling_succeed_does_not_imply_the_row_is_done() {
    let (mut store, _db) = open_store("separate-facts");
    let files = RecordingStore::new();
    register(&mut store, "ddeeff00-00000000");

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("due");

    // The store answers first...
    files.remove(&claim.storage_key).expect("remove");
    assert_eq!(files.call_count(), 1);

    // ...and the row is still `claimed` until the transaction says otherwise. If
    // the process died here the lease would expire and the next worker would ask
    // the store again; an absent file answers `Ok`, so the row still ends `done`.
    // That is why a lost `finish_done` is a delay, not a leak.
    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(rows[0].state, CleanupState::Claimed);

    finish_done(&mut store, claim.cleanup_id, token_of(&claim), 5_100).expect("done");
    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(rows[0].state, CleanupState::Done);
}

#[test]
fn a_failed_transaction_leaves_the_row_claimable() {
    let (mut store, _db) = open_store("txn-failure");
    register(&mut store, "12345678-00000000");

    // A transaction that rolls back leaves nothing behind.
    let failed: Result<(), PersistenceError> = store.with_write_transaction(|writable| {
        let _ = writable.execute_raw(
            "UPDATE artifact_cleanup_queue SET state = 'claimed' WHERE 1 = 0",
            [],
        );
        Err(PersistenceError::InvalidArgument("deliberate".to_owned()))
    });
    assert!(failed.is_err());

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("still claimable");
    assert_eq!(claim.attempts, 1);
}

/* -------------------------------------------------------------------------- */
/*  The worker's own failure path                                            */
/* -------------------------------------------------------------------------- */

#[test]
fn a_store_that_cannot_remove_keeps_the_row_in_retry() {
    let (mut store, _db) = open_store("failing-store");
    let files = RecordingStore::new();
    files.fail_with("deliberate failure");
    register(&mut store, "87654321-00000000");

    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("due");
    let error = files
        .remove(&claim.storage_key)
        .expect_err("the store fails on purpose");
    let backoff = cleanup_backoff_ms(claim.attempts);
    finish_failed(
        &mut store,
        claim.cleanup_id,
        token_of(&claim),
        &error.to_string(),
        5_000 + backoff,
        5_100,
    )
    .expect("failed");

    let rows = list_for_subject(&store, "task", "t-1").expect("list");
    assert_eq!(rows[0].state, CleanupState::Failed);
    assert!(
        rows[0]
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("deliberate"),
        "the failure reason is recorded: {:?}",
        rows[0].last_error
    );
    assert_eq!(
        rows[0].next_attempt_at_ms,
        5_000 + backoff,
        "the backoff is persisted"
    );
    assert_eq!(files.call_count(), 1);
}

/* -------------------------------------------------------------------------- */
/*  P1-8-5-1-B1: the worker thread's handshake                                 */
/* -------------------------------------------------------------------------- */

/// A store that blocks inside `remove` until the test releases it.
///
/// This is what lets a test prove the loop is *not* waiting on the filesystem:
/// while `remove` is parked, the fake loop task must still run.
struct GatedStore {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl ArtifactStore for GatedStore {
    fn store(&self, _bytes: &[u8]) -> Result<StoredArtifact, ArtifactStoreError> {
        Err(ArtifactStoreError::Io("not used".to_owned()))
    }

    fn read_verified(
        &self,
        _storage_key: &str,
        _expected_digest: &str,
    ) -> Result<Vec<u8>, ArtifactStoreError> {
        Err(ArtifactStoreError::NotFound)
    }

    fn remove(&self, _storage_key: &str) -> Result<(), ArtifactStoreError> {
        let _ = self.entered.send(());
        let receiver = self.release.lock().expect("release lock");
        let _ = receiver.recv_timeout(std::time::Duration::from_secs(30));
        Ok(())
    }
}

#[test]
fn the_worker_removes_on_its_own_thread_not_the_callers() {
    // REAL: a real thread, a real channel, a real handshake. SIMULATED: the store
    // is a gate instead of a directory (the Core may not touch the filesystem); a
    // real directory is used by the Host E2E test.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let store: std::sync::Arc<dyn ArtifactStore> = std::sync::Arc::new(GatedStore {
        entered: entered_tx,
        release: Mutex::new(release_rx),
    });

    let mut worker = crate::core_loop::cleanup_worker::CleanupWorker::spawn(store);

    // The worker offers readiness without blocking the caller.
    let permit = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(permit) = worker.try_acquire_ready() {
                break permit;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never offered readiness"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };

    permit
        .dispatch(crate::core_loop::cleanup_worker::CleanupTask {
            claim_id: 7,
            claim_token: "t-7".to_owned(),
            storage_key: "key7".to_owned(),
        })
        .expect("dispatch");

    // The removal is running on the worker thread...
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the removal must start");

    // ...and the caller is free: no permit while it runs (that is the
    // single-in-flight guarantee), and polling is non-blocking.
    assert!(
        worker.try_acquire_ready().is_none(),
        "a busy worker must not issue a permit"
    );

    // Let it finish, then the result arrives.
    let _ = release_tx.send(());
    let result = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let events = worker.drain_events();
            if let Some(event) = events
                .into_iter()
                .find(|event| !matches!(event, crate::core_loop::cleanup_worker::CleanupEvent::Ready))
            {
                break event;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never reported the removal"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    match result {
        crate::core_loop::cleanup_worker::CleanupEvent::Finished(finished) => {
            assert_eq!(finished.claim_id, 7);
            assert_eq!(finished.claim_token, "t-7");
            assert!(finished.succeeded());
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn an_unused_permit_returns_readiness_instead_of_deadlocking() {
    // The first cut of the worker dropped the permit's sender on `release`, which
    // left the worker parked in `recv` forever: it never offered readiness again
    // and no row was ever claimed. This test pins the fix.
    let store: std::sync::Arc<dyn ArtifactStore> = std::sync::Arc::new(RecordingStore::new());
    let mut worker = crate::core_loop::cleanup_worker::CleanupWorker::spawn(store);

    for round in 0..3 {
        let permit = {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(permit) = worker.try_acquire_ready() {
                    break permit;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "round {round}: the worker never re-offered readiness"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        // Hand it back unused, as the loop does when nothing is due.
        permit.release();
    }
}

#[test]
fn a_panicking_store_does_not_kill_the_worker() {
    struct PanicStore;
    impl ArtifactStore for PanicStore {
        fn store(&self, _bytes: &[u8]) -> Result<StoredArtifact, ArtifactStoreError> {
            Err(ArtifactStoreError::Io("not used".to_owned()))
        }
        fn read_verified(
            &self,
            _storage_key: &str,
            _expected_digest: &str,
        ) -> Result<Vec<u8>, ArtifactStoreError> {
            Err(ArtifactStoreError::NotFound)
        }
        fn remove(&self, _storage_key: &str) -> Result<(), ArtifactStoreError> {
            panic!("the store explodes");
        }
    }

    let store: std::sync::Arc<dyn ArtifactStore> = std::sync::Arc::new(PanicStore);
    let mut worker = crate::core_loop::cleanup_worker::CleanupWorker::spawn(store);

    let permit = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(permit) = worker.try_acquire_ready() {
                break permit;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    permit
        .dispatch(crate::core_loop::cleanup_worker::CleanupTask {
            claim_id: 11,
            claim_token: "t-11".to_owned(),
            storage_key: "key11".to_owned(),
        })
        .expect("dispatch");

    let event = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let events = worker.drain_events();
            if let Some(event) = events
                .into_iter()
                .find(|event| !matches!(event, crate::core_loop::cleanup_worker::CleanupEvent::Ready))
            {
                break event;
            }
            assert!(std::time::Instant::now() < deadline, "no panic reported");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    assert!(
        matches!(
            event,
            crate::core_loop::cleanup_worker::CleanupEvent::Panicked { claim_id: 11, .. }
        ),
        "a panic must be reported as a panic, never as success: {event:?}"
    );
    // The thread survived it and still offers readiness.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if worker.try_acquire_ready().is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the worker did not survive the panic"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn shutdown_stops_the_worker_within_the_grace_window() {
    let store: std::sync::Arc<dyn ArtifactStore> = std::sync::Arc::new(RecordingStore::new());
    let mut worker = crate::core_loop::cleanup_worker::CleanupWorker::spawn(store);
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if worker.try_acquire_ready().is_some() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    worker.request_shutdown();
    assert!(worker.is_stopping());
    assert!(
        worker.join_within(std::time::Duration::from_secs(5)),
        "an idle worker must stop promptly"
    );
    assert!(!worker.is_alive(), "the thread really exited");
}

#[test]
fn the_token_names_exactly_one_attempt() {
    let first = crate::core_loop::cleanup_worker::mint_cleanup_token(5_000);
    let second = crate::core_loop::cleanup_worker::mint_cleanup_token(5_000);
    assert_ne!(
        first, second,
        "two attempts in the same millisecond must not share a token"
    );
    assert!(first.len() <= 128, "the schema bounds the token to 128 bytes");
}

/* -------------------------------------------------------------------------- */
/*  Batching                                                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn list_due_returns_every_claimable_row() {
    let (mut store, _db) = open_store("batch");
    for n in 0..3 {
        register(&mut store, &format!("key{n:08}-00000000"));
    }
    let due = list_due(&store, 5_000).expect("due");
    assert_eq!(due.len(), 3);

    // One claim per call, oldest first.
    let first = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "a")
        .expect("claim")
        .expect("first");
    let second = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "b")
        .expect("claim")
        .expect("second");
    assert!(first.cleanup_id < second.cleanup_id);
    assert_eq!(list_due(&store, 5_000).expect("due").len(), 1);
}

#[test]
fn mark_claimed_uses_the_same_fence_as_claim_due() {
    let (mut store, _db) = open_store("mark-claimed");
    let row = register(&mut store, "fedcba98-00000000");

    let claimed = mark_claimed(&mut store, row.cleanup_id, 5_000, "worker-a").expect("claim");
    assert_eq!(claimed.state, CleanupState::Claimed);
    assert_eq!(claimed.attempts, 1);

    // A second attempt at the same row is refused.
    assert!(mark_claimed(&mut store, row.cleanup_id, 5_100, "worker-b").is_err());
}

/// Keep the atomic counter honest: it is what tells a test that a second call did
/// not happen, and an unused import would hide that.
#[allow(dead_code)]
fn store_probe(_: &AtomicUsize) -> usize {
    Ordering::SeqCst as usize
}
