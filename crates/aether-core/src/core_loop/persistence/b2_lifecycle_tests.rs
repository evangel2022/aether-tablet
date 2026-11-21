use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{
    CommitOutcome, MutationPlan, ObservedTxnState, PersistenceError, Store, StoreLifecycle,
    TransactionState,
};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p2.1-b2-{label}-{nanos}-{suffix}.sqlite"))
}

fn initialized_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system("test-system", "0.1.0", 1, 1_000)
        .expect("initialize system");
    (store, path)
}

#[test]
fn b2_lifecycle_transition_table_accepts_only_legal_transitions() {
    use StoreLifecycle::{
        CloseFailed, Closed, Closing, Open, Opening, Quarantined as StoreQuarantined,
    };

    let legal = [
        (Opening, Open),
        (Opening, Closed),
        (Open, StoreQuarantined),
        (Open, Closing),
        (StoreQuarantined, Closing),
        (Closing, Closed),
        (Closing, CloseFailed),
        (CloseFailed, Closing),
    ];
    for (from, to) in legal {
        assert!(from.can_transition_to(to), "{from:?} -> {to:?}");
    }

    let all = [
        Opening,
        Open,
        StoreQuarantined,
        Closing,
        Closed,
        CloseFailed,
    ];
    for from in all {
        for to in all {
            let expected = legal.contains(&(from, to));
            assert_eq!(
                from.can_transition_to(to),
                expected,
                "unexpected transition {from:?} -> {to:?}"
            );
        }
    }
}

#[test]
fn b2_transaction_transition_table_accepts_only_legal_transitions() {
    use TransactionState::{Active, CommitRequested, Finalized, Idle, TerminationUnknown};

    let legal = [
        (Idle, Active),
        (Idle, Idle),
        (Active, CommitRequested),
        (Active, Finalized),
        (CommitRequested, Finalized),
        (CommitRequested, TerminationUnknown),
    ];
    for (from, to) in legal {
        assert!(from.can_transition_to(to), "{from:?} -> {to:?}");
    }
    let all = [Idle, Active, CommitRequested, Finalized, TerminationUnknown];
    for from in all {
        for to in all {
            let expected = legal.contains(&(from, to));
            assert_eq!(
                from.can_transition_to(to),
                expected,
                "unexpected transition {from:?} -> {to:?}"
            );
        }
    }
}

#[test]
fn b2_begin_busy_is_not_started_and_does_not_quarantine() {
    let (store, path) = initialized_store("begin-busy");
    let barrier = Arc::new(Barrier::new(2));
    let writer_barrier = Arc::clone(&barrier);
    let writer_path = path.clone();
    let writer = thread::spawn(move || {
        let mut writer_store =
            Store::open_with_busy_timeout(&writer_path, 50).expect("writer store");
        writer_barrier.wait();
        writer_store
            .apply_plan_with_test_hook(&MutationPlan::new().bump_system_revision(0, 2_000), || {
                thread::sleep(Duration::from_millis(250))
            })
            .expect("writer commits");
    });
    barrier.wait();
    let mut blocked = Store::open_with_busy_timeout(&path, 50).expect("blocked store");
    let error = blocked
        .bump_system_revision(0, 2_001)
        .expect_err("second writer must see BUSY");
    assert!(matches!(error, PersistenceError::Sqlite(_)));
    assert_eq!(blocked.lifecycle(), StoreLifecycle::Open);
    assert_eq!(blocked.transaction_state(), TransactionState::Idle);
    assert_eq!(blocked.commit_outcome(), Some(CommitOutcome::NotStarted));
    writer.join().expect("writer join");
    drop(blocked);
    drop(store);
}

#[test]
fn b2_commit_observation_classification_matrix() {
    use super::sqlite::classify_commit_observation;

    assert_eq!(
        classify_commit_observation(true, true),
        (TransactionState::Finalized, CommitOutcome::Committed, false)
    );
    for (commit_ok, autocommit) in [(true, false), (false, true), (false, false)] {
        let (state, outcome, quarantine) = classify_commit_observation(commit_ok, autocommit);
        assert_eq!(outcome, CommitOutcome::OutcomeUnknown);
        assert!(quarantine);
        if autocommit {
            assert_eq!(state, TransactionState::Finalized);
        } else {
            assert_eq!(state, TransactionState::TerminationUnknown);
        }
    }
}

#[test]
fn b2_successful_commit_establishes_committed_and_explicit_close_receipt() {
    let (store, _path) = initialized_store("close-success");
    assert_eq!(store.lifecycle(), StoreLifecycle::Open);
    assert_eq!(store.transaction_state(), TransactionState::Finalized);
    assert_eq!(store.commit_outcome(), Some(CommitOutcome::Committed));
    let generation = store.generation();

    let receipt = store.close().expect("close succeeds");
    assert_eq!(receipt.transaction_state, ObservedTxnState::Finalized);
    assert_eq!(receipt.commit_outcome, CommitOutcome::Committed);
    assert_eq!(receipt.generation, generation);
    assert!(receipt.closed_at_ms > 0);
}

#[test]
fn b2_commit_ok_but_autocommit_false_quarantines() {
    let (mut store, _path) = initialized_store("autocommit-false");
    store.set_simulate_commit_autocommit_false(true);
    let error = store
        .apply_plan(&MutationPlan::new().bump_system_revision(0, 2_000))
        .expect_err("simulated autocommit-false observation must fail");
    assert!(matches!(error, PersistenceError::CommitOutcomeUnknown(_)));
    assert_eq!(store.lifecycle(), StoreLifecycle::Quarantined);
    assert_eq!(
        store.transaction_state(),
        TransactionState::TerminationUnknown
    );
    assert_eq!(store.commit_outcome(), Some(CommitOutcome::OutcomeUnknown));
}

#[test]
fn b2_real_commit_error_is_outcome_unknown_and_quarantined() {
    let (mut store, _path) = initialized_store("commit-error");
    let error = store
        .test_deferred_foreign_key_commit_error()
        .expect_err("deferred foreign-key violation must fail COMMIT");
    assert!(matches!(error, PersistenceError::CommitOutcomeUnknown(_)));
    assert_eq!(store.lifecycle(), StoreLifecycle::Quarantined);
    assert_eq!(store.commit_outcome(), Some(CommitOutcome::OutcomeUnknown));
    assert_ne!(
        store.commit_outcome(),
        Some(CommitOutcome::DefinitelyNotCommitted)
    );
}

#[test]
fn b2_injected_commit_unknown_quarantines_without_outcome_claim() {
    let (mut store, _path) = initialized_store("commit-unknown");
    store.set_simulate_commit_unknown(true);
    let error = store
        .apply_plan(&MutationPlan::new().bump_system_revision(0, 2_000))
        .expect_err("injected commit unknown must fail");
    assert!(matches!(error, PersistenceError::CommitOutcomeUnknown(_)));
    assert_eq!(store.lifecycle(), StoreLifecycle::Quarantined);
    assert_eq!(store.commit_outcome(), Some(CommitOutcome::OutcomeUnknown));
}

#[test]
fn b2_close_failure_retains_committed_outcome_and_retry_succeeds() {
    let (mut store, _path) = initialized_store("close-retry");
    store.set_simulate_close_failure(true);
    let (mut returned, failure) = store.close().expect_err("simulated close fails");
    assert!(matches!(failure, super::CloseFailure::Simulated));
    assert_eq!(returned.lifecycle(), StoreLifecycle::CloseFailed);
    assert_eq!(returned.commit_outcome(), Some(CommitOutcome::Committed));

    returned.set_simulate_close_failure(false);
    let receipt = returned.close().expect("retry close succeeds");
    assert_eq!(receipt.commit_outcome, CommitOutcome::Committed);
}

#[test]
fn b2_committed_plus_quarantined_preserves_commit_outcome() {
    let (mut store, _path) = initialized_store("committed-quarantine");
    store.quarantine("post-commit integrity failure");
    assert_eq!(store.lifecycle(), StoreLifecycle::Quarantined);
    assert_eq!(store.commit_outcome(), Some(CommitOutcome::Committed));
    assert!(matches!(
        store.system_revision(),
        Err(PersistenceError::Quarantined)
    ));
    let receipt = store.close().expect("quarantined store can still close");
    assert_eq!(receipt.commit_outcome, CommitOutcome::Committed);
}

#[test]
fn b2_verified_rollback_is_definitely_not_committed_and_close_preserves_it() {
    let (mut store, _path) = initialized_store("rollback");
    let error = store
        .apply_plan(&MutationPlan::new().bump_system_revision(999, 2_000))
        .expect_err("stale revision must roll back");
    assert!(matches!(error, PersistenceError::StaleRevision { .. }));
    assert_eq!(store.lifecycle(), StoreLifecycle::Open);
    assert_eq!(store.transaction_state(), TransactionState::Finalized);
    assert_eq!(
        store.commit_outcome(),
        Some(CommitOutcome::DefinitelyNotCommitted)
    );
    let receipt = store.close().expect("close after rollback");
    assert_eq!(
        receipt.commit_outcome,
        CommitOutcome::DefinitelyNotCommitted
    );
}

#[test]
fn b2_read_only_store_closes_with_not_started_outcome() {
    let (store, path) = initialized_store("read-only-close");
    drop(store);
    let store = Store::open_read_only(&path).expect("open read-only");
    assert_eq!(store.transaction_state(), TransactionState::Idle);
    assert_eq!(store.commit_outcome(), Some(CommitOutcome::NotStarted));
    let receipt = store.close().expect("read-only close");
    assert_eq!(receipt.transaction_state, ObservedTxnState::Idle);
    assert_eq!(receipt.commit_outcome, CommitOutcome::NotStarted);
}

#[test]
fn b2_unknown_commit_blocks_normal_close() {
    let (mut store, _path) = initialized_store("unknown-close");
    store.set_simulate_commit_autocommit_false(true);
    let _ = store
        .apply_plan(&MutationPlan::new().bump_system_revision(0, 2_000))
        .expect_err("simulated unknown");
    let (returned, failure) = store.close().expect_err("unknown close rejected");
    assert!(matches!(
        failure,
        super::CloseFailure::TransactionTerminationUnknown
    ));
    assert_eq!(
        returned.commit_outcome(),
        Some(CommitOutcome::OutcomeUnknown)
    );
}

#[test]
fn b2_quarantine_rejects_read_write_and_backup_but_allows_close() {
    let (mut store, path) = initialized_store("quarantine-guard");
    store.quarantine("test quarantine");
    let backup_path = unique_path("quarantine-backup");
    assert!(matches!(
        store.system_revision(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.apply_plan(&MutationPlan::new().bump_system_revision(0, 2_000)),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.backup_to(&backup_path),
        Err(PersistenceError::Quarantined)
    ));
    assert!(!backup_path.exists());
    let _ = path;
    let receipt = store.close().expect("close remains available");
    assert_eq!(receipt.commit_outcome, CommitOutcome::Committed);
}

#[test]
fn b2_panic_before_commit_produces_no_close_receipt_or_termination_proof() {
    let (mut store, _path) = initialized_store("panic");
    let panic_result = catch_unwind(AssertUnwindSafe(|| {
        let _ = store
            .apply_plan_with_test_hook(&MutationPlan::new().bump_system_revision(0, 2_000), || {
                panic!("injected panic before commit")
            });
    }));
    assert!(panic_result.is_err());
    assert_eq!(store.transaction_state(), TransactionState::Active);
    let (returned, failure) = store
        .close()
        .expect_err("active transaction cannot produce close receipt");
    assert!(matches!(failure, super::CloseFailure::ActiveTransaction));
    assert_eq!(returned.lifecycle(), StoreLifecycle::Open);
    drop(returned);
}
