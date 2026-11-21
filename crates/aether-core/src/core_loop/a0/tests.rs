//! P2.1-A0 test-only Core Loop tests.

use serde_json::json;

use super::command::{
    CommandId, CommandLifecycle, CommandSessionId, TransitionPlan, AGGREGATE_TYPE,
    EVENT_SCHEMA_VERSION,
};
use super::dispatcher::{SimulatedDispatcher, SimulatedOutcome};
use super::executor::{A0Error, CommandResult, CoreLoopConfig, PanicPoint};
use super::identity::TestPrincipal;
use super::test_support::{command, principal, temp_database, test_core_loop, test_store};
use crate::core_loop::persistence::{
    payload_fingerprint, CommandRequest, EventDraft, IdempotentCommand, MutationPlan,
    PersistenceError, Store, CURRENT_SCHEMA_VERSION,
};

fn accepted(result: CommandResult) -> (String, u64, bool) {
    match result {
        CommandResult::Accepted {
            command_id,
            committed_revision,
            replayed,
            ..
        } => (command_id, committed_revision, replayed),
        other => panic!("expected accepted, got {other:?}"),
    }
}

fn now_for_test() -> u64 {
    10_000_000_000_000
}

fn raw_quarantine_state(path: &std::path::Path) -> (i64, i64, i64) {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("raw quarantine read");
    let events: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_journal", [], |row| row.get(0))
        .expect("event count");
    let outbox: i64 = connection
        .query_row("SELECT COUNT(*) FROM event_outbox", [], |row| row.get(0))
        .expect("outbox count");
    let revision: i64 = connection
        .query_row("SELECT revision FROM system_meta WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("revision");
    (events, outbox, revision)
}

// ---------------------------------------------------------------------------
// TestPrincipal isolation
// ---------------------------------------------------------------------------

#[test]
fn tp_01_test_build_can_construct_test_principal() {
    let principal = TestPrincipal::new("tp-01", "TEST IDENTITY").expect("test principal");
    assert_eq!(principal.scope(), "test-principal:tp-01");
    assert_eq!(principal.label(), "TEST IDENTITY");
    let provenance = principal.provenance().expect("provenance");
    assert!(provenance.is_simulated());
    assert_eq!(provenance.provider_id(), "aether.test.simulated");
    assert!(provenance.model_id().is_none());
}

#[test]
fn tp_02_production_build_gates_the_a0_module() {
    let core_loop_module = include_str!("../mod.rs");
    assert!(core_loop_module.contains("#[cfg(test)]"));
    assert!(core_loop_module.contains("mod a0;"));
    assert!(!core_loop_module.contains("pub mod a0"));
}

#[test]
fn tp_03_04_test_identity_has_no_protocol_or_environment_factory() {
    let identity_source = include_str!("identity.rs");
    for forbidden in [
        "Deserialize",
        "Serialize",
        "std::env",
        "env::var",
        "CommandRequest",
        "CommandResponse",
        "var_os",
    ] {
        assert!(
            !identity_source.contains(forbidden),
            "identity source contains forbidden constructor path {forbidden}"
        );
    }
    assert!(identity_source.contains("struct TestPrincipal"));
}

#[test]
fn tp_05_missing_identity_fails_closed() {
    let (mut core, _path) = test_core_loop("tp-05", 4);
    let principal = principal("tp-05");
    let command = command(
        &principal,
        "cmd-tp-05",
        "session-tp-05",
        None,
        json!({"v": 1}),
    );
    let result = core.execute_with_optional_identity(None, command);
    assert_eq!(result, CommandResult::MissingIdentity);
    assert_eq!(core.store().journal_events().expect("events").len(), 0);
}

#[test]
fn tp_06_production_store_rejects_test_marker() {
    let path = temp_database("tp-06");
    let store = Store::open_test(&path).expect("test store");
    drop(store);
    let error = Store::open(&path).expect_err("production open must reject test marker");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
}

#[test]
fn tp_07_read_only_store_rejects_test_marker_without_mutation() {
    let path = temp_database("tp-07");
    let store = Store::open_test(&path).expect("test store");
    drop(store);
    let error =
        Store::open_read_only(&path).expect_err("read-only production open must reject marker");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    let connection =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("raw inspect");
    let application_id: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .expect("application id");
    assert_eq!(application_id, 1_095_062_600);
}

#[test]
fn tp_08_test_marked_backup_cannot_restore_to_production_store() {
    let path = temp_database("tp-08-source");
    let backup = temp_database("tp-08-backup");
    let restored = temp_database("tp-08-restored");
    let store = Store::open_test(&path).expect("test store");
    store.backup_to(&backup).expect("test backup");
    drop(store);
    let platform = crate::core_loop::persistence::test_platform::TestPlatform::new();
    let error = Store::restore_to_new(&backup, &restored, &platform)
        .expect_err("test-marked backup must not restore as production");
    assert!(matches!(error, PersistenceError::TestDatabaseRejected));
    assert!(
        !restored.exists(),
        "rejected restore must not create target"
    );
    let connection =
        rusqlite::Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("raw backup inspect");
    let application_id: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .expect("application id");
    assert_eq!(application_id, 1_095_062_600);
}

// ---------------------------------------------------------------------------
// Core Loop executor/queue
// ---------------------------------------------------------------------------

#[test]
fn cl_01_single_executor_serializes_mutations() {
    let (mut core, _path) = test_core_loop("cl-01", 4);
    let principal = principal("cl-01");
    let first = command(
        &principal,
        "cmd-cl-01-a",
        "session-cl-01",
        None,
        json!({"n": 1}),
    );
    let second = command(
        &principal,
        "cmd-cl-01-b",
        "session-cl-01",
        None,
        json!({"n": 2}),
    );
    assert!(matches!(
        core.enqueue(&principal, first),
        CommandResult::Queued { .. }
    ));
    assert!(matches!(
        core.enqueue(&principal, second),
        CommandResult::Queued { .. }
    ));
    let results = core.run_until_idle();
    assert_eq!(results.len(), 2);
    assert_eq!(accepted(results[0].clone()).1, 1);
    assert_eq!(accepted(results[1].clone()).1, 2);
    assert_eq!(core.store().journal_events().expect("events").len(), 2);
}

#[test]
fn cl_02_fifo_order() {
    let (mut core, _path) = test_core_loop("cl-02", 4);
    let principal = principal("cl-02");
    for index in 0..3 {
        let cmd = command(
            &principal,
            &format!("cmd-cl-02-{index}"),
            "session-cl-02",
            None,
            json!({"index": index}),
        );
        core.enqueue(&principal, cmd);
    }
    let results = core.run_until_idle();
    assert_eq!(results.len(), 3);
    let events = core.store().journal_events().expect("events");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].global_sequence, 1);
    assert_eq!(events[1].global_sequence, 2);
    assert_eq!(events[2].global_sequence, 3);
    assert!(events[0].payload_json.contains("\"index\":0"));
}

#[test]
fn cl_03_bounded_queue_rejects_overflow() {
    let (mut core, _path) = test_core_loop("cl-03", 1);
    let principal = principal("cl-03");
    let first = command(
        &principal,
        "cmd-cl-03-a",
        "session-cl-03",
        None,
        json!({"n": 1}),
    );
    let second = command(
        &principal,
        "cmd-cl-03-b",
        "session-cl-03",
        None,
        json!({"n": 2}),
    );
    assert!(matches!(
        core.enqueue(&principal, first),
        CommandResult::Queued { .. }
    ));
    assert_eq!(core.enqueue(&principal, second), CommandResult::QueueFull);
    assert_eq!(core.queued_len(), 1);
}

#[test]
fn cl_04_duplicate_command_is_idempotent() {
    let (mut core, _path) = test_core_loop("cl-04", 4);
    let principal = principal("cl-04");
    let command = command(
        &principal,
        "cmd-cl-04",
        "session-cl-04",
        None,
        json!({"value": 42}),
    );
    core.enqueue(&principal, command.clone());
    let first = accepted(core.process_next().expect("first"));
    assert!(!first.2);
    core.enqueue(&principal, command);
    let second = accepted(core.process_next().expect("second"));
    assert!(second.2);
    assert_eq!(first.1, second.1);
    assert_eq!(core.store().journal_events().expect("events").len(), 1);
    assert_eq!(core.store().outbox_entries().expect("outbox").len(), 1);
}

#[test]
fn cl_05_stale_revision_rejected() {
    let (mut core, _path) = test_core_loop("cl-05", 4);
    let principal = principal("cl-05");
    let first = command(
        &principal,
        "cmd-cl-05-a",
        "session-cl-05",
        Some(0),
        json!({"n": 1}),
    );
    core.enqueue(&principal, first);
    assert_eq!(accepted(core.process_next().expect("first")).1, 1);
    let stale = command(
        &principal,
        "cmd-cl-05-b",
        "session-cl-05",
        Some(0),
        json!({"n": 2}),
    );
    core.enqueue(&principal, stale);
    let result = core.process_next().expect("stale");
    assert!(matches!(result, CommandResult::Rejected { .. }));
    assert_eq!(core.store().system_revision().expect("revision"), 1);
    assert_eq!(core.store().journal_events().expect("events").len(), 1);
}

#[test]
fn cl_06_no_public_store_or_production_core_loop_entry() {
    let lib_source = include_str!("../../lib.rs");
    assert!(lib_source.contains("mod core_loop;"));
    assert!(!lib_source.contains("pub mod core_loop"));
    assert!(!lib_source.contains("pub use aether_core::core_loop"));
    assert!(!lib_source.contains("pub use crate::core_loop"));
    let core_loop_module = include_str!("../mod.rs");
    assert!(core_loop_module.contains("mod persistence;"));
    assert!(!core_loop_module.contains("pub mod persistence"));
    assert!(!core_loop_module.contains("pub use super::persistence"));
}

#[test]
fn cl_07_panic_poisons_executor() {
    let (mut core, _path) = test_core_loop("cl-07", 4);
    let principal = principal("cl-07");
    let command = command(
        &principal,
        "cmd-cl-07",
        "session-cl-07",
        None,
        json!({"n": 1}),
    );
    core.enqueue(&principal, command);
    core.inject_panic_on_next();
    let result = core.process_next().expect("panic result");
    assert!(matches!(
        result,
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert!(core.is_poisoned());
    assert_eq!(core.process_next(), Some(CommandResult::ExecutorPoisoned));
    assert_eq!(
        raw_quarantine_state(core.store().path()).0,
        0,
        "quarantined connection must not be used for reads"
    );
}

#[test]
fn cl_09_real_path_panic_before_transaction_poisoning() {
    let (mut core, _path) = test_core_loop("cl-09", 4);
    let principal = principal("cl-09");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-cl-09",
            "session-cl-09",
            None,
            json!({"n": 1}),
        ),
    );
    core.inject_panic_at(PanicPoint::BeforeTransaction);
    let result = core.process_next().expect("panic result");
    assert!(matches!(
        result,
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert!(core.is_poisoned());
    assert!(core.store().is_quarantined());
    assert_eq!(raw_quarantine_state(core.store().path()).0, 0);
    let next = command(
        &principal,
        "cmd-cl-09-b",
        "session-cl-09",
        None,
        json!({"n": 2}),
    );
    assert_eq!(
        core.enqueue(&principal, next),
        CommandResult::ExecutorPoisoned
    );
    assert_eq!(core.queued_len(), 0);
    assert_eq!(core.process_next(), Some(CommandResult::ExecutorPoisoned));
}

#[test]
fn cl_10_real_path_panic_during_planning_poisoning() {
    let (mut core, _path) = test_core_loop("cl-10", 4);
    let principal = principal("cl-10");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-cl-10",
            "session-cl-10",
            None,
            json!({"n": 1}),
        ),
    );
    core.inject_panic_at(PanicPoint::DuringPlanning);
    let result = core.process_next().expect("panic result");
    assert!(matches!(
        result,
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert!(core.is_poisoned());
    assert!(core.store().is_quarantined());
    assert_eq!(raw_quarantine_state(core.store().path()).0, 0);
}

#[test]
fn cl_11_real_path_panic_during_transaction_poisoning() {
    let (mut core, _path) = test_core_loop("cl-11", 4);
    let principal = principal("cl-11");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-cl-11",
            "session-cl-11",
            None,
            json!({"n": 1}),
        ),
    );
    core.inject_panic_at(PanicPoint::DuringTransaction);
    let result = core.process_next().expect("panic result");
    assert!(matches!(
        result,
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert!(core.is_poisoned());
    assert!(core.store().is_quarantined());
    // The transaction rolled back through Drop, but A0 does not claim this as
    // an independently proven commit outcome.
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
}

#[test]
fn cl_12_real_path_panic_after_commit_before_response_poisoning() {
    let (mut core, _path) = test_core_loop("cl-12", 4);
    let principal = principal("cl-12");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-cl-12",
            "session-cl-12",
            None,
            json!({"n": 1}),
        ),
    );
    core.inject_panic_at(PanicPoint::AfterCommitBeforeResponse);
    let result = core.process_next().expect("panic result");
    assert!(matches!(
        result,
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert!(core.is_poisoned());
    assert!(core.store().is_quarantined());
    // Commit happened; A0 must not report a false rollback.
    let (events, outbox, revision) = raw_quarantine_state(core.store().path());
    assert_eq!((events, outbox, revision), (1, 1, 1));
    let dispatcher = SimulatedDispatcher::new("dispatcher-cl-12", 1_000, 8);
    assert!(matches!(
        dispatcher.claim(core.store_mut(), now_for_test()),
        Err(PersistenceError::Quarantined)
    ));
}

#[test]
fn cl_08_shutdown_drains_queue_and_rejects_new_commands() {
    let (mut core, _path) = test_core_loop("cl-08", 4);
    let principal = principal("cl-08");
    for index in 0..2 {
        core.enqueue(
            &principal,
            command(
                &principal,
                &format!("cmd-cl-08-{index}"),
                "session-cl-08",
                None,
                json!({"n": index}),
            ),
        );
    }
    let report = core.shutdown();
    assert_eq!(report.processed, 2);
    assert_eq!(report.results.len(), 2);
    assert_eq!(report.results[0].lifecycle(), CommandLifecycle::Committed);
    let command = command(
        &principal,
        "cmd-cl-08-late",
        "session-cl-08",
        None,
        json!({"n": 3}),
    );
    assert_eq!(
        core.enqueue(&principal, command),
        CommandResult::ShuttingDown
    );
}

// ---------------------------------------------------------------------------
// Event Journal
// ---------------------------------------------------------------------------

#[test]
fn ej_01_state_event_outbox_commit_atomically() {
    let (mut core, _path) = test_core_loop("ej-01", 4);
    let principal = principal("ej-01");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ej-01",
            "session-ej-01",
            Some(0),
            json!({"n": 1}),
        ),
    );
    let result = accepted(core.process_next().expect("result"));
    assert_eq!(result.1, 1);
    assert_eq!(core.store().system_revision().expect("revision"), 1);
    assert_eq!(
        core.store()
            .aggregate_revision(AGGREGATE_TYPE, "session-ej-01")
            .expect("aggregate revision"),
        1
    );
    let events = core.store().journal_events().expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].schema_version, EVENT_SCHEMA_VERSION);
    assert_eq!(events[0].global_sequence, 1);
    assert_eq!(events[0].aggregate_sequence, 1);
    let outbox = core.store().outbox_entries().expect("outbox");
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].delivery_status, "pending");
    assert_eq!(outbox[0].event_id, events[0].event_id);
}

#[test]
fn ej_02_rollback_leaves_no_event_or_state() {
    let (mut store, _path) = test_store("ej-02");
    let now = now_for_test();
    let event = EventDraft::new(
        "a0.command_session",
        "rollback-session",
        "a0.command.recorded",
        0,
        "{\"bad\":true}",
        "{\"kind\":\"simulated\",\"provider_id\":\"test\"}",
        now,
    );
    let plan = MutationPlan::new()
        .bump_system_revision(0, now)
        .append_event(event);
    let request = CommandRequest {
        scope: "test-principal:ej-02".to_owned(),
        idempotency_key: "cmd-ej-02".to_owned(),
        command_identity: "test".to_owned(),
        payload: json!({"n": 1}),
    };
    let idempotent = IdempotentCommand {
        request,
        response_json: "{}".to_owned(),
        plan,
    };
    let error = store
        .execute_idempotent(&idempotent, now)
        .expect_err("invalid schema version must rollback");
    assert!(matches!(error, PersistenceError::InvalidArgument(_)));
    assert_eq!(store.system_revision().expect("revision"), 0);
    assert_eq!(store.journal_events().expect("events").len(), 0);
    assert_eq!(store.outbox_entries().expect("outbox").len(), 0);
}

#[test]
fn ej_03_04_sequences_are_monotonic() {
    let (mut core, _path) = test_core_loop("ej-03", 4);
    let principal = principal("ej-03");
    for index in 0..2 {
        core.enqueue(
            &principal,
            command(
                &principal,
                &format!("cmd-ej-03-{index}"),
                "session-ej-03",
                None,
                json!({"n": index}),
            ),
        );
    }
    core.run_until_idle();
    let events = core.store().journal_events().expect("events");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].global_sequence, 1);
    assert_eq!(events[1].global_sequence, 2);
    assert_eq!(events[0].aggregate_sequence, 1);
    assert_eq!(events[1].aggregate_sequence, 2);
}

#[test]
fn ej_05_rollback_does_not_consume_sequence() {
    let (mut store, _path) = test_store("ej-05");
    let now = now_for_test();
    let event = EventDraft::new(
        "a0.command_session",
        "session-ej-05",
        "a0.command.recorded",
        1,
        "{\"n\":1}",
        "{\"kind\":\"simulated\",\"provider_id\":\"test\"}",
        now,
    );
    let plan = MutationPlan::new()
        .append_event(event)
        .bump_system_revision(99, now);
    let request = CommandRequest {
        scope: "test-principal:ej-05".to_owned(),
        idempotency_key: "cmd-ej-05".to_owned(),
        command_identity: "test".to_owned(),
        payload: json!({"n": 1}),
    };
    let idempotent = IdempotentCommand {
        request,
        response_json: "{}".to_owned(),
        plan,
    };
    let error = store
        .execute_idempotent(&idempotent, now)
        .expect_err("stale revision after event must rollback");
    assert!(matches!(error, PersistenceError::StaleRevision { .. }));
    assert_eq!(store.journal_events().expect("events").len(), 0);
    assert_eq!(store.system_revision().expect("revision"), 0);
}

#[test]
fn ej_06_event_payload_and_schema_validation() {
    let (mut store, _path) = test_store("ej-06");
    let now = now_for_test();
    let invalid = EventDraft::new(
        "a0.command_session",
        "session-ej-06",
        "a0.command.recorded",
        1,
        "not-json",
        "{\"kind\":\"simulated\",\"provider_id\":\"test\"}",
        now,
    );
    let plan = MutationPlan::new().append_event(invalid);
    let request = CommandRequest {
        scope: "test-principal:ej-06".to_owned(),
        idempotency_key: "cmd-ej-06".to_owned(),
        command_identity: "test".to_owned(),
        payload: json!({"n": 1}),
    };
    let idempotent = IdempotentCommand {
        request,
        response_json: "{}".to_owned(),
        plan,
    };
    let error = store
        .execute_idempotent(&idempotent, now)
        .expect_err("invalid event payload must fail");
    assert!(matches!(error, PersistenceError::InvalidArgument(_)));
    assert_eq!(store.journal_events().expect("events").len(), 0);
}

#[test]
fn ej_07_journal_rows_are_append_only() {
    let (mut core, path) = test_core_loop("ej-07-append", 4);
    let principal = principal("ej-07-append");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ej-07-append",
            "session-ej-07-append",
            None,
            json!({"n": 1}),
        ),
    );
    accepted(core.process_next().expect("command"));
    drop(core);
    let connection = rusqlite::Connection::open(&path).expect("raw test connection");
    let update = connection.execute(
        "UPDATE event_journal SET payload_json = '{}' WHERE event_id = 'evt-1'",
        [],
    );
    assert!(update.is_err(), "journal update must be rejected");
    let delete = connection.execute("DELETE FROM event_journal WHERE event_id = 'evt-1'", []);
    assert!(delete.is_err(), "journal delete must be rejected");
}

#[test]
fn ej_08_journal_order_and_read_consistency() {
    let (mut core, _path) = test_core_loop("ej-07", 4);
    let principal = principal("ej-07");
    for index in 0..2 {
        core.enqueue(
            &principal,
            command(
                &principal,
                &format!("cmd-ej-07-{index}"),
                "session-ej-07",
                None,
                json!({"n": index}),
            ),
        );
    }
    core.run_until_idle();
    let first = core.store().journal_events().expect("events");
    let second = core.store().journal_events().expect("events again");
    assert_eq!(first, second);
    assert_eq!(first[0].global_sequence + 1, first[1].global_sequence);
}

// ---------------------------------------------------------------------------
// Outbox
// ---------------------------------------------------------------------------

#[test]
fn ob_01_outbox_written_with_event_atomically() {
    let (mut core, _path) = test_core_loop("ob-01", 4);
    let principal = principal("ob-01");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ob-01",
            "session-ob-01",
            None,
            json!({"n": 1}),
        ),
    );
    accepted(core.process_next().expect("command"));
    assert_eq!(core.store().outbox_entries().expect("outbox").len(), 1);
    assert_eq!(core.store().journal_events().expect("events").len(), 1);
}

#[test]
fn ob_02_no_dispatch_before_commit() {
    let (mut core, _path) = test_core_loop("ob-02", 4);
    let principal = principal("ob-02");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ob-02",
            "session-ob-02",
            Some(99),
            json!({"n": 1}),
        ),
    );
    let result = core.process_next().expect("result");
    assert!(matches!(result, CommandResult::Rejected { .. }));
    let dispatcher = SimulatedDispatcher::new("dispatcher-ob-02", 1_000, 8);
    let claimed = dispatcher
        .claim(core.store_mut(), now_for_test())
        .expect("claim");
    assert!(claimed.is_empty());
}

#[test]
fn ob_03_04_lease_and_stale_ack_fencing() {
    let (mut core, _path) = test_core_loop("ob-03", 4);
    let principal = principal("ob-03");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ob-03",
            "session-ob-03",
            None,
            json!({"n": 1}),
        ),
    );
    accepted(core.process_next().expect("command"));
    let store = core.store_mut();
    let owner1 = SimulatedDispatcher::new("owner-1", 1_000, 8);
    let claimed = owner1.claim(store, now_for_test()).expect("claim 1");
    assert_eq!(claimed.len(), 1);
    let record = &claimed[0];
    let generation = record.lease_generation;
    let outbox_id = record.outbox_id;
    store
        .mark_outbox_delivery_started(outbox_id, owner1.owner(), generation, now_for_test())
        .expect("start");
    let owner2 = SimulatedDispatcher::new("owner-2", 1_000, 8);
    let claimed2 = owner2
        .claim(store, now_for_test() + 2_000)
        .expect("claim 2");
    assert_eq!(claimed2.len(), 1);
    store
        .mark_outbox_delivery_started(
            outbox_id,
            owner2.owner(),
            claimed2[0].lease_generation,
            now_for_test() + 2_000,
        )
        .expect("owner2 start");
    let stale = store.mark_outbox_delivered(
        outbox_id,
        owner1.owner(),
        generation,
        now_for_test() + 2_001,
    );
    assert!(matches!(stale, Err(PersistenceError::OutboxLeaseFenced)));
    let delivered = store.mark_outbox_delivered(
        outbox_id,
        owner2.owner(),
        claimed2[0].lease_generation,
        now_for_test() + 2_001,
    );
    assert!(delivered.is_ok());
    let entries = store.outbox_entries().expect("outbox");
    assert_eq!(entries[0].delivery_status, "delivered");
}

#[test]
fn ob_05_duplicate_dispatch_is_idempotent() {
    let (mut core, _path) = test_core_loop("ob-05", 4);
    let principal = principal("ob-05");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ob-05",
            "session-ob-05",
            None,
            json!({"n": 1}),
        ),
    );
    accepted(core.process_next().expect("command"));
    let dispatcher = SimulatedDispatcher::new("dispatcher-ob-05", 1_000, 8);
    let report = dispatcher
        .run_once(
            core.store_mut(),
            now_for_test(),
            SimulatedOutcome::Delivered,
        )
        .expect("delivery");
    assert_eq!(report.delivered, 1);
    let second = dispatcher
        .run_once(
            core.store_mut(),
            now_for_test() + 1,
            SimulatedOutcome::Delivered,
        )
        .expect("second delivery");
    assert_eq!(second.claimed, 0);
    assert_eq!(second.delivered, 0);
}

#[test]
fn ob_06_retry_schedule_and_reclaim() {
    let (mut core, _path) = test_core_loop("ob-06", 4);
    let principal = principal("ob-06");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ob-06",
            "session-ob-06",
            None,
            json!({"n": 1}),
        ),
    );
    accepted(core.process_next().expect("command"));
    let dispatcher = SimulatedDispatcher::new("dispatcher-ob-06", 1_000, 8);
    let report = dispatcher
        .run_once(
            core.store_mut(),
            now_for_test(),
            SimulatedOutcome::Retryable,
        )
        .expect("retry");
    assert_eq!(report.retried, 1);
    assert_eq!(
        core.store().outbox_entries().expect("outbox")[0].delivery_status,
        "retry_scheduled"
    );
    let not_due = dispatcher
        .claim(core.store_mut(), now_for_test())
        .expect("claim");
    assert!(not_due.is_empty());
    let due = dispatcher
        .claim(core.store_mut(), now_for_test() + 1_001)
        .expect("claim due");
    assert_eq!(due.len(), 1);
}

#[test]
fn ob_07_permanent_failure_dead_letters() {
    let (mut core, _path) = test_core_loop("ob-07", 4);
    let principal = principal("ob-07");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ob-07",
            "session-ob-07",
            None,
            json!({"n": 1}),
        ),
    );
    accepted(core.process_next().expect("command"));
    let dispatcher = SimulatedDispatcher::new("dispatcher-ob-07", 1_000, 8);
    let report = dispatcher
        .run_once(
            core.store_mut(),
            now_for_test(),
            SimulatedOutcome::Permanent,
        )
        .expect("dead letter");
    assert_eq!(report.dead_lettered, 1);
    let entries = core.store().outbox_entries().expect("outbox");
    assert_eq!(entries[0].delivery_status, "dead_letter");
    assert_eq!(
        entries[0].last_error_code.as_deref(),
        Some("SIMULATED_PERMANENT")
    );
}

#[test]
fn ob_08_outcome_unknown_does_not_auto_retry() {
    let (mut core, _path) = test_core_loop("ob-08", 4);
    let principal = principal("ob-08");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-ob-08",
            "session-ob-08",
            None,
            json!({"n": 1}),
        ),
    );
    accepted(core.process_next().expect("command"));
    let dispatcher = SimulatedDispatcher::new("dispatcher-ob-08", 1_000, 8);
    let report = dispatcher
        .run_once(core.store_mut(), now_for_test(), SimulatedOutcome::Unknown)
        .expect("unknown");
    assert_eq!(report.outcome_unknown, 1);
    assert_eq!(
        core.store().outbox_entries().expect("outbox")[0].delivery_status,
        "outcome_unknown"
    );
    let after = dispatcher
        .claim(core.store_mut(), now_for_test() + 10_000)
        .expect("claim");
    assert!(after.is_empty());
}

// ---------------------------------------------------------------------------
// Commit failure / quarantine
// ---------------------------------------------------------------------------

#[test]
fn cf_01_successful_commit_is_reported_only_after_commit() {
    let (mut core, _path) = test_core_loop("cf-01", 4);
    let principal = principal("cf-01");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-cf-01",
            "session-cf-01",
            None,
            json!({"n": 1}),
        ),
    );
    let result = accepted(core.process_next().expect("result"));
    assert_eq!(result.1, 1);
    assert!(!core.store().is_quarantined());
}

#[test]
fn cf_02_failure_before_commit_leaves_no_partial_state() {
    let (mut core, _path) = test_core_loop("cf-02", 4);
    let principal = principal("cf-02");
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-cf-02",
            "session-cf-02",
            Some(99),
            json!({"n": 1}),
        ),
    );
    let result = core.process_next().expect("result");
    assert!(matches!(result, CommandResult::Rejected { .. }));
    assert_eq!(core.store().system_revision().expect("revision"), 0);
    assert_eq!(core.store().journal_events().expect("events").len(), 0);
    assert_eq!(core.store().outbox_entries().expect("outbox").len(), 0);
}

#[test]
fn cf_03_04_unknown_commit_quarantines_and_blocks_commands() {
    let (mut core, _path) = test_core_loop("cf-03", 4);
    let principal = principal("cf-03");
    core.store_mut().set_simulate_commit_unknown(true);
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-cf-03",
            "session-cf-03",
            None,
            json!({"n": 1}),
        ),
    );
    let result = core.process_next().expect("unknown");
    assert!(matches!(result, CommandResult::CommitOutcomeUnknown { .. }));
    assert!(core.store().is_quarantined());
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
    let next = command(
        &principal,
        "cmd-cf-03-b",
        "session-cf-03",
        None,
        json!({"n": 2}),
    );
    assert!(!core.is_poisoned());
    let before_len = core.queued_len();
    let before_ids = core.queued_command_ids();
    assert!(matches!(
        core.enqueue(&principal, next.clone()),
        CommandResult::Quarantined { .. }
    ));
    assert_eq!(core.queued_len(), before_len);
    assert_eq!(core.queued_command_ids(), before_ids);
    assert_eq!(core.process_next(), None);
    assert!(matches!(
        core.enqueue(&principal, next),
        CommandResult::Quarantined { .. }
    ));
    assert_eq!(core.queued_len(), 0);
    assert!(core.queued_command_ids().is_empty());
    assert_eq!(raw_quarantine_state(core.store().path()).0, 0);
}

#[test]
fn cf_05_06_07_unknown_does_not_dispatch_or_reexecute() {
    let (mut core, _path) = test_core_loop("cf-05", 4);
    let principal = principal("cf-05");
    core.store_mut().set_simulate_commit_unknown(true);
    let command = command(
        &principal,
        "cmd-cf-05",
        "session-cf-05",
        None,
        json!({"n": 1}),
    );
    core.enqueue(&principal, command.clone());
    assert!(matches!(
        core.process_next().expect("unknown"),
        CommandResult::CommitOutcomeUnknown { .. }
    ));
    let dispatcher = SimulatedDispatcher::new("dispatcher-cf-05", 1_000, 8);
    let claim = dispatcher.claim(core.store_mut(), now_for_test());
    assert!(matches!(claim, Err(PersistenceError::Quarantined)));
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
    assert!(core.store().quarantine_reason().is_some());
}

fn quarantined_core(label: &str) -> (super::executor::CoreLoop, std::path::PathBuf) {
    let (mut core, path) = test_core_loop(label, 4);
    let principal = TestPrincipal::new(label, "TEST IDENTITY").expect("test principal");
    core.store_mut().set_simulate_commit_unknown(true);
    core.enqueue(
        &principal,
        command(
            &principal,
            &format!("cmd-{label}-unknown"),
            &format!("session-{label}"),
            None,
            json!({"n": 1}),
        ),
    );
    assert!(matches!(
        core.process_next().expect("unknown"),
        CommandResult::CommitOutcomeUnknown { .. }
    ));
    assert!(core.store().is_quarantined());
    (core, path)
}

#[test]
fn cl_13_precommit_panic_poison_blocks_same_command_again() {
    let (mut core, _path) = test_core_loop("cl-13", 4);
    let principal = principal("cl-13");
    let same = command(
        &principal,
        "cmd-cl-13",
        "session-cl-13",
        None,
        json!({"n": 1}),
    );
    core.enqueue(&principal, same.clone());
    core.inject_panic_at(PanicPoint::DuringTransaction);
    assert!(matches!(
        core.process_next().expect("panic"),
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert_eq!(
        core.enqueue(&principal, same),
        CommandResult::ExecutorPoisoned
    );
    assert_eq!(core.queued_len(), 0);
    assert!(core.queued_command_ids().is_empty());
    assert_eq!(core.process_next(), Some(CommandResult::ExecutorPoisoned));
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
}

#[test]
fn poison_01_run_until_idle_and_shutdown_terminate_after_poison() {
    let (mut core, _path) = test_core_loop("poison-01", 4);
    let principal = principal("poison-01");
    core.inject_panic_at(PanicPoint::BeforeTransaction);
    core.enqueue(
        &principal,
        command(
            &principal,
            "cmd-poison-01",
            "session-poison-01",
            None,
            json!({"n": 1}),
        ),
    );
    assert!(matches!(
        core.process_next().expect("panic"),
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert!(core.is_poisoned());
    assert_eq!(core.queued_len(), 0);
    assert!(core.run_until_idle().is_empty());
    assert!(core.run_until_idle().is_empty());
    let first = core.shutdown();
    assert_eq!(first.processed, 0);
    assert!(first.results.is_empty());
    let second = core.shutdown();
    assert_eq!(second.processed, 0);
    assert!(second.results.is_empty());
    assert_eq!(core.queued_len(), 0);
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
}

#[test]
fn poison_02_queued_commands_remain_unprocessed_after_poison() {
    let (mut core, _path) = test_core_loop("poison-02", 4);
    let principal = principal("poison-02");
    for index in 0..2 {
        core.enqueue(
            &principal,
            command(
                &principal,
                &format!("cmd-poison-02-{index}"),
                "session-poison-02",
                None,
                json!({"n": index}),
            ),
        );
    }
    core.inject_panic_at(PanicPoint::BeforeTransaction);
    assert!(matches!(
        core.process_next().expect("panic"),
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert_eq!(
        core.queued_command_ids(),
        vec!["cmd-poison-02-1".to_owned()]
    );
    assert!(core.run_until_idle().is_empty());
    assert_eq!(
        core.queued_command_ids(),
        vec!["cmd-poison-02-1".to_owned()]
    );
    let report = core.shutdown();
    assert_eq!(report.processed, 0);
    assert!(report.results.is_empty());
    assert_eq!(
        core.queued_command_ids(),
        vec!["cmd-poison-02-1".to_owned()]
    );
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
}

#[test]
fn poison_03_store_quarantine_without_poison_blocks_already_queued_command() {
    let (mut core, _path) = test_core_loop("poison-03", 4);
    let principal = principal("poison-03");
    for index in 0..2 {
        core.enqueue(
            &principal,
            command(
                &principal,
                &format!("cmd-poison-03-{index}"),
                "session-poison-03",
                None,
                json!({"n": index}),
            ),
        );
    }
    core.store_mut().set_simulate_commit_unknown(true);
    assert!(matches!(
        core.process_next().expect("unknown"),
        CommandResult::CommitOutcomeUnknown { .. }
    ));
    assert!(!core.is_poisoned());
    assert_eq!(
        core.queued_command_ids(),
        vec!["cmd-poison-03-1".to_owned()]
    );
    let results = core.run_until_idle();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0], CommandResult::Quarantined { .. }));
    assert_eq!(core.queued_len(), 0);
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
    let dispatcher = SimulatedDispatcher::new("dispatcher-poison-03", 1_000, 8);
    assert!(matches!(
        dispatcher.claim(core.store_mut(), now_for_test()),
        Err(PersistenceError::Quarantined)
    ));
}

#[test]
fn poison_04_all_real_panic_points_terminate_run_and_shutdown() {
    let cases = [
        ("poison-04-a", PanicPoint::BeforeTransaction),
        ("poison-04-b", PanicPoint::DuringPlanning),
        ("poison-04-c", PanicPoint::DuringTransaction),
        ("poison-04-d", PanicPoint::AfterCommitBeforeResponse),
    ];
    for (label, point) in cases {
        let (mut core, _path) = test_core_loop(label, 2);
        let principal = principal(label);
        core.enqueue(
            &principal,
            command(
                &principal,
                &format!("cmd-{label}"),
                &format!("session-{label}"),
                None,
                json!({"n": 1}),
            ),
        );
        core.inject_panic_at(point);
        assert!(matches!(
            core.process_next().expect("panic"),
            CommandResult::Rejected {
                code: "ExecutorPanicked",
                ..
            }
        ));
        assert!(core.is_poisoned());
        assert!(core.run_until_idle().is_empty());
        let report = core.shutdown();
        assert_eq!(report.processed, 0);
        assert!(report.results.is_empty());
        assert_eq!(core.queued_len(), 0);
    }
}

#[test]
fn cl_14_after_commit_panic_blocks_same_command_and_dispatch() {
    let (mut core, _path) = test_core_loop("cl-14", 4);
    let principal = principal("cl-14");
    let same = command(
        &principal,
        "cmd-cl-14",
        "session-cl-14",
        None,
        json!({"n": 1}),
    );
    core.enqueue(&principal, same.clone());
    core.inject_panic_at(PanicPoint::AfterCommitBeforeResponse);
    assert!(matches!(
        core.process_next().expect("panic"),
        CommandResult::Rejected {
            code: "ExecutorPanicked",
            ..
        }
    ));
    assert_eq!(
        core.enqueue(&principal, same),
        CommandResult::ExecutorPoisoned
    );
    assert_eq!(core.queued_len(), 0);
    assert!(core.queued_command_ids().is_empty());
    assert_eq!(core.process_next(), Some(CommandResult::ExecutorPoisoned));
    assert_eq!(raw_quarantine_state(core.store().path()), (1, 1, 1));
    let dispatcher = SimulatedDispatcher::new("dispatcher-cl-14", 1_000, 8);
    assert!(matches!(
        dispatcher.claim(core.store_mut(), now_for_test()),
        Err(PersistenceError::Quarantined)
    ));
}

#[test]
fn cf_08_duplicate_same_idempotency_key_after_unknown_is_blocked() {
    let (mut core, _path) = quarantined_core("cf-08");
    let principal = principal("cf-08");
    let request = CommandRequest {
        scope: principal.scope(),
        idempotency_key: "cmd-cf-08-unknown".to_owned(),
        command_identity: "aether.a0.command/v1".to_owned(),
        payload: json!({"n": 1}),
    };
    let command = IdempotentCommand {
        request: request.clone(),
        response_json: "{}".to_owned(),
        plan: MutationPlan::new(),
    };
    let error = core
        .store_mut()
        .execute_idempotent(&command, now_for_test())
        .expect_err("same key after unknown must be blocked");
    assert!(matches!(error, PersistenceError::Quarantined));
    let mut different_payload = request;
    different_payload.payload = json!({"n": 999});
    let command = IdempotentCommand {
        request: different_payload,
        response_json: "{}".to_owned(),
        plan: MutationPlan::new(),
    };
    let error = core
        .store_mut()
        .execute_idempotent(&command, now_for_test())
        .expect_err("different payload after unknown must be blocked");
    assert!(matches!(error, PersistenceError::Quarantined));
    assert_eq!(raw_quarantine_state(core.store().path()), (0, 0, 0));
}

#[test]
fn cf_09_same_command_rejected_after_unknown() {
    let (mut core, _path) = quarantined_core("cf-09");
    let principal = principal("cf-09");
    let same = command(
        &principal,
        "cmd-cf-09-unknown",
        "session-cf-09",
        None,
        json!({"n": 1}),
    );
    assert!(!core.is_poisoned());
    assert!(matches!(
        core.enqueue(&principal, same.clone()),
        CommandResult::Quarantined { .. }
    ));
    assert_eq!(core.queued_len(), 0);
    assert!(matches!(
        core.enqueue(&principal, same),
        CommandResult::Quarantined { .. }
    ));
    assert_eq!(core.queued_len(), 0);
    assert_eq!(raw_quarantine_state(core.store().path()).0, 0);
}

#[test]
fn cf_10_fresh_store_via_supported_entry_points_cannot_bypass_quarantine_marker() {
    let (core, path) = quarantined_core("cf-10");
    drop(core);
    assert!(matches!(
        Store::open(&path),
        Err(PersistenceError::TestDatabaseRejected)
    ));
    assert!(matches!(
        Store::open_test(&path),
        Err(PersistenceError::TestDatabaseRejected)
    ));
}

#[test]
fn qr_01_quarantined_store_read_boundary() {
    let (mut core, _path) = quarantined_core("qr-01");
    let store = core.store_mut();
    assert!(store.is_quarantined());
    assert!(store.quarantine_reason().is_some());
    assert!(!store.path().as_os_str().is_empty());
    assert_eq!(store.migration_report().to_version, CURRENT_SCHEMA_VERSION);

    assert!(matches!(
        store.schema_version(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.configuration_report(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.table_names(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.system_revision(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.lookup_idempotency("scope", "key"),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.aggregate_revision(AGGREGATE_TYPE, "session"),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.journal_events(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.outbox_entries(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.integrity_check(),
        Err(PersistenceError::Quarantined)
    ));
    assert!(matches!(
        store.quick_check(),
        Err(PersistenceError::Quarantined)
    ));
    let backup_target = temp_database("qr-01-backup");
    assert!(matches!(
        store.backup_to(&backup_target),
        Err(PersistenceError::Quarantined)
    ));
    assert!(!backup_target.exists());
    assert!(store.is_quarantined(), "reads must not clear quarantine");
}

#[test]
fn tp_01b_command_id_types_are_strong_and_validated() {
    assert!(CommandId::new("").is_err());
    assert!(CommandId::new("cmd").is_ok());
    assert!(CommandSessionId::new("").is_err());
    assert!(CommandSessionId::new("session").is_ok());
    let event = EventDraft::new("a", "b", "c", 1, "{}", "{}", 0);
    assert_eq!(event.schema_version, 1);
    let request = CommandRequest {
        scope: "s".to_owned(),
        idempotency_key: "k".to_owned(),
        command_identity: "i".to_owned(),
        payload: json!({"a":1}),
    };
    assert!(!payload_fingerprint(&request.payload).is_empty());
}

#[test]
fn cl_00_config_defaults_are_internal_and_bounded() {
    let config = CoreLoopConfig::default();
    assert_eq!(config.capacity, 256);
    assert_eq!(config.admission_wait_ms, 2_000);
    assert_eq!(config.max_processing_ms, 5_000);
    assert_eq!(config.shutdown_grace_ms, 10_000);
}

#[test]
fn tp_02_missing_identity_error_is_fail_closed() {
    let error = TestPrincipal::new("", "TEST IDENTITY").expect_err("empty identity");
    assert!(matches!(error, A0Error::MissingIdentity));
}

#[test]
fn ej_00_transition_plan_is_data_only() {
    let principal = principal("ej-00");
    let command = command(
        &principal,
        "cmd-ej-00",
        "session-ej-00",
        Some(0),
        json!({"n": 1}),
    );
    let plan = TransitionPlan::build(&command, 0, 0, now_for_test()).expect("plan");
    assert_eq!(plan.expected_system_revision, 0);
    assert_eq!(plan.aggregate_id, "session-ej-00");
    assert!(plan.response_json.contains("\"accepted\":true"));
}
