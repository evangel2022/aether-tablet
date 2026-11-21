use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    payload_fingerprint, CommandRequest, EventDraft, IdempotentCommand, MutationPlan,
    PersistenceError, Store, CANONICALIZATION_VERSION, CURRENT_SCHEMA_VERSION, FINGERPRINT_VERSION,
    RESPONSE_SCHEMA_VERSION,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p1.3-{label}-{nanos}-{suffix}.sqlite"))
}

fn initialized_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open persistent test database");
    store
        .initialize_system("test-system", "0.1.0", 1, 1_000)
        .expect("initialize system metadata");
    (store, path)
}

fn command(key: &str, payload: serde_json::Value) -> CommandRequest {
    CommandRequest {
        scope: "test-command".to_owned(),
        idempotency_key: key.to_owned(),
        command_identity: "test.command/v1".to_owned(),
        payload,
    }
}

fn idempotent(request: &CommandRequest, response: &str, plan: MutationPlan) -> IdempotentCommand {
    IdempotentCommand {
        request: request.clone(),
        response_json: response.to_owned(),
        plan,
    }
}

#[test]
fn fresh_open_migrates_and_configures_connection() {
    let path = unique_path("fresh");
    let store = Store::open(&path).expect("fresh open");
    assert_eq!(
        store.schema_version().expect("version"),
        CURRENT_SCHEMA_VERSION
    );
    let config = store.configuration_report().expect("configuration");
    assert_eq!(config.journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(config.synchronous, 2);
    assert_eq!(config.foreign_keys, 1);
    assert_eq!(config.busy_timeout_ms, 5_000);
    assert_eq!(config.wal_autocheckpoint, 1_000);
    assert!(store.migration_report().applied);

    let tables = store.table_names().expect("tables");
    for required in [
        "system_meta",
        "aggregate_revisions",
        "global_sequence",
        "aggregate_sequences",
        "command_idempotency",
    ] {
        assert!(
            tables.iter().any(|table| table == required),
            "missing {required}"
        );
    }
    assert!(tables.iter().any(|table| table == "event_journal"));
    assert!(tables.iter().any(|table| table == "event_outbox"));
    assert!(tables.iter().any(|table| table == "schema_migrations"));
    assert_eq!(store.integrity_check().expect("integrity"), ());
}

#[test]
fn reopen_preserves_metadata_and_does_not_repeat_migration() {
    let (store, path) = initialized_store("reopen");
    let revision = store.system_revision().expect("revision");
    drop(store);

    let reopened = Store::open(&path).expect("reopen");
    assert_eq!(
        reopened.schema_version().expect("version"),
        CURRENT_SCHEMA_VERSION
    );
    assert!(!reopened.migration_report().applied);
    assert_eq!(reopened.system_revision().expect("revision"), revision);
}

#[test]
fn repeated_initialization_is_idempotent_and_conflicts_on_different_identity() {
    let (mut store, _) = initialized_store("initialize");
    store
        .initialize_system("test-system", "0.1.0", 1, 2_000)
        .expect("same identity is idempotent");
    let error = store
        .initialize_system("other-system", "0.1.0", 1, 2_000)
        .expect_err("different identity must conflict");
    assert!(matches!(error, PersistenceError::AlreadyInitialized));
}

#[test]
fn future_schema_version_fails_closed_without_rewriting() {
    let path = unique_path("future");
    let connection = Connection::open(&path).expect("open raw connection");
    connection
        .pragma_update(None, "user_version", 99_i64)
        .expect("set future version");
    drop(connection);

    let error = Store::open(&path).expect_err("future version must fail");
    assert!(matches!(
        error,
        PersistenceError::UnsupportedSchemaVersion {
            found: 99,
            supported: CURRENT_SCHEMA_VERSION
        }
    ));
    let connection = Connection::open(&path).expect("reopen raw connection");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(version, 99);
}

#[test]
fn invalid_database_path_fails_without_creating_a_database() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let invalid = std::env::temp_dir().join(format!(
        "aether-p1.3-missing-parent-{nanos}/database.sqlite"
    ));
    let error = Store::open(&invalid).expect_err("missing parent must fail");
    assert!(matches!(
        error,
        PersistenceError::Sqlite(_) | PersistenceError::InvalidConfiguration(_)
    ));
}

#[test]
fn read_only_connection_rejects_writes() {
    let (store, path) = initialized_store("readonly");
    drop(store);
    let mut read_only = Store::open_read_only(&path).expect("read-only open");
    let error = read_only
        .bump_system_revision(0, 3_000)
        .expect_err("write must fail");
    assert!(matches!(error, PersistenceError::Sqlite(_)));
}

#[test]
fn optimistic_revision_rejects_stale_writes() {
    let (mut store, _) = initialized_store("revision");
    assert_eq!(store.bump_system_revision(0, 10).expect("first bump"), 1);
    let error = store
        .bump_system_revision(0, 11)
        .expect_err("stale revision must fail");
    assert!(matches!(
        error,
        PersistenceError::StaleRevision {
            expected: 0,
            actual: 1
        }
    ));
    assert_eq!(store.system_revision().expect("revision"), 1);
}

#[test]
fn aggregate_revision_rejects_stale_writes() {
    let (mut store, _) = initialized_store("aggregate-revision");
    let outcome = store
        .apply_plan(&MutationPlan::new().bump_aggregate_revision("task", "task-1", 0, 10))
        .expect("first aggregate bump");
    assert_eq!(outcome.aggregate_revisions, vec![1]);
    let error = store
        .apply_plan(&MutationPlan::new().bump_aggregate_revision("task", "task-1", 0, 11))
        .expect_err("stale aggregate revision must fail");
    assert!(matches!(
        error,
        PersistenceError::StaleAggregateRevision { .. }
    ));
}

#[test]
fn sequence_allocation_is_monotonic_and_scoped() {
    let (mut store, _) = initialized_store("sequences");
    let first_a = store
        .allocate_sequences("task", "task-a", 10)
        .expect("first a");
    let first_b = store
        .allocate_sequences("task", "task-b", 11)
        .expect("first b");
    let second_a = store
        .allocate_sequences("task", "task-a", 12)
        .expect("second a");

    assert_eq!(first_a.global_sequence, 1);
    assert_eq!(first_b.global_sequence, 2);
    assert_eq!(second_a.global_sequence, 3);
    assert_eq!(first_a.aggregate_sequence, 1);
    assert_eq!(first_b.aggregate_sequence, 1);
    assert_eq!(second_a.aggregate_sequence, 2);
}

#[test]
fn transaction_rollback_does_not_consume_sequences_or_revision() {
    let (mut store, _) = initialized_store("rollback");
    let error = store
        .apply_plan(
            &MutationPlan::new()
                .allocate_sequences("task", "task-rollback", 20)
                .bump_system_revision(99, 20),
        )
        .expect_err("injected stale revision failure");
    assert!(matches!(error, PersistenceError::StaleRevision { .. }));
    assert_eq!(store.system_revision().expect("revision"), 0);
    let allocation = store
        .allocate_sequences("task", "task-rollback", 21)
        .expect("allocation after rollback");
    assert_eq!(allocation.global_sequence, 1);
    assert_eq!(allocation.aggregate_sequence, 1);
}

#[test]
fn canonical_payload_fingerprint_is_stable_for_object_order() {
    let left = json!({"b": 2, "a": 1, "nested": {"z": true, "y": "x"}});
    let right = json!({"nested": {"y": "x", "z": true}, "a": 1, "b": 2});
    assert_eq!(payload_fingerprint(&left), payload_fingerprint(&right));
}

#[test]
fn canonical_payload_fingerprint_defines_primitive_and_array_semantics() {
    assert_eq!(payload_fingerprint(&json!(null)), "null");
    assert_eq!(
        payload_fingerprint(&json!([1, null, {"b": true, "a": "x"}])),
        "[1,null,{\"a\":\"x\",\"b\":true}]"
    );
    assert_ne!(
        payload_fingerprint(&json!([1, 2])),
        payload_fingerprint(&json!([2, 1]))
    );
    assert_ne!(
        payload_fingerprint(&json!(1)),
        payload_fingerprint(&json!(1.0))
    );
    assert_ne!(
        payload_fingerprint(&json!({"value": 1})),
        payload_fingerprint(&json!({"value": "1"}))
    );
}

#[test]
fn incompatible_stored_idempotency_versions_fail_closed() {
    let (mut store, path) = initialized_store("version-mismatch");
    let request = command("version-command", json!({"version": 1}));
    store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"ok\":true}",
                MutationPlan::new().bump_system_revision(0, 80),
            ),
            80,
        )
        .expect("seed versioned record");
    drop(store);

    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute(
            "UPDATE command_idempotency SET fingerprint_version = 0, canonicalization_version = 0, response_schema_version = 0",
            [],
        )
        .expect("tamper versions");
    drop(connection);

    let mut reopened = Store::open(&path).expect("reopen");
    let error = reopened
        .execute_idempotent(
            &idempotent(&request, "{\"ignored\":true}", MutationPlan::new()),
            81,
        )
        .expect_err("old version must not be silently replayed");
    assert!(matches!(
        error,
        PersistenceError::IdempotencyVersionMismatch(_)
    ));
    assert_eq!(
        (
            FINGERPRINT_VERSION,
            CANONICALIZATION_VERSION,
            RESPONSE_SCHEMA_VERSION
        ),
        (1, 1, 1)
    );
}

#[test]
fn old_fingerprint_version_fails_closed() {
    let (mut store, path) = initialized_store("old-fingerprint-version");
    let request = command("old-fingerprint-command", json!({"v": 1}));
    store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"ok\":true}",
                MutationPlan::new().bump_system_revision(0, 82),
            ),
            82,
        )
        .expect("seed");
    drop(store);

    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute("UPDATE command_idempotency SET fingerprint_version = 0", [])
        .expect("tamper fingerprint version");
    drop(connection);

    let mut reopened = Store::open(&path).expect("reopen");
    let error = reopened
        .execute_idempotent(
            &idempotent(&request, "{\"ignored\":true}", MutationPlan::new()),
            83,
        )
        .expect_err("old fingerprint version must fail closed");
    assert!(matches!(
        error,
        PersistenceError::IdempotencyVersionMismatch(_)
    ));
}

#[test]
fn old_response_schema_version_fails_closed() {
    let (mut store, path) = initialized_store("old-response-version");
    let request = command("old-response-command", json!({"v": 1}));
    store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"ok\":true}",
                MutationPlan::new().bump_system_revision(0, 84),
            ),
            84,
        )
        .expect("seed");
    drop(store);

    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute(
            "UPDATE command_idempotency SET response_schema_version = 0",
            [],
        )
        .expect("tamper response version");
    drop(connection);

    let mut reopened = Store::open(&path).expect("reopen");
    let error = reopened
        .execute_idempotent(
            &idempotent(&request, "{\"ignored\":true}", MutationPlan::new()),
            85,
        )
        .expect_err("old response schema version must fail closed");
    assert!(matches!(
        error,
        PersistenceError::IdempotencyVersionMismatch(_)
    ));
}

#[test]
fn matching_initialization_does_not_skip_missing_global_sequence() {
    let (store, path) = initialized_store("global-sequence-integrity");
    drop(store);
    let connection = Connection::open(&path).expect("raw connection");
    connection
        .execute("DELETE FROM global_sequence", [])
        .expect("remove global sequence");
    drop(connection);

    let mut reopened = Store::open(&path).expect("reopen");
    let error = reopened
        .initialize_system("test-system", "0.1.0", 1, 1_100)
        .expect_err("matching metadata must not hide missing sequence");
    assert!(matches!(error, PersistenceError::IntegrityCheckFailed(_)));
    let connection = Connection::open(&path).expect("inspect");
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM global_sequence", [], |row| row.get(0))
        .expect("count");
    assert_eq!(count, 0, "initialization must not silently repair");
}

#[test]
fn idempotent_command_commits_business_state_and_marker_together() {
    let (mut store, path) = initialized_store("idempotency");
    let request = command("cmd-1", json!({"amount": 10}));
    let outcome = store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"accepted\":true}",
                MutationPlan::new().bump_system_revision(0, 30),
            ),
            30,
        )
        .expect("first execution");
    assert!(!outcome.replayed);
    assert_eq!(outcome.committed_revision, 1);

    let record = store
        .lookup_idempotency(&request.scope, &request.idempotency_key)
        .expect("lookup")
        .expect("record");
    assert_eq!(record.status, "committed");
    assert_eq!(record.committed_revision, 1);
    drop(store);

    let mut reopened = Store::open(&path).expect("reopen");
    let replay = reopened
        .execute_idempotent(
            &idempotent(&request, "{\"ignored\":true}", MutationPlan::new()),
            31,
        )
        .expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.response_json, "{\"accepted\":true}");
    assert_eq!(replay.committed_revision, 1);
    assert_eq!(reopened.system_revision().expect("revision"), 1);
}

#[test]
fn idempotency_conflict_does_not_replay_or_mutate() {
    let (mut store, _) = initialized_store("conflict");
    let request = command("cmd-2", json!({"amount": 10}));
    store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"accepted\":true}",
                MutationPlan::new().bump_system_revision(0, 40),
            ),
            40,
        )
        .expect("first execution");

    let mut conflicting = request.clone();
    conflicting.payload = json!({"amount": 11});
    let error = store
        .execute_idempotent(
            &idempotent(&conflicting, "{\"unexpected\":true}", MutationPlan::new()),
            41,
        )
        .expect_err("different payload must conflict");
    assert!(matches!(
        error,
        PersistenceError::IdempotencyConflict { .. }
    ));
    assert_eq!(store.system_revision().expect("revision"), 1);
}

#[test]
fn commit_succeeded_but_response_lost_is_recovered_by_replay() {
    let (mut store, path) = initialized_store("response-lost");
    let request = command("cmd-3", json!({"operation": "commit"}));
    let outcome = store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"committed\":true}",
                MutationPlan::new().bump_system_revision(0, 50),
            ),
            50,
        )
        .expect("commit");
    drop(outcome);
    drop(store);

    let mut reopened = Store::open(&path).expect("reopen after response loss");
    let replay = reopened
        .execute_idempotent(
            &idempotent(&request, "{\"ignored\":true}", MutationPlan::new()),
            51,
        )
        .expect("replay after response loss");
    assert!(replay.replayed);
    assert_eq!(replay.response_json, "{\"committed\":true}");
    assert_eq!(reopened.system_revision().expect("revision"), 1);
}

#[test]
fn pre_commit_failure_rolls_back_business_state_and_marker() {
    let (mut store, _) = initialized_store("pre-commit");
    let request = command("cmd-4", json!({"operation": "fail"}));
    let error = store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"unexpected\":true}",
                MutationPlan::new()
                    .bump_system_revision(0, 60)
                    .bump_system_revision(99, 61),
            ),
            60,
        )
        .expect_err("injected failure");
    assert!(matches!(error, PersistenceError::StaleRevision { .. }));
    assert_eq!(store.system_revision().expect("revision"), 0);
    assert!(store
        .lookup_idempotency(&request.scope, &request.idempotency_key)
        .expect("lookup")
        .is_none());
}

#[test]
fn backup_restore_preserves_business_state_and_metadata() {
    let (mut store, _) = initialized_store("backup");
    let request = command("cmd-backup", json!({"backup": true}));
    store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"backedUp\":true}",
                MutationPlan::new().bump_system_revision(0, 70),
            ),
            70,
        )
        .expect("seed state");

    let backup_path = unique_path("backup-file");
    let backup = store.backup_to(&backup_path).expect("backup");
    assert!(backup.integrity_verified);
    drop(store);

    let restored_path = unique_path("restored-file");
    let restored = Store::restore_to_new(
        &backup_path,
        &restored_path,
        &super::test_platform::TestPlatform::new(),
    )
    .expect("restore");
    assert_eq!(
        restored.schema_version().expect("version"),
        CURRENT_SCHEMA_VERSION
    );
    assert_eq!(restored.system_revision().expect("revision"), 1);
    let record = restored
        .lookup_idempotency(&request.scope, &request.idempotency_key)
        .expect("lookup")
        .expect("idempotency record");
    assert_eq!(record.response_json, "{\"backedUp\":true}");
    restored.integrity_check().expect("integrity");
}

fn raw_counts(path: &std::path::Path) -> (i64, i64) {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("raw read connection");
    let events: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_journal", [], |row| row.get(0))
        .expect("event count");
    let outbox: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_outbox", [], |row| row.get(0))
        .expect("outbox count");
    (events, outbox)
}

fn marked_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("test store");
    store
        .initialize_system("tx-boundary-system", "0.1.0", 1, 1_000)
        .expect("initialize test store");
    store
        .mark_test_database()
        .expect("mark test database after initialization");
    (store, path)
}

fn transaction_event(session: &str, now: u64) -> EventDraft {
    EventDraft::new(
        "a0.command_session",
        session,
        "a0.command.recorded",
        1,
        "{\"n\":1}",
        "{\"kind\":\"simulated\",\"provider_id\":\"test\"}",
        now,
    )
    .with_outbox("a0.simulated")
}

#[test]
fn uncommitted_event_and_outbox_are_invisible_and_unclaimable() {
    let (mut store, path) = marked_store("tx-boundary-open");
    let now = 2_000_000_000_000;
    let plan = MutationPlan::new()
        .bump_system_revision(0, now)
        .append_event(transaction_event("tx-open", now));
    store
        .apply_plan_with_test_hook(&plan, || {
            assert_eq!(
                raw_counts(&path),
                (0, 0),
                "uncommitted journal/outbox rows must be invisible"
            );
            let mut secondary =
                Store::open_test_secondary(&path, 50).expect("secondary test connection");
            match secondary.claim_outbox("dispatcher-tx-open", now, 1_000, 8) {
                Ok(records) => assert!(records.is_empty(), "uncommitted outbox was claimed"),
                Err(PersistenceError::Sqlite(_)) => {
                    // A write-lock busy result is also a valid no-claim result.
                }
                Err(error) => panic!("unexpected claim error: {error}"),
            }
        })
        .expect("commit boundary transaction");
    assert_eq!(raw_counts(&path), (1, 1));
    let mut secondary = Store::open_test_secondary(&path, 50).expect("secondary after commit");
    assert_eq!(
        secondary
            .claim_outbox("dispatcher-tx-open", now, 1_000, 8)
            .expect("claim after commit")
            .len(),
        1
    );
}

#[test]
fn rolled_back_event_outbox_leave_no_rows_and_do_not_consume_sequence() {
    let (mut store, path) = marked_store("tx-boundary-rollback");
    let now = 2_000_000_000_000;
    let plan = MutationPlan::new()
        .bump_system_revision(0, now)
        .append_event(transaction_event("tx-rollback", now));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store
            .apply_plan_with_test_hook(&plan, || panic!("test transaction rollback"))
            .expect("unexpected commit");
    }));
    assert!(result.is_err(), "rollback hook must unwind");
    assert_eq!(raw_counts(&path), (0, 0));
    let outcome = store
        .apply_plan(&MutationPlan::new().append_event(transaction_event("tx-after", now)))
        .expect("event after rollback");
    assert_eq!(outcome.events[0].global_sequence, 1);
    assert_eq!(raw_counts(&path), (1, 1));
}

fn raw_marker_basic(path: &std::path::Path) -> (i64, i64) {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("raw marker connection");
    let application_id: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .expect("application id");
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user version");
    (application_id, user_version)
}

fn raw_marker_state(path: &std::path::Path) -> (i64, i64, i64, i64) {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("raw marker state connection");
    let application_id: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .expect("application id");
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user version");
    let system_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM system_meta", [], |row| row.get(0))
        .expect("system rows");
    let sequence_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM global_sequence", [], |row| row.get(0))
        .expect("sequence rows");
    (application_id, user_version, system_rows, sequence_rows)
}

#[test]
fn initialize_system_rejects_test_marker_without_mutation() {
    let path = unique_path("initialize-marker");
    let mut store = Store::open(&path).expect("production test store");
    store
        .initialize_system("production-system", "0.1.0", 1, 1_000)
        .expect("initialize production test store");
    drop(store);
    let connection = Connection::open(&path).expect("raw mark connection");
    connection
        .pragma_update(None, "application_id", 1_095_062_600_i64)
        .expect("set test marker");
    drop(connection);
    let before = raw_marker_state(&path);
    assert_eq!(before.0, 1_095_062_600);
    assert_eq!(before.1, i64::from(CURRENT_SCHEMA_VERSION));

    let mut marked = Store::open_test_secondary(&path, 50).expect("secondary marked Store");
    let error = marked
        .initialize_system("production-system", "0.1.0", 1, 2_000)
        .expect_err("test-marked Store initialization must fail");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    drop(marked);
    let after = raw_marker_state(&path);
    assert_eq!(after, before, "initialize rejection must not mutate DB");
}

#[test]
fn malformed_marked_database_is_rejected_without_migration() {
    let path = unique_path("malformed-marker");
    let connection = Connection::open(&path).expect("raw malformed db");
    connection
        .execute("CREATE TABLE probe (id INTEGER)", [])
        .expect("probe table");
    connection
        .pragma_update(None, "application_id", 1_095_062_600_i64)
        .expect("set test marker");
    drop(connection);
    let before = raw_marker_basic(&path);
    let error = Store::open(&path).expect_err("malformed test marker must reject");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    let after = raw_marker_basic(&path);
    assert_eq!(after, before);
    let connection = Connection::open(&path).expect("inspect malformed db");
    let user_tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .expect("user tables");
    assert_eq!(user_tables, 1, "migration must not create schema tables");
}

#[test]
fn backup_rejects_existing_target_and_unavailable_parent() {
    let (store, _) = initialized_store("backup-failure");
    let backup_path = unique_path("existing-target");
    store.backup_to(&backup_path).expect("first backup");
    let error = store
        .backup_to(&backup_path)
        .expect_err("existing target must not be overwritten");
    assert!(matches!(error, PersistenceError::BackupFailed(_)));

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let unavailable = std::env::temp_dir().join(format!(
        "aether-p1.3-missing-backup-parent-{nanos}/backup.sqlite"
    ));
    let error = store
        .backup_to(&unavailable)
        .expect_err("unavailable backup target must fail");
    assert!(matches!(error, PersistenceError::BackupFailed(_)));
}

#[test]
fn restore_rejects_an_existing_target_database() {
    let (store, _) = initialized_store("restore-existing-source");
    let backup_path = unique_path("restore-existing-backup");
    store.backup_to(&backup_path).expect("backup");
    let existing_path = unique_path("restore-existing-target");
    let existing_store = Store::open(&existing_path).expect("existing target");
    drop(existing_store);

    let error = Store::restore_to_new(
        &backup_path,
        &existing_path,
        &super::test_platform::TestPlatform::new(),
    )
    .expect_err("restore must not overwrite an existing database");
    assert!(matches!(error, PersistenceError::BackupFailed(_)));
}
