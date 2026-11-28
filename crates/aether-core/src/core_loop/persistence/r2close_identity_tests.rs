//! P0-4C-B2-A6-P1-R2-CLOSE: `system_meta` / `core_epoch` cross-consistency.
//!
//! Identity is recorded in two places. `initialize_system` must treat *any*
//! disagreement between them as unprovable and fail closed — never silently
//! accept the caller's `system_id` because one of the two tables happens to
//! match.
//!
//! Each test builds a real SQLite database, forges the exact
//! `(system_meta, core_epoch)` combination under test, then calls
//! `initialize_system` and records the outcome plus before/after snapshots.

use std::path::PathBuf;

use super::{PersistenceError, Store};
use rusqlite::{Connection, OpenFlags};

const A: &str = "system-a";
const B: &str = "system-b";

fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("aether-r2close-{label}-{nanos}.sqlite3"))
}

/// Migrate the schema without binding any identity.
fn migrated_path(label: &str) -> PathBuf {
    let path = unique_path(label);
    let store = Store::open(&path).expect("open");
    drop(store);
    path
}

/// Replace the identity state with exactly the requested combination.
///
/// `meta` / `epoch` are `Some(id)` for a binding, `None` for SQL NULL; passing
/// `meta_row = false` deletes the `system_meta` row outright (the "missing"
/// case, which NULL cannot express because `system_id` is NOT NULL).
fn forge(path: &PathBuf, meta_row: bool, meta: Option<&str>, epoch: Option<&str>) {
    let connection = Connection::open(path).expect("raw open");
    connection
        .execute("DELETE FROM system_meta", [])
        .expect("clear meta");
    connection
        .execute("UPDATE core_epoch SET system_id = ?1 WHERE id = 1", rusqlite::params![epoch])
        .expect("set epoch");
    if meta_row {
        connection
            .execute(
                "INSERT INTO system_meta
                    (id, system_id, core_version, protocol_version, revision, created_at_ms, updated_at_ms)
                 VALUES (1, ?1, '0.1.0', 1, 0, 1, 1)",
                rusqlite::params![meta.expect("meta id required")],
            )
            .expect("insert meta");
    }
}

/// Seed one `task_state` row (a business table).
fn seed_business_data(path: &PathBuf) {
    let connection = Connection::open(path).expect("raw open");
    connection
        .execute(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES ('task-close','run-1','agent-1','t','queued','{}',1,1)",
            [],
        )
        .expect("seed business row");
}

/// Logical snapshot of identity + business tables.
fn snapshot(path: &PathBuf) -> Vec<(String, i64, Option<String>)> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only");
    let mut out = Vec::new();
    for table in ["system_meta", "core_epoch", "task_state", "event_journal"] {
        let n: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
            .expect("count");
        out.push((table.to_owned(), n, None));
    }
    let meta: Option<String> = connection
        .query_row("SELECT system_id FROM system_meta WHERE id = 1", [], |row| row.get(0))
        .ok();
    let epoch: Option<String> = connection
        .query_row("SELECT system_id FROM core_epoch WHERE id = 1", [], |row| row.get(0))
        .expect("epoch");
    out.push(("meta.system_id".to_owned(), 0, meta));
    out.push(("epoch.system_id".to_owned(), 0, epoch));
    out
}

/// Run `initialize_system` and report success/failure without asserting.
fn attempt(path: &PathBuf, caller: &str) -> Result<(), PersistenceError> {
    let mut store = Store::open(path).expect("open for attempt");
    store.initialize_system(caller, "0.1.0", 1, 1_000)
}

// ---------------------------------------------------------------------------
// Combination 1: system_meta = A, core_epoch = A  (consistent)
// ---------------------------------------------------------------------------


#[test]
fn r2close_combo1_meta_equals_epoch_accepts_matching_caller() {
    let path = migrated_path("combo1");
    forge(&path, true, Some(A), Some(A));
    let before = snapshot(&path);

    attempt(&path, A).expect("a consistent identity must accept a matching caller");

    let after = snapshot(&path);
    assert_eq!(
        before, after,
        "an idempotent init must not change any identity or business row"
    );
    assert_eq!(after[4].2.as_deref(), Some(A));
    assert_eq!(after[5].2.as_deref(), Some(A));
}

#[test]
fn r2close_combo1_meta_equals_epoch_rejects_other_caller() {
    let path = migrated_path("combo1b");
    forge(&path, true, Some(A), Some(A));
    let error = attempt(&path, B).expect_err("a different caller must be rejected");
    assert!(
        matches!(error, PersistenceError::AlreadyInitialized),
        "expected AlreadyInitialized, got {error:?}"
    );
}

// ---------------------------------------------------------------------------
// Combination 2: system_meta = A, core_epoch = NULL
// ---------------------------------------------------------------------------

#[test]
fn r2close_combo2_null_epoch_is_bound_by_matching_caller() {
    // core_epoch.system_id is NULL, so nothing contradicts the meta identity;
    // the legitimately matching caller binds the epoch. This is the documented
    // upgrade path for a database migrated from v4.
    let path = migrated_path("combo2");
    forge(&path, true, Some(A), None);
    attempt(&path, A).expect("a matching caller may bind a NULL epoch");

    let after = snapshot(&path);
    assert_eq!(
        after[5].2.as_deref(),
        Some(A),
        "the NULL epoch must be bound to the matching identity"
    );
}

#[test]
fn r2close_combo2_null_epoch_still_rejects_other_caller() {
    let path = migrated_path("combo2b");
    forge(&path, true, Some(A), None);
    let error = attempt(&path, B).expect_err("a mismatched caller must be rejected");
    assert!(matches!(error, PersistenceError::AlreadyInitialized));
    let after = snapshot(&path);
    assert_eq!(
        after[5].2, None,
        "a rejected init must not bind the NULL epoch"
    );
}

// ---------------------------------------------------------------------------
// Combination 3: system_meta = A, core_epoch = B  (contradiction)
// ---------------------------------------------------------------------------

#[test]
fn r2close_combo3_contradictory_epoch_fails_closed() {
    let path = migrated_path("combo3");
    forge(&path, true, Some(A), Some(B));
    let before = snapshot(&path);

    let error = attempt(&path, A)
        .expect_err("meta=A but epoch=B must never be accepted, even for caller A");
    assert!(
        matches!(error, PersistenceError::CoreEpochSystemMismatch),
        "expected CoreEpochSystemMismatch, got {error:?}"
    );
    assert_eq!(
        before,
        snapshot(&path),
        "a refused contradiction must leave every row unchanged"
    );
}

// ---------------------------------------------------------------------------
// Combination 4: system_meta = A, core_epoch row missing
// ---------------------------------------------------------------------------

#[test]
fn r2close_combo4_missing_epoch_row_fails_closed() {
    let path = migrated_path("combo4");
    forge(&path, true, Some(A), Some(A));
    let connection = Connection::open(&path).expect("raw open");
    connection
        .execute("DELETE FROM core_epoch", [])
        .expect("remove epoch row");
    drop(connection);

    // NOTE (R2-CLOSE): `Store::open` is the *test-only* constructor
    // (`open_with_busy_timeout`, `writer_lease = None`) and deliberately skips
    // `startup_core_epoch`; it therefore neither reads nor recreates the row.
    // The production constructors (`open_with_owner` / `open_with_platform`)
    // do run it. This test asserts the persistence-layer contract only:
    // `initialize_system` must refuse to bind while the epoch row is gone.
    let mut store = Store::open(&path).expect("test-only open");
    let error = store
        .initialize_system(A, "0.1.0", 1, 1_000)
        .expect_err("a missing core_epoch row must fail closed");
    assert!(
        matches!(error, PersistenceError::CoreEpochSystemMismatch),
        "expected CoreEpochSystemMismatch (epoch row absent while meta is bound), got {error:?}"
    );
    // A missing row must never be silently recreated.
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only");
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM core_epoch", [], |row| row.get(0))
        .expect("count");
    assert_eq!(rows, 0, "a refused init must not recreate the epoch row");
}

// ---------------------------------------------------------------------------
// Combination 5: system_meta missing, core_epoch = A
// ---------------------------------------------------------------------------

#[test]
fn r2close_combo5_epoch_bound_without_meta_fails_closed() {
    let path = migrated_path("combo5");
    forge(&path, false, None, Some(A));
    let before = snapshot(&path);

    let error = attempt(&path, A)
        .expect_err("an epoch binding without a meta row must fail closed");
    assert!(
        matches!(error, PersistenceError::IdentityUnbound(_)),
        "expected IdentityUnbound, got {error:?}"
    );
    assert_eq!(before, snapshot(&path));
}

#[test]
fn r2close_combo5_epoch_bound_without_meta_rejects_other_caller() {
    let path = migrated_path("combo5b");
    forge(&path, false, None, Some(A));
    let error = attempt(&path, B)
        .expect_err("a different caller must not capture an existing epoch binding");
    assert!(
        matches!(error, PersistenceError::IdentityUnbound(_)),
        "expected IdentityUnbound, got {error:?}"
    );
}

// ---------------------------------------------------------------------------
// Combination 6: system_meta missing, core_epoch = NULL, business data present
// ---------------------------------------------------------------------------

#[test]
fn r2close_combo6_unbound_epoch_plus_business_data_fails_closed() {
    let path = migrated_path("combo6");
    forge(&path, false, None, None);
    seed_business_data(&path);
    let before = snapshot(&path);

    let error = attempt(&path, A)
        .expect_err("business data without any identity must fail closed");
    assert!(
        matches!(error, PersistenceError::IdentityUnbound(_)),
        "expected IdentityUnbound, got {error:?}"
    );
    assert_eq!(
        before,
        snapshot(&path),
        "a refused bind must not alter business data"
    );
    assert_eq!(snapshot(&path)[4].2, None, "no identity may be written");
}

#[test]
fn r2close_combo6_truly_empty_epoch_and_meta_initializes() {
    // Control: same shape but no business data -> this is the genuine Case A.
    let path = migrated_path("combo6b");
    forge(&path, false, None, None);
    attempt(&path, A).expect("a genuinely empty database must initialize");
    let after = snapshot(&path);
    assert_eq!(after[4].2.as_deref(), Some(A));
    assert_eq!(after[5].2.as_deref(), Some(A));
}
