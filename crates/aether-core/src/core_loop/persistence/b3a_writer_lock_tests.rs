use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_platform_api::PlatformProvider;

use super::test_platform::TestPlatform;
use super::{CloseFailure, PersistenceError, Store};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-b3a-core-{label}-{nanos}-{suffix}.sqlite"))
}

#[test]
fn b3a_store_open_with_platform_holds_lock_until_close() {
    let db_path = unique_db_path("open-close");
    let lock_path = aether_platform_api::writer_lock_path(&db_path);
    let platform = TestPlatform::new();

    let store = Store::open_with_platform(&db_path, 50, &platform).expect("locked store");
    assert!(platform.is_held(&lock_path), "Store owns the guard");

    let _ = store.close().expect("close");
    assert!(
        !platform.is_held(&lock_path),
        "guard released after SQLite close"
    );
}

#[test]
fn b3a_second_store_open_fails_before_database_creation() {
    let db_path = unique_db_path("second-store");
    let platform = TestPlatform::new();
    let lock = platform
        .acquire_writer_lock(&db_path)
        .expect("hold injected lock");

    let error = Store::open_with_platform(&db_path, 50, &platform)
        .expect_err("second Store must fail closed");
    assert!(matches!(error, PersistenceError::WriterLockHeld));
    assert!(
        !db_path.exists(),
        "database must not be created without lock"
    );

    drop(lock);
    let store =
        Store::open_with_platform(&db_path, 50, &platform).expect("Store opens after release");
    let _ = store.close();
}

#[test]
fn b3a_close_failure_retains_lock_until_resolved() {
    let db_path = unique_db_path("close-failure");
    let lock_path = aether_platform_api::writer_lock_path(&db_path);
    let platform = TestPlatform::new();
    let mut store = Store::open_with_platform(&db_path, 50, &platform).expect("locked store");
    store
        .initialize_system("test-system", "0.1.0", 1, 1_000)
        .expect("initialize");
    store.set_simulate_close_failure(true);

    let (mut retained, failure) = store.close().expect_err("simulated close failure");
    assert!(matches!(failure, CloseFailure::Simulated));
    assert!(
        platform.is_held(&lock_path),
        "lock retained after close failure"
    );
    let second =
        Store::open_with_platform(&db_path, 50, &platform).expect_err("second store denied");
    assert!(matches!(second, PersistenceError::WriterLockHeld));

    retained.set_simulate_close_failure(false);
    let _ = retained.close().expect("retry close");
    assert!(
        !platform.is_held(&lock_path),
        "guard released after retry close"
    );
}
