//! B4c process-scoped writer ownership and Core-gate tests.
//!
//! These tests use the test platform only for in-process timing. Real Windows
//! cross-process acceptance lives outside `aether-core`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::process_owner::ProcessWriterOwner;
use super::test_platform::TestPlatform;
use super::{CoreEpoch, PersistenceError, Store};
use crate::core_gate::{CoreGateError, CoreLifecycle, CoreQuarantineGate};
use crate::persistent_core::{PersistentCore, StartupError};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-b4c-{label}-{nanos}-{suffix}.sqlite"))
}

fn owner(platform: &TestPlatform, path: &std::path::Path) -> std::sync::Arc<ProcessWriterOwner> {
    ProcessWriterOwner::acquire(platform, path).expect("owner")
}

#[test]
fn b4c_t01_store_close_does_not_release_process_owner() {
    let path = unique_db_path("t01");
    let lock_path = aether_platform_api::writer_lock_path(&path);
    let platform = TestPlatform::new();
    let owner = owner(&platform, &path);
    let gate = CoreQuarantineGate::new();

    let store = Store::open_with_owner(&path, 50, &owner, &gate).expect("owned store");
    assert!(platform.is_held(&lock_path));
    assert_eq!(store.writer_lease_owner_id(), Some(owner.owner_id()));

    let _ = store.close().expect("close");
    assert!(
        platform.is_held(&lock_path),
        "process owner still holds the lock after Store close"
    );
    assert_eq!(gate.lifecycle(), CoreLifecycle::Running);
}

#[test]
fn b4c_t02_store_drop_does_not_release_process_owner() {
    let path = unique_db_path("t02");
    let lock_path = aether_platform_api::writer_lock_path(&path);
    let platform = TestPlatform::new();
    let owner = owner(&platform, &path);
    let gate = CoreQuarantineGate::new();

    {
        let _store = Store::open_with_owner(&path, 50, &owner, &gate).expect("owned store");
    }
    assert!(
        platform.is_held(&lock_path),
        "process owner still holds the lock after Store drop"
    );
}

#[test]
fn b4c_t03_core_quarantine_rejects_store_recreation() {
    let path = unique_db_path("t03");
    let platform = TestPlatform::new();
    let owner = owner(&platform, &path);
    let gate = CoreQuarantineGate::new();

    let store = Store::open_with_owner(&path, 50, &owner, &gate).expect("first store");
    let _ = store.close().expect("close");
    gate.quarantine("test quarantine");

    let error = Store::open_with_owner(&path, 50, &owner, &gate)
        .expect_err("quarantined Core must reject Store recreation");
    assert!(matches!(error, PersistenceError::CoreQuarantined));
}

#[test]
fn b4c_t04_shutdown_is_irreversible_and_rejects_store() {
    let path = unique_db_path("t04");
    let platform = TestPlatform::new();
    let owner = owner(&platform, &path);
    let gate = CoreQuarantineGate::new();

    gate.quarantine("before shutdown");
    assert_eq!(gate.begin_shutdown(), CoreLifecycle::ShuttingDown);
    assert_eq!(gate.quarantine("late"), CoreLifecycle::ShuttingDown);
    assert_eq!(gate.check_business(), Err(CoreGateError::ShuttingDown));
    assert_eq!(gate.check_store_open(), Err(CoreGateError::ShuttingDown));
    assert_eq!(gate.check_dispatch(), Err(CoreGateError::ShuttingDown));

    let error = Store::open_with_owner(&path, 50, &owner, &gate)
        .expect_err("shutting-down Core must reject Store creation");
    assert!(matches!(error, PersistenceError::CoreShuttingDown));
}

#[test]
fn b4c_t05_shutdown_does_not_release_lock_while_alive() {
    let path = unique_db_path("t05");
    let lock_path = aether_platform_api::writer_lock_path(&path);
    let platform = TestPlatform::new();
    let owner = owner(&platform, &path);
    let gate = CoreQuarantineGate::new();

    let store = Store::open_with_owner(&path, 50, &owner, &gate).expect("owned store");
    gate.begin_shutdown();
    let _ = store.close().expect("close allowed during shutdown");

    assert!(
        platform.is_held(&lock_path),
        "shutdown must not release the process WriterLock"
    );
    assert_eq!(gate.lifecycle(), CoreLifecycle::ShuttingDown);
}

#[test]
fn b4c_t13_private_single_store_lease() {
    let path = unique_db_path("t13");
    let platform = TestPlatform::new();
    let owner = owner(&platform, &path);
    let gate = CoreQuarantineGate::new();

    let first = Store::open_with_owner(&path, 50, &owner, &gate).expect("first store");
    let second = Store::open_with_owner(&path, 50, &owner, &gate)
        .expect_err("second simultaneous Store must fail");
    assert!(matches!(second, PersistenceError::WriterLockUnavailable(_)));
    let _ = first.close().expect("close first");

    let reopened = Store::open_with_owner(&path, 50, &owner, &gate)
        .expect("Store may reopen after previous lease closed");
    let _ = reopened.close();
}

#[test]
fn b4c_t07_new_core_epoch_advances_with_process_owner() {
    let path = unique_db_path("t07");
    let platform = TestPlatform::new();
    let owner = owner(&platform, &path);
    let gate = CoreQuarantineGate::new();

    let first = Store::open_with_owner(&path, 50, &owner, &gate).expect("first epoch");
    assert_eq!(first.core_epoch().map(CoreEpoch::value), Some(1));
    let _ = first.close().expect("close first");

    let second = Store::open_with_owner(&path, 50, &owner, &gate).expect("second epoch");
    assert_eq!(second.core_epoch().map(CoreEpoch::value), Some(2));
    let _ = second.close().expect("close second");
}

fn init_identity(path: &std::path::Path, platform: &TestPlatform) {
    PersistentCore::initialize(platform, path, "system-a", "0.1.0", 1)
        .expect("initialize identity");
}

fn mutate_with_store(
    path: &std::path::Path,
    platform: &TestPlatform,
    mutation: impl FnOnce(&mut Store),
) {
    let owner = ProcessWriterOwner::acquire(platform, path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("mutation store");
    mutation(&mut store);
    let _ = store.close().expect("close mutation store");
}

#[test]
fn b4c_t09_i1_corrupt_identity_fails_closed() {
    let path = unique_db_path("t09-i1");
    let platform = TestPlatform::new();
    init_identity(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store
            .set_system_identity_for_test("")
            .expect("empty identity");
    });

    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("corrupt identity must fail");
    assert!(
        matches!(error, StartupError::IdentityCorrupt(_)),
        "{error:?}"
    );
}

#[test]
fn b4c_t09_s1_unsupported_schema_version_fails_closed() {
    let path = unique_db_path("t09-s1");
    let platform = TestPlatform::new();
    init_identity(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store
            .set_user_version_for_test(999)
            .expect("bad schema version");
    });

    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("unsupported schema must fail");
    assert!(matches!(error, StartupError::SchemaInvalid(_)), "{error:?}");
}

#[test]
fn b4c_t09_s2_missing_schema_structure_fails_closed() {
    let path = unique_db_path("t09-s2");
    let platform = TestPlatform::new();
    init_identity(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store
            .drop_schema_table_for_test("command_idempotency")
            .expect("drop schema table");
    });

    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("missing schema structure must fail");
    assert!(matches!(error, StartupError::SchemaInvalid(_)), "{error:?}");
}

#[test]
fn b4c_t09_d1_integrity_check_failure_fails_closed() {
    let path = unique_db_path("t09-d1");
    let platform = TestPlatform::new();
    init_identity(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store
            .corrupt_extra_index_for_integrity_test()
            .expect("corrupt integrity fixture");
    });

    let connection = rusqlite::Connection::open(&path).expect("raw integrity probe");
    let integrity_result: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity_check query");
    println!("T09_D1_SQLITE_INTEGRITY_CHECK={integrity_result}");
    assert_ne!(integrity_result, "ok");
    drop(connection);

    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("integrity failure must fail closed");
    assert!(
        matches!(error, StartupError::IntegrityFailure(_)),
        "expected IntegrityFailure, got {error:?}"
    );
}

/// B4c final lifetime audit: a failed startup must not release the process
/// WriterLock while the OS process stays alive (ADR-053).
#[test]
fn b4c_failed_startup_retains_process_writer_lock() {
    let path = unique_db_path("lifetime");
    let lock_path = aether_platform_api::writer_lock_path(&path);
    let platform = TestPlatform::new();
    init_identity(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store.set_system_identity_for_test("").expect("corrupt");
    });

    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("corrupt identity must fail closed");
    assert!(
        matches!(error, StartupError::IdentityCorrupt(_)),
        "{error:?}"
    );
    assert!(
        platform.is_held(&lock_path),
        "failed startup must keep the WriterLock while the process is alive"
    );
    // The process-global retention slot is shared by other tests; only the
    // per-platform lock observation above is a reliable per-test assertion.
    assert!(crate::persistent_core::retained_failed_startup_owners() >= 1);

    let second = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("retained failed startup must block a new startup");
    assert!(matches!(second, StartupError::Open(_)), "{second:?}");
}
