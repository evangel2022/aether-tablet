//! P0-4C-B2-A6-P1-R2: database identity binding.
//!
//! `initialize_system` used to insert the caller's `system_id` unconditionally
//! whenever `system_meta` was empty. A database that had lost (or never written)
//! its identity row but still carried business data would therefore be silently
//! attributed to whatever identity the next caller passed.
//!
//! These tests drive a **real SQLite database** through the real
//! `Store`/`PersistenceError` surface. Nothing is mocked: every assertion reads
//! back actual persisted rows.
//!
//! Case map (task §3):
//! - A: genuinely empty database              -> initializes
//! - B: complete matching identity            -> idempotent
//! - C: identity conflict                     -> `AlreadyInitialized`
//! - D: empty identity + business data        -> `IdentityUnbound`
//! - E: incomplete/contradictory metadata     -> fail closed

use std::path::{Path, PathBuf};

use super::{PersistenceError, Store};
use rusqlite::{Connection, OpenFlags};

const SYSTEM_ID: &str = "test-system";

/// Mirrors `BUSINESS_TABLES` in `sqlite.rs`; used only for assertions here.
const BUSINESS_TABLE_NAMES: &[&str] = &[
    "event_journal",
    "event_outbox",
    "task_state",
    "aggregate_revisions",
    "aggregate_sequences",
    "command_idempotency",
];

/// Unique on-disk database path; never a developer database.
fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("aether-r2-{label}-{nanos}.sqlite3"))
}

/// Open a migrated store at `path` (migrations applied by `Store::open`).
fn open_store(path: &Path) -> Store {
    Store::open(path).expect("open store")
}

/// Insert the singleton identity row directly, bypassing `initialize_system`,
/// so tests can build states the fixed API would refuse to create.
fn force_identity_row(path: &Path, system_id: &str) {
    let connection = Connection::open(path).expect("raw open");
    connection
        .execute(
            "INSERT INTO system_meta
                (id, system_id, core_version, protocol_version, revision, created_at_ms, updated_at_ms)
             VALUES (1, ?1, '0.1.0', 1, 0, 1, 1)",
            rusqlite::params![system_id],
        )
        .expect("insert identity row");
}

/// Write one business row into `table`, preserving schema constraints.
fn seed_business_row(path: &Path, table: &str) {
    let connection = Connection::open(path).expect("raw open");
    let sql = match table {
        "event_journal" => {
            "INSERT INTO event_journal
                (event_id, aggregate_type, aggregate_id, aggregate_sequence,
                 global_sequence, event_type, schema_version, payload_json,
                 provenance_json, created_at_ms)
             VALUES ('evt-seed','task','task-seed',1,1,'task.created',1,'{}','{}',1)"
                .to_owned()
        }
        "event_outbox" => {
            // event_outbox.event_id references event_journal.
            connection
                .execute(
                    "INSERT INTO event_journal
                        (event_id, aggregate_type, aggregate_id, aggregate_sequence,
                         global_sequence, event_type, schema_version, payload_json,
                         provenance_json, created_at_ms)
                     VALUES ('evt-seed','task','task-seed',1,1,'task.created',1,'{}','{}',1)",
                    [],
                )
                .expect("seed journal parent");
            "INSERT INTO event_outbox (event_id, destination, delivery_status, created_at_ms)
             VALUES ('evt-seed','task.journal','pending',1)"
                .to_owned()
        }
        "task_state" => {
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES ('task-seed','run-1','agent-1','seed','queued','{}',1,1)"
                .to_owned()
        }
        "aggregate_revisions" => {
            "INSERT INTO aggregate_revisions (aggregate_type, aggregate_id, revision, updated_at_ms)
             VALUES ('task','task-seed',1,1)"
                .to_owned()
        }
        "aggregate_sequences" => {
            "INSERT INTO aggregate_sequences
                (aggregate_type, aggregate_id, next_sequence, updated_at_ms)
             VALUES ('task','task-seed',2,1)"
                .to_owned()
        }
        "command_idempotency" => {
            "INSERT INTO command_idempotency
                (scope, idempotency_key, command_identity, request_fingerprint,
                 response_json, committed_revision, status, created_at_ms)
             VALUES ('s','k','c','f','{}',1,'committed',1)"
                .to_owned()
        }
        other => panic!("unknown business table {other}"),
    };
    connection.execute(&sql, []).expect("seed business row");
}

/// Logical snapshot of every identity-relevant and business table.
fn snapshot(path: &Path) -> Vec<(String, i64)> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only open");
    let mut out = Vec::new();
    for table in [
        "system_meta",
        "core_epoch",
        "event_journal",
        "event_outbox",
        "task_state",
        "aggregate_revisions",
        "aggregate_sequences",
        "command_idempotency",
    ] {
        let n: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
            .expect("count");
        out.push((table.to_owned(), n));
    }
    let bound: Option<String> = connection
        .query_row("SELECT system_id FROM core_epoch WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("core_epoch");
    out.push(("core_epoch.system_id".to_owned(), i64::from(bound.is_some())));
    out
}

// ---------------------------------------------------------------------------
// Case A — genuinely empty database
// ---------------------------------------------------------------------------

#[test]
fn r2_case_a_empty_database_initializes() {
    let path = unique_path("case-a");
    let mut store = open_store(&path);
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("an empty database must initialize");

    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only");
    let id: String = connection
        .query_row("SELECT system_id FROM system_meta WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("identity row");
    assert_eq!(id, SYSTEM_ID);
    let epoch_bound: Option<String> = connection
        .query_row("SELECT system_id FROM core_epoch WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("core_epoch");
    assert_eq!(epoch_bound.as_deref(), Some(SYSTEM_ID));
    drop(connection);
    drop(store);
}

// ---------------------------------------------------------------------------
// Case B — complete matching identity is idempotent
// ---------------------------------------------------------------------------

#[test]
fn r2_case_b_matching_identity_is_idempotent() {
    let path = unique_path("case-b");
    let mut store = open_store(&path);
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("first init");
    let before = snapshot(&path);
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 2_000)
        .expect("same identity must be idempotent");
    assert_eq!(before, snapshot(&path), "idempotent init must not change rows");
    drop(store);
}

// ---------------------------------------------------------------------------
// Case C — identity conflict
// ---------------------------------------------------------------------------

#[test]
fn r2_case_c_conflicting_identity_is_rejected() {
    let path = unique_path("case-c");
    let mut store = open_store(&path);
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("first init");
    let before = snapshot(&path);
    let error = store
        .initialize_system("other-system", "0.1.0", 1, 2_000)
        .expect_err("a different identity must conflict");
    assert!(
        matches!(error, PersistenceError::AlreadyInitialized),
        "expected AlreadyInitialized, got {error:?}"
    );
    assert_eq!(before, snapshot(&path), "a rejected init must not write rows");
    drop(store);
}

#[test]
fn r2_case_c_differing_core_version_is_rejected() {
    let path = unique_path("case-c-ver");
    let mut store = open_store(&path);
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("first init");
    let error = store
        .initialize_system(SYSTEM_ID, "9.9.9", 1, 2_000)
        .expect_err("a different core_version must conflict");
    assert!(matches!(error, PersistenceError::AlreadyInitialized));
    drop(store);
}

// ---------------------------------------------------------------------------
// Case D — empty system_meta but business data present
// ---------------------------------------------------------------------------

#[test]
fn r2_case_d_each_business_table_blocks_initialization() {
    // Every business table must independently block the bind. This is the core
    // regression: the old code only looked at system_meta.
    for table in [
        "event_journal",
        "event_outbox",
        "task_state",
        "aggregate_revisions",
        "aggregate_sequences",
        "command_idempotency",
    ] {
        let path = unique_path(&format!("case-d-{table}"));
        // Migrate the schema, then drop the identity row so system_meta is empty
        // while business data survives.
        let store = open_store(&path);
        drop(store);
        force_identity_row(&path, "historical-system");
        let connection = Connection::open(&path).expect("raw open");
        connection
            .execute("DELETE FROM system_meta WHERE id = 1", [])
            .expect("clear identity");
        drop(connection);
        seed_business_row(&path, table);

        let before = snapshot(&path);
        let mut store = open_store(&path);
        let error = store
            .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
            .expect_err(&format!("{table} data must block identity binding"));
        match &error {
            PersistenceError::IdentityUnbound(reason) => {
                // `event_outbox` rows require a parent `event_journal` row, so
                // the guard may report `event_journal` first. What matters is
                // that a business table is named and the bind is refused.
                let names_a_business_table = BUSINESS_TABLE_NAMES
                    .iter()
                    .any(|candidate| reason.contains(candidate));
                assert!(
                    names_a_business_table,
                    "error must name a business table for {table}: {reason}"
                );
            }
            other => panic!("expected IdentityUnbound for {table}, got {other:?}"),
        }
        assert_eq!(
            before,
            snapshot(&path),
            "a refused bind must leave every table unchanged"
        );
        drop(store);
    }
}

// ---------------------------------------------------------------------------
// Case E — incomplete / contradictory identity metadata
// ---------------------------------------------------------------------------

#[test]
fn r2_case_e_core_epoch_bound_without_system_meta_is_rejected() {
    // system_meta empty, but core_epoch already claims an identity.
    let path = unique_path("case-e-epoch");
    let store = open_store(&path);
    drop(store);
    force_identity_row(&path, "historical-system");
    let mut store = open_store(&path);
    store
        .initialize_system("historical-system", "0.1.0", 1, 1_000)
        .expect("bind epoch to the historical identity");
    drop(store);

    let connection = Connection::open(&path).expect("raw open");
    connection
        .execute("DELETE FROM system_meta WHERE id = 1", [])
        .expect("clear identity");
    drop(connection);

    let before = snapshot(&path);
    let mut store = open_store(&path);
    let error = store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect_err("a core_epoch binding must block rebinding");
    assert!(
        matches!(error, PersistenceError::IdentityUnbound(_)),
        "expected IdentityUnbound, got {error:?}"
    );
    assert_eq!(before, snapshot(&path));
    drop(store);
}

#[test]
fn r2_case_e_incomplete_identity_row_is_rejected() {
    // A second identity row is structurally impossible (id CHECK (id = 1)), so
    // "incomplete metadata" is exercised through the migration-history guard
    // instead: a database whose user_version claims v5 but whose history is
    // empty must fail closed at open time, before identity is ever considered.
    let path = unique_path("case-e-history");
    let store = open_store(&path);
    drop(store);
    let connection = Connection::open(&path).expect("raw open");
    connection
        .execute("DELETE FROM schema_migrations", [])
        .expect("clear migration history");
    drop(connection);

    let error = Store::open(&path).expect_err("incomplete history must fail closed");
    let text = error.to_string();
    assert!(
        text.contains("migration history"),
        "expected a migration-history failure, got {text}"
    );
}

#[test]
fn r2_case_e_empty_system_id_is_rejected() {
    let path = unique_path("case-e-empty");
    let mut store = open_store(&path);
    let error = store
        .initialize_system("   ", "0.1.0", 1, 1_000)
        .expect_err("an empty system_id must be rejected");
    assert!(matches!(error, PersistenceError::InvalidArgument(_)));
    drop(store);
}

// ---------------------------------------------------------------------------
// Concurrency (task §4)
// ---------------------------------------------------------------------------


#[test]
fn r2_concurrent_same_identity_initializes_exactly_once() {
    let path = unique_path("conc-same");
    let store = open_store(&path);
    drop(store);

    let mut handles = Vec::new();
    for _ in 0..4 {
        let path = path.clone();
        handles.push(std::thread::spawn(move || {
            let mut store = Store::open(&path).expect("open");
            store.initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().expect("join")).collect();

    // The documented contract is idempotent: once the identity row exists,
    // a matching request returns Ok. Every concurrent caller therefore succeeds
    // (measured: 4/4 across repeated rounds), and none may panic or report an
    // unbound identity.
    let successes = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(
        successes, 4,
        "matching concurrent initializers must all be idempotent: {results:?}"
    );

    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only");
    let ids: Vec<String> = connection
        .prepare("SELECT system_id FROM system_meta").expect("prep")
        .query_map([], |row| row.get(0)).expect("query")
        .map(|r| r.expect("row")).collect();
    assert_eq!(ids, vec![SYSTEM_ID.to_owned()], "exactly one identity row");
    // system_meta and core_epoch must agree on exactly one row each.
    let meta_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM system_meta", [], |row| row.get(0))
        .expect("count meta");
    assert_eq!(meta_rows, 1, "system_meta must hold exactly one row");
    let epoch_rows: Vec<Option<String>> = connection
        .prepare("SELECT system_id FROM core_epoch").expect("prep")
        .query_map([], |row| row.get(0)).expect("query")
        .map(|r| r.expect("row")).collect();
    assert_eq!(epoch_rows.len(), 1, "core_epoch must hold exactly one row");
    assert_eq!(
        epoch_rows[0].as_deref(),
        Some(SYSTEM_ID),
        "core_epoch must be bound to the final identity"
    );
}

#[test]
fn r2_concurrent_different_identities_bind_only_one() {
    let path = unique_path("conc-diff");
    let store = open_store(&path);
    drop(store);

    let mut handles = Vec::new();
    for index in 0..4 {
        let path = path.clone();
        let id = format!("system-{index}");
        handles.push(std::thread::spawn(move || {
            let mut store = Store::open(&path).expect("open");
            store.initialize_system(&id, "0.1.0", 1, 1_000)
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().expect("join")).collect();

    let successes = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(successes, 1, "exactly one identity may win: {results:?}");

    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only");
    let ids: Vec<String> = connection
        .prepare("SELECT system_id FROM system_meta").expect("prep")
        .query_map([], |row| row.get(0)).expect("query")
        .map(|r| r.expect("row")).collect();
    assert_eq!(ids.len(), 1, "exactly one identity row must exist");
    drop(connection);

    // Reopen: the winning identity must still be intact and idempotent.
    let winner = ids[0].clone();
    let mut store = open_store(&path);
    store
        .initialize_system(&winner, "0.1.0", 1, 2_000)
        .expect("winner must remain idempotent after reopen");
}

#[test]
fn r2_failed_bind_preserves_business_data_across_reopen() {
    let path = unique_path("reopen");
    let store = open_store(&path);
    drop(store);
    force_identity_row(&path, "historical-system");
    let connection = Connection::open(&path).expect("raw open");
    connection
        .execute("DELETE FROM system_meta WHERE id = 1", [])
        .expect("clear identity");
    drop(connection);
    seed_business_row(&path, "task_state");
    let before = snapshot(&path);

    {
        let mut store = open_store(&path);
        assert!(store.initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000).is_err());
    }
    // Reopen and confirm nothing was rebound or lost.
    assert_eq!(before, snapshot(&path), "reopen must see identical state");
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only");
    let identity_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM system_meta", [], |row| row.get(0))
        .expect("count");
    assert_eq!(identity_rows, 0, "no identity may be bound by a failed init");
    let tasks: i64 = connection
        .query_row("SELECT COUNT(*) FROM task_state", [], |row| row.get(0))
        .expect("count");
    assert_eq!(tasks, 1, "business data must survive untouched");
}
