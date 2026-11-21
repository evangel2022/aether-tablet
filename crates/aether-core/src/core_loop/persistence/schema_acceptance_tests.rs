use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{PersistenceError, Store, CURRENT_SCHEMA_VERSION};
use rusqlite::Connection;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p1.3.3-{label}-{nanos}-{suffix}.sqlite"))
}

fn created_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("create store");
    store
        .initialize_system("test-system", "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

fn open_error(path: &PathBuf) -> PersistenceError {
    Store::open(path).expect_err("modified schema must be rejected")
}

#[test]
fn future_version_is_rejected_before_journal_mode_change() {
    let path = unique_path("future-journal");
    let connection = Connection::open(&path).expect("open raw database");
    connection
        .pragma_update(None, "journal_mode", "DELETE")
        .expect("set delete journal");
    connection
        .execute("CREATE TABLE probe (id INTEGER)", [])
        .expect("create probe");
    connection
        .pragma_update(None, "user_version", 99_i64)
        .expect("set future version");
    drop(connection);

    let before = Connection::open(&path).expect("inspect before");
    let before_mode: String = before
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("before journal");
    let before_version: i64 = before
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("before version");
    drop(before);
    assert_eq!(before_mode.to_ascii_lowercase(), "delete");
    assert_eq!(before_version, 99);

    let error = Store::open(&path).expect_err("future version must fail");
    assert!(matches!(
        error,
        PersistenceError::UnsupportedSchemaVersion {
            found: 99,
            supported: CURRENT_SCHEMA_VERSION
        }
    ));

    let after = Connection::open(&path).expect("inspect after");
    let after_mode: String = after
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("after journal");
    let after_version: i64 = after
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("after version");
    let probe_tables: i64 = after
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'probe'",
            [],
            |row| row.get(0),
        )
        .expect("probe table");
    assert_eq!(after_mode.to_ascii_lowercase(), "delete");
    assert_eq!(after_version, 99);
    assert_eq!(probe_tables, 1);
}

#[test]
fn missing_system_meta_column_is_schema_mismatch() {
    let (store, path) = created_store("missing-system-column");
    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute("ALTER TABLE system_meta DROP COLUMN core_version", [])
        .expect("drop column");
    drop(connection);

    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn missing_aggregate_revision_column_is_schema_mismatch() {
    let (store, path) = created_store("missing-aggregate-column");
    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute(
            "ALTER TABLE aggregate_revisions DROP COLUMN updated_at_ms",
            [],
        )
        .expect("drop column");
    drop(connection);

    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn removed_command_idempotency_primary_key_is_schema_mismatch() {
    let (store, path) = created_store("missing-idempotency-pk");
    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute_batch(
            "DROP TABLE command_idempotency;
             CREATE TABLE command_idempotency (
                 scope TEXT NOT NULL,
                 idempotency_key TEXT NOT NULL,
                 command_identity TEXT NOT NULL,
                 request_fingerprint TEXT NOT NULL,
                 response_json TEXT NOT NULL,
                 committed_revision INTEGER NOT NULL,
                 status TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             );",
        )
        .expect("recreate without primary key");
    drop(connection);

    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn removed_system_meta_unique_constraint_is_schema_mismatch() {
    let (store, path) = created_store("missing-unique");
    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute_batch(
            "DROP TABLE system_meta;
             CREATE TABLE system_meta (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 system_id TEXT NOT NULL,
                 core_version TEXT NOT NULL,
                 protocol_version INTEGER NOT NULL,
                 revision INTEGER NOT NULL DEFAULT 0,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL
             );",
        )
        .expect("recreate without unique");
    drop(connection);

    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn removed_idempotency_created_at_index_is_schema_mismatch() {
    let (store, path) = created_store("missing-index");
    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute("DROP INDEX command_idempotency_created_at_idx", [])
        .expect("drop index");
    drop(connection);

    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn unexpected_foreign_key_is_schema_mismatch() {
    let (store, path) = created_store("unexpected-foreign-key");
    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE aggregate_revisions;
             CREATE TABLE aggregate_revisions (
                 aggregate_type TEXT NOT NULL,
                 aggregate_id TEXT NOT NULL,
                 revision INTEGER NOT NULL DEFAULT 0,
                 updated_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (aggregate_type, aggregate_id),
                 FOREIGN KEY (aggregate_id) REFERENCES system_meta(system_id)
             );",
        )
        .expect("recreate with unexpected foreign key");
    drop(connection);

    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn incomplete_version_one_schema_is_schema_mismatch() {
    let path = unique_path("incomplete-v1");
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute("CREATE TABLE unrelated (id INTEGER)", [])
        .expect("create unrelated table");
    connection
        .pragma_update(None, "user_version", 1_i64)
        .expect("set version one");
    drop(connection);

    assert!(matches!(
        open_error(&path),
        PersistenceError::MigrationFailed { version: 2, .. }
    ));
}

#[test]
fn conflicting_objects_at_version_zero_fail_migration_and_remain_unrepaired() {
    let path = unique_path("conflicting-v0");
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute("CREATE TABLE system_meta (id INTEGER)", [])
        .expect("create conflicting table");
    drop(connection);

    let error = Store::open(&path).expect_err("migration must fail on conflict");
    assert!(matches!(
        error,
        PersistenceError::MigrationFailed { version: 1, .. }
    ));

    let connection = Connection::open(&path).expect("inspect after failure");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    let conflicting_columns: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('system_meta')",
            [],
            |row| row.get(0),
        )
        .expect("conflicting table columns");
    assert_eq!(version, 0);
    assert_eq!(conflicting_columns, 1);
}

fn recreate_event_journal_with_table_sql(path: &PathBuf, transform: impl Fn(String) -> String) {
    let connection = Connection::open(path).expect("raw connection");
    connection
        .pragma_update(None, "foreign_keys", "OFF")
        .expect("foreign_keys off");
    let journal_sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'event_journal'",
            [],
            |row| row.get(0),
        )
        .expect("event journal SQL");
    let tampered = transform(journal_sql);
    connection
        .execute_batch(
            "DROP TRIGGER IF EXISTS event_journal_no_update;
             DROP TRIGGER IF EXISTS event_journal_no_delete;
             DROP INDEX IF EXISTS event_journal_global_sequence_uq;
             DROP INDEX IF EXISTS event_journal_aggregate_sequence_uq;
             DROP INDEX IF EXISTS event_journal_created_at_idx;
             DROP INDEX IF EXISTS event_journal_type_created_idx;
             DROP TABLE event_journal;",
        )
        .expect("drop event journal");
    connection
        .execute_batch(&tampered)
        .expect("recreate tampered event journal");
    connection
        .execute_batch(
            "CREATE UNIQUE INDEX event_journal_global_sequence_uq
                 ON event_journal (global_sequence);
             CREATE UNIQUE INDEX event_journal_aggregate_sequence_uq
                 ON event_journal (aggregate_type, aggregate_id, aggregate_sequence);
             CREATE INDEX event_journal_created_at_idx
                 ON event_journal (created_at_ms);
             CREATE INDEX event_journal_type_created_idx
                 ON event_journal (event_type, created_at_ms);
             CREATE TRIGGER event_journal_no_update
             BEFORE UPDATE ON event_journal
             BEGIN
                 SELECT RAISE(ABORT, 'event_journal is append-only');
             END;
             CREATE TRIGGER event_journal_no_delete
             BEFORE DELETE ON event_journal
             BEGIN
                 SELECT RAISE(ABORT, 'event_journal is append-only');
             END;",
        )
        .expect("restore event journal indexes/triggers");
}

fn recreate_event_outbox_with_table_sql(path: &PathBuf, transform: impl Fn(String) -> String) {
    let connection = Connection::open(path).expect("raw connection");
    let outbox_sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'event_outbox'",
            [],
            |row| row.get(0),
        )
        .expect("event outbox SQL");
    let tampered = transform(outbox_sql);
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS event_outbox_claim_idx;
             DROP INDEX IF EXISTS event_outbox_lease_idx;
             DROP INDEX IF EXISTS event_outbox_status_idx;
             DROP TABLE event_outbox;",
        )
        .expect("drop event outbox");
    connection
        .execute_batch(&tampered)
        .expect("recreate tampered event outbox");
    connection
        .execute_batch(
            "CREATE INDEX event_outbox_claim_idx
                 ON event_outbox (delivery_status, next_attempt_at_ms, outbox_id);
             CREATE INDEX event_outbox_lease_idx
                 ON event_outbox (lease_expires_at_ms);
             CREATE INDEX event_outbox_status_idx
                 ON event_outbox (delivery_status);",
        )
        .expect("restore event outbox indexes");
}

#[test]
fn missing_v3_check_constraint_is_schema_mismatch() {
    let (store, path) = created_store("missing-event-check");
    drop(store);
    recreate_event_journal_with_table_sql(&path, |sql| {
        let transformed = sql.replace("CHECK (aggregate_sequence > 0)", "");
        assert_ne!(transformed, sql, "expected CHECK text not found");
        transformed
    });
    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
    let connection = Connection::open(&path).expect("inspect");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));
}

#[test]
fn weakened_v3_payload_check_constraint_is_schema_mismatch() {
    let (store, path) = created_store("weakened-payload-check");
    drop(store);
    recreate_event_journal_with_table_sql(&path, |sql| {
        let transformed = sql.replace("1048576", "2097152");
        assert_ne!(transformed, sql, "payload size CHECK not found");
        transformed
    });
    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn weakened_outbox_status_check_is_schema_mismatch() {
    let (store, path) = created_store("weakened-outbox-check");
    drop(store);
    recreate_event_outbox_with_table_sql(&path, |sql| {
        let transformed = sql.replace(
            "CHECK (delivery_status IN (",
            "CHECK (1 OR delivery_status IN (",
        );
        assert_ne!(transformed, sql, "outbox status CHECK not found");
        transformed
    });
    assert!(matches!(
        open_error(&path),
        PersistenceError::SchemaMismatch(_)
    ));
}

#[test]
fn normal_version_one_schema_still_opens() {
    let (store, path) = created_store("normal");
    drop(store);
    let reopened = Store::open(&path).expect("normal schema remains valid");
    assert_eq!(
        reopened.schema_version().expect("version"),
        CURRENT_SCHEMA_VERSION
    );
}
