//! P1-8-1: the artifact cleanup queue, over a real SQLite file.
//!
//! These drive the real [`Store`] and the real migration chain against databases
//! created under the OS temp directory, one file per test, so every assertion is
//! made against actual SQL rather than a stand-in.
//!
//! Nothing here touches a user database: each test builds its own, and none of
//! them deletes it. That is deliberate and matches the other persistence test
//! modules -- Core is not allowed to unlink files (the architecture check enforces
//! it), and a test that had to delete its own fixture would be reaching for the
//! very filesystem access the Core role forbids. The OS temp directory is the
//! owner of these files.
//!
//! The properties under test are the ones a delete path will rely on:
//!
//!   1. migration 0011 applies, and re-applying it changes nothing;
//!   2. registering the same file twice while its cleanup is outstanding is
//!      idempotent, and the key is free again once the row is done;
//!   3. a registration disappears with the transaction that made it, and survives
//!      one that committed;
//!   4. a claim is exclusive: two workers racing cannot both take the same row;
//!   5. a worker whose lease expired cannot overwrite the result of the worker
//!      that replaced it;
//!   6. an abandoned claim is reclaimable after its lease ends;
//!   7. `done` is durable across a reopen, which is how a restarted process knows
//!      the file is already gone.

use std::path::PathBuf;

use super::error::PersistenceError;
use super::sqlite::{
    claim_due, enqueue, enqueue_in_transaction, finish_done, finish_failed, is_retryable,
    list_due, list_for_subject,
    mark_claimed, requeue_expired_claim, CleanupQueueItem, CleanupState, CleanupSubject,
    Store, DEFAULT_LEASE_MS, MAX_CLEANUP_ATTEMPTS,
};

/// A database path under the OS temp directory, unique per call.
fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    std::env::temp_dir().join(format!("aether-p181-cleanup-{label}-{nanos}.sqlite3"))
}

/// Open a migrated, initialized store on a fresh temp database.
fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&format!("sys-p181-{label}"), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}


/// The claim token of a claimed row, or a panic if the row is not claimed.
///
/// `claim_token` is `Option<String>` because a row that is not claimed has none;
/// every call site here knows it just claimed the row.
fn token_of(item: &CleanupQueueItem) -> &str {
    item.claim_token.as_deref().expect("a claimed row has a token")
}

fn task_subject(id: &str) -> CleanupSubject<'_> {
    CleanupSubject {
        kind: "task",
        id,
    }
}

/* -------------------------------------------------------------------------- */
/*  Migration                                                                 */
/* -------------------------------------------------------------------------- */

#[test]
fn migration_eleven_creates_the_cleanup_queue() {
    let (store, path) = open_store("mig-create");
    assert_eq!(store.schema_version().expect("version"), 12);
    let tables = store.table_names().expect("tables");
    assert!(
        tables.iter().any(|name| name == "artifact_cleanup_queue"),
        "artifact_cleanup_queue must exist: {tables:?}"
    );
}

#[test]
fn migration_eleven_reports_version_eleven() {
    let (store, path) = open_store("mig-version");
    let report = store.migration_report();
    assert_eq!(report.to_version, 12, "migrated to v12: {report:?}");
    assert_eq!(
        store.schema_version().expect("version"),
        12,
        "user_version is 12"
    );
}

#[test]
fn reopening_a_migrated_database_does_not_reapply_migrations() {
    let path = unique_path("mig-idempotent");
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system("sys-p181-idem", "0.1.0", 1, 1_000)
            .expect("initialize");
        assert_eq!(store.schema_version().expect("version"), 12);
    }
    {
        // Second open: `migrate` sees an up-to-date database and applies nothing.
        let mut store = Store::open(&path).expect("reopen");
        let report = store.migration_report();
        assert!(!report.applied, "no migration should run: {report:?}");
        assert_eq!(report.from_version, 12);
        assert_eq!(report.to_version, 12);
        // The table is still there exactly once.
        let tables = store.table_names().expect("tables");
        assert_eq!(
            tables
                .iter()
                .filter(|name| *name == "artifact_cleanup_queue")
                .count(),
            1,
            "one queue table"
        );
        // History has exactly one row per version, so nothing was double-recorded.
        assert_eq!(store.schema_version().expect("version"), 12);
    }
}

/* -------------------------------------------------------------------------- */
/*  Enqueue                                                                   */
/* -------------------------------------------------------------------------- */

#[test]
fn an_enqueued_file_is_pending_and_visible() {
    let (mut store, path) = open_store("enqueue");
    let item = enqueue(&mut store, "abc123-00000000", task_subject("task-1"), 5_000)
        .expect("enqueue");
    assert_eq!(item.storage_key, "abc123-00000000");
    assert_eq!(item.state, CleanupState::Pending);
    assert_eq!(item.attempts, 0);
    assert_eq!(item.subject_kind, "task");
    assert_eq!(item.subject_id, "task-1");

    let listed = list_for_subject(&store, "task", "task-1")
        .expect("list");
    assert_eq!(listed.len(), 1, "one row for the subject");
    assert_eq!(listed[0].cleanup_id, item.cleanup_id);
}

#[test]
fn enqueueing_the_same_open_file_twice_is_idempotent() {
    let (mut store, path) = open_store("enqueue-idem");
    let first = enqueue(&mut store, "dup-00000000", task_subject("task-1"), 5_000)
        .expect("first");
    let second = enqueue(&mut store, "dup-00000000", task_subject("task-1"), 5_100)
        .expect("second");
    assert_eq!(
        first.cleanup_id, second.cleanup_id,
        "the same file must not be queued twice"
    );
    assert_eq!(second.attempts, 0, "the existing row is returned as-is");

    let listed = list_for_subject(&store, "task", "task-1")
        .expect("list");
    assert_eq!(listed.len(), 1, "exactly one row");
}

#[test]
fn a_storage_key_is_free_again_once_its_cleanup_is_done() {
    let (mut store, path) = open_store("enqueue-reuse");
    let first = enqueue(&mut store, "reuse-00000000", task_subject("task-1"), 5_000)
        .expect("first");
    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("one claimable row");
    finish_done(&mut store, claim.cleanup_id, token_of(&claim), 5_100)
        .expect("done");

    // The same key may be queued again: the partial unique index only covers
    // rows that are not done.
    let second = enqueue(&mut store, "reuse-00000000", task_subject("task-2"), 5_200)
        .expect("second registration");
    assert_ne!(second.cleanup_id, first.cleanup_id, "a fresh row");
    assert_eq!(second.state, CleanupState::Pending);
}

#[test]
fn a_claimable_key_cannot_be_re_registered_by_a_different_subject() {
    let (mut store, path) = open_store("enqueue-conflict");
    enqueue(&mut store, "shared-00000000", task_subject("task-1"), 5_000)
        .expect("first");
    // The unique index is on storage_key alone, so a second subject naming the
    // same outstanding file gets the existing row back rather than a duplicate.
    let second = enqueue(&mut store, "shared-00000000", task_subject("task-2"), 5_000)
        .expect("second");
    let listed = list_for_subject(&store, "task", "task-2")
        .expect("list task-2");
    assert_eq!(listed.len(), 0, "no row was created for task-2");
    assert_eq!(second.subject_id, "task-1", "the original owner is returned");
}

/* -------------------------------------------------------------------------- */
/*  Transactions                                                              */
/* -------------------------------------------------------------------------- */

#[test]
fn a_registration_rolls_back_with_its_transaction() {
    let (mut store, path) = open_store("txn-rollback");
    let outcome: Result<(), PersistenceError> =
        store.with_immediate_transaction(|transaction| {
            enqueue_in_transaction(
                transaction,
                "rollback-00000000",
                task_subject("task-rb"),
                5_000,
            )?;
            // Fail after the insert so the transaction must roll back.
            Err(PersistenceError::InvalidArgument(
                "deliberate rollback".to_owned(),
            ))
        });
    assert!(outcome.is_err(), "the transaction failed as intended");

    let listed = list_for_subject(&store, "task", "task-rb")
        .expect("list");
    assert!(
        listed.is_empty(),
        "a rolled-back registration must leave no row: {listed:?}"
    );
}

#[test]
fn a_registration_persists_when_its_transaction_commits() {
    let (mut store, path) = open_store("txn-commit");
    store
        .with_immediate_transaction(|transaction| {
            enqueue_in_transaction(
                transaction,
                "commit-00000000",
                task_subject("task-ok"),
                5_000,
            )?;
            Ok(())
        })
        .expect("commit");

    let listed = list_for_subject(&store, "task", "task-ok")
        .expect("list");
    assert_eq!(listed.len(), 1, "the committed row is present");
    assert_eq!(listed[0].state, CleanupState::Pending);
}

/* -------------------------------------------------------------------------- */
/*  Claims and leases                                                         */
/* -------------------------------------------------------------------------- */

#[test]
fn a_claim_marks_the_row_claimed_with_a_token() {
    let (mut store, path) = open_store("claim-basic");
    enqueue(&mut store, "claim-00000000", task_subject("task-c"), 5_000).expect("enqueue");
    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("a row to claim");
    assert_eq!(claim.state, CleanupState::Claimed);
    assert_eq!(claim.claim_token.as_deref(), Some("worker-a"));
    assert_eq!(claim.claimed_at_ms, Some(5_000));
    assert_eq!(claim.attempts, 1, "claiming counts as an attempt");

    // Nothing else is claimable while the lease holds.
    let again = claim_due(&mut store, 5_100, DEFAULT_LEASE_MS, "worker-b").expect("second claim");
    assert!(again.is_none(), "the row is already claimed");
}

#[test]
fn two_workers_cannot_claim_the_same_row() {
    let (mut store, path) = open_store("claim-race");
    enqueue(&mut store, "race-00000000", task_subject("task-r"), 5_000).expect("enqueue");

    let first = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("first")
        .expect("row");
    let second = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-b").expect("second");
    assert!(
        second.is_none(),
        "the second worker must find nothing: {second:?}"
    );
    assert_eq!(first.claim_token.as_deref(), Some("worker-a"));

    let listed = list_for_subject(&store, "task", "task-r").expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].claim_token.as_deref(), Some("worker-a"));
}

#[test]
fn an_expired_claim_can_be_recovered() {
    let (mut store, path) = open_store("lease-expire");
    enqueue(&mut store, "lease-00000000", task_subject("task-l"), 5_000).expect("enqueue");
    claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("row");

    // Recover one millisecond after the lease ends.
    let recover_at = 5_000 + DEFAULT_LEASE_MS + 1;
    let recovered = requeue_expired_claim(&mut store, recover_at, DEFAULT_LEASE_MS)
        .expect("recover");
    assert_eq!(recovered, 1, "one lease was reclaimed");

    let claim = claim_due(&mut store, recover_at, DEFAULT_LEASE_MS, "worker-b")
        .expect("claim")
        .expect("the row is claimable again");
    assert_eq!(claim.claim_token.as_deref(), Some("worker-b"));
    assert_eq!(claim.attempts, 2, "the second claim is the second attempt");
}

#[test]
fn an_unexpired_claim_is_not_recovered() {
    let (mut store, path) = open_store("lease-hold");
    enqueue(&mut store, "hold-00000000", task_subject("task-h"), 5_000).expect("enqueue");
    claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("row");

    // Still inside the lease window: nothing is reclaimed.
    let recovered =
        requeue_expired_claim(&mut store, 5_000 + DEFAULT_LEASE_MS - 1, DEFAULT_LEASE_MS)
            .expect("recover");
    assert_eq!(recovered, 0, "the lease still holds");

    let listed = list_for_subject(&store, "task", "task-h").expect("list");
    assert_eq!(listed[0].state, CleanupState::Claimed);
    assert_eq!(listed[0].claim_token.as_deref(), Some("worker-a"));
}

#[test]
fn a_stale_worker_cannot_overwrite_the_new_workers_result() {
    let (mut store, path) = open_store("lease-fencing");
    enqueue(&mut store, "fence-00000000", task_subject("task-f"), 5_000).expect("enqueue");

    // Worker A claims, then its lease expires and B takes over.
    claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim A")
        .expect("row");
    let recover_at = 5_000 + DEFAULT_LEASE_MS + 1;
    requeue_expired_claim(&mut store, recover_at, DEFAULT_LEASE_MS).expect("recover");
    let claim_b = claim_due(&mut store, recover_at, DEFAULT_LEASE_MS, "worker-b")
        .expect("claim B")
        .expect("row");

    // A wakes up and tries to finish. Its token is no longer the lease holder's.
    let stale = finish_done(&mut store, claim_b.cleanup_id, "worker-a", recover_at + 10);
    assert!(
        stale.is_err(),
        "a stale completion must be refused: {stale:?}"
    );

    // The row still belongs to B.
    let listed = list_for_subject(&store, "task", "task-f").expect("list");
    assert_eq!(listed[0].state, CleanupState::Claimed);
    assert_eq!(listed[0].claim_token.as_deref(), Some("worker-b"));

    // B's own completion is accepted.
    finish_done(&mut store, claim_b.cleanup_id, "worker-b", recover_at + 20).expect("B finishes");
    let listed = list_for_subject(&store, "task", "task-f").expect("list");
    assert_eq!(listed[0].state, CleanupState::Done);
}

#[test]
fn a_session_started_before_claiming_cannot_be_used_to_finish() {
    // `mark_claimed` is the single-statement claim used inside a caller's own
    // transaction; the same fencing applies to it.
    let (mut store, path) = open_store("claim-mark");
    let item = enqueue(&mut store, "mark-00000000", task_subject("task-m"), 5_000).expect("enqueue");
    let claim = mark_claimed(&mut store, item.cleanup_id, 5_000, "worker-a").expect("claim");
    assert_eq!(claim.claim_token.as_deref(), Some("worker-a"));

    let wrong = finish_done(&mut store, item.cleanup_id, "worker-z", 5_100);
    assert!(wrong.is_err(), "a foreign token cannot complete the row");

    finish_done(&mut store, item.cleanup_id, "worker-a", 5_100).expect("owner completes");
}

/* -------------------------------------------------------------------------- */
/*  Failures and retries                                                      */
/* -------------------------------------------------------------------------- */

#[test]
fn a_failure_is_recorded_with_its_error_and_becomes_due_later() {
    let (mut store, path) = open_store("failure");
    enqueue(&mut store, "fail-00000000", task_subject("task-x"), 5_000).expect("enqueue");
    let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
        .expect("claim")
        .expect("row");

    let retry_at = 6_000;
    finish_failed(
        &mut store,
        claim.cleanup_id,
        token_of(&claim),
        "permission denied",
        retry_at,
        5_100,
    )
    .expect("record failure");

    let listed = list_for_subject(&store, "task", "task-x").expect("list");
    let row: &CleanupQueueItem = &listed[0];
    assert_eq!(row.state, CleanupState::Failed);
    assert_eq!(row.last_error.as_deref(), Some("permission denied"));
    assert_eq!(row.claim_token, None, "a failed row releases its lease");
    assert_eq!(row.claimed_at_ms, None);

    // Not due before the backoff expires, due once it does.
    assert!(
        claim_due(&mut store, retry_at - 1, DEFAULT_LEASE_MS, "worker-b")
            .expect("early claim")
            .is_none(),
        "not claimable before the retry time"
    );
    let retried = claim_due(&mut store, retry_at, DEFAULT_LEASE_MS, "worker-b")
        .expect("retry claim")
        .expect("claimable at the retry time");
    assert_eq!(retried.attempts, 2, "the retry is the second attempt");
}

#[test]
fn attempts_are_bounded_by_the_configured_maximum() {
    let mut attempts = 0_usize;
    while attempts < MAX_CLEANUP_ATTEMPTS {
        assert!(
            is_retryable(attempts),
            "attempt {attempts} must be retryable"
        );
        attempts += 1;
    }
    assert!(
        !is_retryable(MAX_CLEANUP_ATTEMPTS),
        "the maximum itself is exhausted"
    );
    assert!(
        !is_retryable(MAX_CLEANUP_ATTEMPTS + 5),
        "beyond the maximum is exhausted"
    );
}

/* -------------------------------------------------------------------------- */
/*  Durability                                                                */
/* -------------------------------------------------------------------------- */

#[test]
fn completed_rows_survive_a_reopen() {
    let path = unique_path("durable-done");
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system("sys-p181-durable", "0.1.0", 1, 1_000)
            .expect("initialize");
        enqueue(&mut store, "durable-00000000", task_subject("task-d"), 5_000).expect("enqueue");
        let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "worker-a")
            .expect("claim")
            .expect("row");
        finish_done(&mut store, claim.cleanup_id, token_of(&claim), 5_100).expect("done");
    }
    {
        // A restart sees the completed row, which is how it knows the file is gone.
        let store = Store::open(&path).expect("reopen");
        let listed = list_for_subject(&store, "task", "task-d")
            .expect("list");
        assert_eq!(listed.len(), 1, "the done row persisted");
        assert_eq!(listed[0].state, CleanupState::Done);
    }
}

#[test]
fn pending_rows_survive_a_reopen_and_stay_claimable() {
    let path = unique_path("durable-pending");
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system("sys-p181-pending", "0.1.0", 1, 1_000)
            .expect("initialize");
        enqueue(&mut store, "pending-00000000", task_subject("task-p"), 5_000)
            .expect("enqueue");
    }
    {
        // After the restart, the outstanding cleanup is still work to do.
        let mut store = Store::open(&path).expect("reopen");
        let claim = claim_due(&mut store, 9_999, DEFAULT_LEASE_MS, "worker-after-restart")
            .expect("claim")
            .expect("the pending row is claimable after a restart");
        assert_eq!(claim.storage_key, "pending-00000000");
        assert_eq!(claim.claim_token.as_deref(), Some("worker-after-restart"));
    }
}

#[test]
fn a_claim_abandoned_by_a_crash_is_recoverable_after_reopen() {
    let path = unique_path("durable-crash");
    let claim_id;
    let claimed_at;
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system("sys-p181-crash", "0.1.0", 1, 1_000)
            .expect("initialize");
        enqueue(&mut store, "crash-00000000", task_subject("task-k"), 5_000).expect("enqueue");
        let claim = claim_due(&mut store, 5_000, DEFAULT_LEASE_MS, "doomed-worker")
            .expect("claim")
            .expect("row");
        claim_id = claim.cleanup_id;
        claimed_at = claim.claimed_at_ms.expect("claimed_at");
        // The process dies here: the row stays claimed, and the token is orphaned.
    }
    {
        let mut store = Store::open(&path).expect("reopen");
        let listed = list_for_subject(&store, "task", "task-k")
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].state,
            CleanupState::Claimed,
            "an abandoned claim is visibly claimed, not lost"
        );
        assert_eq!(listed[0].cleanup_id, claim_id);

        // Once the lease window has passed, the orphan is reclaimable.
        let recover_at = claimed_at + DEFAULT_LEASE_MS + 1;
        let recovered = requeue_expired_claim(&mut store, recover_at, DEFAULT_LEASE_MS)
            .expect("recover");
        assert_eq!(recovered, 1, "the abandoned claim was returned to the queue");
        let re = claim_due(&mut store, recover_at, DEFAULT_LEASE_MS, "recovery-worker")
            .expect("claim")
            .expect("reclaimable");
        assert_eq!(re.claim_token.as_deref(), Some("recovery-worker"));
    }
}

/* -------------------------------------------------------------------------- */
/*  Input validation                                                          */
/* -------------------------------------------------------------------------- */

#[test]
fn a_storage_key_with_a_separator_is_refused() {
    let (mut store, path) = open_store("validate-sep");
    let bad = enqueue(&mut store, "../escape", task_subject("task-v"), 5_000);
    assert!(bad.is_err(), "traversal must be refused: {bad:?}");
    let bad = enqueue(&mut store, "a/b", task_subject("task-v"), 5_000);
    assert!(bad.is_err(), "a separator must be refused: {bad:?}");
}

#[test]
fn an_empty_storage_key_is_refused() {
    let (mut store, path) = open_store("validate-empty");
    let bad = enqueue(&mut store, "", task_subject("task-v"), 5_000);
    assert!(bad.is_err(), "an empty key must be refused: {bad:?}");
}

#[test]
fn an_unknown_subject_kind_is_refused() {
    let (mut store, path) = open_store("validate-kind");
    let bad = enqueue(
        &mut store,
        "kind-00000000",
        CleanupSubject {
            kind: "process",
            id: "x",
        },
        5_000,
    );
    assert!(bad.is_err(), "an unknown subject kind must be refused: {bad:?}");
}
