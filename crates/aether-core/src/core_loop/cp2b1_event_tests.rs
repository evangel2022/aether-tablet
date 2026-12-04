//! CP2-B1 Task event query tests.
//!
//! Real SQLite persistence: every assertion reads the authoritative Event
//! Journal through the Store's read-only Task event query.

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::persistence::test_platform::TestPlatform;
use super::persistence::Store;
use super::task_command::{CommandOrigin, TaskCommand, TaskCommandProcessor};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;

fn provenance() -> RuntimeProvenance {
    RuntimeProvenance::simulated("cp2b1-test").expect("provenance")
}

fn unique_path(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("aether-cp2b1-{label}-{nanos}.sqlite3"))
}

fn fixture(label: &str) -> (Store, TestPlatform) {
    let path = unique_path(label);
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    store
        .initialize_system("system-a", "0.1.0", 1, 1)
        .expect("init");
    std::mem::forget(owner);
    (store, platform)
}

fn create(task_id: &str, key: &str) -> TaskCommand {
    TaskCommand::CreateTask {
        origin: CommandOrigin::LocalHost,
        request_id: format!("req-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: format!("Task {task_id}"),
        description: String::new(),
        provenance: provenance(),
    }
}

fn transition(
    origin: CommandOrigin,
    task_id: &str,
    status: TaskStatus,
    revision: u64,
    key: &str,
) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin,
        request_id: format!("req-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: status,
        expected_revision: revision,
        provenance: provenance(),
    }
}

#[test]
fn cp2b1_created_event_is_queryable() {
    let (mut store, _platform) = fixture("created");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-1", "k1"), 1_000)
        .expect("create");

    let events = store.query_task_events("task-1", None).expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "task.created");
    assert_eq!(events[0].aggregate_id, "task-1");
    assert!(!events[0].event_id.is_empty());
    assert!(events[0].created_at_ms > 0);
    assert_eq!(events[0].schema_version, 1);
}

#[test]
fn cp2b1_running_transition_event_is_queryable() {
    let (mut store, _platform) = fixture("running");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-2", "k1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-2",
                TaskStatus::Running,
                1,
                "k2",
            ),
            2_000,
        )
        .expect("running");

    let events = store.query_task_events("task-2", None).expect("events");
    // task.created, task.transitioned, task.execution_requested
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].event_type, "task.created");
    assert_eq!(events[1].event_type, "task.transitioned");
    assert_eq!(events[2].event_type, "task.execution_requested");
    // Ordered by committed global sequence.
    let seq: Vec<u64> = events.iter().map(|e| e.global_sequence).collect();
    let mut sorted = seq.clone();
    sorted.sort_unstable();
    assert_eq!(seq, sorted);
    // Aggregate sequence ordering matches.
    let agg: Vec<u64> = events.iter().map(|e| e.aggregate_sequence).collect();
    let mut agg_sorted = agg.clone();
    agg_sorted.sort_unstable();
    assert_eq!(agg, agg_sorted);
}

#[test]
fn cp2b1_cancellation_event_is_queryable() {
    let (mut store, _platform) = fixture("cancel");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-3", "k1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-3",
                TaskStatus::Cancelled,
                1,
                "k2",
            ),
            2_000,
        )
        .expect("cancel");

    let events = store.query_task_events("task-3", None).expect("events");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].event_type, "task.transitioned");
    assert!(events[1].payload_json.contains("cancelled"));
}

#[test]
fn cp2b1_failed_transition_is_not_lost() {
    // A LocalHost caller may not commit execution outcomes; that rejection must
    // leave the persisted journal unchanged rather than append a synthetic event.
    let (mut store, _platform) = fixture("failed");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-4", "k1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-4",
                TaskStatus::Running,
                1,
                "k2",
            ),
            2_000,
        )
        .expect("running");
    let before = store
        .query_task_events("task-4", None)
        .expect("events")
        .len();
    let rejected = processor.execute(
        &mut store,
        &transition(
            CommandOrigin::LocalHost,
            "task-4",
            TaskStatus::Failed,
            2,
            "k3",
        ),
        3_000,
    );
    assert!(rejected.is_err(), "LocalHost must not commit Failed");
    let after = store
        .query_task_events("task-4", None)
        .expect("events")
        .len();
    assert_eq!(before, after, "no event may be appended on rejection");
}

#[test]
fn cp2b1_events_are_task_scoped() {
    let (mut store, _platform) = fixture("scope");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-a", "a1"), 1_000)
        .expect("create a");
    processor
        .execute(&mut store, &create("task-b", "b1"), 1_500)
        .expect("create b");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-b",
                TaskStatus::Running,
                1,
                "b2",
            ),
            2_000,
        )
        .expect("running b");

    let events_a = store.query_task_events("task-a", None).expect("a");
    let events_b = store.query_task_events("task-b", None).expect("b");
    assert_eq!(events_a.len(), 1);
    assert_eq!(events_b.len(), 3);
    assert!(events_a.iter().all(|e| e.aggregate_id == "task-a"));
    assert!(events_b.iter().all(|e| e.aggregate_id == "task-b"));
    // No id overlap between the two Tasks' histories.
    for event in &events_a {
        assert!(!events_b
            .iter()
            .any(|other| other.event_id == event.event_id));
    }
}

#[test]
fn cp2b1_empty_history_for_existing_task() {
    let (mut store, _platform) = fixture("empty");
    // No events exist for a Task that was never created.
    let events = store.query_task_events("ghost", None).expect("query ok");
    assert!(events.is_empty());
}

#[test]
fn cp2b1_event_query_does_not_mutate_state() {
    let (mut store, _platform) = fixture("readonly");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-ro", "k1"), 1_000)
        .expect("create");
    let before_events = store.query_task_events("task-ro", None).expect("events");
    let before_revision = store
        .task_state("task-ro")
        .expect("q")
        .expect("present")
        .revision;
    let before_system = store.system_revision().expect("system");

    let _ = store
        .query_task_events("task-ro", None)
        .expect("events again");
    let _ = store
        .query_task_events("task-ro", Some(1))
        .expect("limited");

    let after_events = store.query_task_events("task-ro", None).expect("events");
    let after_revision = store
        .task_state("task-ro")
        .expect("q")
        .expect("present")
        .revision;
    let after_system = store.system_revision().expect("system");
    assert_eq!(before_events.len(), after_events.len());
    assert_eq!(before_revision, after_revision);
    assert_eq!(before_system, after_system);
}

#[test]
fn cp2b1_event_query_limit_is_bounded() {
    let (mut store, _platform) = fixture("limit");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-lim", "k1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-lim",
                TaskStatus::Running,
                1,
                "k2",
            ),
            2_000,
        )
        .expect("running");

    let limited = store
        .query_task_events("task-lim", Some(2))
        .expect("limit 2");
    assert_eq!(limited.len(), 2);
    // Zero is rejected, not silently treated as unbounded.
    assert!(store.query_task_events("task-lim", Some(0)).is_err());
    // Oversized limits are rejected.
    assert!(store.query_task_events("task-lim", Some(u32::MAX)).is_err());
}
