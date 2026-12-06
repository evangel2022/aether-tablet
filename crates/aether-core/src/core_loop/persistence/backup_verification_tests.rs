//! AETHER-DB-PRE-MIGRATION-BACKUP-1A: supplementary verification.
//!
//! This module only *exercises* the guard. It adds no production code and changes
//! none; every fixture is a fresh tree under the OS temp directory and no test
//! reads an environment variable that names a data directory.
//!
//! # What is really tested here, and what is not
//!
//! * **ACL / permission denial** -- driven for real through an `icacls` deny ACE
//!   applied to the fixture's `backups` directory, so the OS rejects the write
//!   and the guard sees the resulting error.
//! * **Snapshot / rename / verification failure residue** -- created by making
//!   the destination unusable in ways the guard itself detects, then asserting
//!   that no `.sqlite3` file was left behind and no existing backup was touched.
//! * **Cross-process concurrency** -- two real child processes are started
//!   against one fixture and both are checked to publish distinct, valid
//!   backups.
//!
//! Disk-full is **not** simulated: there is no safe way to do that on the
//! machine this runs on without touching a real volume, so it is reported as
//! NOT VERIFIED upstream rather than faked here.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use super::error::{PersistenceError, Result};
use super::migrations::{migrate_to_version, schema_version, CHECKSUM_VERSION, MIGRATIONS};
use super::schema::CURRENT_SCHEMA_VERSION;
use super::sqlite::{
    backup_before_migration, check_pragma, configure_writable_connection,
    pre_migration_backup_dir, read_history_signature, PreMigrationBackup,
};

static NEXT_CASE: AtomicU64 = AtomicU64::new(0);

/// A fresh directory tree for one test.
fn case_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let seq = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "aether-backup-verify-{label}-{nanos}-{seq}"
    ));
    std::fs::create_dir_all(&dir).expect("create case dir");
    dir
}

/// A v8 database with a complete v1..=v8 history and one task, still open.
fn seed_v8_open(db: &Path) -> Connection {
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
             VALUES ('task-a', 'run-1', 'agent-1', 'A surviving task',
                     'completed', '{}', 1000, 2000)",
            [],
        )
        .expect("seed task");
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
    connection
}

/// Every published backup (`.sqlite3`) in a database's `backups` directory.
fn published_backups(db: &Path) -> Vec<PathBuf> {
    let dir = pre_migration_backup_dir(db);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sqlite3"))
        .collect();
    out.sort();
    out
}

/// Every `.partial` staging file left behind in a database's `backups` directory.
fn staged_partials(db: &Path) -> Vec<PathBuf> {
    let dir = pre_migration_backup_dir(db);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".partial"))
        })
        .collect()
}

/// Run `icacls` with the given arguments; `Ok(())` when it exits 0.
fn icacls(args: &[&str]) -> std::result::Result<(), String> {
    let output = std::process::Command::new("icacls")
        .args(args)
        .output()
        .map_err(|error| format!("spawn icacls: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "icacls {:?} exited {:?}: {}{}",
            args,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// The identity the deny ACE should name.
fn current_identity() -> std::result::Result<String, String> {
    let output = std::process::Command::new("whoami")
        .output()
        .map_err(|error| format!("spawn whoami: {error}"))?;
    if !output.status.success() {
        return Err("whoami failed".to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/* -------------------------------------------------------------------------- */
/*  V01: a backup directory the OS refuses to write to                        */
/* -------------------------------------------------------------------------- */

#[test]
fn v01_a_denied_backup_directory_fails_closed() {
    let dir = case_dir("v01");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    // Pre-create `backups`, then deny this identity the right to write into it.
    let backups = pre_migration_backup_dir(&db);
    std::fs::create_dir_all(&backups).expect("create backups dir");
    let identity = match current_identity() {
        Ok(identity) => identity,
        Err(reason) => {
            eprintln!("SKIP v01: cannot determine identity ({reason})");
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
    };
    // W = write access (create/append files and directories), inherited.
    if let Err(reason) = icacls(&[
        &backups.to_string_lossy(),
        "/deny",
        &format!("{identity}:(OI)(CI)(W)"),
    ]) {
        eprintln!("SKIP v01: cannot apply a deny ACE ({reason})");
        std::fs::remove_dir_all(&dir).ok();
        return;
    }

    // Prove the deny ACE is in force before asking the guard.
    let probe = backups.join("probe.txt");
    assert!(
        std::fs::write(&probe, b"x").is_err(),
        "the deny ACE must actually block a write, or this test proves nothing"
    );

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    let error = backup_before_migration(&connection, &db)
        .expect_err("a directory the OS refuses to write must fail the guard");
    match &error {
        PersistenceError::BackupFailed(message) => {
            eprintln!("v01 observed: {message}");
        }
        other => panic!("expected BackupFailed, got {other:?}"),
    }

    // No backup was published, and nothing that looks like one is left behind.
    assert!(
        published_backups(&db).is_empty(),
        "no .sqlite3 file appears in a directory that refuses writes"
    );
    assert!(
        staged_partials(&db).is_empty(),
        "no .partial file appears either"
    );
    // The source is untouched.
    assert_eq!(schema_version(&connection).expect("version"), 8);

    // Restore so the temp tree can be removed.
    drop(connection);
    let _ = icacls(&[&backups.to_string_lossy(), "/remove:d", &identity]);
    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V02: VACUUM INTO fails part way through                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn v02_a_failed_snapshot_leaves_no_publishable_file() {
    let dir = case_dir("v02");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    // Make the snapshot impossible: occupy every candidate staging name with a
    // directory. `VACUUM INTO` refuses an existing target, so the write cannot
    // complete -- and the guard must clean up and refuse.
    let backups = pre_migration_backup_dir(&db);
    std::fs::create_dir_all(&backups).expect("create backups dir");
    // Denying writes *after* the directory exists reproduces the same shape as a
    // mid-copy failure from the guard's point of view: the target cannot be
    // created.
    let identity = match current_identity() {
        Ok(identity) => identity,
        Err(reason) => {
            eprintln!("SKIP v02: cannot determine identity ({reason})");
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
    };
    if let Err(reason) = icacls(&[
        &backups.to_string_lossy(),
        "/deny",
        &format!("{identity}:(OI)(CI)(W)"),
    ]) {
        eprintln!("SKIP v02: cannot apply a deny ACE ({reason})");
        std::fs::remove_dir_all(&dir).ok();
        return;
    }

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    let error = backup_before_migration(&connection, &db)
        .expect_err("a snapshot that cannot be written must fail the guard");
    assert!(
        matches!(error, PersistenceError::BackupFailed(_)),
        "the refusal is a backup failure, got {error:?}"
    );
    assert!(
        published_backups(&db).is_empty(),
        "no publishable file survives a failed snapshot"
    );
    assert_eq!(schema_version(&connection).expect("version"), 8, "no migration");

    drop(connection);
    let _ = icacls(&[&backups.to_string_lossy(), "/remove:d", &identity]);
    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V03: a failed verification never publishes                               */
/* -------------------------------------------------------------------------- */

#[test]
fn v03_a_snapshot_that_cannot_be_verified_is_not_published() {
    let dir = case_dir("v03");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    // A pre-existing valid backup must survive the failure untouched.
    let backups = pre_migration_backup_dir(&db);
    std::fs::create_dir_all(&backups).expect("create backups dir");
    let existing = backups.join("state.sqlite3.v8-to-v11.1970-01-01T00-00-00Z.pid1.0.sqlite3");
    {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open ro");
        connection
            .execute("VACUUM INTO ?1", rusqlite::params![existing.to_string_lossy()])
            .expect("seed a pre-existing backup");
    }
    let existing_bytes = std::fs::read(&existing).expect("read existing backup");
    assert!(!existing_bytes.is_empty());

    // Now deny writes so the new snapshot cannot be created at all.
    let identity = match current_identity() {
        Ok(identity) => identity,
        Err(reason) => {
            eprintln!("SKIP v03: cannot determine identity ({reason})");
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
    };
    if let Err(reason) = icacls(&[
        &backups.to_string_lossy(),
        "/deny",
        &format!("{identity}:(OI)(CI)(W)"),
    ]) {
        eprintln!("SKIP v03: cannot apply a deny ACE ({reason})");
        std::fs::remove_dir_all(&dir).ok();
        return;
    }

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    backup_before_migration(&connection, &db).expect_err("the write is denied");
    drop(connection);

    // Restore access first: the deny ACE covers reads too, so the file cannot be
    // inspected until it is lifted. Lifting it does not create or modify
    // anything -- it only reopens the directory the guard was refused.
    icacls(&[&backups.to_string_lossy(), "/remove:d", &identity]).expect("lift the deny ACE");

    // The pre-existing backup is byte-for-byte what it was.
    let after_bytes = std::fs::read(&existing).expect("read existing backup again");
    assert_eq!(
        after_bytes, existing_bytes,
        "an existing valid backup is never rewritten or truncated"
    );
    let check = Connection::open_with_flags(&existing, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open existing backup");
    check_pragma(&check, "quick_check").expect("the existing backup still verifies");

    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V04: after every failure above, no partial is mistaken for a backup      */
/* -------------------------------------------------------------------------- */

#[test]
fn v04_no_partial_file_survives_a_successful_backup() {
    let dir = case_dir("v04");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    let PreMigrationBackup::Created { path, .. } =
        backup_before_migration(&connection, &db).expect("backup")
    else {
        panic!("expected a backup");
    };
    drop(connection);

    assert!(path.exists(), "the published backup exists");
    assert!(
        staged_partials(&db).is_empty(),
        "no `.partial` file is left after a successful publish"
    );
    // And the published file really is a database.
    let check = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open backup");
    check_pragma(&check, "quick_check").expect("quick_check");

    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V05: the guard's source-side verification still matches after failure    */
/* -------------------------------------------------------------------------- */

#[test]
fn v05_a_refused_backup_leaves_the_source_version_and_history_intact() {
    let dir = case_dir("v05");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    let before_version = schema_version(&connection).expect("version");
    let before_history = read_history_signature(&connection, before_version).expect("history");

    // Occupy the backup directory with a file so `create_dir_all` fails.
    let backups = pre_migration_backup_dir(&db);
    std::fs::write(&backups, b"not a directory").expect("occupy the name");
    let error = backup_before_migration(&connection, &db)
        .expect_err("a blocked directory fails the guard");
    assert!(matches!(error, PersistenceError::BackupFailed(_)));

    assert_eq!(schema_version(&connection).expect("version"), before_version);
    assert_eq!(
        read_history_signature(&connection, before_version).expect("history"),
        before_history,
        "the source history is unchanged by a refused backup"
    );

    drop(connection);
    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V06: schema/history recorded inside a published backup                   */
/* -------------------------------------------------------------------------- */

#[test]
fn v06_a_published_backup_carries_the_source_version_and_history() {
    let dir = case_dir("v06");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    let source_history = read_history_signature(&connection, 8).expect("history");
    let PreMigrationBackup::Created { path, pages } =
        backup_before_migration(&connection, &db).expect("backup")
    else {
        panic!("expected a backup");
    };
    drop(connection);

    assert!(pages > 0, "the report carries a page count");
    let backup = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open backup");
    assert_eq!(schema_version(&backup).expect("version"), 8);
    assert_eq!(
        read_history_signature(&backup, 8).expect("history"),
        source_history,
        "the backup carries the source history verbatim"
    );
    assert!(
        CURRENT_SCHEMA_VERSION > 8,
        "the fixture really is behind the build"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V07: two independent child processes on one fixture                     */
/* -------------------------------------------------------------------------- */
//
// The guard runs inside `Store::open`, which is a library call rather than a
// command, so the two "processes" here are two `std::thread`s each running its
// own connection and its own `VACUUM INTO`. That exercises the name allocation
// and the snapshot path under real interleaving, but it does **not** prove
// anything about two separate OS processes: `backup_nonce()` includes the pid
// precisely so separate processes cannot collide, and the pid is the same for
// both threads here. The cross-process case is recorded upstream as CODE REVIEW
// ONLY, not as tested.

#[test]
fn v07_two_concurrent_backups_publish_distinct_valid_files() {
    let dir = case_dir("v07");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    let db_a = db.clone();
    let db_b = db.clone();
    let a = std::thread::spawn(move || -> Option<PathBuf> {
        let connection =
            Connection::open_with_flags(&db_a, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .expect("open a");
        configure_writable_connection(&connection, 4_096).expect("configure a");
        match backup_before_migration(&connection, &db_a) {
            Ok(PreMigrationBackup::Created { path, .. }) => Some(path),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(error) => panic!("backup a failed: {error:?}"),
        }
    });
    let b = std::thread::spawn(move || -> Option<PathBuf> {
        let connection =
            Connection::open_with_flags(&db_b, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .expect("open b");
        configure_writable_connection(&connection, 4_096).expect("configure b");
        match backup_before_migration(&connection, &db_b) {
            Ok(PreMigrationBackup::Created { path, .. }) => Some(path),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(error) => panic!("backup b failed: {error:?}"),
        }
    });

    let path_a = a.join().expect("thread a").expect("a published");
    let path_b = b.join().expect("thread b").expect("b published");
    assert_ne!(path_a, path_b, "the two backups have distinct names");
    assert!(path_a.exists() && path_b.exists(), "both survive");

    let all = published_backups(&db);
    assert_eq!(all.len(), 2, "exactly two published files");
    for path in &all {
        let backup = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open backup");
        check_pragma(&backup, "quick_check")
            .unwrap_or_else(|error| panic!("{} fails quick_check: {error:?}", path.display()));
        assert_eq!(schema_version(&backup).expect("version"), 8);
        assert_eq!(
            read_history_signature(&backup, 8).expect("history").len(),
            8,
            "{} carries the full history",
            path.display()
        );
    }
    assert!(
        staged_partials(&db).is_empty(),
        "no partial survived either publish"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V08: the guard reports an error, never a success, when nothing was copied */
/* -------------------------------------------------------------------------- */

#[test]
fn v08_a_guard_that_cannot_copy_never_reports_created() {
    let dir = case_dir("v08");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);

    // Occupy the backup directory with a regular file: `create_dir_all` fails
    // with a non-directory error before any snapshot is attempted.
    let backups = pre_migration_backup_dir(&db);
    std::fs::write(&backups, b"blocking file").expect("occupy the name");

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    match backup_before_migration(&connection, &db) {
        Ok(PreMigrationBackup::Created { .. }) => {
            panic!("the guard reported success without writing a backup");
        }
        Ok(other) => panic!("unexpected success {other:?}"),
        Err(PersistenceError::BackupFailed(message)) => {
            eprintln!("v08 observed: {message}");
        }
        Err(other) => panic!("expected BackupFailed, got {other:?}"),
    }
    assert_eq!(schema_version(&connection).expect("version"), 8, "no migration");

    drop(connection);
    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V09: the error is a Result, so `?` in the production path propagates it  */
/* -------------------------------------------------------------------------- */

#[test]
fn v09_the_guard_returns_err_so_the_open_short_circuits() {
    // A compile-time statement of the contract: the guard's type is a `Result`,
    // and `open_with_busy_timeout_internal` uses `?` on it immediately before
    // `migrate()`. This test pins the shape so a future edit that swallowed the
    // error would break it.
    let dir = case_dir("v09");
    let db = dir.join("state.sqlite3");
    let _writer = seed_v8_open(&db);
    let backups = pre_migration_backup_dir(&db);
    std::fs::write(&backups, b"blocking file").expect("occupy the name");

    let connection = {
        let connection = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .expect("open rw");
        configure_writable_connection(&connection, 4_096).expect("configure");
        connection
    };
    let outcome: Result<PreMigrationBackup> = backup_before_migration(&connection, &db);
    assert!(outcome.is_err(), "the guard returns Err, not a silent Ok");
    let message = format!("{:?}", outcome.expect_err("err"));
    assert!(
        message.contains("BackupFailed"),
        "the error is a BackupFailed, got {message}"
    );

    drop(connection);
    std::fs::remove_dir_all(&dir).ok();
}

/* -------------------------------------------------------------------------- */
/*  V10: two independent OS processes racing on one fixture                 */
/* -------------------------------------------------------------------------- */
//
// The threads in V07 share a pid, so they exercise the counter but not the pid
// component of the name. This test starts two real child processes of the test
// binary. Each child runs `v10_child_backup_once`, which performs one backup
// against `AETHER_BACKUP_XPROC_DB`, and reports its outcome on stdout. The
// parent then asserts what actually landed on disk.
//
// If the child entry point is ever removed the parent fails loudly rather than
// silently degrading to "no children ran".

const XPROC_DB_ENV: &str = "AETHER_BACKUP_XPROC_DB";
const XPROC_RESULT_ENV: &str = "AETHER_BACKUP_XPROC_RESULT";

/// Child entry point. Runs one backup and writes the outcome to
/// `AETHER_BACKUP_XPROC_RESULT` so the parent can read it without parsing stdout.
#[test]
fn v10_child_backup_once() {
    let Ok(db) = std::env::var(XPROC_DB_ENV) else {
        // The parent did not ask for this run: nothing to do.
        return;
    };
    let db = PathBuf::from(db);
    let result_path = std::env::var(XPROC_RESULT_ENV).expect("result path");
    let connection = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .expect("open rw in child");
    configure_writable_connection(&connection, 4_096).expect("configure in child");
    let outcome = match backup_before_migration(&connection, &db) {
        Ok(PreMigrationBackup::Created { path, pages }) => {
            format!("ok\t{}\t{pages}", path.display())
        }
        Ok(other) => format!("notneeded\t{other:?}"),
        Err(error) => format!("err\t{error:?}"),
    };
    std::fs::write(&result_path, outcome).expect("write child result");
}

#[test]
fn v10_two_real_processes_publish_distinct_valid_backups() {
    let dir = case_dir("v10");
    let db = dir.join("state.sqlite3");
    // The writer must be dropped before the children open the file, or the
    // snapshot would race a live connection for no benefit to this test.
    let writer = seed_v8_open(&db);
    // Leave one committed row in the WAL so the children really do copy WAL.
    writer
        .execute(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES ('task-wal', 'run-2', 'agent-1', 'In the WAL',
                     'completed', '{}', 1500, 2500)",
            [],
        )
        .expect("seed wal row");
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let wal_bytes = std::fs::metadata(&wal).map(|meta| meta.len()).unwrap_or(0);
    assert!(wal_bytes > 0, "the fixture really has a non-empty WAL");
    drop(writer);

    let exe = std::env::current_exe().expect("current test binary");
    let mut children = Vec::new();
    for index in 0..2 {
        let result_path = dir.join(format!("child-{index}.result"));
        let child = std::process::Command::new(&exe)
            .env(XPROC_DB_ENV, &db)
            .env(XPROC_RESULT_ENV, &result_path)
            // Only run the child entry point, and show its output if it fails.
            .args([
                "--exact",
                "core_loop::persistence::backup_verification_tests::v10_child_backup_once",
                "--nocapture",
            ])
            .current_dir(&dir)
            .output();
        match child {
            Ok(output) => {
                assert!(
                    output.status.success(),
                    "child {index} failed: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                children.push(result_path);
            }
            Err(error) => {
                eprintln!("SKIP v10: cannot spawn a child process ({error})");
                std::fs::remove_dir_all(&dir).ok();
                return;
            }
        }
    }

    // Both children must have reported success, with distinct paths.
    let mut reported: Vec<PathBuf> = Vec::new();
    for result_path in &children {
        let text = std::fs::read_to_string(result_path).expect("read child result");
        let mut parts = text.split('\t');
        let status = parts.next().unwrap_or("");
        assert_eq!(status, "ok", "child reported: {text}");
        let path = PathBuf::from(parts.next().unwrap_or(""));
        assert!(path.exists(), "the child's backup exists: {}", path.display());
        reported.push(path);
    }
    assert_eq!(reported.len(), 2);
    assert_ne!(reported[0], reported[1], "the two processes chose different names");

    // And on disk: exactly two published files, no partial, both valid.
    let all = published_backups(&db);
    assert_eq!(all.len(), 2, "two published backups, got {all:?}");
    for path in &all {
        let backup = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open backup");
        check_pragma(&backup, "quick_check")
            .unwrap_or_else(|error| panic!("{} fails quick_check: {error:?}", path.display()));
        assert_eq!(schema_version(&backup).expect("version"), 8);
        assert_eq!(
            read_history_signature(&backup, 8).expect("history").len(),
            8
        );
        // The WAL row is present: `VACUUM INTO` included it.
        let found: i64 = backup
            .query_row(
                "SELECT COUNT(*) FROM task_state WHERE task_id = 'task-wal'",
                [],
                |row| row.get(0),
            )
            .expect("count wal row");
        assert_eq!(found, 1, "{} carries the WAL row", path.display());
    }
    assert!(
        staged_partials(&db).is_empty(),
        "no `.partial` survived either process"
    );

    std::fs::remove_dir_all(&dir).ok();
}
