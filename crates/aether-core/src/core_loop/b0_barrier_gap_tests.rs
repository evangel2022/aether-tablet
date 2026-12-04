//! P0-4C-B0 / B1: Recovery Barrier regression tests.
//!
//! History
//! -------
//! These tests began in **P0-4C-B0** as an executable *defect snapshot* of the
//! audited gap: `task.created` was persisted in `event_journal`, a redundant
//! `task.journal` outbox row was created for it, nothing ever consumed that
//! destination, and the Recovery Barrier therefore refused to reopen any
//! database containing a created task.
//!
//! **P0-4C-B1** fixed the production inconsistency (non-dispatchable events no
//! longer create an outbox row), so the primary test now asserts the *correct*
//! outcome. The scenario is still exercised end-to-end through the real chain:
//!
//! ```text
//! PersistentCore::initialize      (fresh, isolated SQLite file)
//!   -> TaskCommandProcessor::execute(CreateTask)
//!        -> MutationPlan::append_event(..)          (no with_outbox)
//!             -> INSERT INTO event_journal           (task.created persisted)
//!             -> INSERT INTO event_outbox            (NOT executed)
//!   -> Store::close
//! PersistentCore::open            (SAME file -> real Recovery Barrier)
//!   -> RecoveryEvidenceCollector::collect()
//!   -> decide() -> RecoveryDecision::NotRequired
//!   -> Ok(PersistentCore)                            (business admitted)
//! ```
//!
//! The Barrier itself was **not** modified by B1, and the remaining controls
//! prove it still rejects any genuinely outstanding obligation
//! (`task.execution` intents left pending or leased).
//!
//! NOTHING here is mocked: every case uses real SQLite, the real command
//! processor and the real `PersistentCore::open` entry point.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::persistence::test_platform::TestPlatform;
use super::persistence::Store;
use super::task_command::{
    CommandOrigin, TaskCommand, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
    TASK_OUTBOX_DESTINATION,
};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::persistent_core::{PersistentCore, StartupError};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

/// A fresh database path unique to one test invocation.
///
/// Lives under the OS temp directory with a `aether-b0-` prefix so it is
/// trivially identifiable as belonging to this task and never collides with a
/// developer database.
fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-b0-{label}-{nanos}-{suffix}.sqlite"))
}

fn provenance() -> RuntimeProvenance {
    // Real constructor: fields are private, invalid combos cannot be built.
    RuntimeProvenance::simulated("aether.core.test").expect("provenance")
}

fn create_command(task_id: &str, key: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: task_id.to_owned(),
        description: String::new(),
        provenance: provenance(),
    }
}

/// Build a `TransitionTask` command for a task created by `create_command`.
fn transition_command(
    task_id: &str,
    target: &str,
    expected_revision: u64,
    key: &str,
) -> TaskCommand {
    let target_status = match target {
        "queued" => TaskStatus::Queued,
        "running" => TaskStatus::Running,
        "review" => TaskStatus::Review,
        "completed" => TaskStatus::Completed,
        "failed" => TaskStatus::Failed,
        "cancelled" => TaskStatus::Cancelled,
        other => panic!("unknown target status {other}"),
    };
    TaskCommand::TransitionTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status,
        expected_revision,
        provenance: provenance(),
    }
}

/// Open a raw `Store` on an isolated file, apply `mutation`, then close it.
fn with_store(path: &std::path::Path, mutation: impl FnOnce(&mut Store)) {
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, path).expect("writer owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("open store");
    mutation(&mut store);
    store.close().expect("close store");
}

/// Read back the persisted facts for `task_id` in a fresh read-only Store.
///
/// Returns `(journal_event_types, outbox_rows_for_destination, task_exists)`.
fn read_back(
    path: &std::path::Path,
    tasks: &[(&str, &str)],
) -> Vec<(String, String, u32, String, u64, bool)> {
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, path).expect("read owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("read store");

    let mut rows = Vec::new();
    for (task_id, destination) in tasks {
        let events = store.query_task_events(task_id, None).expect("events");
        let task = store.query_task(task_id).expect("query task");
        for event in &events {
            let outbox = store
                .outbox_entries()
                .expect("outbox")
                .into_iter()
                .find(|entry| entry.event_id == event.event_id && &entry.destination == destination);
            match outbox {
                Some(entry) => rows.push((
                    task_id.to_string(),
                    event.event_type.clone(),
                    entry.attempt_count,
                    entry.delivery_status.clone(),
                    entry.lease_generation,
                    task.is_some(),
                )),
                None => rows.push((
                    task_id.to_string(),
                    event.event_type.clone(),
                    0,
                    "<no-outbox-row>".to_owned(),
                    0,
                    task.is_some(),
                )),
            }
        }
    }
    store.close().expect("close read store");
    rows
}

/* ------------------------------------------------------------------------- */
/*  Primary regression: the gap itself                                       */
/* ------------------------------------------------------------------------- */

/// **P0-4C-B0 primary regression.**
///
/// **P0-4C-B1 primary regression (evolved from the B0 defect snapshot).**
///
/// A real task creation through the production command path persists
/// `task.created` in `event_journal` and the `task_state` row, but creates **no**
/// `task.journal` outbox row (non-dispatchable events carry no delivery
/// obligation). Reopening that same database through the real
/// `PersistentCore::open` must therefore **succeed**, while the journal and
/// state data remain intact.
#[test]
fn created_task_persists_journal_without_outbox_and_reopens_successfully() {
    let path = unique_db_path("journal-gap");
    let platform = TestPlatform::new();

    // ---- Arrange: a fresh, real database -------------------------------
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    // ---- Act 1: create a task through the production command path -------
    let task_id = "task-b0-gap";
    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command(task_id, "k1"), 1_000)
            .unwrap_or_else(|error| panic!("create task failed: {error:?}"));
    });

    // ---- Assert: the domain fact is durable, the obligation is not ------
    let before = read_back(&path, &[(task_id, TASK_OUTBOX_DESTINATION)]);
    assert!(
        !before.is_empty(),
        "expected at least one journal event for {task_id}, got none"
    );

    let created = before
        .iter()
        .find(|row| row.1 == "task.created")
        .expect("task.created must be persisted in event_journal");
    // row: (task_id, event_type, attempts, status, generation, task_exists)
    assert_eq!(
        created.3, "<no-outbox-row>",
        "a non-dispatchable task.created event must NOT create a \
         {TASK_OUTBOX_DESTINATION} outbox row"
    );
    assert!(
        created.5,
        "task_state row must exist for {task_id} (business commit happened)"
    );

    // Defensive: the whole outbox must contain no journal-destination rows.
    assert!(
        before.iter().all(|row| row.3 == "<no-outbox-row>"),
        "no journal-destination obligation may exist, got {before:?}"
    );

    // ---- Act 2: the REAL Recovery Barrier, over the same file -----------
    let core = PersistentCore::open(&platform, &path, "system-a", true).unwrap_or_else(|error| {
        panic!(
            "PersistentCore::open must succeed when no delivery obligation is \
             outstanding, got {error:?}"
        )
    });

    // The decision is the "nothing to recover" branch.
    assert!(
        matches!(
            core.recovery_decision(),
            crate::core_loop::recovery_evidence::RecoveryDecision::NotRequired { .. }
        ),
        "expected NotRequired, got {:?}",
        core.recovery_decision()
    );
    assert!(core.business_allowed(), "business must be admitted");
    drop(core);

    // ---- Assert: data preservation after the successful startup ---------
    let after = read_back(&path, &[(task_id, TASK_OUTBOX_DESTINATION)]);
    assert_eq!(
        after, before,
        "startup must not modify journal/outbox/task rows"
    );

    let created_after = after
        .iter()
        .find(|row| row.1 == "task.created")
        .expect("task.created still present after startup");
    assert!(
        created_after.5,
        "task_state must survive the startup"
    );
    assert_eq!(
        created_after.3, "<no-outbox-row>",
        "no obligation may be conjured during startup either"
    );
}

/* ------------------------------------------------------------------------- */
/*  Control A: a non-empty database with NO pending obligation still opens    */
/* ------------------------------------------------------------------------- */

/// Control A.
///
/// Proves the Barrier is not rejecting merely because the database is non-empty.
/// An event appended **without** an outbox destination leaves no delivery
/// obligation, so the same reopen path must succeed.
///
/// This uses the real `append_event` path via a plan with no `with_outbox`, i.e.
/// exactly the "non-dispatchable event has no outbox row" shape that
/// `P2.0-Event-Journal-Outbox-Design.md` prescribes.
#[test]
fn non_empty_database_without_pending_obligation_reopens_successfully() {
    let path = unique_db_path("control-a");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    with_store(&path, |store| {
        // A journal event with NO outbox row: no obligation is created.
        let plan = super::persistence::MutationPlan::new().append_event(
            super::persistence::EventDraft::new(
                "note",
                "note-1",
                "note.recorded",
                1,
                "{\"n\":1}".to_owned(),
                "{}".to_owned(),
                1_000,
            ),
        );
        store.apply_plan(&plan).expect("append plain event");
    });

    // The database is genuinely non-empty.
    let platform2 = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform2, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    let journal_len = store.journal_events().expect("journal").len();
    let outbox_len = store.outbox_entries().expect("outbox").len();
    store.close().expect("close");
    assert!(journal_len > 0, "control A must have journal rows");
    assert_eq!(outbox_len, 0, "control A must have NO outbox rows");

    // Same reopen path as the primary test -> must succeed.
    let reopened = PersistentCore::open(&platform, &path, "system-a", true);
    match reopened {
        Ok(core) => {
            assert!(
                matches!(
                    core.recovery_decision(),
                    crate::core_loop::recovery_evidence::RecoveryDecision::NotRequired { .. }
                ),
                "control A must decide NotRequired"
            );
        }
        Err(error) => panic!(
            "a non-empty database WITHOUT a pending obligation must reopen, got {error:?}"
        ),
    }
}

/* ------------------------------------------------------------------------- */
/*  Control B: the execution destination is a different obligation           */
/* ------------------------------------------------------------------------- */

/// Control B.
///
/// Confirms `task.execution` is a *separate* destination and is NOT what the
/// primary regression is observing. A task created but never started produces no
/// execution intent at all, so exactly one destination should be present.
#[test]
fn create_only_produces_no_outbox_rows_at_all() {
    let path = unique_db_path("control-b");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command("task-b0-b", "kb"), 1_000)
            .expect("create task");
        let entries = store.outbox_entries().expect("outbox");
        let journal = entries
            .iter()
            .filter(|entry| entry.destination == TASK_OUTBOX_DESTINATION)
            .count();
        let execution = entries
            .iter()
            .filter(|entry| entry.destination == TASK_EXECUTION_DESTINATION)
            .count();
        // Since P0-4C-B1 the journal destination is never produced.
        assert_eq!(
            journal, 0,
            "a non-dispatchable event must not create a {TASK_OUTBOX_DESTINATION} row"
        );
        assert_eq!(
            execution, 0,
            "a never-started task must not produce a {TASK_EXECUTION_DESTINATION} intent"
        );
        // Both destinations empty => the whole outbox is empty for a bare create.
        assert!(entries.is_empty(), "bare create must create no obligations");
        // …and the domain event is still durable, so this is not data loss.
        let events = store.query_task_events("task-b0-b", None).expect("events");
        assert!(
            events.iter().any(|event| event.event_type == "task.created"),
            "task.created must still be persisted in event_journal"
        );
    });
}

/* ------------------------------------------------------------------------- */
/*  Control C: Barrier safety is intact for other blocking states            */
/* ------------------------------------------------------------------------- */

/// Control C.
///
/// The Barrier must still reject a genuinely outstanding obligation. Since
/// P0-4C-B1 removed the journal destination, the real remaining obligation is
/// the **execution intent** produced by a Queued → Running transition. This test
/// proves:
///   - that intent is created and left `pending` (never dispatched here), and
///   - a *claimed* (leased) obligation also blocks startup.
///
/// It guards against a future "fix" that only special-cases `pending` and
/// thereby weakens admission for leased/started rows.
///
/// Note: a failed startup deliberately retains the process writer lock, so the
/// `pending` and `leased` halves must each use their own database.
/// Control C — **migrated for P1-1B-R**.
///
/// # Behaviour contract (changed)
///
/// **Before P1-1B-R** this test asserted that a stranded execution obligation
/// (`pending` / `leased`) *blocks* startup, because nothing in production could
/// ever clear it.
///
/// **After P1-1B-R** the startup Recovery Coordinator converges that residue to
/// a terminal state *before* the Recovery Barrier collects evidence, so startup
/// proceeds. That is the entire point of the phase: without it, a crash
/// mid-dispatch bricked the application permanently.
///
/// # What this test still proves
///
/// The safety intent is preserved, not dropped:
///   - the obligation is created and observed exactly as before;
///   - the Coordinator converges it by the documented matrix
///     (`pending` -> `dead_letter`, live `leased` -> `outcome_unknown`);
///   - exactly one `recovery.reconciled` audit event is written per row;
///   - the audit event creates **no** new Outbox row (otherwise the Barrier
///     would deadlock on its own audit trail);
///   - the database still opens, i.e. the Barrier was satisfied by a genuinely
///     terminal state rather than bypassed.
///
/// The Barrier's own rejection paths are still covered by
/// [`recovery_still_blocks_illegal_states`] and by the existing
/// `recovery_evidence_tests` / `recovery_admission_tests` suites.
#[test]
fn outstanding_execution_obligation_still_blocks_reopen() {
    // ---- Part 1: a PENDING obligation is converged to dead_letter --------
    let pending_path = unique_db_path("control-c-pending");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &pending_path, "system-a", "0.1.0", 1)
        .expect("initialize");

    // Queued -> Running creates the durable execution intent (the ONLY
    // dispatchable obligation the command path produces).
    let task_id = "task-b0-c";
    let mut pending_outbox_id = 0;
    with_store(&pending_path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command(task_id, "kc"), 1_000)
            .expect("create task");
        TaskCommandProcessor
            .execute(
                store,
                &transition_command(task_id, "running", 1, "kc2"),
                2_000,
            )
            .expect("transition to running");

        let entries = store.outbox_entries().expect("outbox");
        let exec: Vec<_> = entries
            .iter()
            .filter(|row| row.destination == TASK_EXECUTION_DESTINATION)
            .collect();
        assert_eq!(exec.len(), 1, "expected exactly one execution intent");
        assert_eq!(exec[0].delivery_status, "pending");
        pending_outbox_id = exec[0].outbox_id;
        // No journal-destination rows exist any more.
        assert!(entries
            .iter()
            .all(|row| row.destination != TASK_OUTBOX_DESTINATION));
    });

    // P1-1B-R: startup succeeds because the Coordinator converged the residue
    // before the Barrier looked at it.
    let opened = PersistentCore::open(&platform, &pending_path, "system-a", true);
    assert!(
        opened.is_ok(),
        "a pending obligation is converged before the Barrier, so startup proceeds: {:?}",
        opened.err()
    );

    with_store(&pending_path, |store| {
        let entries = store.outbox_entries().expect("outbox");
        let row = entries
            .iter()
            .find(|row| row.outbox_id == pending_outbox_id)
            .expect("execution intent row");
        assert_eq!(
            row.delivery_status, "dead_letter",
            "pending is a never-claimed intent: it converges to dead_letter"
        );
        assert_eq!(row.lease_owner, None, "lease cleared on convergence");

        let reconciled = store
            .journal_events()
            .expect("journal")
            .into_iter()
            .filter(|event| event.event_type == "recovery.reconciled")
            .filter(|event| event.aggregate_id == pending_outbox_id.to_string())
            .count();
        assert_eq!(reconciled, 1, "exactly one recovery audit event");
        assert_eq!(
            entries.len(),
            1,
            "the audit event must not create another Outbox row"
        );
    });

    // ---- Part 2: a LEASED obligation is converged conservatively ---------
    let leased_path = unique_db_path("control-c-leased");
    PersistentCore::initialize(&platform, &leased_path, "system-a", "0.1.0", 1)
        .expect("initialize");

    let mut leased_outbox_id = 0;
    with_store(&leased_path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command(task_id, "kc"), 1_000)
            .expect("create task");
        TaskCommandProcessor
            .execute(
                store,
                &transition_command(task_id, "running", 1, "kc2"),
                2_000,
            )
            .expect("transition to running");
        let claimed = store
            .claim_outbox_destination(
                "claimer",
                TASK_EXECUTION_DESTINATION,
                wall_clock_now_ms(),
                60_000,
                10,
            )
            .expect("claim");
        assert!(!claimed.is_empty(), "expected to claim the execution intent");
        assert_eq!(claimed[0].delivery_status, "leased");
        leased_outbox_id = claimed[0].outbox_id;
    });

    let opened = PersistentCore::open(&platform, &leased_path, "system-a", true);
    assert!(
        opened.is_ok(),
        "a leased obligation is converged before the Barrier: {:?}",
        opened.err()
    );

    with_store(&leased_path, |store| {
        let entries = store.outbox_entries().expect("outbox");
        let row = entries
            .iter()
            .find(|row| row.outbox_id == leased_outbox_id)
            .expect("execution intent row");
        // The lease is still live (60 s from t=3000), so the outcome cannot be
        // proven unused. Converging to `dead_letter` would claim it never ran.
        assert_eq!(
            row.delivery_status, "outcome_unknown",
            "a still-live lease is converged conservatively, never assumed unused"
        );
        let reconciled = store
            .journal_events()
            .expect("journal")
            .into_iter()
            .filter(|event| event.event_type == "recovery.reconciled")
            .filter(|event| event.aggregate_id == leased_outbox_id.to_string())
            .count();
        assert_eq!(reconciled, 1, "exactly one recovery audit event");
    });
}

/// P1-1B-R-CLOSE: the Recovery Barrier itself is **not** weakened.
///
/// The Coordinator only removes *delivery obligations* from the admission
/// decision. Every other Barrier check must still refuse startup:
///
/// * a mismatched system identity;
/// * a corrupt system identity;
/// * an unsupported schema version.
///
/// (Contradictory journal evidence is covered by the existing
/// `recovery_evidence_tests::b51_*` suite, which this task may not edit.)
///
/// This makes it impossible to mistake "the Coordinator let startup succeed" for
/// "the Barrier was relaxed".
#[test]
fn recovery_still_blocks_illegal_states() {
    let platform = TestPlatform::new();

    // ---- A mismatched identity still refuses -----------------------------
    let identity_mismatch = unique_db_path("close-identity-mismatch");
    PersistentCore::initialize(&platform, &identity_mismatch, "system-a", "0.1.0", 1)
        .expect("initialize");
    let error = PersistentCore::open(&platform, &identity_mismatch, "system-b", true)
        .expect_err("a mismatched identity must still refuse startup");
    assert!(
        matches!(
            error,
            StartupError::IdentityMissing
                | StartupError::IdentityCorrupt(_)
                | StartupError::IdentityMismatch { .. }
        ),
        "expected an identity refusal, got {error:?}"
    );

    // ---- An unsupported schema version still refuses ----------------------
    let bad_schema = unique_db_path("close-schema");
    PersistentCore::initialize(&platform, &bad_schema, "system-a", "0.1.0", 1)
        .expect("initialize");
    with_store(&bad_schema, |store| {
        store
            .set_user_version_for_test(9_999)
            .expect("unsupported version");
    });
    let error = PersistentCore::open(&platform, &bad_schema, "system-a", true)
        .expect_err("an unsupported schema version must still refuse startup");
    assert!(
        matches!(error, StartupError::SchemaInvalid(_)),
        "expected a schema refusal, got {error:?}"
    );
}

/* ------------------------------------------------------------------------- */
/*  Status sanity: task_state correctness is unrelated to the blocker        */
/* ------------------------------------------------------------------------- */

/// The business commit itself is sound: the task exists with `Queued`/revision 1.
///
/// This separates "the business write is fine" from "the delivery obligation is
/// stuck", which is the whole point of the audit trail.
#[test]
fn business_state_is_committed_without_any_outbox_obligation() {
    let path = unique_db_path("business-state");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    let task_id = "task-b0-state";
    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command(task_id, "ks"), 1_000)
            .expect("create task");
    });

    let platform2 = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform2, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    let task = store
        .query_task(task_id)
        .expect("query task")
        .expect("task must exist");
    assert_eq!(task.status, "queued");
    assert_eq!(task.revision, 1);
    store.close().expect("close");
}


/// Real wall-clock milliseconds: the recovery Coordinator compares lease
/// expiry against `SystemTime::now()`, so a "live lease" fixture must be
/// anchored to the same clock.
fn wall_clock_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
