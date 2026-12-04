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

