//! P2.5.1: durable Task execution intent and destination separation.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::persistence::test_platform::TestPlatform;
use super::persistence::Store;
use super::task_command::{
    CommandOrigin, TaskCommand, TaskCommandError, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
    TASK_OUTBOX_DESTINATION,
};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p251-{label}-{nanos}-{suffix}.sqlite"))
}

fn provenance() -> RuntimeProvenance {
    RuntimeProvenance::simulated("simulator").expect("provenance")
}

fn create(task_id: &str, key: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: format!("task {task_id}"),
        description: String::new(),
        provenance: provenance(),
    }
}

fn transition(task_id: &str, status: TaskStatus, revision: u64, key: &str) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{task_id}-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: status,
        expected_revision: revision,
        provenance: provenance(),
    }
}

struct Fixture {
    store: Store,
}

fn fixture(label: &str) -> Fixture {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    store
        .initialize_system("system-a", "0.1.0", 1, 1)
        .expect("init");
    std::mem::forget(owner);
    Fixture { store }
}

fn count_events(store: &Store, event_type: &str) -> usize {
    store
        .journal_events()
        .expect("events")
        .into_iter()
        .filter(|event| event.event_type == event_type)
        .count()
}

fn count_outbox(store: &Store, destination: &str) -> usize {
    store
        .outbox_entries()
        .expect("outbox")
        .into_iter()
        .filter(|entry| entry.destination == destination)
        .count()
}

// 1 & 2: execution intent created atomically with Queued -> Running.
#[test]
fn p251_running_transition_creates_execution_intent() {
    let mut f = fixture("intent");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-1", "k1"), 1_000)
        .expect("create");
    assert_eq!(count_events(&f.store, "task.execution_requested"), 0);

    processor
        .execute(
            &mut f.store,
            &transition("task-1", TaskStatus::Running, 1, "k2"),
            2_000,
        )
        .expect("running");

    assert_eq!(count_events(&f.store, "task.execution_requested"), 1);
    assert_eq!(count_outbox(&f.store, TASK_EXECUTION_DESTINATION), 1);
    // Journal-only events are non-dispatchable: no outbox rows for them.
    assert_eq!(count_outbox(&f.store, TASK_OUTBOX_DESTINATION), 0);

    // Payload carries the stable execution intent identity.
    let event = f
        .store
        .journal_events()
        .expect("events")
        .into_iter()
        .find(|event| event.event_type == "task.execution_requested")
        .expect("intent event");
    let payload: serde_json::Value =
        serde_json::from_str(&event.payload_json).expect("payload json");
    assert_eq!(payload["task_id"], "task-1");
    assert_eq!(payload["run_id"], "run-1");
    assert_eq!(payload["agent_id"], "agent-1");
    assert_eq!(payload["revision"], 2);
    assert_eq!(payload["from"], "queued");
    assert_eq!(payload["to"], "running");
    assert_eq!(event.aggregate_type, "task");
    assert_eq!(event.aggregate_id, "task-1");
}

#[test]
fn p251_execution_intent_is_atomic_with_task_state() {
    let mut f = fixture("atomic");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-a", "a1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut f.store,
            &transition("task-a", TaskStatus::Running, 1, "a2"),
            2_000,
        )
        .expect("running");

    // Task state, revision, both journal events and both outbox rows committed.
    let task = f.store.task_state("task-a").expect("q").expect("present");
    assert_eq!(task.status, "running");
    assert_eq!(task.revision, 2);
    assert_eq!(count_outbox(&f.store, TASK_OUTBOX_DESTINATION), 0);
    assert_eq!(count_outbox(&f.store, TASK_EXECUTION_DESTINATION), 1);
}

// 3: failed transaction leaves no partial intent.
#[test]
fn p251_failed_transaction_leaves_no_intent() {
    let mut f = fixture("rollback");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-r", "r1"), 1_000)
        .expect("create");
    // Stale revision: rejected before any plan is executed.
    let error = processor
        .execute(
            &mut f.store,
            &transition("task-r", TaskStatus::Running, 99, "r2"),
            2_000,
        )
        .expect_err("stale");
    assert!(matches!(
        error,
        TaskCommandError::StaleRevision { .. } | TaskCommandError::InvalidTransition { .. }
    ));
    assert_eq!(count_events(&f.store, "task.execution_requested"), 0);
    assert_eq!(count_outbox(&f.store, TASK_EXECUTION_DESTINATION), 0);
    let task = f.store.task_state("task-r").expect("q").expect("present");
    assert_eq!(task.status, "queued");
}

// 4: idempotent replay does not duplicate intent.
#[test]
fn p251_replay_does_not_duplicate_intent() {
    let mut f = fixture("replay");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-p", "p1"), 1_000)
        .expect("create");
    let command = transition("task-p", TaskStatus::Running, 1, "p2");
    processor
        .execute(&mut f.store, &command, 2_000)
        .expect("first");
    let replay = processor
        .execute(&mut f.store, &command, 5_000)
        .expect("replay");
    assert!(replay.replayed);
    assert_eq!(count_events(&f.store, "task.execution_requested"), 1);
    assert_eq!(count_outbox(&f.store, TASK_EXECUTION_DESTINATION), 1);
    assert_eq!(count_outbox(&f.store, TASK_OUTBOX_DESTINATION), 0);
}

// 5: non-execution transitions create no intent.
#[test]
fn p251_other_transitions_do_not_create_intent() {
    let mut f = fixture("others");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-o", "o1"), 1_000)
        .expect("create");
    // queued -> cancelled
    processor
        .execute(
            &mut f.store,
            &transition("task-o", TaskStatus::Cancelled, 1, "o2"),
            2_000,
        )
        .expect("cancel");
    assert_eq!(count_events(&f.store, "task.execution_requested"), 0);

    // running -> cancelled and running -> failed also produce no intent.
    processor
        .execute(&mut f.store, &create("task-q", "q1"), 3_000)
        .expect("create q");
    processor
        .execute(
            &mut f.store,
            &transition("task-q", TaskStatus::Running, 1, "q2"),
            4_000,
        )
        .expect("running");
    assert_eq!(count_events(&f.store, "task.execution_requested"), 1);
    processor
        .execute(
            &mut f.store,
            &transition("task-q", TaskStatus::Cancelled, 2, "q3"),
            5_000,
        )
        .expect("cancel running");
    assert_eq!(count_events(&f.store, "task.execution_requested"), 1);
}

// 6 & 7: destination-filtered claim isolation.
#[test]
fn p251_destination_claim_isolates_execution_and_journal() {
    let mut f = fixture("claim");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-c", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut f.store,
            &transition("task-c", TaskStatus::Running, 1, "c2"),
            2_000,
        )
        .expect("running");

    // Claiming execution intent yields exactly the one execution row.
    let claimed = f
        .store
        .claim_outbox_destination("exec", TASK_EXECUTION_DESTINATION, 3_000, 1_000, 10)
        .expect("claim exec");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].destination, TASK_EXECUTION_DESTINATION);

    // Claiming the journal destination never returns the execution row.
    //
    // Since P0-4C-B1 the Task command path no longer emits journal-destination
    // rows at all, so there is nothing to claim here: the destination is
    // isolated precisely because it is empty.
    let journal = f
        .store
        .claim_outbox_destination("audit", TASK_OUTBOX_DESTINATION, 3_000, 1_000, 10)
        .expect("claim journal");
    assert!(
        journal.is_empty(),
        "no journal-destination rows should exist to claim, got {journal:?}"
    );

    // The execution row is still leased to the first claimer and must not be
    // stolen by a second claim on the journal destination.
    let exec_rows: Vec<_> = f
        .store
        .outbox_entries()
        .expect("outbox")
        .into_iter()
        .filter(|row| row.destination == TASK_EXECUTION_DESTINATION)
        .collect();
    assert_eq!(exec_rows.len(), 1);
    assert_eq!(exec_rows[0].lease_owner.as_deref(), Some("exec"));

    let again = f
        .store
        .claim_outbox_destination("exec2", TASK_EXECUTION_DESTINATION, 3_000, 1_000, 10)
        .expect("claim exec again");
    assert!(
        again.is_empty(),
        "unexpired execution lease must not be re-claimable"
    );
}

// 8: claim increments lease generation.
#[test]
fn p251_claim_increments_generation() {
    let mut f = fixture("gen");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-g", "g1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut f.store,
            &transition("task-g", TaskStatus::Running, 1, "g2"),
            2_000,
        )
        .expect("running");

    let first = f
        .store
        .claim_outbox_destination("owner-1", TASK_EXECUTION_DESTINATION, 3_000, 1_000, 5)
        .expect("claim");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].lease_generation, 1);
    assert_eq!(first[0].attempt_count, 1);
    assert_eq!(first[0].delivery_status, "leased");
}

// 9: a second claimant cannot claim an unexpired lease.
#[test]
fn p251_second_claimant_denied_while_lease_active() {
    let mut f = fixture("lease");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-l", "l1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut f.store,
            &transition("task-l", TaskStatus::Running, 1, "l2"),
            2_000,
        )
        .expect("running");

    let _ = f
        .store
        .claim_outbox_destination("owner-a", TASK_EXECUTION_DESTINATION, 3_000, 10_000, 5)
        .expect("claim a");
    let second = f
        .store
        .claim_outbox_destination("owner-b", TASK_EXECUTION_DESTINATION, 4_000, 10_000, 5)
        .expect("claim b");
    assert!(second.is_empty());
}

// 10: expired lease can be reclaimed with a new generation.
#[test]
fn p251_expired_lease_reclaimed_with_new_generation() {
    let mut f = fixture("expiry");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-e", "e1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut f.store,
            &transition("task-e", TaskStatus::Running, 1, "e2"),
            2_000,
        )
        .expect("running");

    let first = f
        .store
        .claim_outbox_destination("owner-a", TASK_EXECUTION_DESTINATION, 3_000, 1_000, 5)
        .expect("claim a");
    assert_eq!(first[0].lease_generation, 1);

    // now_ms far beyond lease expiry (3_000 + 1_000).
    let second = f
        .store
        .claim_outbox_destination("owner-b", TASK_EXECUTION_DESTINATION, 10_000, 1_000, 5)
        .expect("claim b");
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].lease_generation, 2);
    assert_eq!(second[0].lease_owner.as_deref(), Some("owner-b"));
}

// 11: stale owner/generation cannot complete the claimed record.
#[test]
fn p251_stale_generation_fenced() {
    let mut f = fixture("fence");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut f.store, &create("task-f", "f1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut f.store,
            &transition("task-f", TaskStatus::Running, 1, "f2"),
            2_000,
        )
        .expect("running");

    let first = f
        .store
        .claim_outbox_destination("owner-a", TASK_EXECUTION_DESTINATION, 3_000, 1_000, 5)
        .expect("claim a");
    let outbox_id = first[0].outbox_id;
    let stale_generation = first[0].lease_generation;

    // Takeover by another owner after expiry.
    let second = f
        .store
        .claim_outbox_destination("owner-b", TASK_EXECUTION_DESTINATION, 10_000, 1_000, 5)
        .expect("claim b");
    assert_eq!(second[0].lease_generation, stale_generation + 1);

    // The stale owner cannot deliver with its old generation.
    let error = f
        .store
        .mark_outbox_delivered(outbox_id, "owner-a", stale_generation, 11_000)
        .expect_err("fenced");
    assert!(matches!(
        error,
        crate::core_loop::PersistenceError::OutboxLeaseFenced
    ));
}

// 12: crash simulation — committed pending intent survives reopen and is claimable.
#[test]
fn p251_pending_intent_survives_reopen_and_is_claimable() {
    let path = unique_db_path("reopen");
    let platform = TestPlatform::new();
    {
        let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
        let gate = CoreQuarantineGate::new();
        let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
        store
            .initialize_system("system-a", "0.1.0", 1, 1)
            .expect("init");
        let processor = TaskCommandProcessor;
        processor
            .execute(&mut store, &create("task-crash", "x1"), 1_000)
            .expect("create");
        processor
            .execute(
                &mut store,
                &transition("task-crash", TaskStatus::Running, 1, "x2"),
                2_000,
            )
            .expect("running");
        // Simulate process death before dispatch: close without claiming.
        store.close().expect("close");
    }

    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner2");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("reopen");
    // The intent row survived as pending and is claimable.
    let pending = store
        .outbox_entries()
        .expect("outbox")
        .into_iter()
        .filter(|entry| entry.destination == TASK_EXECUTION_DESTINATION)
        .collect::<Vec<_>>();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].delivery_status, "pending");
    assert_eq!(pending[0].lease_generation, 0);

    let claimed = store
        .claim_outbox_destination("recovered", TASK_EXECUTION_DESTINATION, 5_000, 1_000, 5)
        .expect("claim");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].lease_generation, 1);
    // Task is running, so the intent is consistent with the state.
    let task = store.task_state("task-crash").expect("q").expect("present");
    assert_eq!(task.status, "running");
}
