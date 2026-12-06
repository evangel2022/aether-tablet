//! P1-2E-B2-2-R1: migration compatibility and uncertain-outcome safety.
//!
//! # Migration test strategy
//!
//! `migrate_to_version` (test-only, in `migrations.rs`) applies the repository's
//! real migration SQL up to a requested version. A test can therefore build a
//! genuine v6 database — real tables, real constraints, real history rows — and
//! then hand it to the real `migrate()` to observe the v6 -> v7 upgrade.
//!
//! `CURRENT_SCHEMA_VERSION` is never modified and no migration file is edited:
//! the database is simply older than the build.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use super::migrations::{migrate, migrate_to_version, schema_version};
use super::schema::CURRENT_SCHEMA_VERSION;
use super::Store;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p12eb2r1-{label}-{nanos}-{suffix}.sqlite"))
}

fn namespace(label: &str) -> String {
    format!("p12eb2r1-{label}")
}

fn open_readonly(path: &PathBuf) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only connection")
}

/// Build a real v6 database with representative AgentRun history.
///
/// Two runs are seeded directly with the v6 column set: one terminal and one
/// non-terminal, so the migration is exercised against both shapes.
fn seed_v6_database(label: &str) -> PathBuf {
    let path = unique_path(label);
    let mut connection = Connection::open(&path).expect("open v6 file");
    migrate_to_version(&mut connection, 6).expect("build v6");
    // A6: a v6 file only exists in the wild with its history, because every
    // successful migrate() wrote one row per version. Writing the rows here is
    // what makes this fixture the shape production actually has.
    backfill_history(&connection, 6);
    assert_eq!(schema_version(&connection).expect("version"), 6);

    // v6 columns only. 0007 has not run, so attempt_id / result_json /
    // recovery_state do not exist yet.
    connection
        .execute_batch(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES
                ('task-a', 'run-1', 'agent-1', 'Task A', 'completed', '{}', 1000, 2000),
                ('task-b', 'run-1', 'agent-1', 'Task B', 'queued',    '{}', 1000, 2000);",
        )
        .expect("seed tasks");
    connection
        .execute_batch(
            "INSERT INTO agent_runs
                (agent_run_id, task_id, status, revision, cancel_requested,
                 started_at_ms, finished_at_ms, failure_code, metadata_json,
                 provenance_json, created_at_ms, updated_at_ms)
             VALUES
                ('run-done', 'task-a', 'completed', 6, 0, 1500, 2000, NULL,
                 '{\"k\":1}', '{\"kind\":\"simulated\"}', 1000, 2000),
                ('run-live', 'task-b', 'running', 4, 0, 1500, NULL, NULL,
                 '{}', '{\"kind\":\"simulated\"}', 1000, 2000);",
        )
        .expect("seed agent runs");
    drop(connection);
    path
}

/* -------------------------------------------------------------------------- */
/*  Real v6 -> v7 upgrade                                                     */
/* -------------------------------------------------------------------------- */

#[test]
fn a_real_v6_database_upgrades_to_v7_without_losing_history() {
    let path = seed_v6_database("upgrade");

    // The real migration runner, exactly as production uses it.
    let mut connection = Connection::open(&path).expect("reopen");
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .expect("fk on");
    let report = migrate(&mut connection).expect("migrate v6 -> current");
    assert_eq!(report.from_version, 6, "the database really was at v6");
    assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
    assert!(report.applied, "every pending migration was applied");
    assert_eq!(schema_version(&connection).expect("version"), CURRENT_SCHEMA_VERSION);
    drop(connection);

    // Historical rows survive untouched.
    let connection = open_readonly(&path);
    let (status, revision, metadata): (String, i64, String) = connection
        .query_row(
            "SELECT status, revision, metadata_json FROM agent_runs
              WHERE agent_run_id = 'run-done'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read the terminal run");
    assert_eq!(status, "completed");
    assert_eq!(revision, 6);
    assert_eq!(metadata, "{\"k\":1}", "metadata is not rewritten");

    let (status, revision): (String, i64) = connection
        .query_row(
            "SELECT status, revision FROM agent_runs WHERE agent_run_id = 'run-live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read the live run");
    assert_eq!(status, "running", "a non-terminal run keeps its status");
    assert_eq!(revision, 4);

    // New columns exist and start NULL.
    let (attempt, reserved, result, recovery): (
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = connection
        .query_row(
            "SELECT attempt_id, attempt_reserved_at_ms, result_json, recovery_state
               FROM agent_runs WHERE agent_run_id = 'run-live'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read new columns");
    assert!(attempt.is_none(), "an upgraded row claims no attempt");
    assert!(reserved.is_none());
    assert!(result.is_none());
    assert!(recovery.is_none());
    let still_there: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE agent_run_id = 'run-done'",
            [],
            |row| row.get(0),
        )
        .expect("connection still usable");
    assert_eq!(still_there, 1, "the terminal run is still readable");
}

#[test]
fn the_upgraded_database_has_the_recovery_table_and_indexes() {
    let path = seed_v6_database("shape");
    let mut connection = Connection::open(&path).expect("reopen");
    migrate(&mut connection).expect("migrate");
    drop(connection);

    let connection = open_readonly(&path);
    let table: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'table' AND name = 'agent_run_recovery'",
            [],
            |row| row.get(0),
        )
        .expect("table lookup");
    assert_eq!(table, 1, "the recovery audit table exists");

    for index in [
        "agent_runs_recovery_idx",
        "agent_run_recovery_run_idx",
    ] {
        let found: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [index],
                |row| row.get(0),
            )
            .expect("index lookup");
        assert_eq!(found, 1, "missing index {index}");
    }
}

#[test]
fn the_upgraded_database_passes_integrity_and_foreign_key_checks() {
    let path = seed_v6_database("integrity");
    let mut connection = Connection::open(&path).expect("reopen");
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .expect("fk on");
    migrate(&mut connection).expect("migrate");

    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity_check");
    assert_eq!(integrity, "ok", "integrity_check must be ok");

    let mut statement = connection
        .prepare("PRAGMA foreign_key_check")
        .expect("prepare fk check");
    let violations: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("fk check")
        .map(|item| item.expect("row"))
        .collect();
    assert!(violations.is_empty(), "foreign_key_check found {violations:?}");
}

#[test]
fn the_recovery_table_is_writable_after_the_upgrade() {
    let path = seed_v6_database("writable");
    let mut connection = Connection::open(&path).expect("reopen");
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .expect("fk on");
    migrate(&mut connection).expect("migrate");

    connection
        .execute(
            "INSERT INTO agent_run_recovery
                (recovery_id, agent_run_id, attempt_id, from_status, to_status,
                 actor, decision, reason, evidence_json, operator,
                 from_revision, decided_at_ms)
             VALUES ('rec-1', 'run-live', NULL, 'running', 'running',
                     'automatic', 'auto_marked_unknown', 'v6 upgrade probe',
                     NULL, 'system:test', 4, 3000)",
            [],
        )
        .expect("insert an audit row");
    let (actor, decision): (String, String) = connection
        .query_row(
            "SELECT actor, decision FROM agent_run_recovery WHERE recovery_id = 'rec-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read back");
    assert_eq!(actor, "automatic");
    assert_eq!(decision, "auto_marked_unknown");

    // The foreign key still bites on the upgraded database.
    let rejected = connection.execute(
        "INSERT INTO agent_run_recovery
            (recovery_id, agent_run_id, attempt_id, from_status, to_status,
             actor, decision, reason, evidence_json, operator,
             from_revision, decided_at_ms)
         VALUES ('rec-orphan', 'run-missing', NULL, 'running', 'running',
                 'automatic', 'auto_marked_unknown', 'orphan', NULL, 'system:test', 1, 3000)",
        [],
    );
    assert!(rejected.is_err(), "the FK rejects an orphan audit row");
}

#[test]
fn reopening_an_upgraded_database_is_idempotent() {
    let path = seed_v6_database("idempotent");
    {
        let mut connection = Connection::open(&path).expect("reopen");
        migrate(&mut connection).expect("first migration");
    }

    let mut connection = Connection::open(&path).expect("second open");
    let report = migrate(&mut connection).expect("second migration");
    assert!(!report.applied, "an up-to-date database is not migrated again");
    assert_eq!(report.from_version, CURRENT_SCHEMA_VERSION);
    assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);

    let history: i64 = connection
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .expect("history count");
    assert_eq!(
        history,
        i64::from(CURRENT_SCHEMA_VERSION),
        "one history row per migration, none duplicated"
    );
    drop(connection);
}

#[test]
fn a_store_opens_an_upgraded_v6_database() {
    // The production entry point must accept the upgraded file.
    let path = seed_v6_database("store-open");
    {
        let mut connection = Connection::open(&path).expect("reopen");
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .expect("fk on");
        migrate(&mut connection).expect("migrate");
    }
    let store = Store::open(&path).expect("a Store opens the upgraded database");
    let run = store.agent_run("run-live").expect("read").expect("exists");
    assert_eq!(run.status, aether_agent::AgentRunStatus::Running);
    assert_eq!(run.revision, 4);
    let state = store
        .agent_run_recovery_state("run-live")
        .expect("read recovery state");
    assert!(state.is_none(), "an upgraded live run is not marked");
    drop(store);
    let _ = namespace("store-open");
}

/* -------------------------------------------------------------------------- */
/*  Uncertain-outcome safety                                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn an_uncertain_attempt_stays_non_terminal_with_its_attempt() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use super::schema::{AgentRunStateDraft, AttemptDirective, MutationPlan, TaskStateDraft};

    let path = unique_path("uncertain");
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system(&namespace("uncertain"), "0.1.0", 1, 1_000)
        .expect("initialize");
    store
        .apply_plan(
            &MutationPlan::new()
                .allocate_sequences("task", "task-1", 1_000)
                .upsert_task_state(TaskStateDraft {
                    task_id: "task-1".to_owned(),
                    run_id: "run-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: "task-1".to_owned(),
                    description: String::new(),
                    status: "queued".to_owned(),
                    provenance_json: "{}".to_owned(),
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                }),
        )
        .expect("seed task");
    AgentRunProcessor
        .execute(
            &mut store,
            &AgentRunCommand::Create {
                agent_run_id: "run-1".to_owned(),
                task_id: "task-1".to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json: "{}".to_owned(),
            },
        )
        .expect("create");

    // Reach `running` with a live attempt, the way a dispatch leaves it.
    store
        .apply_plan(
            &MutationPlan::new()
                .bump_aggregate_revision("agent_run", "run-1", 1, 3_000)
                .push_agent_run(AgentRunStateDraft {
                    agent_run_id: "run-1".to_owned(),
                    task_id: "task-1".to_owned(),
                    status: "running".to_owned(),
                    revision: 2,
                    cancel_requested: false,
                    started_at_ms: Some(2_000),
                    finished_at_ms: None,
                    failure_code: None,
                    metadata_json: "{}".to_owned(),
                    provenance_json: "{}".to_owned(),
                    created_at_ms: 1_000,
                    updated_at_ms: 3_000,
                    attempt: AttemptDirective::Set {
                        attempt_id: "run-1:2".to_owned(),
                        reserved_at_ms: 3_000,
                    },
                    result_json: None,
                    recovery_state: None,
                }),
        )
        .expect("running with attempt");

    // What the runtime now does when a record will not encode or a commit fails.
    AgentRunProcessor
        .execute(
            &mut store,
            &AgentRunCommand::Transition(AgentRunTransition {
                agent_run_id: "run-1".to_owned(),
                expected_revision: 2,
                target: aether_agent::AgentRunStatus::Running,
                failure_code: None,
                cancel_requested: false,
                now_ms: 4_000,
                provenance_json: "{}".to_owned(),
                attempt: AttemptDirective::Preserve,
                result_json: None,
                recovery_state: Some("outcome_unknown".to_owned()),
            }),
        )
        .expect("park the attempt");

    let run = store.agent_run("run-1").expect("read").expect("exists");
    assert_eq!(
        run.status,
        aether_agent::AgentRunStatus::Running,
        "an uncertain attempt is never terminal"
    );
    assert!(run.finished_at_ms.is_none(), "it does not claim to be finished");
    assert!(run.failure_code.is_none(), "it does not invent a cause");
    let (attempt, reserved) = store.agent_run_attempt("run-1").expect("attempt");
    assert_eq!(
        attempt.as_deref(),
        Some("run-1:2"),
        "the attempt identity survives"
    );
    assert_eq!(reserved, Some(3_000));
    let recovery = store
        .agent_run_recovery_state("run-1")
        .expect("recovery state");
    assert_eq!(recovery.as_deref(), Some("outcome_unknown"));
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12 phase 2: v8 -> v9 adds the Task description                      */
/* -------------------------------------------------------------------------- */

#[test]
fn a_real_v8_database_upgrades_to_v9_and_keeps_its_tasks() {
    let path = unique_path("v8-to-v9");
    {
        let mut connection = Connection::open(&path).expect("open");
        migrate_to_version(&mut connection, 8).expect("build v8");
        // A6: the real shape of a v8 file carries its history.
        backfill_history(&connection, 8);
        connection
            .execute(
                "INSERT INTO task_state
                    (task_id, run_id, agent_id, title, status, provenance_json,
                     created_at_ms, updated_at_ms)
                 VALUES ('task-old', 'run-old', 'agent-1', 'A pre-existing task',
                         'queued', '{}', 1, 1)",
                [],
            )
            .expect("seed a v8 task");
    }

    // Reopen through the real runner: this is the upgrade under test. The chain
    // now continues past v8 all the way to the current version.
    let store = Store::open(&path).expect("upgrade to the current version");
    assert_eq!(
        schema_version(&open_readonly(&path)).expect("version"),
        CURRENT_SCHEMA_VERSION
    );

    // The old row survives, and its description is genuinely empty rather than
    // invented: the column did not exist when the user created this Task.
    let task = store.task_state("task-old").expect("read").expect("exists");
    assert_eq!(task.title, "A pre-existing task");
    assert_eq!(
        task.description, "",
        "a pre-existing Task must not acquire a fabricated description"
    );
    drop(store);
}

#[test]
fn the_v9_upgrade_is_idempotent_on_reopen() {
    let path = unique_path("v9-idempotent");
    {
        let mut connection = Connection::open(&path).expect("open");
        migrate_to_version(&mut connection, 8).expect("build v8");
        backfill_history(&connection, 8);
    }
    // First open applies v9.
    drop(Store::open(&path).expect("first upgrade"));
    // Second open must observe v9 already applied and change nothing.
    let store = Store::open(&path).expect("second open");
    let connection = open_readonly(&path);
    assert_eq!(
        schema_version(&connection).expect("version"),
        CURRENT_SCHEMA_VERSION
    );
    let history: i64 = connection
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| row.get(0))
        .expect("history count");
    drop(store);
    assert_eq!(
        history,
        i64::from(CURRENT_SCHEMA_VERSION),
        "exactly one history row per applied migration"
    );
}

#[test]
fn a_description_written_after_the_upgrade_round_trips() {
    let path = unique_path("v9-roundtrip");
    {
        let mut connection = Connection::open(&path).expect("open");
        migrate_to_version(&mut connection, 8).expect("build v8");
        backfill_history(&connection, 8);
    }
    let store = Store::open(&path).expect("upgrade");
    Connection::open(&path)
        .expect("writable connection")
        .execute(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, description, status,
                 provenance_json, created_at_ms, updated_at_ms)
             VALUES ('task-new', 'run-new', 'agent-1', 'New task', ?1, 'queued',
                     '{}', 1, 1)",
            rusqlite::params!["第一行\n第二行 with ASCII and 中文"],
        )
        .expect("insert with a description");
    let task = store.task_state("task-new").expect("read").expect("exists");
    assert_eq!(task.description, "第一行\n第二行 with ASCII and 中文");
}

/* -------------------------------------------------------------------------- */
/*  AETHER-DB-MIGRATION-FIX-1: realistic history shapes                        */
/* -------------------------------------------------------------------------- */
//
// The tests above build their fixtures with `migrate_to_version`, which applies
// the SQL and sets `user_version` but deliberately writes no history rows. That
// is one legal shape, but not the shape a real installation has: a file the
// application created and upgraded has `schema_migrations` filled in for every
// version it passed through. A v8 file in that state used to fail to open with
// `UNIQUE constraint failed: schema_migrations.version`, and no test caught it
// because every fixture had an empty history.
//
// These fixtures write the history rows the real runner would have written.

/// The checksum a real history row carries for `version`.
fn embedded_checksum(version: u32) -> String {
    super::migrations::embedded_checksum_for_test(version)
}

/// Insert history rows `1..=version`, exactly as the real runner records them.
fn backfill_history(connection: &Connection, version: u32) {
    for v in 1..=version {
        connection
            .execute(
                "INSERT INTO schema_migrations
                    (version, name, checksum, checksum_version, applied_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    i64::from(v),
                    super::migrations::embedded_name_for_test(v),
                    embedded_checksum(v),
                    i64::from(super::migrations::checksum_version_for_test()),
                    1000 + i64::from(v)
                ],
            )
            .expect("insert history row");
    }
}

/// Build a database at `version` whose history matches what the real runner
/// would have written, then backfill the history rows.
fn seed_with_real_history(label: &str, version: u32) -> PathBuf {
    let path = unique_path(label);
    let mut connection = Connection::open(&path).expect("open");
    migrate_to_version(&mut connection, version).expect("build schema");
    backfill_history(&connection, version);
    drop(connection);
    path
}

/// The history rows as `(version, name)`, ordered.
fn history_rows(path: &PathBuf) -> Vec<(i64, String)> {
    let connection = open_readonly(path);
    let mut statement = connection
        .prepare("SELECT version, name FROM schema_migrations ORDER BY version")
        .expect("prepare");
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");
    rows
}

fn seed_task(path: &PathBuf, task_id: &str, title: &str) {
    Connection::open(path)
        .expect("open")
        .execute(
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms)
             VALUES (?1, 'run-1', 'agent-1', ?2, 'completed', '{}', 1000, 2000)",
            rusqlite::params![task_id, title],
        )
        .expect("seed task");
}

/* T01: v8 schema + complete v1-v8 history ---------------------------------- */

#[test]
fn t01_v8_with_complete_history_migrates_to_current() {
    let path = seed_with_real_history("t01-v8-full", 8);
    assert_eq!(
        history_rows(&path).len(),
        8,
        "fixture really is v8 with history"
    );

    let mut connection = Connection::open(&path).expect("reopen");
    let report = migrate(&mut connection).expect("v8 with full history must migrate");
    assert_eq!(report.from_version, 8);
    assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
    assert!(report.applied, "the pending migrations ran");
    assert_eq!(
        schema_version(&connection).expect("version"),
        CURRENT_SCHEMA_VERSION
    );
    drop(connection);

    let rows = history_rows(&path);
    assert_eq!(rows.len(), CURRENT_SCHEMA_VERSION as usize);
    for (index, (version, _name)) in rows.iter().enumerate() {
        assert_eq!(
            *version,
            index as i64 + 1,
            "history is contiguous from 1 to the current version"
        );
    }
}

/* T02: v5 schema + complete v1-v5 history ---------------------------------- */

#[test]
fn t02_v5_with_complete_history_migrates_to_current() {
    let path = seed_with_real_history("t02-v5-full", 5);
    assert_eq!(history_rows(&path).len(), 5);

    let mut connection = Connection::open(&path).expect("reopen");
    let report = migrate(&mut connection).expect("v5 with full history must migrate");
    assert_eq!(report.from_version, 5);
    assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
    drop(connection);

    let rows = history_rows(&path);
    assert_eq!(rows.len(), CURRENT_SCHEMA_VERSION as usize);
    for (index, (version, _)) in rows.iter().enumerate() {
        assert_eq!(*version, index as i64 + 1);
    }
}

/* T03: v8 schema + empty history ------------------------------------------- */
//
// A6 (AETHER-DB-MIGRATION-FIX-1A): this used to assert that an empty history at
// v8 was backfilled. That was wrong. `0001_initial.sql` has no
// `schema_migrations` table -- `0002_idempotency_versions_and_migration_history.sql`
// creates it -- so no version above 2 can have had an empty table: every
// successful `migrate()` wrote its rows in the same transaction that raised
// `user_version`. A v8 file with no rows has lost them, and synthesising `1..=11`
// would hide that. The test now asserts the refusal.

#[test]
fn t03_v8_with_empty_history_is_refused() {
    // `migrate_to_version` leaves exactly this shape behind.
    let path = unique_path("t03-v8-empty");
    {
        let mut connection = Connection::open(&path).expect("open");
        migrate_to_version(&mut connection, 8).expect("build v8");
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 0, "fixture really has no history rows");
    }

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection)
        .expect_err("an empty history above the history-creating version must be refused");
    let text = format!("{error}");
    assert!(
        text.contains("migration history is empty"),
        "the refusal names the cause, got: {text}"
    );
    drop(connection);

    assert_eq!(
        schema_version(&open_readonly(&path)).expect("version"),
        8,
        "the refusal leaves user_version where it was"
    );
    assert!(
        history_rows(&path).is_empty(),
        "no rows are invented by the refusal"
    );
}

/* T04: duplicate or conflicting rows in the history ------------------------- */

#[test]
fn t04_a_duplicate_version_fails_and_leaves_the_file_alone() {
    let path = seed_with_real_history("t04-duplicate", 8);
    // A second row claiming version 3. The primary key on `version` normally
    // makes this impossible; the check must still refuse rather than assume.
    Connection::open(&path)
        .expect("open")
        .execute(
            "INSERT INTO schema_migrations
                (version, name, checksum, checksum_version, applied_at_ms)
             VALUES (3, '0003_event_journal_outbox', '0', 1, 1)",
            [],
        )
        .expect_err("duplicate version must be rejected by the schema itself");

    // The same contradiction expressed the way a corrupted file could carry it:
    // a checksum that does not match the embedded migration.
    Connection::open(&path)
        .expect("open")
        .execute(
            "UPDATE schema_migrations SET checksum = 'not-the-real-checksum' WHERE version = 3",
            [],
        )
        .expect("corrupt a row");
    let before = history_rows(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection).expect_err("a corrupted history must fail closed");
    let text = format!("{error}");
    assert!(
        text.contains("migration history mismatch"),
        "the refusal names the cause, got: {text}"
    );
    drop(connection);

    assert_eq!(
        history_rows(&path),
        before,
        "nothing is deleted or rewritten to make the file pass"
    );
    assert_eq!(
        schema_version(&open_readonly(&path)).expect("version"),
        8,
        "user_version is untouched by the refusal"
    );
}

/* T05: a gap in the history ------------------------------------------------ */

#[test]
fn t05_a_missing_middle_version_fails_closed() {
    let path = seed_with_real_history("t05-gap", 8);
    Connection::open(&path)
        .expect("open")
        .execute("DELETE FROM schema_migrations WHERE version = 5", [])
        .expect("remove a middle row");
    let before = history_rows(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection).expect_err("a gap must fail closed");
    let text = format!("{error}");
    assert!(
        text.contains("not contiguous") || text.contains("covers"),
        "the refusal names the cause, got: {text}"
    );
    drop(connection);

    assert_eq!(
        history_rows(&path),
        before,
        "the gap is not silently filled"
    );
}

/* T06: a failure mid-migration rolls back ---------------------------------- */

#[test]
fn t06_a_failure_mid_migration_rolls_everything_back() {
    let path = seed_with_real_history("t06-rollback", 8);
    // Make one of the pending migrations impossible: v10 creates the
    // `conversations` table, so a conflicting table of that name makes it fail
    // while v9 has already run inside the same transaction.
    Connection::open(&path)
        .expect("open")
        .execute_batch("CREATE TABLE conversations (bogus INTEGER);")
        .expect("occupy the name");
    let before_history = history_rows(&path);
    let before_tables: i64 = open_readonly(&path)
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .expect("table count");

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection).expect_err("v10 cannot run over that table");
    assert!(
        format!("{error}").contains("migration"),
        "the refusal is a migration failure, got: {error}"
    );
    drop(connection);

    assert_eq!(
        schema_version(&open_readonly(&path)).expect("version"),
        8,
        "user_version rolls back to where it was"
    );
    assert_eq!(
        history_rows(&path),
        before_history,
        "no history row is added"
    );
    let after_tables: i64 = open_readonly(&path)
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .expect("table count");
    assert_eq!(
        after_tables, before_tables,
        "no half-applied DDL survives: v9's task description column is rolled back"
    );
    // The strongest check: v9 would have added `task_state.description`.
    let columns: i64 = open_readonly(&path)
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('task_state') WHERE name = 'description'",
            [],
            |row| row.get(0),
        )
        .expect("column count");
    assert_eq!(columns, 0, "v9's column did not survive the rollback");
}

/* T07: reopening a migrated database --------------------------------------- */

#[test]
fn t07_reopening_a_migrated_database_does_not_migrate_again() {
    let path = seed_with_real_history("t07-reopen", 8);
    {
        let mut connection = Connection::open(&path).expect("reopen");
        migrate(&mut connection).expect("first migrate");
    }
    let after_first = history_rows(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let report = migrate(&mut connection).expect("second migrate");
    assert!(!report.applied, "nothing was applied the second time");
    assert_eq!(report.from_version, CURRENT_SCHEMA_VERSION);
    drop(connection);

    assert_eq!(history_rows(&path), after_first, "history is not rewritten");
}

/* T08: history matches the schema after migration --------------------------- */

#[test]
fn t08_history_matches_the_schema_it_describes() {
    let path = seed_with_real_history("t08-consistency", 8);
    let mut connection = Connection::open(&path).expect("reopen");
    migrate(&mut connection).expect("migrate");
    drop(connection);

    let connection = open_readonly(&path);
    let version = schema_version(&connection).expect("version");
    let rows = history_rows(&path);
    assert_eq!(rows.len(), version as usize);
    for (index, (stored, name)) in rows.iter().enumerate() {
        assert_eq!(*stored, index as i64 + 1);
        assert_eq!(
            name,
            &super::migrations::embedded_name_for_test(*stored as u32)
        );
    }
    // The tables the latest migrations introduce really exist.
    for table in [
        "conversations",
        "messages",
        "artifacts",
        "artifact_cleanup_queue",
    ] {
        let present: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert_eq!(present, 1, "{table} exists after migration");
    }
    // And the history the file carries satisfies the same invariant production
    // enforces on every open.
    super::migrations::validate_history_for_test(&connection).expect("history validates");
}

/* T09: business data survives ---------------------------------------------- */

#[test]
fn t09_business_rows_survive_the_upgrade() {
    let path = seed_with_real_history("t09-data", 8);
    seed_task(&path, "task-keep", "A task that predates the upgrade");
    Connection::open(&path)
        .expect("open")
        .execute(
            "INSERT INTO agent_runs
                (agent_run_id, task_id, status, revision, cancel_requested,
                 started_at_ms, finished_at_ms, failure_code, metadata_json,
                 provenance_json, created_at_ms, updated_at_ms)
             VALUES ('run-keep', 'task-keep', 'completed', 6, 0, 1500, 2000,
                     NULL, '{\"k\":1}', '{\"kind\":\"simulated\"}', 1000, 2000)",
            [],
        )
        .expect("seed run");

    let mut connection = Connection::open(&path).expect("reopen");
    migrate(&mut connection).expect("migrate");
    drop(connection);

    let connection = open_readonly(&path);
    let (title, description): (String, String) = connection
        .query_row(
            "SELECT title, description FROM task_state WHERE task_id = 'task-keep'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the task is still there");
    assert_eq!(title, "A task that predates the upgrade");
    assert_eq!(
        description, "",
        "no description is invented for an old task"
    );

    let (status, revision, metadata): (String, i64, String) = connection
        .query_row(
            "SELECT status, revision, metadata_json FROM agent_runs
              WHERE agent_run_id = 'run-keep'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the run is still there");
    assert_eq!(status, "completed");
    assert_eq!(revision, 6);
    assert_eq!(metadata, "{\"k\":1}", "metadata is not rewritten");
}

/* T10: concurrent migration attempts --------------------------------------- */

#[test]
fn t10_two_connections_migrating_at_once_serialise() {
    let path = seed_with_real_history("t10-concurrent", 8);
    let path_a = path.clone();
    let path_b = path.clone();

    // Two real migration runs against the same file. SQLite's IMMEDIATE
    // transaction makes them serialise: the loser either sees the finished
    // schema (and applies nothing) or fails with a busy error, but it can never
    // write a second history row or leave a half-applied schema.
    let handle_a = std::thread::spawn(move || {
        let mut connection = Connection::open(&path_a).expect("open a");
        migrate(&mut connection).map(|report| report.applied)
    });
    let handle_b = std::thread::spawn(move || {
        let mut connection = Connection::open(&path_b).expect("open b");
        migrate(&mut connection).map(|report| report.applied)
    });
    let result_a = handle_a.join().expect("thread a");
    let result_b = handle_b.join().expect("thread b");

    // At most one of them applied the chain; neither may have corrupted it.
    let applied = [&result_a, &result_b]
        .iter()
        .filter(|result| matches!(result, Ok(true)))
        .count();
    assert!(applied <= 1, "the chain is not applied twice");

    let rows = history_rows(&path);
    assert_eq!(
        rows.len(),
        CURRENT_SCHEMA_VERSION as usize,
        "exactly one row per version, however the race resolved"
    );
    for (index, (version, _)) in rows.iter().enumerate() {
        assert_eq!(*version, index as i64 + 1);
    }
    super::migrations::validate_history_for_test(&open_readonly(&path)).expect("history validates");
}

/* -------------------------------------------------------------------------- */
/*  AETHER-DB-MIGRATION-FIX-1A: where an empty history is legal               */
/* -------------------------------------------------------------------------- */
//
// `0001_initial.sql` says in its own header that it creates no
// `schema_migrations` table; `0002_idempotency_versions_and_migration_history.sql`
// creates it. So the only shapes that have never held a history row are:
//
//   * v0 -- nothing has run yet            (`from_version == 0`)
//   * v1 -- only 0001 ran, no table exists (`from_version == 1`)
//   * v2 -- 0002 has just created the empty table in this very run
//
// Everything above that was produced by `insert_history`, which writes one row
// per version inside the transaction that raises `user_version`. An empty table
// there is a lost record, and backfilling would invent the past. The tests below
// pin both sides of that line.

/// Build a database at `version` and then delete every history row, which is
/// the shape a file whose history was lost has.
fn seed_with_history_deleted(label: &str, version: u32) -> PathBuf {
    let path = seed_with_real_history(label, version);
    let deleted = Connection::open(&path)
        .expect("open")
        .execute("DELETE FROM schema_migrations", [])
        .expect("delete history");
    assert_eq!(deleted, version as usize, "the fixture really had history");
    path
}

/// Everything a refusal must leave untouched.
fn snapshot(path: &PathBuf) -> (u32, Vec<(i64, String)>, i64, i64) {
    let connection = open_readonly(path);
    let version = schema_version(&connection).expect("version");
    let tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .expect("table count");
    // `task_state` only exists from v5, so a snapshot of an older file reports 0
    // rather than failing on a missing table.
    let has_tasks: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'task_state'",
            [],
            |row| row.get(0),
        )
        .expect("task_state lookup");
    let tasks: i64 = if has_tasks == 1 {
        connection
            .query_row("SELECT COUNT(*) FROM task_state", [], |row| row.get(0))
            .expect("task count")
    } else {
        0
    };
    (version, history_rows(path), tables, tasks)
}

/* A6-T01: a legal v0 upgrade ------------------------------------------------ */

#[test]
fn a6t01_a_v0_database_migrates_and_records_its_history() {
    // Version 0 is "the file exists but nothing has run". `migrate()` applies
    // the whole chain and must end up with one row per version.
    let path = unique_path("a6t01-v0");
    Connection::open(&path).expect("create");

    let mut connection = Connection::open(&path).expect("reopen");
    let report = migrate(&mut connection).expect("a v0 database migrates");
    assert_eq!(report.from_version, 0);
    assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
    drop(connection);

    let rows = history_rows(&path);
    assert_eq!(rows.len(), CURRENT_SCHEMA_VERSION as usize);
    for (index, (version, name)) in rows.iter().enumerate() {
        assert_eq!(*version, index as i64 + 1);
        assert_eq!(
            name,
            &super::migrations::embedded_name_for_test(*version as u32)
        );
    }
    super::migrations::validate_history_for_test(&open_readonly(&path)).expect("history validates");
}

/* A6-T02: a legal v1 upgrade ------------------------------------------------ */

#[test]
fn a6t02_a_v1_database_migrates_and_backfills_its_history() {
    // Version 1 is the last shape with no history table at all: 0001 creates
    // none. The rows for 1..=current are owed and must be written.
    let path = unique_path("a6t02-v1");
    {
        let mut connection = Connection::open(&path).expect("create");
        migrate_to_version(&mut connection, 1).expect("build v1");
        let has_table: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
                [],
                |row| row.get(0),
            )
            .expect("lookup");
        assert_eq!(has_table, 0, "v1 has no schema_migrations table at all");
    }

    let mut connection = Connection::open(&path).expect("reopen");
    let report = migrate(&mut connection).expect("a v1 database migrates");
    assert_eq!(report.from_version, 1);
    drop(connection);

    let rows = history_rows(&path);
    assert_eq!(rows.len(), CURRENT_SCHEMA_VERSION as usize);
    for (index, (version, _)) in rows.iter().enumerate() {
        assert_eq!(*version, index as i64 + 1);
    }
}

/* A6-T03: v2 with an empty history ------------------------------------------ */
//
// v2 is the first version at which the table exists, but no production path can
// leave a database at v2 with an empty table:
//
//   * a fresh file goes 0 -> 11 in one `migrate()`, whose `insert_history`
//     writes 1..=11 before `user_version` moves;
//   * a file that is *at* v2 got there from a `migrate()` that already wrote
//     1..=2.
//
// The only way to observe "v2, table present, no rows" is the test helper
// `migrate_to_version`, which applies SQL and sets `user_version` without writing
// history. That is not a shape production produces, so it is refused rather than
// silently backfilled.

#[test]
fn a6t03_a_v2_database_with_an_empty_history_is_refused() {
    let path = unique_path("a6t03-v2");
    {
        let mut connection = Connection::open(&path).expect("create");
        migrate_to_version(&mut connection, 2).expect("build v2");
        let rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(rows, 0, "0002 creates the table and writes no rows");
    }
    let before = snapshot(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let error =
        migrate(&mut connection).expect_err("no production path leaves v2 with an empty history");
    let text = format!("{error}");
    assert!(
        text.contains("migration history is empty") && text.contains("2"),
        "the refusal names the version, got: {text}"
    );
    drop(connection);

    assert_eq!(snapshot(&path), before, "the refusal changes nothing");
}

/* A6-T04 .. A6-T05: versions past the boundary refuse an empty history ------ */

#[test]
fn a6t04_a_v5_database_with_empty_history_is_refused() {
    let path = seed_with_history_deleted("a6t04-v5", 5);
    let before = snapshot(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection).expect_err("a v5 file with no history is a lost record");
    let text = format!("{error}");
    assert!(
        text.contains("migration history is empty") && text.contains("5"),
        "the refusal names the version, got: {text}"
    );
    drop(connection);

    assert_eq!(snapshot(&path), before, "nothing is changed by the refusal");
}

#[test]
fn a6t05_a_v8_database_with_empty_history_is_refused() {
    let path = seed_with_history_deleted("a6t05-v8", 8);
    let before = snapshot(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection).expect_err("a v8 file with no history is a lost record");
    let text = format!("{error}");
    assert!(
        text.contains("migration history is empty") && text.contains("8"),
        "the refusal names the version, got: {text}"
    );
    drop(connection);

    assert_eq!(snapshot(&path), before, "nothing is changed by the refusal");
}

/* A6-T06 .. A6-T07: the complete-history paths still migrate ------------------ */

#[test]
fn a6t06_a_v5_database_with_complete_history_migrates() {
    let path = seed_with_real_history("a6t06-v5", 5);
    let mut connection = Connection::open(&path).expect("reopen");
    let report = migrate(&mut connection).expect("a real v5 migrates");
    assert_eq!(report.from_version, 5);
    assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
    drop(connection);
    assert_eq!(history_rows(&path).len(), CURRENT_SCHEMA_VERSION as usize);
}

#[test]
fn a6t07_a_v8_database_with_complete_history_migrates() {
    let path = seed_with_real_history("a6t07-v8", 8);
    let mut connection = Connection::open(&path).expect("reopen");
    let report = migrate(&mut connection).expect("a real v8 migrates");
    assert_eq!(report.from_version, 8);
    assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
    drop(connection);
    assert_eq!(history_rows(&path).len(), CURRENT_SCHEMA_VERSION as usize);
}

/* A6-T08 .. A6-T09: contradictions in a partial history --------------------- */

#[test]
fn a6t08_a_gap_in_the_history_is_refused() {
    let path = seed_with_real_history("a6t08-gap", 8);
    Connection::open(&path)
        .expect("open")
        .execute("DELETE FROM schema_migrations WHERE version = 4", [])
        .expect("remove a middle row");
    let before = snapshot(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection).expect_err("a gap is a contradiction");
    let text = format!("{error}");
    assert!(
        text.contains("not contiguous") || text.contains("covers"),
        "the refusal names the cause, got: {text}"
    );
    drop(connection);

    assert_eq!(snapshot(&path), before, "nothing is filled in");
}

#[test]
fn a6t09_a_checksum_mismatch_is_refused() {
    let path = seed_with_real_history("a6t09-checksum", 8);
    Connection::open(&path)
        .expect("open")
        .execute(
            "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 4",
            [],
        )
        .expect("corrupt a row");
    let before = snapshot(&path);

    let mut connection = Connection::open(&path).expect("reopen");
    let error = migrate(&mut connection).expect_err("a tampered checksum is a contradiction");
    let text = format!("{error}");
    assert!(
        text.contains("migration history mismatch"),
        "the refusal names the cause, got: {text}"
    );
    drop(connection);

    assert_eq!(snapshot(&path), before, "nothing is rewritten");
}

/* A6-T10: a refusal changes nothing ----------------------------------------- */

#[test]
fn a6t10_a_refusal_leaves_schema_version_history_and_rows_untouched() {
    // Every refusal above asserts its own snapshot; this one checks the shape
    // that matters most, because it is the one that used to be backfilled: a v8
    // file with business data and no history.
    let path = seed_with_real_history("a6t10-untouched", 8);
    seed_task(&path, "task-survivor", "A task that must not be touched");
    Connection::open(&path)
        .expect("open")
        .execute("DELETE FROM schema_migrations", [])
        .expect("lose the history");
    let before = snapshot(&path);
    assert_eq!(before.0, 8, "the file is still at v8");
    assert_eq!(before.3, 1, "and still has its task");

    let mut connection = Connection::open(&path).expect("reopen");
    migrate(&mut connection).expect_err("the empty history is refused");
    drop(connection);

    let after = snapshot(&path);
    assert_eq!(
        after, before,
        "version, history, table count and rows all unchanged"
    );
    let title: String = open_readonly(&path)
        .query_row(
            "SELECT title FROM task_state WHERE task_id = 'task-survivor'",
            [],
            |row| row.get(0),
        )
        .expect("the task is still readable");
    assert_eq!(title, "A task that must not be touched");
}
