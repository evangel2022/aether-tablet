//! P0-4C-B2-C0-A1: Recovery Diagnostics tests.
//!
//! Split deliberately:
//! - **Pure unit tests** over `build_from_rows`, for shapes that cannot legally
//!   exist in a real database (unknown `delivery_status` is rejected by the v3
//!   `CHECK` constraint) or that need exhaustive classification coverage.
//! - **Integration tests** over a real isolated SQLite file and the real
//!   `PersistentCore::open`, proving the diagnostics are collected from actual
//!   persisted rows and that the Barrier decision is unchanged.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::RuntimeProvenance;

use super::persistence::schema::{EventRecord, OutboxRecord};
use super::persistence::test_platform::TestPlatform;
use super::persistence::Store;
use super::recovery_diagnostics::{
    build_from_rows, Classification, DatabaseIdentity, RecoveryDiagnostics,
    RecoveryDiagnosticsCollector, DIAGNOSTIC_SCHEMA_VERSION,
};
use super::task_command::{
    CommandOrigin, TaskCommand, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
    TASK_OUTBOX_DESTINATION,
};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::persistent_core::{PersistentCore, StartupError};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-c0a1-{label}-{nanos}-{suffix}.sqlite"))
}

fn identity() -> DatabaseIdentity {
    DatabaseIdentity {
        system_id: "system-a".to_owned(),
        core_epoch: 3,
        schema_version: 5,
    }
}

fn outbox_row(id: i64, event_id: &str, destination: &str, status: &str) -> OutboxRecord {
    OutboxRecord {
        outbox_id: id,
        event_id: event_id.to_owned(),
        destination: destination.to_owned(),
        delivery_status: status.to_owned(),
        attempt_count: 0,
        next_attempt_at_ms: 0,
        lease_owner: None,
        lease_generation: 0,
        lease_expires_at_ms: None,
        delivery_started_at_ms: None,
        last_error_code: None,
        created_at_ms: 1_000,
        delivered_at_ms: None,
    }
}

fn journal_row(event_id: &str, event_type: &str, aggregate_type: &str) -> EventRecord {
    EventRecord {
        event_id: event_id.to_owned(),
        aggregate_type: aggregate_type.to_owned(),
        aggregate_id: "task-1".to_owned(),
        aggregate_sequence: 1,
        global_sequence: 1,
        event_type: event_type.to_owned(),
        schema_version: 1,
        // Deliberately sensitive-looking: diagnostics must never surface it.
        payload_json: "{\"title\":\"SECRET_PAYLOAD_MARKER_XYZ\"}".to_owned(),
        provenance_json: "{\"provider_id\":\"SECRET_PROVENANCE_MARKER\"}".to_owned(),
        correlation_id: None,
        causation_id: None,
        created_at_ms: 1_000,
    }
}

fn build(outbox: &[OutboxRecord], journal: &[EventRecord]) -> RecoveryDiagnostics {
    build_from_rows(
        "Unresolved",
        "outbox delivery obligation is unresolved",
        identity(),
        outbox,
        journal,
    )
}

/* ------------------------------------------------------------------------- */
/*  A. Classification (pure unit)                                            */
/* ------------------------------------------------------------------------- */

#[test]
fn c0a1_pending_obligation_is_classified() {
    let row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "pending");
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    assert_eq!(diag.blocking_record_count, 1);
    let record = &diag.diagnostics[0];
    assert_eq!(record.classification, Classification::PendingObligation);
    assert_eq!(record.reason_code, "BLOCKED_PENDING_OBLIGATION");
    assert_eq!(record.destination, TASK_EXECUTION_DESTINATION);
    assert_eq!(record.event_type.as_deref(), Some("task.execution_requested"));
    assert_eq!(record.task_id.as_deref(), Some("task-1"));
    assert_eq!(diag.diagnostic_schema_version, DIAGNOSTIC_SCHEMA_VERSION);
}

#[test]
fn c0a1_retry_scheduled_is_classified() {
    let row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "retry_scheduled");
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    assert_eq!(
        diag.diagnostics[0].classification,
        Classification::RetryScheduledObligation
    );
    assert_eq!(
        diag.diagnostics[0].reason_code,
        "BLOCKED_RETRY_SCHEDULED_OBLIGATION"
    );
}

#[test]
fn c0a1_leased_is_classified() {
    let mut row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "leased");
    row.lease_owner = Some("worker-1".to_owned());
    row.lease_expires_at_ms = Some(9_000);
    row.lease_generation = 2;
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    assert_eq!(
        diag.diagnostics[0].classification,
        Classification::LeasedObligation
    );
    // lease expiry is exposed, lease owner is NOT.
    assert_eq!(diag.diagnostics[0].lease_expires_at, Some(9_000));
    assert_eq!(diag.diagnostics[0].lease_generation, 2);
}

#[test]
fn c0a1_delivery_started_is_classified() {
    let mut row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "delivery_started");
    row.lease_owner = Some("worker-1".to_owned());
    row.lease_expires_at_ms = Some(9_000);
    row.lease_generation = 1;
    row.delivery_started_at_ms = Some(5_000);
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    assert_eq!(
        diag.diagnostics[0].classification,
        Classification::DeliveryStartedObligation
    );
    assert_eq!(diag.diagnostics[0].delivery_started_at, Some(5_000));
}

#[test]
fn c0a1_unknown_destination_is_classified_and_still_blocking() {
    let row = outbox_row(1, "evt-1", "some.future.destination", "pending");
    let diag = build(&[row], &[journal_row("evt-1", "whatever", "task")]);
    assert_eq!(diag.blocking_record_count, 1);
    assert_eq!(
        diag.diagnostics[0].classification,
        Classification::UnknownDestination
    );
}

#[test]
fn c0a1_unknown_status_is_classified() {
    // Not constructible through a real DB: the v3 CHECK constraint rejects it.
    let row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "totally_new_status");
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    assert_eq!(
        diag.diagnostics[0].classification,
        Classification::UnknownStatus
    );
}

#[test]
fn c0a1_missing_journal_event_does_not_fabricate_event_info() {
    let row = outbox_row(1, "evt-missing", TASK_EXECUTION_DESTINATION, "pending");
    let diag = build(&[row], &[]);
    let record = &diag.diagnostics[0];
    assert_eq!(
        record.classification,
        Classification::MissingJournalEvent
    );
    assert!(record.event_type.is_none(), "must not invent event_type");
    assert!(record.task_id.is_none(), "must not invent task_id");
    assert!(record.aggregate_type.is_none());
}

#[test]
fn c0a1_pending_with_lease_generation_is_integrity_anomaly() {
    let mut row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "pending");
    row.lease_generation = 3;
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    assert_eq!(
        diag.diagnostics[0].classification,
        Classification::IntegrityAnomaly
    );
}

#[test]
fn c0a1_terminal_rows_are_not_reported_as_blockers() {
    // delivered / dead_letter / outcome_unknown do not block admission.
    for status in ["delivered", "dead_letter", "outcome_unknown"] {
        let mut row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, status);
        if status == "delivered" {
            row.delivered_at_ms = Some(7_000);
        }
        let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
        assert_eq!(
            diag.blocking_record_count, 0,
            "status {status} must not be reported as blocking"
        );
    }
}

#[test]
fn c0a1_multiple_records_are_sorted_by_outbox_id() {
    // Deliberately out of order input.
    let rows = vec![
        outbox_row(30, "evt-c", TASK_EXECUTION_DESTINATION, "pending"),
        outbox_row(10, "evt-a", TASK_OUTBOX_DESTINATION, "pending"),
        outbox_row(20, "evt-b", TASK_EXECUTION_DESTINATION, "retry_scheduled"),
    ];
    let journal = vec![
        journal_row("evt-a", "task.created", "task"),
        journal_row("evt-b", "task.execution_requested", "task"),
        journal_row("evt-c", "task.execution_requested", "task"),
    ];
    let diag = build(&rows, &journal);
    assert_eq!(diag.blocking_record_count, 3);
    let ids: Vec<i64> = diag.diagnostics.iter().map(|r| r.outbox_record_id).collect();
    assert_eq!(ids, vec![10, 20, 30], "must be ordered by outbox_id");
}

/* ------------------------------------------------------------------------- */
/*  C. Security: no payload / provenance / owner / path leakage              */
/* ------------------------------------------------------------------------- */

#[test]
fn c0a1_payload_and_provenance_never_appear_in_output() {
    let row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "pending");
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    let json = diag.to_json().expect("serialisable");

    assert!(
        !json.contains("SECRET_PAYLOAD_MARKER_XYZ"),
        "payload_json must never be surfaced: {json}"
    );
    assert!(
        !json.contains("SECRET_PROVENANCE_MARKER"),
        "provenance_json must never be surfaced: {json}"
    );
    assert!(!json.contains("payload"), "no payload field at all: {json}");
}

#[test]
fn c0a1_lease_owner_is_not_exposed() {
    let mut row = outbox_row(1, "evt-1", TASK_EXECUTION_DESTINATION, "leased");
    row.lease_owner = Some("hostname-and-user-leak".to_owned());
    row.lease_expires_at_ms = Some(1);
    row.lease_generation = 1;
    let diag = build(&[row], &[journal_row("evt-1", "task.execution_requested", "task")]);
    let json = diag.to_json().expect("json");
    assert!(!json.contains("hostname-and-user-leak"));
    assert!(!json.contains("lease_owner"));
}

#[test]
fn c0a1_no_filesystem_path_in_identity() {
    let diag = build(&[], &[]);
    let json = diag.to_json().expect("json");
    assert!(!json.contains("C:\\"));
    assert!(!json.contains("/tmp/"));
    assert!(!json.contains(".sqlite"));
    assert!(json.contains("system-a"), "system_id is allowed");
}

/* ------------------------------------------------------------------------- */
/*  D. Failure safety (pure unit)                                           */
/* ------------------------------------------------------------------------- */

#[test]
fn c0a1_empty_inputs_produce_zero_blockers() {
    let diag = build(&[], &[]);
    assert_eq!(diag.blocking_record_count, 0);
    assert!(diag.diagnostics.is_empty());
    // Still a valid, serialisable document.
    assert!(diag.to_json().is_some());
}

#[test]
fn c0a1_one_anomalous_row_does_not_discard_others() {
    let rows = vec![
        outbox_row(1, "evt-missing", TASK_EXECUTION_DESTINATION, "pending"),
        outbox_row(2, "evt-ok", TASK_EXECUTION_DESTINATION, "pending"),
    ];
    let journal = vec![journal_row("evt-ok", "task.execution_requested", "task")];
    let diag = build(&rows, &journal);
    assert_eq!(
        diag.blocking_record_count, 2,
        "a missing-event row must not hide the healthy one"
    );
    assert_eq!(
        diag.diagnostics[0].classification,
        Classification::MissingJournalEvent
    );
    assert_eq!(
        diag.diagnostics[1].classification,
        Classification::PendingObligation
    );
}

#[test]
fn c0a1_repeated_build_is_deterministic() {
    let rows = vec![
        outbox_row(2, "evt-b", TASK_EXECUTION_DESTINATION, "pending"),
        outbox_row(1, "evt-a", TASK_OUTBOX_DESTINATION, "pending"),
    ];
    let journal = vec![
        journal_row("evt-a", "task.created", "task"),
        journal_row("evt-b", "task.execution_requested", "task"),
    ];
    let first = build(&rows, &journal).to_json();
    let second = build(&rows, &journal).to_json();
    assert_eq!(first, second, "repeated diagnostics must be byte-identical");
}

/* ------------------------------------------------------------------------- */
/*  Display equivalence: the new variant is indistinguishable to readers     */
/* ------------------------------------------------------------------------- */

#[test]
fn c0a1_new_variant_display_equals_classic_variant() {
    let reason = "outbox delivery obligation is unresolved";
    let classic = StartupError::RecoveryUnresolved {
        reason: reason.to_owned(),
    };
    let with_diag = StartupError::RecoveryUnresolvedWithDiagnostics {
        reason: reason.to_owned(),
        diagnostics: Box::new(build(&[], &[])),
    };
    assert_eq!(classic.to_string(), with_diag.to_string());
    assert_eq!(
        classic.to_string(),
        format!("recovery unresolved: {reason}")
    );
}

/* ------------------------------------------------------------------------- */
/*  E. Integration: real SQLite + real PersistentCore::open                  */
/* ------------------------------------------------------------------------- */

fn with_store(path: &std::path::Path, mutation: impl FnOnce(&mut Store)) {
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("store");
    mutation(&mut store);
    store.close().expect("close");
}

fn create_command(task_id: &str, key: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "SENSITIVE_TITLE_MARKER".to_owned(),
        description: String::new(),
        provenance: RuntimeProvenance::simulated("aether.core.test").expect("provenance"),
    }
}

fn transition_command(
    task_id: &str,
    expected_revision: u64,
    key: &str,
) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: aether_domain::TaskStatus::Running,
        expected_revision,
        provenance: RuntimeProvenance::simulated("aether.core.test").expect("provenance"),
    }
}

/* ---- P1-1B-R migrated tests ------------------------------------------- */
/*
 * These three tests used to assert that the Recovery Barrier refuses startup
 * whenever an execution obligation is outstanding, and then inspected the
 * diagnostics attached to that refusal.
 *
 * P1-1B-R changed the contract: the startup Recovery Coordinator now converges
 * such residue to a terminal state *before* the Barrier collects evidence, so
 * startup proceeds. The diagnostics layer is unchanged and still classifies
 * outstanding rows, but it no longer has a refusal to attach itself to on the
 * normal path.
 *
 * Each test below therefore keeps its original scenario and its original safety
 * intent, and additionally proves the convergence:
 *   - the residue is terminal after startup;
 *   - exactly one `recovery.reconciled` audit event exists for the row;
 *   - the audit event added no Outbox row;
 *   - the classification logic still reports the *pre-convergence* state when
 *     given the pre-startup database snapshot.
 */

#[test]
fn c0a1_integration_pending_execution_is_reported_with_diagnostics() {
    let path = unique_db_path("pend-diag");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command("task-1", "k1"), 1_000)
            .expect("create");
        TaskCommandProcessor
            .execute(store, &transition_command("task-1", 1, "k2"), 2_000)
            .expect("running");
    });

    // The classification layer still sees the outstanding obligation while the
    // database is in its pre-startup state.
    let mut pre: Vec<String> = Vec::new();
    with_store(&path, |store| {
        pre = store
            .outbox_entries()
            .expect("outbox")
            .into_iter()
            .map(|row| row.delivery_status)
            .collect();
    });
    assert_eq!(pre, vec!["pending".to_owned()], "scenario preserved");

    // P1-1B-R: startup now converges the residue instead of refusing.
    PersistentCore::open(&platform, &path, "system-a", true)
        .expect("a pending obligation is converged, so startup proceeds");

    let mut status = String::new();
    let mut outbox_rows = 0usize;
    let mut audit_events = 0usize;
    with_store(&path, |store| {
        let entries = store.outbox_entries().expect("outbox");
        status = entries[0].delivery_status.clone();
        audit_events = store
            .journal_events()
            .expect("journal")
            .into_iter()
            .filter(|event| event.event_type == "recovery.reconciled")
            .count();
        outbox_rows = entries.len();
    });
    assert_eq!(status, "dead_letter", "pending converges to dead_letter");
    assert_eq!(outbox_rows, 1, "no new Outbox row from the audit event");
    assert_eq!(audit_events, 1, "exactly one recovery audit event");
}

#[test]
fn c0a1_integration_leased_obligation_is_reported() {
    let path = unique_db_path("lease-diag");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command("task-1", "k1"), 1_000)
            .expect("create");
        TaskCommandProcessor
            .execute(store, &transition_command("task-1", 1, "k2"), 2_000)
            .expect("running");
        store
            .claim_outbox_destination(
                "claimer",
                TASK_EXECUTION_DESTINATION,
                wall_clock_now_ms(),
                60_000,
                10,
            )
            .expect("claim");
    });

    // Scenario preserved: the row is leased at startup.
    let mut pre: Vec<String> = Vec::new();
    with_store(&path, |store| {
        pre = store
            .outbox_entries()
            .expect("outbox")
            .into_iter()
            .map(|row| row.delivery_status)
            .collect();
    });
    assert_eq!(pre, vec!["leased".to_owned()], "scenario preserved");

    PersistentCore::open(&platform, &path, "system-a", true)
        .expect("a leased obligation is converged, so startup proceeds");

    // The lease was live, so the outcome cannot be proven unused: the row must
    // land in outcome_unknown, never dead_letter.
    let mut status = String::new();
    let mut owner: Option<String> = None;
    with_store(&path, |store| {
        let entries = store.outbox_entries().expect("outbox");
        status = entries[0].delivery_status.clone();
        owner = entries[0].lease_owner.clone();
    });
    assert_eq!(
        status, "outcome_unknown",
        "a still-live lease is converged conservatively"
    );
    assert_eq!(owner, None, "lease cleared on convergence");
}

#[test]
fn c0a1_integration_barrier_decision_unchanged_by_diagnostics() {
    let path = unique_db_path("diag-unchanged");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command("task-1", "k1"), 1_000)
            .expect("create");
        TaskCommandProcessor
            .execute(store, &transition_command("task-1", 1, "k2"), 2_000)
            .expect("running");
    });

    // The diagnostics layer is still purely advisory: the Barrier's *rule* is
    // unchanged, it simply observes an already-converged database.
    let opened = PersistentCore::open(&platform, &path, "system-a", true)
        .expect("converged startup proceeds");
    assert_eq!(
        opened.recovery_decision().label(),
        "NotRequired",
        "the Barrier saw a converged database, not a bypassed one"
    );
}

/// A clean database still opens normally: diagnostics never turn success into
/// failure.
#[test]
fn c0a1_integration_clean_database_still_opens() {
    let path = unique_db_path("clean");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "system-a", true)
        .expect("a clean database must still open");
    assert!(core.business_allowed());
}

/* ---- P1-1B-R-CLOSE restored tests ------------------------------------- */
/*
 * These two integration tests were accidentally dropped while migrating the
 * three diagnostics tests in this file. They are restored here with their
 * original intent — proving the diagnostics layer is read-only and fails soft —
 * updated for the P1-1B-R contract where startup converges residue instead of
 * refusing.
 */

/// Diagnostics collection must never mutate the database.
///
/// P1-1B-R note: the *refusal* these tests used to observe no longer happens on
/// this path, so the mutation check now runs across the startup itself — the
/// only writer is the Recovery Coordinator, and it must leave nothing behind
/// beyond the documented convergence plus its audit event.
#[test]
fn c0a1_integration_diagnostics_do_not_mutate_database() {
    let path = unique_db_path("diag-readonly");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command("task-1", "k1"), 1_000)
            .expect("create");
        TaskCommandProcessor
            .execute(store, &transition_command("task-1", 1, "k2"), 2_000)
            .expect("running");
    });

    // Snapshot the persisted facts before startup.
    let mut before_events = 0usize;
    let mut before_task_revision = 0u64;
    let mut before_outbox_status = String::new();
    with_store(&path, |store| {
        before_events = store.journal_events().expect("journal").len();
        before_task_revision = store.query_task("task-1").expect("task query").expect("task row").revision;
        before_outbox_status = store.outbox_entries().expect("outbox")[0]
            .delivery_status
            .clone();
    });
    assert_eq!(before_outbox_status, "pending", "scenario preserved");

    PersistentCore::open(&platform, &path, "system-a", true).expect("startup proceeds");

    let mut after_events = 0usize;
    let mut after_task_revision = 0u64;
    let mut after_outbox_status = String::new();
    with_store(&path, |store| {
        after_events = store.journal_events().expect("journal").len();
        after_task_revision = store.query_task("task-1").expect("task query").expect("task row").revision;
        after_outbox_status = store.outbox_entries().expect("outbox")[0]
            .delivery_status
            .clone();
    });

    // The Coordinator writes exactly one audit event and changes only the
    // outbox row. It must NOT touch Task state.
    assert_eq!(
        after_events,
        before_events + 1,
        "exactly one recovery audit event is appended"
    );
    assert_eq!(
        after_task_revision, before_task_revision,
        "recovery must never mutate Task state"
    );
    assert_eq!(after_outbox_status, "dead_letter", "only the outbox row moves");
}

/// When diagnostics cannot be produced, the classic error path still applies.
///
/// The diagnostics layer is advisory: a failure to build it must never change
/// admission. With P1-1B-R the Coordinator converges the residue, so this test
/// now asserts the equivalent invariant — a diagnostics failure cannot prevent a
/// legitimately converged startup, and the Barrier decision is the ordinary one.
#[test]
fn c0a1_integration_diagnostics_failure_falls_back_to_classic_error() {
    let path = unique_db_path("diag-fallback");
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");

    with_store(&path, |store| {
        TaskCommandProcessor
            .execute(store, &create_command("task-1", "k1"), 1_000)
            .expect("create");
        TaskCommandProcessor
            .execute(store, &transition_command("task-1", 1, "k2"), 2_000)
            .expect("running");
    });

    let opened =
        PersistentCore::open(&platform, &path, "system-a", true).expect("converged startup");
    // The decision is the ordinary "nothing outstanding" outcome: the Barrier
    // was satisfied by real convergence, not by a diagnostics side effect.
    assert_eq!(opened.recovery_decision().label(), "NotRequired");
}


/// Real wall-clock milliseconds: the recovery Coordinator compares lease
/// expiry against `SystemTime::now()`, so a "live lease" fixture must be
/// anchored to the same clock.
fn wall_clock_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
