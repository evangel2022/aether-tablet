//! P1-1B-R: fenced Recovery CAS tests.
//!
//! These exercise [`Store::mark_outbox_recovered`] directly, before the
//! Coordinator exists, so the fencing rules are pinned independently of it:
//! status, generation and owner must all still match, the target is a closed
//! enum, and the audit event shares the transaction with the state change.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::outbox_test_helpers::{
    count_journal_events_for, count_outbox_rows, count_recovery_events, force_outbox_state,
    read_raw_outbox_row,
};
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::core_loop::persistence::sqlite::{
    RecoveryCasOutcome, RecoveryFence, RecoveryTarget,
};
use crate::core_loop::persistence::Store;
use crate::core_loop::persistence::test_platform::TestPlatform;
use crate::core_loop::task_command::{TaskCommand, TaskCommandProcessor};
use crate::persistent_core::{PersistentCore, StartupError};

const RECOVERY_EVENT: &str = "recovery.reconciled";

fn unique_db_path(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut path = std::env::temp_dir();
    path.push(format!("aether-p11br-{tag}-{stamp}-{n}.sqlite3"));
    path
}

/// Initialise a fresh, isolated database and run `mutation` against its Store.
///
/// Mirrors the production order used by the existing Core Loop tests: a real
/// `PersistentCore::initialize` first (identity, schema, migrations), then a
/// writer-owned `Store`.
fn with_store(path: &Path, mutation: impl FnOnce(&mut Store)) {
    let init_platform = TestPlatform::new();
    PersistentCore::initialize(&init_platform, path, "system-a", "0.1.0", 1).expect("initialize");

    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, path).expect("writer owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("open store");
    mutation(&mut store);
    store.close().expect("close store");
}

fn create_command(task_id: &str, key: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: crate::core_loop::task_command::CommandOrigin::LocalHost,
        request_id: format!("req-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        run_id: format!("run-{task_id}"),
        agent_id: "research".to_owned(),
        title: "recovery test".to_owned(),
        description: String::new(),
        provenance: RuntimeProvenance::simulated("test").expect("provenance"),
    }
}

fn transition_command(task_id: &str, target: TaskStatus, revision: u64, key: &str) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin: crate::core_loop::task_command::CommandOrigin::LocalHost,
        request_id: format!("req-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: target,
        expected_revision: revision,
        provenance: RuntimeProvenance::simulated("test").expect("provenance"),
    }
}

/// Create a task, promote it to running (which produces exactly one
/// `task.execution` outbox row), and return that row's id.
fn seed_running_task(store: &mut Store, task_id: &str) -> i64 {
    TaskCommandProcessor
        .execute(store, &create_command(task_id, &format!("k-create-{task_id}")), 1_000)
        .expect("create task");
    TaskCommandProcessor
        .execute(
            store,
            &transition_command(task_id, TaskStatus::Running, 1, &format!("k-run-{task_id}")),
            2_000,
        )
        .expect("transition to running");

    store
        .outbox_entries()
        .expect("outbox")
        .into_iter()
        .find(|row| row.destination == "task.execution")
        .expect("execution intent")
        .outbox_id
}

fn fence(row_id: i64, status: &str, generation: u64, owner: Option<&str>) -> RecoveryFence {
    RecoveryFence {
        outbox_id: row_id,
        expected_status: status.to_owned(),
        expected_generation: generation,
        expected_owner: owner.map(str::to_owned),
    }
}

/* ------------------------------------------------------------------------- */
/*  Fencing: status                                                        */
/* ------------------------------------------------------------------------- */

#[test]
fn converges_only_when_observed_status_still_matches() {
    let path = unique_db_path("status-match");
    let mut row_id = 0;
    with_store(&path, |store| {
        row_id = seed_running_task(store, "t-status");
        force_outbox_state(store, row_id, "delivery_started", Some("exec"), 1, Some(9_999))
            .expect("force");

        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "delivery_started", 1, Some("exec")),
                RecoveryTarget::OutcomeUnknown,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Converged);

        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "outcome_unknown");
        assert_eq!(row.lease_owner, None, "lease cleared");
        assert_eq!(row.lease_expires_at_ms, None);
        assert_eq!(row.last_error_code.as_deref(), Some("test"));
        assert_eq!(count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(), 1);
    });
}

#[test]
fn does_not_converge_when_observed_status_is_stale() {
    let path = unique_db_path("status-stale");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-status-stale");
        force_outbox_state(store, row_id, "outcome_unknown", None, 3, None).expect("force");

        // Caller believes it is still delivery_started.
        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "delivery_started", 3, None),
                RecoveryTarget::DeadLetter,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Fenced, "stale status must fence");

        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "outcome_unknown", "untouched");
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            0,
            "a fenced CAS must write no audit event"
        );
    });
}

/* ------------------------------------------------------------------------- */
/*  Fencing: generation                                                    */
/* ------------------------------------------------------------------------- */

#[test]
fn does_not_converge_when_generation_moved() {
    let path = unique_db_path("gen-moved");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-gen");
        // Another claimant took the row: generation bumped to 2.
        force_outbox_state(store, row_id, "delivery_started", Some("other"), 2, Some(9_999))
            .expect("force");

        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "delivery_started", 1, Some("other")),
                RecoveryTarget::OutcomeUnknown,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Fenced, "stale generation must fence");

        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "delivery_started", "untouched");
        assert_eq!(row.lease_owner.as_deref(), Some("other"), "new owner preserved");
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            0
        );
    });
}

/* ------------------------------------------------------------------------- */
/*  Fencing: owner                                                         */
/* ------------------------------------------------------------------------- */

#[test]
fn does_not_converge_when_owner_differs() {
    let path = unique_db_path("owner-differs");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-owner");
        force_outbox_state(store, row_id, "delivery_started", Some("other"), 1, Some(9_999))
            .expect("force");

        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "delivery_started", 1, Some("someone-else")),
                RecoveryTarget::OutcomeUnknown,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Fenced, "wrong owner must fence");

        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "delivery_started");
        assert_eq!(row.lease_owner.as_deref(), Some("other"));
    });
}

#[test]
fn null_owner_is_matched_as_null_not_empty_string() {
    let path = unique_db_path("owner-null");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-null");
        // `pending` rows have no lease owner at all.
        force_outbox_state(store, row_id, "pending", None, 0, None).expect("force");

        // Claiming a NULL owner while the row really has NULL matches.
        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "pending", 0, None),
                RecoveryTarget::DeadLetter,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Converged, "NULL must match NULL");

        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "dead_letter");
    });
}

#[test]
fn empty_string_owner_does_not_match_a_null_owner_row() {
    let path = unique_db_path("owner-empty");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-empty");
        force_outbox_state(store, row_id, "pending", None, 0, None).expect("force");

        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "pending", 0, Some("")),
                RecoveryTarget::DeadLetter,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(
            outcome,
            RecoveryCasOutcome::Fenced,
            "empty string must never be treated as NULL"
        );
        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "pending");
    });
}

/* ------------------------------------------------------------------------- */
/*  Target is a closed set                                                 */
/* ------------------------------------------------------------------------- */

#[test]
fn only_dead_letter_and_outcome_unknown_are_producible() {
    // Variant-level proof that the target cannot express delivered / retried.
    let targets = [RecoveryTarget::DeadLetter, RecoveryTarget::OutcomeUnknown];
    for target in targets {
        let status = match target {
            RecoveryTarget::DeadLetter => "dead_letter",
            RecoveryTarget::OutcomeUnknown => "outcome_unknown",
        };
        assert!(
            status == "dead_letter" || status == "outcome_unknown",
            "unexpected target status {status}"
        );
    }
}

/* ------------------------------------------------------------------------- */
/*  Atomicity: audit event shares the state change transaction              */
/* ------------------------------------------------------------------------- */

#[test]
fn audit_event_is_written_in_the_same_transaction_as_the_update() {
    let path = unique_db_path("atomic-ok");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-atomic");
        force_outbox_state(store, row_id, "pending", None, 0, None).expect("force");

        let outbox_before = count_outbox_rows(store).expect("count");
        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "pending", 0, None),
                RecoveryTarget::DeadLetter,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Converged);

        // The state changed...
        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "dead_letter");
        // ...and exactly one audit event exists for it.
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            1
        );
        // The audit event created NO new outbox obligation.
        assert_eq!(
            count_outbox_rows(store).expect("count"),
            outbox_before,
            "a recovery audit event must never create an outbox row"
        );
    });
}

#[test]
fn audit_failure_rolls_back_the_state_change() {
    let path = unique_db_path("atomic-fail");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-atomic-fail");
        force_outbox_state(store, row_id, "pending", None, 0, None).expect("force");

        // Force the second write in the transaction to fail by arming the
        // pre-commit failure injection, which rolls the whole transaction back.
        store.arm_pre_commit_failure_for_test();
        let result = store.mark_outbox_recovered(
            &fence(row_id, "pending", 0, None),
            RecoveryTarget::DeadLetter,
            "test",
            5_000,
        );
        assert!(result.is_err(), "injected failure must surface as an error");

        // Nothing was written: the row is still pending and no audit event exists.
        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "pending", "state change rolled back");
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            0,
            "audit event rolled back with the state change"
        );
    });
}

#[test]
fn missing_row_reports_fenced_without_writing_anything() {
    let path = unique_db_path("missing-row");
    with_store(&path, |store| {
        let _ = seed_running_task(store, "t-missing");
        let before = count_recovery_events(store).expect("count");

        let outcome = store
            .mark_outbox_recovered(
                &fence(999_999, "pending", 0, None),
                RecoveryTarget::DeadLetter,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Fenced);
        assert_eq!(
            count_recovery_events(store).expect("count"),
            before,
            "no audit event for a row that does not exist"
        );
    });
}

/* ------------------------------------------------------------------------- */
/*  Idempotence                                                            */
/* ------------------------------------------------------------------------- */

#[test]
fn repeated_convergence_of_the_same_fence_is_fenced_the_second_time() {
    let path = unique_db_path("idempotent");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-idem");
        force_outbox_state(store, row_id, "pending", None, 0, None).expect("force");

        let first = store
            .mark_outbox_recovered(
                &fence(row_id, "pending", 0, None),
                RecoveryTarget::DeadLetter,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(first, RecoveryCasOutcome::Converged);

        // Same fence again: status no longer matches, so nothing happens and no
        // duplicate audit event is produced.
        let second = store
            .mark_outbox_recovered(
                &fence(row_id, "pending", 0, None),
                RecoveryTarget::DeadLetter,
                "test",
                6_000,
            )
            .expect("cas");
        assert_eq!(second, RecoveryCasOutcome::Fenced);
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            1,
            "no duplicate audit event on a fenced retry"
        );
    });
}

/* ------------------------------------------------------------------------- */
/*  The recovered database still opens cleanly                              */
/* ------------------------------------------------------------------------- */

#[test]
fn converged_database_passes_the_recovery_barrier() {
    let path = unique_db_path("barrier-after");
    with_store(&path, |store| {
        let row_id = seed_running_task(store, "t-barrier");
        force_outbox_state(store, row_id, "delivery_started", Some("exec"), 1, Some(9_999))
            .expect("force");
        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "delivery_started", 1, Some("exec")),
                RecoveryTarget::OutcomeUnknown,
                "test",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Converged);
    });

    let platform = TestPlatform::new();
    let core = PersistentCore::open(&platform, &path, "system-a", true);
    assert!(
        core.is_ok(),
        "a converged database must pass the Recovery Barrier: {:?}",
        core.err()
    );
}


/* ------------------------------------------------------------------------- */
/*  Recovery Coordinator (T5-T13)                                          */
/* ------------------------------------------------------------------------- */

use crate::core_loop::recovery_coordinator;

/// Seed a running task and return its execution outbox row id.
fn seed(path: &Path, task_id: &str, status: &str, owner: Option<&str>, generation: u64, expires: Option<u64>) -> i64 {
    let mut row_id = 0;
    with_store(path, |store| {
        row_id = seed_running_task(store, task_id);
        force_outbox_state(store, row_id, status, owner, generation, expires).expect("force");
    });
    row_id
}

fn run_coordinator(path: &Path) -> (usize, usize) {
    let mut converged = 0;
    let mut deferred = 0;
    with_store(path, |store| {
        let report = recovery_coordinator::reconcile(store, 5_000).expect("reconcile");
        converged = report.reconciled.len();
        deferred = report.deferred;
    });
    (converged, deferred)
}

fn outbox_status(path: &Path, row_id: i64) -> String {
    let mut status = String::new();
    with_store(path, |store| {
        status = read_raw_outbox_row(store, row_id)
            .expect("read")
            .expect("row")
            .delivery_status;
    });
    status
}

#[test]
fn t5_pending_is_converged_to_dead_letter() {
    let path = unique_db_path("t5");
    let row_id = seed(&path, "t5", "pending", None, 0, None);
    let (converged, _) = run_coordinator(&path);
    assert_eq!(converged, 1);
    assert_eq!(outbox_status(&path, row_id), "dead_letter");
    assert!(PersistentCore::open(&TestPlatform::new(), &path, "system-a", true).is_ok());
}

#[test]
fn t6_expired_lease_is_converged_to_dead_letter() {
    let path = unique_db_path("t6");
    // Lease expired at 1_000; coordinator runs at 5_000.
    let row_id = seed(&path, "t6", "leased", Some("exec"), 1, Some(1_000));
    let (converged, _) = run_coordinator(&path);
    assert_eq!(converged, 1);
    assert_eq!(outbox_status(&path, row_id), "dead_letter");
}

#[test]
fn t7_live_lease_is_conservatively_converged_without_waiting() {
    let path = unique_db_path("t7");
    // Lease expires far in the future; coordinator must NOT wait for it.
    let row_id = seed(&path, "t7", "leased", Some("exec"), 1, Some(999_999));
    let (converged, _) = run_coordinator(&path);
    assert_eq!(converged, 1);
    assert_eq!(
        outbox_status(&path, row_id),
        "outcome_unknown",
        "a live-looking lease must be treated as possibly-started"
    );
}

#[test]
fn t8_delivery_started_becomes_outcome_unknown() {
    let path = unique_db_path("t8");
    let row_id = seed(&path, "t8", "delivery_started", Some("exec"), 2, Some(999_999));
    let (converged, _) = run_coordinator(&path);
    assert_eq!(converged, 1);
    assert_eq!(outbox_status(&path, row_id), "outcome_unknown");
}

#[test]
fn retry_scheduled_becomes_dead_letter() {
    let path = unique_db_path("retry");
    let row_id = seed(&path, "retry", "retry_scheduled", None, 1, None);
    let (converged, _) = run_coordinator(&path);
    assert_eq!(converged, 1);
    assert_eq!(outbox_status(&path, row_id), "dead_letter");
}

#[test]
fn t9_audit_events_are_written_and_create_no_outbox_rows() {
    let path = unique_db_path("t9");
    let row_id = seed(&path, "t9", "delivery_started", Some("exec"), 1, Some(999_999));
    let before = {
        let mut n = 0;
        with_store(&path, |store| n = count_outbox_rows(store).expect("count"));
        n
    };
    run_coordinator(&path);
    with_store(&path, |store| {
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            1,
            "exactly one audit event per converged row"
        );
        assert_eq!(
            count_outbox_rows(store).expect("count"),
            before,
            "audit events must never add an outbox row"
        );
    });
}

#[test]
fn t11_repeated_startup_is_idempotent() {
    let path = unique_db_path("t11");
    let row_id = seed(&path, "t11", "delivery_started", Some("exec"), 1, Some(999_999));

    let (first_converged, _) = run_coordinator(&path);
    assert_eq!(first_converged, 1);

    let (second_converged, _) = run_coordinator(&path);
    assert_eq!(second_converged, 0, "second startup must converge nothing");
    assert_eq!(outbox_status(&path, row_id), "outcome_unknown");
    with_store(&path, |store| {
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            1,
            "no duplicate audit event on repeat startup"
        );
    });
}

#[test]
fn t13_terminal_rows_are_never_touched() {
    let path = unique_db_path("t13");
    let row_id = seed(&path, "t13", "delivered", None, 1, None);
    let (converged, _) = run_coordinator(&path);
    assert_eq!(converged, 0, "delivered rows must never be converged");
    assert_eq!(outbox_status(&path, row_id), "delivered");
    with_store(&path, |store| {
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            0
        );
    });
}

#[test]
fn t10_coordinator_converges_before_barrier_admits() {
    // End-to-end: a database with residue becomes startable, and the residue is
    // terminal by the time the Barrier runs.
    let path = unique_db_path("t10");
    let row_id = seed(&path, "t10", "delivery_started", Some("exec"), 1, Some(999_999));

    let core = PersistentCore::open(&TestPlatform::new(), &path, "system-a", true);
    assert!(core.is_ok(), "coordinator must converge before the barrier");
    assert_eq!(outbox_status(&path, row_id), "outcome_unknown");
}

#[test]
fn t3_c6_converges_stale_revision_to_outcome_unknown() {
    // Direct store-level proof of the C6 convergence path: the same CAS the
    // executor calls after a non-fenced rejection.
    let path = unique_db_path("t3");
    let mut row_id = 0;
    with_store(&path, |store| {
        row_id = seed_running_task(store, "t3");
        force_outbox_state(store, row_id, "delivery_started", Some("exec"), 1, Some(999_999))
            .expect("force");
        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "delivery_started", 1, Some("exec")),
                RecoveryTarget::OutcomeUnknown,
                "execution.stale_revision",
                5_000,
            )
            .expect("cas");
        assert_eq!(outcome, RecoveryCasOutcome::Converged);
    });
    assert_eq!(outbox_status(&path, row_id), "outcome_unknown");
}


/* ========================================================================= */
/*  P1-1B-G: Recovery Integrity Gate                                       */
/*                                                                          */
/*  `pending` with a non-zero `lease_generation` is the one Outbox          */
/*  combination the Recovery Barrier classifies as `Contradictory`. If the   */
/*  Coordinator converged it, the row would become terminal *before*         */
/*  admission inspected it, so the Barrier would see `Ok` and admit a        */
/*  database it should have quarantined.                                     */
/*                                                                          */
/*  Two independent gates now prevent that:                                  */
/*    A. `recovery_coordinator::plan` returns `None` for the combination.    */
/*    B. `Store::mark_outbox_recovered` refuses it in SQL.                   */
/*                                                                          */
/*  These tests prove both, and that the anomaly survives to the Barrier.    */
/* ========================================================================= */

/// Build the exact contradiction: `pending` + generation>0 + NULL owner/expiry.
///
/// The DDL permits this combination (`lease_generation >= 0` with no
/// status/generation coupling; owner and expiry must both be NULL for
/// `pending`), which is precisely why it has to be rejected in code.
fn seed_integrity_contradiction(path: &Path, task_id: &str) -> i64 {
    let mut row_id = 0;
    with_store(path, |store| {
        row_id = seed_running_task(store, task_id);
        force_outbox_state(store, row_id, "pending", None, 5, None)
            .expect("force contradiction");
    });
    row_id
}

/// T1: the SQL CAS refuses the contradiction and leaves the row untouched.
#[test]
fn g1_integrity_contradiction_cannot_pass_the_cas() {
    let path = unique_db_path("g1-cas");
    let mut row_id = 0;
    with_store(&path, |store| {
        row_id = seed_running_task(store, "g1");
        force_outbox_state(store, row_id, "pending", None, 5, None).expect("force");

        let before_outbox_rows = count_outbox_rows(store).expect("count");
        let before_audit = count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string())
            .expect("audit count");

        let outcome = store
            .mark_outbox_recovered(
                &fence(row_id, "pending", 5, None),
                RecoveryTarget::DeadLetter,
                "should-not-apply",
                5_000,
            )
            .expect("cas");

        assert_eq!(
            outcome,
            RecoveryCasOutcome::Fenced,
            "a pending row with a non-zero generation must never converge"
        );

        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "pending", "status untouched");
        assert_eq!(row.lease_generation, 5, "generation untouched");
        assert_eq!(row.lease_owner, None, "owner untouched");
        assert_eq!(row.lease_expires_at_ms, None, "expiry untouched");

        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            before_audit,
            "a fenced CAS must write no recovery audit event"
        );
        assert_eq!(
            count_outbox_rows(store).expect("count"),
            before_outbox_rows,
            "no Outbox row may be added"
        );
    });
}

/// T2: the Coordinator generates no convergence plan for the contradiction.
#[test]
fn g2_coordinator_does_not_plan_for_the_contradiction() {
    let path = unique_db_path("g2-coordinator");
    let row_id = seed_integrity_contradiction(&path, "g2");

    let (converged, deferred) = run_coordinator(&path);
    assert_eq!(converged, 0, "the contradiction must not be converged");
    assert_eq!(deferred, 0, "and must not be reported as deferred either");

    with_store(&path, |store| {
        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "pending", "left exactly as found");
        assert_eq!(row.lease_generation, 5, "generation preserved");

        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            0,
            "no recovery audit event for a row that was never converged"
        );
    });
}

/// T3: the real `PersistentCore::open` path still refuses the anomaly.
///
/// This is the end-to-end assertion the audit found missing: the Coordinator
/// runs first, must leave the contradiction alone, and the Recovery Barrier must
/// then quarantine the database.
#[test]
fn g3_real_startup_still_rejects_the_integrity_contradiction() {
    let path = unique_db_path("g3-startup");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    let row_id = seed_integrity_contradiction(&path, "g3");

    // The Coordinator runs (inside open), then the Barrier must refuse.
    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("a contradicting Outbox row must still refuse startup");
    assert!(
        matches!(
            error,
            StartupError::RecoveryQuarantined { .. }
                | StartupError::RecoveryUnresolved { .. }
                | StartupError::RecoveryUnresolvedWithDiagnostics { .. }
        ),
        "expected a recovery refusal, got {error:?}"
    );

    // The anomaly must still be in the database, byte-for-byte.
    with_store(&path, |store| {
        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "pending", "anomaly preserved for the operator");
        assert_eq!(row.lease_generation, 5, "generation preserved");
        assert_eq!(row.lease_owner, None);
        assert_eq!(row.lease_expires_at_ms, None);

        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            0,
            "no recovery audit event was produced before the refusal"
        );
        assert_eq!(
            count_outbox_rows(store).expect("count"),
            1,
            "no extra Outbox row"
        );
    });
}

/// T4: a clean `pending` row is unaffected and still converges.
#[test]
fn g4_clean_pending_still_converges() {
    let path = unique_db_path("g4-clean");
    let row_id = seed_integrity_contradiction(&path, "g4-unused");
    // Reset the same row to a clean `pending` (generation 0).
    with_store(&path, |store| {
        force_outbox_state(store, row_id, "pending", None, 0, None).expect("force clean");
    });

    let (converged, deferred) = run_coordinator(&path);
    assert_eq!(converged, 1, "a clean pending row must converge");
    assert_eq!(deferred, 0);

    with_store(&path, |store| {
        let row = read_raw_outbox_row(store, row_id).expect("read").expect("row");
        assert_eq!(row.delivery_status, "dead_letter");
        assert_eq!(
            count_journal_events_for(store, RECOVERY_EVENT, &row_id.to_string()).unwrap(),
            1,
            "the normal audit event is still written"
        );
    });
}

/// T5: every legal state keeps its previous recovery policy.
///
/// Guards against the new gate accidentally widening into legitimate rows.
#[test]
fn g5_legal_states_keep_their_recovery_policy() {
    // (status, owner, generation, expiry_offset_ms, expected target)
    /// (status, owner, generation, expiry offset from the coordinator clock, expected target)
    type Case<'a> = (&'a str, Option<&'a str>, u64, Option<i64>, &'a str);
    let cases: [Case<'_>; 5] = [
        ("leased", Some("exec"), 1, Some(-1_000), "dead_letter"), // expired
        ("leased", Some("exec"), 1, Some(86_400_000), "outcome_unknown"), // live
        ("delivery_started", Some("exec"), 2, Some(86_400_000), "outcome_unknown"),
        ("retry_scheduled", None, 1, None, "dead_letter"),
        ("delivered", None, 3, None, "delivered"), // terminal: untouched
    ];

    for (index, (status, owner, generation, offset, expected)) in cases.into_iter().enumerate() {
        let path = unique_db_path(&format!("g5-{index}"));
        let task_id = format!("g5-{index}");
        let mut row_id = 0;
        with_store(&path, |store| {
            row_id = seed_running_task(store, &task_id);
            // `run_coordinator` drives the Coordinator at a fixed now_ms of
            // 5_000, so lease expiry must be expressed relative to that
            // instant, not to the wall clock.
            let expiry = offset.map(|delta: i64| (5_000 + delta).max(0) as u64);
            force_outbox_state(store, row_id, status, owner, generation, expiry)
                .expect("force state");
            // `delivered` requires a timestamp to satisfy the DDL.
            if status == "delivered" {
                store
                    .with_immediate_transaction_for_test(|transaction| {
                        transaction
                            .execute(
                                "UPDATE event_outbox SET delivered_at_ms = 1 WHERE outbox_id = ?1",
                                [row_id],
                            )
                            .map_err(Into::into)
                    })
                    .expect("stamp delivered");
            }
        });

        run_coordinator(&path);
        assert_eq!(
            outbox_status(&path, row_id),
            *expected,
            "status {status} (gen {generation}) must keep its previous policy"
        );
    }
}
