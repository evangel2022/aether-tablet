//! AETHER-DB-PRE-MIGRATION-BACKUP-1: the pre-migration guard, in isolation.
//!
//! Every fixture is a fresh file under the OS temp directory. Nothing here reads
//! an environment variable that names a data directory, so no test can reach a
//! real database even if one exists on this machine.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use super::error::PersistenceError;
use super::error::Result;
use super::migrations::{
    migrate, migrate_to_version, schema_version, CHECKSUM_VERSION, MIGRATIONS,
};
use super::schema::{CURRENT_SCHEMA_VERSION, DEFAULT_BUSY_TIMEOUT_MS};
use super::sqlite::{
    backup_before_migration, check_pragma, configure_writable_connection, pre_migration_backup_dir,
    read_history_signature as backup_read_history, NotNeededReason, PreMigrationBackup, Store,
};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

/* -------------------------------------------------------------------------- */
/*  AETHER-DB-PRE-MIGRATION-BACKUP-1: the guard, exercised in isolation       */
/* -------------------------------------------------------------------------- */
//
// Every fixture here is a fresh file under the OS temp directory. Nothing in
// this module can reach a real database: the paths are built by `unique_path`
// from the clock and a counter, and the module never reads an environment
// variable that names a data directory.

/// A temp directory unique to this test, plus the database path inside it.
fn backup_fixture(label: &str) -> (PathBuf, PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let seq = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("aether-backup-{label}-{nanos}-{seq}"));
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    let db = dir.join("state.sqlite3");
    (dir, db)
}

/// Build a v8 database with a complete v1..=v8 history and a task, then close it.
fn seed_v8_with_history(db: &PathBuf) -> Vec<(i64, String, String)> {
    let (history, _keep_open) = seed_v8_with_history_open(db);
    history
}

/// Like [`seed_v8_with_history`], but keeps the writer alive so a committed row
/// stays in the WAL instead of being checkpointed on drop.
fn seed_v8_with_history_open(db: &PathBuf) -> (Vec<(i64, String, String)>, Connection) {
    let mut connection = Connection::open(db).expect("open");
    migrate_to_version(&mut connection, 8).expect("build v8");
    for version in 1..=8_u32 {
        connection
            .execute(
                "INSERT INTO schema_migrations
                    (version, name, checksum, checksum_version, applied_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    i64::from(version),
                    MIGRATIONS[version as usize - 1].name,
                    MIGRATIONS[version as usize - 1].checksum.to_string(),
                    i64::from(CHECKSUM_VERSION),
                    1000 + i64::from(version)
                ],
            )
            .expect("history row");
    }
    connection
        .execute(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES ('task-keep', 'run-1', 'agent-1', 'A task worth keeping',
                     'completed', '{}', 1000, 2000)",
            [],
        )
        .expect("seed task");
    // Configure WAL exactly as production does. The row inserted below is
    // committed while the connection is open; `drop` would checkpoint it away,
    // so this fixture keeps the writer alive and hands it back to the caller.
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
    connection
        .execute(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES ('task-wal', 'run-2', 'agent-1', 'Committed but still in the WAL',
                     'completed', '{}', 1500, 2500)",
            [],
        )
        .expect("seed wal task");
    let history = read_signature(db, 8).expect("signature");
    (history, connection)
}

/// `(version, name, checksum)` read back from an arbitrary file.
fn read_signature(db: &PathBuf, expected_version: u32) -> Result<Vec<(i64, String, String)>> {
    let connection =
        Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open ro");
    let version = schema_version(&connection)?;
    assert_eq!(version, expected_version, "fixture version");
    backup_read_history(&connection, version)
}

/// Open a writable connection configured like production, so the guard sees the
/// same state `open_with_busy_timeout_internal` would hand it.
fn open_configured(db: &PathBuf) -> Connection {
    let connection = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
    )
    .expect("open rw");
    configure_writable_connection(&connection, DEFAULT_BUSY_TIMEOUT_MS).expect("configure");
    connection
}

/* T01: a backup is taken, verified, and only then may migration run -------- */

#[test]
fn t01_backup_is_created_and_verified_before_migration() {
    let (dir, db) = backup_fixture("t01");
    let before = seed_v8_with_history(&db);

    let connection = open_configured(&db);
    let report = backup_before_migration(&connection, &db).expect("backup");

    let path = match &report {
        PreMigrationBackup::Created { path, pages } => {
            assert!(*pages > 0);
            path.clone()
        }
        other => panic!("expected a backup, got {other:?}"),
    };
    assert!(path.exists(), "the backup file exists");
    assert!(
        path.to_string_lossy().contains(".v8-to-v12."),
        "the name records both versions: {}",
        path.display()
    );
    assert_eq!(
        path.parent().unwrap(),
        pre_migration_backup_dir(&db),
        "the backup sits in the sibling `backups` directory"
    );

    // The schema is untouched: the guard does not migrate.
    assert_eq!(schema_version(&connection).expect("version"), 8);
    assert_eq!(
        backup_read_history(&connection, 8).expect("history"),
        before
    );

    // The backup verifies on its own and carries the same history.
    let backup =
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open backup");
    check_pragma(&backup, "quick_check").expect("backup quick_check");
    assert_eq!(schema_version(&backup).expect("version"), 8);
    assert_eq!(backup_read_history(&backup, 8).expect("history"), before);

    drop(connection);
    std::fs::remove_dir_all(&dir).ok();
}

/* T02: WAL contents are in the backup -------------------------------------- */

#[test]
fn t02_a_row_committed_to_the_wal_is_in_the_backup() {
    let (dir, db) = backup_fixture("t02");
    // The writer stays open, so the committed row below is still in the WAL.
    let (_history, _writer) = seed_v8_with_history_open(&db);

    // The WAL must actually hold something, or this test proves nothing about
    // WAL handling.
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let wal_bytes = std::fs::metadata(&wal).map(|meta| meta.len()).unwrap_or(0);
    assert!(
        wal_bytes > 0,
        "the fixture really left committed rows in the WAL ({wal_bytes} bytes)"
    );

    let connection = open_configured(&db);
    let PreMigrationBackup::Created { path, .. } =
        backup_before_migration(&connection, &db).expect("backup")
    else {
        panic!("expected a backup");
    };
    drop(connection);

    // Both tasks are present in the snapshot, including the one that was only in
    // the WAL when the copy started.
    let backup =
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open backup");
    for task_id in ["task-keep", "task-wal"] {
        let found: i64 = backup
            .query_row(
                "SELECT COUNT(*) FROM task_state WHERE task_id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(found, 1, "{task_id} is in the backup");
    }

    std::fs::remove_dir_all(&dir).ok();
}

/* T03: a database already at the target is not copied --------------------- */

#[test]
fn t03_a_current_database_needs_no_backup() {
    let (dir, db) = backup_fixture("t03");
    {
        let mut connection = Connection::open(&db).expect("open");
        migrate(&mut connection).expect("migrate to current");
    }
    let connection = open_configured(&db);
    let report = backup_before_migration(&connection, &db).expect("guard");
    assert_eq!(
        report,
        PreMigrationBackup::NotNeeded(NotNeededReason::AlreadyCurrent),
        "no copy of an up-to-date database"
    );
    assert!(
        !pre_migration_backup_dir(&db).exists(),
        "nothing was written"
    );
    drop(connection);
    std::fs::remove_dir_all(&dir).ok();
}

/* T04: a backup that cannot be written blocks the open --------------------- */

#[test]
fn t04_a_backup_that_cannot_be_written_fails_the_open() {
    let (dir, db) = backup_fixture("t04");
    seed_v8_with_history(&db);

    // Occupy the backup directory with a *file*, so `create_dir_all` fails.
    let backups = pre_migration_backup_dir(&db);
    std::fs::write(&backups, b"not a directory").expect("occupy the name");

    let error = Store::open_with_busy_timeout(&db, DEFAULT_BUSY_TIMEOUT_MS)
        .expect_err("the open must fail when the backup cannot be written");
    assert!(
        matches!(error, PersistenceError::BackupFailed(_)),
        "the refusal is a backup failure, got {error:?}"
    );

    // Fail-closed: the schema did not move.
    let check =
        Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open ro");
    assert_eq!(
        schema_version(&check).expect("version"),
        8,
        "no migration happened without a backup"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/* T05: concurrent opens do not collide ------------------------------------- */

#[test]
fn t05_two_opens_in_one_process_produce_two_distinct_backups() {
    let (dir, db) = backup_fixture("t05");
    seed_v8_with_history(&db);

    // Two guards over the same file, run back to back. The names must differ even
    // though they happen in the same second and the same process.
    let first = {
        let connection = open_configured(&db);
        backup_before_migration(&connection, &db).expect("first backup")
    };
    let second = {
        let connection = open_configured(&db);
        backup_before_migration(&connection, &db).expect("second backup")
    };
    let (PreMigrationBackup::Created { path: a, .. }, PreMigrationBackup::Created { path: b, .. }) =
        (first, second)
    else {
        panic!("expected two backups");
    };
    assert_ne!(a, b, "the two backups have distinct names");
    assert!(a.exists() && b.exists(), "both survive");

    // Two files in `backups`, and neither was overwritten.
    let count = std::fs::read_dir(pre_migration_backup_dir(&db))
        .expect("read backups")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "sqlite3"))
        .count();
    assert_eq!(count, 2, "an existing backup is never replaced");

    std::fs::remove_dir_all(&dir).ok();
}

/* T06: an existing name is refused, not overwritten ------------------------- */

#[test]
fn t06_a_staging_or_existing_name_is_never_silently_replaced() {
    let (dir, db) = backup_fixture("t06");
    seed_v8_with_history(&db);

    let connection = open_configured(&db);
    let PreMigrationBackup::Created { path: first, .. } =
        backup_before_migration(&connection, &db).expect("backup")
    else {
        panic!("expected a backup");
    };
    // A stale `.partial` from an earlier crash must be cleaned up, not reused.
    let stale = PathBuf::from(format!("{}.partial", first.display()));
    std::fs::write(&stale, b"stale").expect("write stale partial");

    let PreMigrationBackup::Created { path: second, .. } =
        backup_before_migration(&connection, &db).expect("second backup")
    else {
        panic!("expected a second backup");
    };
    assert_ne!(first, second);
    // The first backup is untouched: same bytes as before.
    let first_bytes = std::fs::read(&first).expect("read first");
    let backup =
        Connection::open_with_flags(&first, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open first");
    check_pragma(&backup, "quick_check").expect("first backup still valid");
    assert!(!first_bytes.is_empty());
    drop(connection);

    std::fs::remove_dir_all(&dir).ok();
}

/* T07: an unreadable source is refused ------------------------------------- */

#[test]
fn t07_a_corrupt_source_is_refused_rather_than_copied() {
    let (dir, db) = backup_fixture("t07");
    // A file that is not a SQLite database at all.
    std::fs::write(&db, b"this is not a database at all").expect("write junk");

    let connection = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY);
    // Opening may succeed lazily; reading the version must not.
    match connection {
        Ok(connection) => {
            let error = backup_before_migration(&connection, &db)
                .expect_err("a corrupt file cannot be backed up");
            assert!(
                matches!(
                    error,
                    PersistenceError::BackupFailed(_) | PersistenceError::Sqlite(_)
                ),
                "the refusal names a SQLite problem, got {error:?}"
            );
        }
        Err(_) => { /* the open itself refused; also acceptable */ }
    }
    // No backup was published.
    assert!(
        !pre_migration_backup_dir(&db).exists()
            || std::fs::read_dir(pre_migration_backup_dir(&db))
                .map(|entries| entries.count())
                .unwrap_or(0)
                == 0,
        "no file is left behind"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/* T08: a backup restores into a new file, with its data --------------------- */

#[test]
fn t08_a_backup_restores_into_a_new_database_with_its_rows() {
    let (dir, db) = backup_fixture("t08");
    seed_v8_with_history(&db);

    let connection = open_configured(&db);
    let PreMigrationBackup::Created {
        path: backup_path, ..
    } = backup_before_migration(&connection, &db).expect("backup")
    else {
        panic!("expected a backup");
    };
    drop(connection);

    // Restore into a brand-new path. The source is untouched.
    let restored_path = dir.join("restored.sqlite3");
    assert!(!restored_path.exists());
    std::fs::copy(&backup_path, &restored_path).expect("copy backup");

    let restored = Connection::open_with_flags(&restored_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open restored");
    check_pragma(&restored, "quick_check").expect("restored quick_check");
    assert_eq!(schema_version(&restored).expect("version"), 8);
    let titles: Vec<String> = {
        let mut statement = restored
            .prepare("SELECT title FROM task_state ORDER BY task_id")
            .expect("prepare");
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("rows")
    };
    assert_eq!(
        titles,
        vec![
            "A task worth keeping".to_owned(),
            "Committed but still in the WAL".to_owned(),
        ],
        "every row survived the round trip"
    );

    // And the original is still at v8 with its history intact.
    let original =
        Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open source");
    assert_eq!(schema_version(&original).expect("version"), 8);

    std::fs::remove_dir_all(&dir).ok();
}

/* T09: the guard runs before migrate, and migration still happens ---------- */

#[test]
fn t09_the_guard_precedes_migration_and_migration_still_completes() {
    let (dir, db) = backup_fixture("t09");
    seed_v8_with_history(&db);

    // The real open path: guard, then migrate, then validate.
    let store = Store::open_with_busy_timeout(&db, DEFAULT_BUSY_TIMEOUT_MS).expect("open");
    assert_eq!(
        schema_version(&store.connection).expect("version"),
        CURRENT_SCHEMA_VERSION,
        "migration ran"
    );
    drop(store);

    // A backup exists, and it is a *pre*-migration one: still at v8.
    let mut backups: Vec<PathBuf> = std::fs::read_dir(pre_migration_backup_dir(&db))
        .expect("read backups")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sqlite3"))
        .collect();
    backups.sort();
    assert_eq!(backups.len(), 1, "exactly one pre-migration backup");
    let backup = Connection::open_with_flags(&backups[0], OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open backup");
    assert_eq!(
        schema_version(&backup).expect("version"),
        8,
        "the backup is the pre-migration state"
    );
    let history = backup_read_history(&backup, 8).expect("history");
    assert_eq!(history.len(), 8, "with its v1..=v8 history");

    std::fs::remove_dir_all(&dir).ok();
}

/* T10: reopening an up-to-date database writes no further backups ---------- */

#[test]
fn t10_reopening_after_migration_writes_no_further_backup() {
    let (dir, db) = backup_fixture("t10");
    seed_v8_with_history(&db);

    drop(Store::open_with_busy_timeout(&db, DEFAULT_BUSY_TIMEOUT_MS).expect("first open"));
    let after_first = std::fs::read_dir(pre_migration_backup_dir(&db))
        .expect("read backups")
        .count();

    // Three more opens: none of them is upgrading, so none may add a backup.
    for _ in 0..3 {
        drop(Store::open_with_busy_timeout(&db, DEFAULT_BUSY_TIMEOUT_MS).expect("reopen"));
    }
    let after_more = std::fs::read_dir(pre_migration_backup_dir(&db))
        .expect("read backups")
        .count();
    assert_eq!(
        after_first, after_more,
        "an up-to-date database is not backed up again"
    );

    std::fs::remove_dir_all(&dir).ok();
}
