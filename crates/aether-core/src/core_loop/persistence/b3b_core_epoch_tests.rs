use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use super::test_platform::TestPlatform;
use aether_platform_api::PlatformProvider;

use super::sqlite::StartupEpochFault;
use super::{CoreEpoch, PersistenceError, Store};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-b3b-{label}-{nanos}-{suffix}.sqlite"))
}

fn read_epoch(path: &Path) -> i64 {
    let connection = Connection::open(path).expect("raw epoch connection");
    connection
        .query_row("SELECT epoch FROM core_epoch WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("read epoch")
}

fn initialized_locked(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store =
        Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("locked Store");
    store
        .initialize_system("test-system", "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

/// Test-harness entry point for an actual separate-process restart check.
/// When the environment variable is absent this is a normal no-op test.
#[test]
fn b3b_process_restart_step() {
    let Some(path) = std::env::var_os("AETHER_B3B_PROCESS_DB") else {
        return;
    };
    let expected: u64 = std::env::var("AETHER_B3B_EXPECTED_EPOCH")
        .expect("expected epoch")
        .parse()
        .expect("epoch number");
    let store = Store::open_with_platform(PathBuf::from(path), 50, &TestPlatform::new())
        .expect("process startup");
    assert_eq!(
        store.core_epoch().map(CoreEpoch::value),
        Some(expected),
        "persisted epoch across process restart"
    );
    let _ = store.close();
}

#[test]
fn b3b_first_startup_increments_epoch_and_binds_store() {
    let path = unique_path("first");
    let store = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("first startup");
    assert_eq!(store.core_epoch(), Some(CoreEpoch::from_persisted(1)));
    assert_eq!(read_epoch(&path), 1);
    let _ = store.close();
}

#[test]
fn b3b_successive_startups_are_monotonic() {
    let path = unique_path("monotonic");
    let mut first = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("first");
    assert_eq!(first.core_epoch().map(CoreEpoch::value), Some(1));
    first
        .initialize_system("test-system", "0.1.0", 1, 1_000)
        .expect("initialize bound system");
    let _ = first.close();

    let second = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("second");
    assert_eq!(second.core_epoch().map(CoreEpoch::value), Some(2));
    let _ = second.close();

    let third = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("third");
    assert_eq!(third.core_epoch().map(CoreEpoch::value), Some(3));
    let _ = third.close();
}

#[test]
fn b3b_missing_epoch_fails_closed_without_store_exposure() {
    let path = unique_path("missing");
    let store = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("prepare");
    let _ = store.close();
    let connection = Connection::open(&path).expect("raw");
    connection
        .execute("DELETE FROM core_epoch WHERE id = 1", [])
        .expect("delete epoch");
    drop(connection);

    let error = Store::open_with_platform(&path, 50, &TestPlatform::new())
        .expect_err("missing epoch must fail");
    assert!(matches!(error, PersistenceError::CoreEpochMissing));
}

#[test]
fn b3b_malformed_epoch_fails_closed() {
    let path = unique_path("malformed");
    let store = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("prepare");
    let _ = store.close();
    let connection = Connection::open(&path).expect("raw");
    connection
        .execute(
            "UPDATE core_epoch SET epoch = 'not-an-integer' WHERE id = 1",
            [],
        )
        .expect("malform epoch");
    drop(connection);

    let error = Store::open_with_platform(&path, 50, &TestPlatform::new())
        .expect_err("malformed epoch must fail");
    assert!(matches!(error, PersistenceError::CoreEpochMalformed(_)));
}

#[test]
fn b3b_epoch_system_identity_mismatch_fails_closed() {
    let (store, path) = initialized_locked("system-mismatch");
    let _ = store.close();
    let connection = Connection::open(&path).expect("raw");
    connection
        .execute(
            "UPDATE core_epoch SET system_id = 'other-system' WHERE id = 1",
            [],
        )
        .expect("mismatch identity");
    drop(connection);

    let error = Store::open_with_platform(&path, 50, &TestPlatform::new())
        .expect_err("identity mismatch must fail");
    assert!(matches!(error, PersistenceError::CoreEpochSystemMismatch));
}

#[test]
fn b3b_overflow_fails_closed() {
    let path = unique_path("overflow");
    let store = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("prepare");
    let _ = store.close();
    let connection = Connection::open(&path).expect("raw");
    connection
        .execute(
            "UPDATE core_epoch SET epoch = 9223372036854775807 WHERE id = 1",
            [],
        )
        .expect("set max epoch");
    drop(connection);

    let error =
        Store::open_with_platform(&path, 50, &TestPlatform::new()).expect_err("overflow must fail");
    assert!(matches!(error, PersistenceError::CoreEpochOverflow));
}

#[test]
fn b3b_startup_does_not_increment_without_writer_lock() {
    let path = unique_path("locked-startup");
    let store = Store::open_with_platform(&path, 50, &TestPlatform::new()).expect("prepare");
    let _ = store.close();
    assert_eq!(read_epoch(&path), 1);

    let platform = TestPlatform::new();
    let held = platform.acquire_writer_lock(&path).expect("hold lock");
    let error =
        Store::open_with_platform(&path, 50, &platform).expect_err("lock denial must stop startup");
    assert!(matches!(error, PersistenceError::WriterLockHeld));
    assert_eq!(read_epoch(&path), 1, "lock denial must not increment epoch");
    drop(held);
}

#[test]
fn b3b_startup_panic_before_commit_does_not_persist_epoch() {
    let path = unique_path("panic-before");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = Store::open_with_platform_for_test(
            &path,
            50,
            &TestPlatform::new(),
            StartupEpochFault::PanicBeforeCommit,
        );
    }));
    assert!(result.is_err());
    assert_eq!(read_epoch(&path), 0);
}

#[test]
fn b3b_startup_panic_after_commit_persists_epoch_before_exposure() {
    let path = unique_path("panic-after");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = Store::open_with_platform_for_test(
            &path,
            50,
            &TestPlatform::new(),
            StartupEpochFault::PanicAfterCommit,
        );
    }));
    assert!(result.is_err());
    assert_eq!(
        read_epoch(&path),
        1,
        "COMMIT happened before exposure panic"
    );

    let store = Store::open_with_platform(&path, 50, &TestPlatform::new())
        .expect("reopen after post-commit crash");
    assert_eq!(store.core_epoch().map(CoreEpoch::value), Some(2));
    let _ = store.close();
}

#[test]
fn b3b_startup_commit_unknown_does_not_expose_store() {
    let path = unique_path("unknown");
    let error = Store::open_with_platform_for_test(
        &path,
        50,
        &TestPlatform::new(),
        StartupEpochFault::UnknownAfterCommit,
    )
    .expect_err("unknown startup commit must fail");
    assert!(matches!(error, PersistenceError::CommitOutcomeUnknown(_)));
}

#[test]
fn b3b_stale_epoch_rejects_business_write_and_quarantines() {
    let (mut store, path) = initialized_locked("stale-write");
    let connection = Connection::open(&path).expect("raw epoch bump");
    connection
        .execute("UPDATE core_epoch SET epoch = epoch + 1 WHERE id = 1", [])
        .expect("bump epoch");
    drop(connection);

    let error = store
        .apply_plan(&super::MutationPlan::new().bump_system_revision(0, 2_000))
        .expect_err("stale Store must reject write");
    assert!(matches!(
        error,
        PersistenceError::StaleWriter {
            store_epoch: 1,
            persisted_epoch: 2
        }
    ));
    assert!(store.is_quarantined());
    assert!(matches!(
        store.system_revision(),
        Err(PersistenceError::Quarantined)
    ));

    let connection = Connection::open(&path).expect("inspect");
    let revision: i64 = connection
        .query_row("SELECT revision FROM system_meta WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("revision");
    let journal: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_journal", [], |row| row.get(0))
        .expect("journal");
    let outbox: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_outbox", [], |row| row.get(0))
        .expect("outbox");
    let idempotency: i64 = connection
        .query_row("SELECT COUNT(*) FROM command_idempotency", [], |row| {
            row.get(0)
        })
        .expect("idempotency");
    assert_eq!(revision, 0);
    assert_eq!(journal, 0);
    assert_eq!(outbox, 0);
    assert_eq!(idempotency, 0);
}

#[test]
fn b3b_epoch_check_succeeds_then_transaction_failure_rolls_back_without_epoch_change() {
    let (mut store, path) = initialized_locked("post-check-failure");
    assert_eq!(
        store
            .bump_system_revision(0, 2_000)
            .expect("first epoch-fenced write"),
        1
    );
    let epoch_after_success = read_epoch(&path);
    let error = store
        .bump_system_revision(0, 2_001)
        .expect_err("stale revision fails after epoch check");
    assert!(matches!(error, PersistenceError::StaleRevision { .. }));
    assert_eq!(read_epoch(&path), epoch_after_success);
    assert_eq!(store.system_revision().expect("revision"), 1);
}

#[test]
fn b3b_stale_epoch_rejects_idempotent_command_without_records() {
    use super::{CommandRequest, IdempotentCommand, MutationPlan};
    use serde_json::json;

    let (mut store, path) = initialized_locked("stale-idempotent");
    let connection = Connection::open(&path).expect("raw epoch bump");
    connection
        .execute("UPDATE core_epoch SET epoch = epoch + 1 WHERE id = 1", [])
        .expect("bump epoch");
    drop(connection);
    let request = CommandRequest {
        scope: "stale".to_owned(),
        idempotency_key: "stale-key".to_owned(),
        command_identity: "stale.command/v1".to_owned(),
        payload: json!({"n": 1}),
    };
    let command = IdempotentCommand {
        request,
        response_json: "{}".to_owned(),
        plan: MutationPlan::new().bump_system_revision(0, 2_000),
    };
    let error = store
        .execute_idempotent(&command, 2_000)
        .expect_err("stale idempotent command must fail");
    assert!(matches!(error, PersistenceError::StaleWriter { .. }));
    let connection = Connection::open(&path).expect("inspect");
    let idempotency: i64 = connection
        .query_row("SELECT COUNT(*) FROM command_idempotency", [], |row| {
            row.get(0)
        })
        .expect("idempotency count");
    assert_eq!(idempotency, 0);
}

#[test]
fn b3b_rollback_failure_after_stale_rejection_fails_closed() {
    let (mut store, path) = initialized_locked("rollback-failure");
    store.set_simulate_rollback_failure(true);
    let connection = Connection::open(&path).expect("raw epoch bump");
    connection
        .execute("UPDATE core_epoch SET epoch = epoch + 1 WHERE id = 1", [])
        .expect("bump epoch");
    drop(connection);

    let error = store
        .apply_plan(&super::MutationPlan::new().bump_system_revision(0, 2_000))
        .expect_err("simulated rollback failure must be unknown");
    assert!(matches!(error, PersistenceError::CommitOutcomeUnknown(_)));
    assert!(store.is_quarantined());
    let connection = Connection::open(&path).expect("inspect");
    let revision: i64 = connection
        .query_row("SELECT revision FROM system_meta WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("revision");
    assert_eq!(revision, 0);
}

#[test]
fn b3b_stale_epoch_rejects_initialize_and_outbox_paths() {
    let (mut store, path) = initialized_locked("stale-paths");
    let connection = Connection::open(&path).expect("raw epoch bump");
    connection
        .execute("UPDATE core_epoch SET epoch = epoch + 1 WHERE id = 1", [])
        .expect("bump epoch");
    drop(connection);

    let init_error = store
        .initialize_system("test-system", "0.1.0", 1, 2_000)
        .expect_err("stale initialize must fail");
    assert!(matches!(init_error, PersistenceError::StaleWriter { .. }));

    let (mut fresh, fresh_path) = initialized_locked("stale-outbox");
    let connection = Connection::open(&fresh_path).expect("raw epoch bump");
    connection
        .execute("UPDATE core_epoch SET epoch = epoch + 1 WHERE id = 1", [])
        .expect("bump epoch");
    drop(connection);
    let outbox_error = fresh
        .claim_outbox("owner", 2_000, 1_000, 1)
        .expect_err("stale outbox claim must fail");
    assert!(matches!(outbox_error, PersistenceError::StaleWriter { .. }));
}
