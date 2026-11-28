//! P0-4C-B2-A6-P1-R2-CLOSE: `IdentityUnbound` must never be swallowed.
//!
//! Propagation chain under test:
//!
//! ```text
//! Store::initialize_system        -> PersistenceError::IdentityUnbound
//!   PersistentCore::initialize    -> StartupError::IdentityCorrupt("initialize: ...")
//!     host run_command Err arm    -> startup_failed stage=initialize, exit 3
//! ```
//!
//! The Host CLI only calls `PersistentCore::initialize` when the database file
//! does not exist, and a brand-new file cannot already hold business data. Case D
//! is therefore unreachable from the CLI and exists as a defence-in-depth guard
//! for the *public* `PersistentCore::initialize` entry point, which accepts any
//! path. These tests drive that public entry point directly.

use aether_core::persistent_core::{PersistentCore, StartupError};
use aether_platform_windows::WindowsPlatform;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

fn unique_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("aether-r2close-host-{label}-{nanos}.sqlite3"))
}

/// Create a migrated database, then forge "identity lost but business data kept".
fn migrated_db_with_unbound_identity(label: &str) -> PathBuf {
    let path = unique_path(label);
    let platform = WindowsPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1)
        .expect("initial creation");
    let connection = Connection::open(&path).expect("raw open");
    connection
        .execute("DELETE FROM system_meta", [])
        .expect("strip identity");
    connection
        .execute("UPDATE core_epoch SET system_id = NULL", [])
        .expect("clear epoch binding");
    connection
        .execute(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES ('t-host','r1','a1','title','queued','{}',1,1)",
            [],
        )
        .expect("seed business data");
    drop(connection);
    path
}

/// Count rows in `table`, read-only.
fn count(path: &Path, table: &str) -> i64 {
    let connection = Connection::open(path).expect("raw open");
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
        .expect("count")
}

#[test]
fn r2close_identity_unbound_surfaces_as_identity_corrupt() {
    let path = migrated_db_with_unbound_identity("corrupt");
    let platform = WindowsPlatform::new();

    let error = PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1)
        .expect_err("an unbound identity must never initialize silently");

    // The error must be surfaced, classified, and carry the cause.
    let text = error.to_string();
    assert!(
        matches!(error, StartupError::IdentityCorrupt(_)),
        "expected IdentityCorrupt, got {error:?}"
    );
    assert!(
        text.starts_with("identity corrupt:"),
        "the Display impl must keep the stage prefix: {text}"
    );
    // The cause chain must be legible to an operator: the persistence message
    // is wrapped as `initialize: <persistence message>`, and that message names
    // the offending table.
    assert!(
        text.contains("initialize:"),
        "the initialize stage must be preserved: {text}"
    );
    assert!(
        text.contains("identity cannot be established"),
        "the IdentityUnbound cause must survive wrapping: {text}"
    );
    assert!(
        text.contains("task_state"),
        "the offending business table must be named: {text}"
    );

    // Nothing may have been bound by the failed attempt.
    assert_eq!(count(&path, "system_meta"), 0, "no identity may be written");
    assert_eq!(count(&path, "task_state"), 1, "business data must survive");
    let connection = Connection::open(&path).expect("raw open");
    let epoch: Option<String> = connection
        .query_row("SELECT system_id FROM core_epoch WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("epoch");
    assert_eq!(epoch, None, "the epoch must not be rebound");
}

#[test]
fn r2close_initialize_on_clean_path_still_succeeds() {
    // Control: the same public API must still initialize a genuinely empty path.
    let path = unique_path("clean");
    let platform = WindowsPlatform::new();
    let epoch = PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1)
        .expect("a clean path must initialize");
    // `initialize` returns the epoch AFTER the startup epoch bump, so a fresh
    // database reports 1 (migration 0004 seeds 0, then startup increments it).
    assert_eq!(epoch, 1, "a fresh database reports epoch 1 after startup");
    assert_eq!(count(&path, "system_meta"), 1);
    assert_eq!(count(&path, "task_state"), 0);
}

#[test]
fn r2close_opening_unbound_identity_fails_and_never_runs() {
    // The production *startup* path (`PersistentCore::open`) must reject the same
    // database before any runtime is composed. This mirrors what the Host does
    // when the file already exists.
    let path = migrated_db_with_unbound_identity("open");
    let platform = WindowsPlatform::new();
    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("startup must refuse a database with no identity");
    assert!(
        matches!(error, StartupError::IdentityMissing),
        "expected IdentityMissing, got {error:?}"
    );
    // Business data is never touched by a refused startup.
    assert_eq!(count(&path, "task_state"), 1);
}
