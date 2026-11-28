//! Test-only marker/initialization verification. `std::fs` is used here only to
//! record test database bytes; this file is allowlisted as a test fixture by
//! the architecture checker and has no production entry point.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use super::hashing::sha256;
use super::{PersistenceError, Store};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn test_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "aether-a1-r2-marker-{label}-{nanos}-{suffix}.sqlite"
    ))
}

fn file_sha256(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("read database bytes");
    let hash = sha256(&bytes);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

type SidecarState = Option<(String, u64)>;

fn sidecar_fingerprint(path: &Path) -> (SidecarState, SidecarState) {
    let side = |suffix: &str| {
        let candidate = PathBuf::from(format!("{}{suffix}", path.display()));
        if !candidate.exists() {
            return None;
        }
        let bytes = std::fs::read(&candidate).expect("sidecar bytes");
        let length = u64::try_from(bytes.len()).expect("sidecar length");
        Some((
            sha256(&bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            length,
        ))
    };
    (side("-wal"), side("-shm"))
}

fn raw_state(path: &Path) -> (i64, i64, i64, i64) {
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("raw state connection");
    let marker: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .expect("marker");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    let system_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM system_meta", [], |row| row.get(0))
        .expect("system rows");
    let sequence_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM global_sequence", [], |row| row.get(0))
        .expect("sequence rows");
    (marker, version, system_rows, sequence_rows)
}


#[test]
fn sha256_known_vector() {
    assert_eq!(
        file_sha256_bytes(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

fn file_sha256_bytes(bytes: &[u8]) -> String {
    sha256(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn production_initialized_path(label: &str) -> PathBuf {
    let path = test_path(label);
    let mut store = Store::open(&path).expect("production test store");
    store
        .initialize_system("marker-system", "0.1.0", 1, 1_000)
        .expect("initialize production test store");
    drop(store);
    let connection = Connection::open(&path).expect("raw marker write");
    connection
        .pragma_update(None, "application_id", 1_095_062_600_i64)
        .expect("set test marker");
    drop(connection);
    path
}

#[test]
fn open_rejects_test_marker_without_main_database_mutation() {
    let path = production_initialized_path("open-marker");
    let hash_before = file_sha256(&path);
    let length_before = std::fs::metadata(&path).expect("metadata").len();
    let state_before = raw_state(&path);
    let sidecars_before = sidecar_fingerprint(&path);
    let error = Store::open(&path).expect_err("marked open must reject");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    let hash_after = file_sha256(&path);
    let length_after = std::fs::metadata(&path).expect("metadata").len();
    assert_eq!(hash_after, hash_before);
    assert_eq!(length_after, length_before);
    assert_eq!(raw_state(&path), state_before);
    assert_eq!(
        sidecar_fingerprint(&path),
        sidecars_before,
        "Store::open marker rejection must not mutate sidecars"
    );
}

#[test]
fn open_read_only_rejects_test_marker_without_main_database_mutation() {
    let path = production_initialized_path("read-only-marker");
    let hash_before = file_sha256(&path);
    let length_before = std::fs::metadata(&path).expect("metadata").len();
    let state_before = raw_state(&path);
    let sidecars_before = sidecar_fingerprint(&path);
    let error = Store::open_read_only(&path).expect_err("marked read-only open must reject");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    let hash_after = file_sha256(&path);
    let length_after = std::fs::metadata(&path).expect("metadata").len();
    assert_eq!(hash_after, hash_before);
    assert_eq!(length_after, length_before);
    assert_eq!(raw_state(&path), state_before);
    assert_eq!(
        sidecar_fingerprint(&path),
        sidecars_before,
        "Store::open_read_only marker rejection must not mutate sidecars"
    );
}

#[test]
fn initialize_system_rejects_test_marker_without_byte_or_logical_mutation() {
    let path = test_path("initialize");
    let mut store = Store::open(&path).expect("production test store");
    store
        .initialize_system("marker-system", "0.1.0", 1, 1_000)
        .expect("initialize production test store");
    drop(store);
    let connection = Connection::open(&path).expect("raw marker write");
    connection
        .pragma_update(None, "application_id", 1_095_062_600_i64)
        .expect("set test marker");
    drop(connection);

    let hash_before = file_sha256(&path);
    let length_before = std::fs::metadata(&path).expect("metadata").len();
    let state_before = raw_state(&path);
    let mut marked = Store::open_test_secondary(&path, 50).expect("test-marked secondary Store");
    let sidecars_before = sidecar_fingerprint(&path);
    let error = marked
        .initialize_system("marker-system", "0.1.0", 1, 2_000)
        .expect_err("test marker must be rejected");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    let sidecars_after = sidecar_fingerprint(&path);
    assert_eq!(sidecars_after, sidecars_before);
    drop(marked);

    let hash_after = file_sha256(&path);
    let length_after = std::fs::metadata(&path).expect("metadata").len();
    assert_eq!(hash_after, hash_before);
    assert_eq!(length_after, length_before);
    assert_eq!(raw_state(&path), state_before);
}

#[test]
fn malformed_marked_database_is_rejected_without_mutation() {
    let path = test_path("malformed");
    let connection = Connection::open(&path).expect("raw malformed");
    connection
        .execute("CREATE TABLE probe (id INTEGER)", [])
        .expect("probe");
    connection
        .pragma_update(None, "application_id", 1_095_062_600_i64)
        .expect("marker");
    drop(connection);
    let hash_before = file_sha256(&path);
    let length_before = std::fs::metadata(&path).expect("metadata").len();
    let error = Store::open(&path).expect_err("malformed marked database must reject");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    let hash_after = file_sha256(&path);
    let length_after = std::fs::metadata(&path).expect("metadata").len();
    assert_eq!(hash_after, hash_before);
    assert_eq!(length_after, length_before);
}
