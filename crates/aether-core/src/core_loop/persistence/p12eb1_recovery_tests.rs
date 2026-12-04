//! P1-2E-B2-1: AgentRun recovery persistence tests.
//!
//! Covers the migration, the `AttemptDirective` SQL semantics and the recovery
//! audit table. Everything here drives the real `Store`; raw SQL is only ever
//! read through a separate read-only connection.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use super::hashing::sha256_hex;
use super::schema::{
    AgentRunStateDraft, AttemptDirective, Mutation, MutationPlan, RecoveryDecisionDraft,
    TaskStateDraft, CURRENT_SCHEMA_VERSION,
};
use super::Store;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p12eb1-{label}-{nanos}-{suffix}.sqlite"))
}

fn namespace(label: &str) -> String {
    format!("p12eb1-{label}")
}

/// Read-only connection used for inspection only.
fn inspect(path: &PathBuf) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("inspect connection")
}

fn seed_task(store: &mut Store, task_id: &str) {
    let plan = MutationPlan::new()
        .allocate_sequences("task", task_id, 1_000)
        .upsert_task_state(TaskStateDraft {
            task_id: task_id.to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            title: task_id.to_owned(),
            description: String::new(),
            status: "queued".to_owned(),
            provenance_json: "{}".to_owned(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        });
    store.apply_plan(&plan).expect("seed task");
}

fn create_run(store: &mut Store, run_id: &str, task_id: &str) {
    use crate::core_loop::agent_run::{AgentRunCommand, AgentRunProcessor};
    AgentRunProcessor
        .execute(
            store,
            &AgentRunCommand::Create {
                agent_run_id: run_id.to_owned(),
                task_id: task_id.to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json: "{}".to_owned(),
            },
        )
        .expect("create agent run");
}

fn raw_attempt(path: &PathBuf, run_id: &str) -> (Option<String>, Option<i64>) {
    inspect(path)
        .query_row(
            "SELECT attempt_id, attempt_reserved_at_ms FROM agent_runs WHERE agent_run_id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read attempt columns")
}

/// A plan that rewrites the run row to `running` with the given directive.
fn attempt_plan(
    run_id: &str,
    task_id: &str,
    revision: u64,
    directive: AttemptDirective,
) -> MutationPlan {
    MutationPlan::new()
        .bump_aggregate_revision("agent_run", run_id, revision - 1, 4_000)
        .push_agent_run(AgentRunStateDraft {
            agent_run_id: run_id.to_owned(),
            task_id: task_id.to_owned(),
            status: "running".to_owned(),
            revision,
            cancel_requested: false,
            started_at_ms: Some(2_000),
            finished_at_ms: None,
            failure_code: None,
            metadata_json: "{}".to_owned(),
            provenance_json: "{}".to_owned(),
            created_at_ms: 2_000,
            updated_at_ms: 4_000,
            attempt: directive,
            result_json: None,
            recovery_state: None,
        })
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open store");
    store
        .initialize_system(&namespace(label), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

/* -------------------------------------------------------------------------- */
/*  Migration                                                                 */
/* -------------------------------------------------------------------------- */

#[test]
fn fresh_database_reaches_current_schema_version() {
    let (store, path) = open_store("fresh");
    // The test asserts "a fresh database is at the current version", so it names
    // the constant rather than a literal: a literal would have to be edited on
    // every schema bump and would silently stop testing anything once forgotten.
    let version: i64 = inspect(&path)
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(
        version,
        i64::from(CURRENT_SCHEMA_VERSION),
        "a fresh database is at the current schema version"
    );
    drop(store);
}

#[test]
fn new_columns_start_null_for_a_fresh_run() {
    let (mut store, path) = open_store("null-cols");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    assert_eq!(raw_attempt(&path, "run-1"), (None, None));
    let (result, recovery): (Option<String>, Option<String>) = inspect(&path)
        .query_row(
            "SELECT result_json, recovery_state FROM agent_runs WHERE agent_run_id = 'run-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read new columns");
    assert!(result.is_none(), "no result before verifying");
    assert!(recovery.is_none(), "no recovery pending");
    drop(store);
}

#[test]
fn migration_is_not_reapplied_on_reopen() {
    let path = unique_path("idempotent");
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system(&namespace("idempotent"), "0.1.0", 1, 1_000)
            .expect("initialize");
    }
    // A second open must see the current version already applied and change nothing.
    let mut reopened = Store::open(&path).expect("reopen");
    let history: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .expect("history count");
    assert_eq!(
        history,
        i64::from(CURRENT_SCHEMA_VERSION),
        "exactly one history row per applied migration"
    );
    // The store is usable after reopen.
    seed_task(&mut reopened, "task-1");
    create_run(&mut reopened, "run-1", "task-1");
    drop(reopened);
}

#[test]
fn recovery_audit_table_has_its_columns_and_index() {
    let (store, path) = open_store("audit-shape");
    let connection = inspect(&path);
    let columns: Vec<String> = connection
        .prepare("PRAGMA table_info(agent_run_recovery)")
        .expect("prepare")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query")
        .map(|item| item.expect("column"))
        .collect();
    for required in [
        "recovery_id",
        "agent_run_id",
        "attempt_id",
        "from_status",
        "to_status",
        "actor",
        "decision",
        "reason",
        "evidence_json",
        "operator",
        "from_revision",
        "decided_at_ms",
    ] {
        assert!(
            columns.iter().any(|column| column == required),
            "missing column {required}"
        );
    }
    let index_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'index' AND name = 'agent_run_recovery_run_idx'",
            [],
            |row| row.get(0),
        )
        .expect("index lookup");
    assert_eq!(index_count, 1, "the audit index exists");
    drop(store);
}

#[test]
fn recovery_scan_index_exists() {
    let (store, path) = open_store("scan-index");
    let index_count: i64 = inspect(&path)
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'index' AND name = 'agent_runs_recovery_idx'",
            [],
            |row| row.get(0),
        )
        .expect("index lookup");
    assert_eq!(index_count, 1);
    drop(store);
}

/* -------------------------------------------------------------------------- */
/*  AttemptDirective                                                          */
/* -------------------------------------------------------------------------- */

#[test]
fn preserve_leaves_both_attempt_columns_untouched() {
    let (mut store, path) = open_store("preserve");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let plan = attempt_plan(
        "run-1",
        "task-1",
        2,
        AttemptDirective::Set {
            attempt_id: "run-1:2".to_owned(),
            reserved_at_ms: 7_000,
        },
    );
    store.apply_plan(&plan).expect("stamp attempt");
    assert_eq!(
        raw_attempt(&path, "run-1"),
        (Some("run-1:2".to_owned()), Some(7_000))
    );

    let plan = attempt_plan("run-1", "task-1", 3, AttemptDirective::Preserve);
    store.apply_plan(&plan).expect("preserve attempt");
    assert_eq!(
        raw_attempt(&path, "run-1"),
        (Some("run-1:2".to_owned()), Some(7_000)),
        "Preserve must not clear either column"
    );
    drop(store);
}

#[test]
fn set_writes_both_columns_together() {
    let (mut store, path) = open_store("set");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let plan = attempt_plan(
        "run-1",
        "task-1",
        2,
        AttemptDirective::Set {
            attempt_id: "run-1:2".to_owned(),
            reserved_at_ms: 9_000,
        },
    );
    store.apply_plan(&plan).expect("set attempt");
    assert_eq!(
        raw_attempt(&path, "run-1"),
        (Some("run-1:2".to_owned()), Some(9_000))
    );
    drop(store);
}

#[test]
fn set_rejects_an_empty_attempt_id() {
    let (mut store, path) = open_store("set-empty");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let plan = attempt_plan(
        "run-1",
        "task-1",
        2,
        AttemptDirective::Set {
            attempt_id: "  ".to_owned(),
            reserved_at_ms: 9_000,
        },
    );
    assert!(
        store.apply_plan(&plan).is_err(),
        "an empty attempt id is refused"
    );
    assert_eq!(raw_attempt(&path, "run-1"), (None, None), "nothing written");
    drop(store);
}

#[test]
fn clear_nullifies_both_columns() {
    let (mut store, path) = open_store("clear");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let plan = attempt_plan(
        "run-1",
        "task-1",
        2,
        AttemptDirective::Set {
            attempt_id: "run-1:2".to_owned(),
            reserved_at_ms: 7_000,
        },
    );
    store.apply_plan(&plan).expect("stamp");

    let plan = attempt_plan("run-1", "task-1", 3, AttemptDirective::Clear);
    store.apply_plan(&plan).expect("clear attempt");
    assert_eq!(raw_attempt(&path, "run-1"), (None, None));
    drop(store);
}

#[test]
fn clear_if_matching_id_clears_the_attempt() {
    let (mut store, path) = open_store("clearif-hit");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let plan = attempt_plan(
        "run-1",
        "task-1",
        2,
        AttemptDirective::Set {
            attempt_id: "run-1:2".to_owned(),
            reserved_at_ms: 7_000,
        },
    );
    store.apply_plan(&plan).expect("stamp");

    let plan = attempt_plan(
        "run-1",
        "task-1",
        3,
        AttemptDirective::ClearIf("run-1:2".to_owned()),
    );
    store.apply_plan(&plan).expect("clearif match");
    assert_eq!(raw_attempt(&path, "run-1"), (None, None));
    drop(store);
}

#[test]
fn clear_if_mismatched_id_is_refused_and_changes_nothing() {
    let (mut store, path) = open_store("clearif-miss");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let plan = attempt_plan(
        "run-1",
        "task-1",
        2,
        AttemptDirective::Set {
            attempt_id: "run-1:2".to_owned(),
            reserved_at_ms: 7_000,
        },
    );
    store.apply_plan(&plan).expect("stamp");

    // A late writer holding an older identity must not clear the newer one.
    let plan = attempt_plan(
        "run-1",
        "task-1",
        3,
        AttemptDirective::ClearIf("run-1:1".to_owned()),
    );
    assert!(store.apply_plan(&plan).is_err(), "a stale ClearIf is refused");
    assert_eq!(
        raw_attempt(&path, "run-1"),
        (Some("run-1:2".to_owned()), Some(7_000)),
        "the refused ClearIf left both columns intact"
    );
    drop(store);
}

/* -------------------------------------------------------------------------- */
/*  Recovery audit                                                            */
/* -------------------------------------------------------------------------- */

fn decision(run_id: &str, recovery_id: &str, actor: &str, kind: &str) -> RecoveryDecisionDraft {
    RecoveryDecisionDraft {
        recovery_id: recovery_id.to_owned(),
        agent_run_id: run_id.to_owned(),
        attempt_id: Some("run-1:2".to_owned()),
        from_status: "running".to_owned(),
        to_status: "running".to_owned(),
        actor: actor.to_owned(),
        decision: kind.to_owned(),
        reason: "startup scan".to_owned(),
        evidence_json: None,
        operator: "system:startup_recovery".to_owned(),
        from_revision: 2,
        decided_at_ms: 5_000,
    }
}

#[test]
fn recovery_decision_inserts_and_reads_back() {
    let (mut store, path) = open_store("audit-ok");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let plan = MutationPlan::new()
        .insert_recovery_decision(decision("run-1", "rec-1", "automatic", "auto_marked_unknown"));
    store.apply_plan(&plan).expect("insert decision");

    let (actor, kind, operator): (String, String, String) = inspect(&path)
        .query_row(
            "SELECT actor, decision, operator FROM agent_run_recovery
              WHERE recovery_id = 'rec-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read decision");
    assert_eq!(actor, "automatic");
    assert_eq!(kind, "auto_marked_unknown");
    assert_eq!(operator, "system:startup_recovery");
    drop(store);
}

#[test]
fn recovery_decision_for_a_missing_run_is_refused_by_the_foreign_key() {
    let (mut store, path) = open_store("audit-fk");
    seed_task(&mut store, "task-1");

    let plan = MutationPlan::new().insert_recovery_decision(decision(
        "run-does-not-exist",
        "rec-fk",
        "automatic",
        "auto_marked_unknown",
    ));
    assert!(
        store.apply_plan(&plan).is_err(),
        "the foreign key rejects an audit row for a non-existent run"
    );
    let count: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM agent_run_recovery", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(count, 0, "nothing was written");
    drop(store);
}

#[test]
fn recovery_decision_rejects_an_unknown_actor() {
    let (mut store, path) = open_store("audit-actor");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let plan = MutationPlan::new().insert_recovery_decision(decision(
        "run-1",
        "rec-actor",
        "robot",
        "auto_marked_unknown",
    ));
    assert!(
        store.apply_plan(&plan).is_err(),
        "only automatic and human actors are allowed"
    );
    drop(store);
}

#[test]
fn recovery_decision_rejects_an_unknown_decision_kind() {
    let (mut store, path) = open_store("audit-kind");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let plan = MutationPlan::new().insert_recovery_decision(decision(
        "run-1",
        "rec-kind",
        "automatic",
        "silently_completed",
    ));
    assert!(
        store.apply_plan(&plan).is_err(),
        "an unknown decision is refused"
    );
    drop(store);
}

#[test]
fn recovery_decision_requires_its_mandatory_fields() {
    let (mut store, path) = open_store("audit-required");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    for mutate in [
        |d: &mut RecoveryDecisionDraft| d.reason = "  ".to_owned(),
        |d: &mut RecoveryDecisionDraft| d.operator = String::new(),
        |d: &mut RecoveryDecisionDraft| d.recovery_id = String::new(),
        |d: &mut RecoveryDecisionDraft| d.from_revision = 0,
    ] {
        let mut draft = decision("run-1", "rec-req", "human", "kept_unresolved");
        mutate(&mut draft);
        let plan = MutationPlan::new().insert_recovery_decision(draft);
        assert!(
            store.apply_plan(&plan).is_err(),
            "a missing mandatory field is refused"
        );
    }
    let count: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM agent_run_recovery", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(count, 0);
    drop(store);
}

#[test]
fn a_failing_plan_rolls_back_the_state_change_with_its_audit_row() {
    let (mut store, path) = open_store("audit-atomic");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    // Stamp an attempt AND insert an invalid audit row: the audit row fails, so
    // the attempt write must not survive.
    let plan = attempt_plan(
        "run-1",
        "task-1",
        2,
        AttemptDirective::Set {
            attempt_id: "run-1:2".to_owned(),
            reserved_at_ms: 7_000,
        },
    )
    .insert_recovery_decision(decision(
        "run-1",
        "rec-rollback",
        "not-an-actor",
        "auto_marked_unknown",
    ));
    assert!(store.apply_plan(&plan).is_err(), "the plan fails");
    assert_eq!(
        raw_attempt(&path, "run-1"),
        (None, None),
        "the attempt write rolled back with the failed audit row"
    );
    let count: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM agent_run_recovery", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(count, 0);
    drop(store);
}

/* -------------------------------------------------------------------------- */
/*  SHA-256                                                                   */
/* -------------------------------------------------------------------------- */

#[test]
fn production_sha256_matches_the_published_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn sha256_digest_is_usable_for_result_evidence() {
    // The recovery design pins `result_json` with a digest, so the helper must
    // produce a stable 64-character lowercase hex string.
    let payload = br#"{"schema_version":1,"attempt_id":"run-1:2"}"#;
    let digest = sha256_hex(payload);
    assert_eq!(digest.len(), 64);
    assert!(digest
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert_eq!(digest, sha256_hex(payload));
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-7: recovery decision history projection                          */
/* -------------------------------------------------------------------------- */

/// A decision with every field spelled out, so the projection can be checked
/// field by field rather than only by count.
fn history_decision(
    run_id: &str,
    recovery_id: &str,
    actor: &str,
    kind: &str,
    operator: &str,
    decided_at_ms: u64,
) -> RecoveryDecisionDraft {
    RecoveryDecisionDraft {
        recovery_id: recovery_id.to_owned(),
        agent_run_id: run_id.to_owned(),
        attempt_id: Some("run-1:2".to_owned()),
        from_status: "running".to_owned(),
        to_status: "verifying".to_owned(),
        actor: actor.to_owned(),
        decision: kind.to_owned(),
        reason: "recorded for the history projection".to_owned(),
        evidence_json: Some(r#"{"note":"opaque"}"#.to_owned()),
        operator: operator.to_owned(),
        from_revision: 7,
        decided_at_ms,
    }
}

fn insert_decision(store: &mut Store, draft: RecoveryDecisionDraft) {
    let plan = MutationPlan::new().insert_recovery_decision(draft);
    store.apply_plan(&plan).expect("insert decision");
}

#[test]
fn history_projection_maps_every_column() {
    let (mut store, _path) = open_store("history-fields");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    insert_decision(
        &mut store,
        history_decision(
            "run-1",
            "rec-field",
            "human",
            "kept_unresolved",
            "local-session",
            9_000,
        ),
    );

    let rows = store.recovery_audits_for_run("run-1").expect("read history");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.recovery_id, "rec-field");
    assert_eq!(row.agent_run_id, "run-1");
    assert_eq!(row.attempt_id.as_deref(), Some("run-1:2"));
    assert_eq!(row.from_status, "running");
    assert_eq!(row.to_status, "verifying");
    assert_eq!(row.actor, "human");
    assert_eq!(row.decision, "kept_unresolved");
    assert_eq!(row.reason, "recorded for the history projection");
    assert_eq!(row.evidence_json.as_deref(), Some(r#"{"note":"opaque"}"#));
    assert_eq!(row.operator, "local-session");
    assert_eq!(row.from_revision, 7);
    assert_eq!(row.decided_at_ms, 9_000);
}

#[test]
fn history_for_a_run_without_decisions_is_empty() {
    let (mut store, _path) = open_store("history-empty");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let rows = store.recovery_audits_for_run("run-1").expect("read history");
    assert!(rows.is_empty(), "a run with no decisions yields an empty list");
}

#[test]
fn history_for_an_unknown_run_is_empty_not_an_error() {
    let (store, _path) = open_store("history-unknown");

    // The projection itself is a plain query: whether the run exists is decided
    // by the caller, so an unknown id simply matches no rows.
    let rows = store
        .recovery_audits_for_run("no-such-run")
        .expect("read history");
    assert!(rows.is_empty());
}

#[test]
fn history_is_ordered_newest_first() {
    let (mut store, _path) = open_store("history-order");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    insert_decision(
        &mut store,
        history_decision("run-1", "rec-old", "automatic", "auto_marked_unknown", "system:startup_recovery", 1_000),
    );
    insert_decision(
        &mut store,
        history_decision("run-1", "rec-mid", "automatic", "auto_marked_unknown", "system:startup_recovery", 2_000),
    );
    insert_decision(
        &mut store,
        history_decision("run-1", "rec-new", "human", "kept_unresolved", "local-session", 3_000),
    );

    let rows = store.recovery_audits_for_run("run-1").expect("read history");
    let ids: Vec<&str> = rows.iter().map(|row| row.recovery_id.as_str()).collect();
    assert_eq!(ids, vec!["rec-new", "rec-mid", "rec-old"]);
}

#[test]
fn history_orders_stably_when_timestamps_tie() {
    let (mut store, _path) = open_store("history-tie");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    // Same millisecond: the primary key must break the tie deterministically.
    for id in ["rec-a", "rec-c", "rec-b"] {
        insert_decision(
            &mut store,
            history_decision("run-1", id, "automatic", "auto_marked_unknown", "system:startup_recovery", 4_000),
        );
    }

    let first = store.recovery_audits_for_run("run-1").expect("read history");
    let second = store
        .recovery_audits_for_run("run-1")
        .expect("read history again");
    let ids: Vec<&str> = first.iter().map(|row| row.recovery_id.as_str()).collect();
    assert_eq!(ids, vec!["rec-c", "rec-b", "rec-a"], "tie broken by recovery_id DESC");
    assert_eq!(
        ids,
        second.iter().map(|row| row.recovery_id.as_str()).collect::<Vec<_>>(),
        "repeated reads return the same order"
    );
}

#[test]
fn history_caps_at_one_hundred_rows() {
    let (mut store, _path) = open_store("history-cap");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    for index in 0..105u64 {
        insert_decision(
            &mut store,
            history_decision(
                "run-1",
                &format!("rec-{index:03}"),
                "automatic",
                "auto_marked_unknown",
                "system:startup_recovery",
                1_000 + index,
            ),
        );
    }

    let rows = store.recovery_audits_for_run("run-1").expect("read history");
    assert_eq!(rows.len(), 100, "the read is capped at RECOVERY_HISTORY_LIMIT");
    // Newest first, so the highest timestamps survive the cap.
    assert_eq!(rows[0].recovery_id, "rec-104");
}

#[test]
fn history_distinguishes_automatic_from_human() {
    let (mut store, _path) = open_store("history-actors");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    insert_decision(
        &mut store,
        history_decision("run-1", "rec-auto", "automatic", "auto_marked_unknown", "system:startup_recovery", 1_000),
    );
    insert_decision(
        &mut store,
        history_decision("run-1", "rec-human", "human", "confirmed_failed", "local-session", 2_000),
    );

    let rows = store.recovery_audits_for_run("run-1").expect("read history");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].actor, "human");
    assert_eq!(rows[0].operator, "local-session");
    assert_eq!(rows[1].actor, "automatic");
    assert_eq!(rows[1].operator, "system:startup_recovery");
}

#[test]
fn history_read_does_not_write_anything() {
    let (mut store, path) = open_store("history-readonly");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    insert_decision(
        &mut store,
        history_decision("run-1", "rec-only", "automatic", "auto_marked_unknown", "system:startup_recovery", 1_000),
    );

    let before: (i64, i64) = inspect(&path)
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agent_run_recovery),
                    (SELECT COUNT(*) FROM event_journal)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("counts before");

    for _ in 0..3 {
        let _ = store.recovery_audits_for_run("run-1").expect("read history");
    }

    let after: (i64, i64) = inspect(&path)
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agent_run_recovery),
                    (SELECT COUNT(*) FROM event_journal)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("counts after");
    assert_eq!(before, after, "reading history never writes");
    assert_eq!(after.0, 1, "no audit row was appended by the read");
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-7-CLOSE: truncation boundary (99 / 100 / 101)                    */
/* -------------------------------------------------------------------------- */

/// Seed `count` decisions for one run, newest-first readable by timestamp.
fn seed_history(store: &mut Store, count: u64) {
    for index in 0..count {
        insert_decision(
            store,
            history_decision(
                "run-1",
                &format!("rec-{index:04}"),
                "automatic",
                "auto_marked_unknown",
                "system:startup_recovery",
                1_000 + index,
            ),
        );
    }
}

#[test]
fn history_page_reports_no_truncation_for_99() {
    let (mut store, _path) = open_store("hist-99");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    seed_history(&mut store, 99);

    let page = store.recovery_history_page("run-1").expect("page");
    assert_eq!(page.records.len(), 99);
    assert!(!page.truncated, "99 rows are complete, not truncated");
}

#[test]
fn history_page_reports_no_truncation_for_exactly_100() {
    let (mut store, _path) = open_store("hist-100");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    seed_history(&mut store, 100);

    // The off-by-one this stage fixes: a full page is NOT evidence of more.
    let page = store.recovery_history_page("run-1").expect("page");
    assert_eq!(page.records.len(), 100);
    assert!(
        !page.truncated,
        "exactly RECOVERY_HISTORY_LIMIT rows must not be reported as truncated"
    );
}

#[test]
fn history_page_truncates_at_101_and_returns_the_newest_100() {
    let (mut store, _path) = open_store("hist-101");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    seed_history(&mut store, 101);

    let page = store.recovery_history_page("run-1").expect("page");
    assert_eq!(page.records.len(), 100, "the 101st row is dropped");
    assert!(page.truncated, "101 rows mean there is more than one page");
    // Newest first: the highest timestamp survives, the oldest is dropped.
    assert_eq!(page.records[0].recovery_id, "rec-0100");
    assert_eq!(page.records[99].recovery_id, "rec-0001");
    assert!(
        !page
            .records
            .iter()
            .any(|record| record.recovery_id == "rec-0000"),
        "the oldest row is the one dropped"
    );
}

#[test]
fn history_page_truncates_for_more_than_101() {
    let (mut store, _path) = open_store("hist-150");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    seed_history(&mut store, 150);

    let page = store.recovery_history_page("run-1").expect("page");
    assert_eq!(page.records.len(), 100);
    assert!(page.truncated);
    assert_eq!(page.records[0].recovery_id, "rec-0149");
}

#[test]
fn history_page_is_empty_and_untruncated_for_zero_and_one() {
    let (mut store, _path) = open_store("hist-0-1");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");

    let empty = store.recovery_history_page("run-1").expect("page");
    assert_eq!(empty.records.len(), 0);
    assert!(!empty.truncated);

    seed_history(&mut store, 1);
    let one = store.recovery_history_page("run-1").expect("page");
    assert_eq!(one.records.len(), 1);
    assert!(!one.truncated);
}

#[test]
fn history_page_keeps_stable_order_when_timestamps_tie() {
    let (mut store, _path) = open_store("hist-tie-close");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    // Identical timestamps: only the primary key can order these.
    for id in ["rec-a", "rec-c", "rec-b"] {
        insert_decision(
            &mut store,
            history_decision(
                "run-1",
                id,
                "automatic",
                "auto_marked_unknown",
                "system:startup_recovery",
                4_000,
            ),
        );
    }

    let first = store.recovery_history_page("run-1").expect("page");
    let second = store.recovery_history_page("run-1").expect("page");
    let ids: Vec<&str> = first.records.iter().map(|r| r.recovery_id.as_str()).collect();
    assert_eq!(ids, vec!["rec-c", "rec-b", "rec-a"]);
    assert_eq!(
        ids,
        second
            .records
            .iter()
            .map(|r| r.recovery_id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(!first.truncated);
}

#[test]
fn history_audit_rows_are_still_returned_by_the_legacy_accessor() {
    let (mut store, _path) = open_store("hist-legacy");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    seed_history(&mut store, 3);

    // `recovery_audits_for_run` keeps its old shape for the recovery scanner.
    let audits = store.recovery_audits_for_run("run-1").expect("audits");
    assert_eq!(audits.len(), 3);
}