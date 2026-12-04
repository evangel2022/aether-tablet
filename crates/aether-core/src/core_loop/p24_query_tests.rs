//! P2.4 Task query, Core Snapshot and runtime query tests (real SQLite).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::persistence::test_platform::TestPlatform;
use super::persistence::{TaskPageQuery, TaskStatusFilter};
use super::runtime_loop::{
    RuntimeHandle, RuntimeLoop, RuntimeRejection, RuntimeReport, RuntimeState,
};
use super::task_command::{CommandOrigin, TaskCommand, TaskCommandProcessor};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::core_loop::persistence::Store;
use crate::core_query::{QueryError, QueryRequest, QueryResponse};
use crate::persistent_core::PersistentCore;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p24-{label}-{nanos}-{suffix}.sqlite"))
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
    transition_with_origin(CommandOrigin::LocalHost, task_id, status, revision, key)
}

fn transition_with_origin(
    origin: CommandOrigin,
    task_id: &str,
    status: TaskStatus,
    revision: u64,
    key: &str,
) -> TaskCommand {
    TaskCommand::TransitionTask {
        origin,
        request_id: format!("req-{task_id}-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: status,
        expected_revision: revision,
        provenance: provenance(),
    }
}

/// Direct Store fixture with an initialized system and a live process owner.
fn store_fixture(label: &str) -> (Store, TestPlatform, std::path::PathBuf) {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    store
        .initialize_system("system-a", "0.1.0", 1, 1)
        .expect("init");
    std::mem::forget(owner);
    (store, platform, path)
}

fn admitted_core(label: &str) -> PersistentCore {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    PersistentCore::open(&platform, &path, "system-a", true).expect("core")
}

fn spawn_loop(core: PersistentCore) -> (RuntimeHandle, std::thread::JoinHandle<RuntimeReport>) {
    let runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    let join = std::thread::spawn(move || runtime.run_with_report());
    let start = std::time::Instant::now();
    while handle.status().state != RuntimeState::Running {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "runtime never reached Running"
        );
        std::thread::yield_now();
    }
    (handle, join)
}

// --- Task Query -------------------------------------------------------------

#[test]
fn p24_get_task_returns_full_state() {
    let (mut store, _platform, _path) = store_fixture("get");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-1", "k1"), 1_000)
        .expect("create");

    let item = store.query_task("task-1").expect("query").expect("found");
    assert_eq!(item.task_id, "task-1");
    assert_eq!(item.run_id, "run-1");
    assert_eq!(item.agent_id, "agent-1");
    assert_eq!(item.title, "task task-1");
    assert_eq!(item.status, "queued");
    assert!(item.provenance_json.contains("simulated"));
    assert_eq!(item.created_at_ms, 1_000);
    assert_eq!(item.updated_at_ms, 1_000);
    assert_eq!(item.revision, 1);
}

#[test]
fn p24_missing_task_is_none() {
    let (mut store, _platform, _path) = store_fixture("missing");
    assert!(store.query_task("nope").expect("query").is_none());
}

#[test]
fn p24_empty_database_returns_empty_page() {
    let (mut store, _platform, _path) = store_fixture("empty");
    let page = store
        .query_tasks(&TaskPageQuery {
            status: None,
            page_size: None,
            cursor: None,
        })
        .expect("query");
    assert!(page.items.is_empty());
    assert!(!page.has_more);
    assert!(page.next_cursor.is_none());
    assert_eq!(page.system_revision, 0);
}

#[test]
fn p24_status_filters_cover_every_status() {
    let (mut store, _platform, _path) = store_fixture("status");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("t-queued", "c1"), 1_000)
        .expect("create queued");
    processor
        .execute(&mut store, &create("t-running", "c2"), 2_000)
        .expect("create running");
    processor
        .execute(
            &mut store,
            &transition("t-running", TaskStatus::Running, 1, "t1"),
            2_500,
        )
        .expect("running");
    processor
        .execute(&mut store, &create("t-completed", "c3"), 3_000)
        .expect("create completed");
    processor
        .execute(
            &mut store,
            &transition("t-completed", TaskStatus::Running, 1, "t2"),
            3_100,
        )
        .expect("running2");
    processor
        .execute(
            &mut store,
            &transition_with_origin(
                CommandOrigin::ExecutionResult,
                "t-completed",
                TaskStatus::Completed,
                2,
                "t3",
            ),
            3_200,
        )
        .expect("completed");

    let cases = [
        (TaskStatusFilter::Queued, "t-queued"),
        (TaskStatusFilter::Running, "t-running"),
        (TaskStatusFilter::Completed, "t-completed"),
    ];
    for (filter, expected) in cases {
        let page = store
            .query_tasks(&TaskPageQuery {
                status: Some(filter),
                page_size: None,
                cursor: None,
            })
            .expect("query");
        assert_eq!(page.items.len(), 1, "{filter:?}");
        assert_eq!(page.items[0].task_id, expected);
    }
    // Statuses with no rows are empty pages, not errors.
    for filter in [
        TaskStatusFilter::Review,
        TaskStatusFilter::Cancelled,
        TaskStatusFilter::Failed,
    ] {
        let page = store
            .query_tasks(&TaskPageQuery {
                status: Some(filter),
                page_size: None,
                cursor: None,
            })
            .expect("query");
        assert!(page.items.is_empty(), "{filter:?}");
    }
}

#[test]
fn p24_invalid_page_size_rejected() {
    let (mut store, _platform, _path) = store_fixture("page-size");
    for size in [0u32, 201] {
        let error = store
            .query_tasks(&TaskPageQuery {
                status: None,
                page_size: Some(size),
                cursor: None,
            })
            .expect_err("invalid page size");
        assert!(matches!(
            error,
            crate::core_loop::PersistenceError::InvalidArgument(_)
        ));
    }
    // Maximum page size is accepted.
    let page = store
        .query_tasks(&TaskPageQuery {
            status: None,
            page_size: Some(200),
            cursor: None,
        })
        .expect("max page size");
    assert_eq!(page.page_size, 200);
}

#[test]
fn p24_malformed_cursor_rejected() {
    let (mut store, _platform, _path) = store_fixture("cursor");
    for cursor in ["", "abc", ":task", "notanumber:task", "123:"] {
        let error = store
            .query_tasks(&TaskPageQuery {
                status: None,
                page_size: None,
                cursor: Some(cursor.to_owned()),
            })
            .expect_err("malformed cursor");
        assert!(
            matches!(
                error,
                crate::core_loop::PersistenceError::InvalidArgument(_)
            ),
            "{cursor}: {error:?}"
        );
    }
}

#[test]
fn p24_stable_ordering_with_equal_timestamps() {
    let (mut store, _platform, _path) = store_fixture("ordering");
    let processor = TaskCommandProcessor;
    // Same created_at_ms for all: task_id breaks the tie deterministically.
    for (index, task_id) in ["task-c", "task-a", "task-b"].iter().enumerate() {
        processor
            .execute(&mut store, &create(task_id, &format!("k{index}")), 5_000)
            .expect("create");
    }
    let page = store
        .query_tasks(&TaskPageQuery {
            status: None,
            page_size: None,
            cursor: None,
        })
        .expect("query");
    let ids: Vec<_> = page
        .items
        .iter()
        .map(|item| item.task_id.as_str())
        .collect();
    assert_eq!(ids, ["task-a", "task-b", "task-c"]);
}

#[test]
fn p24_pagination_has_no_duplicates_or_omissions() {
    let (mut store, _platform, _path) = store_fixture("paging");
    let processor = TaskCommandProcessor;
    for index in 0..7 {
        processor
            .execute(
                &mut store,
                &create(&format!("task-{index}"), &format!("k{index}")),
                1_000 + index,
            )
            .expect("create");
    }
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .query_tasks(&TaskPageQuery {
                status: None,
                page_size: Some(3),
                cursor: cursor.clone(),
            })
            .expect("page");
        for item in &page.items {
            seen.push(item.task_id.clone());
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(seen.len(), 7);
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 7, "no duplicates");
    assert_eq!(seen, sorted, "stable ordering across pages");
}

// --- Snapshot ---------------------------------------------------------------

#[test]
fn p24_snapshot_matches_single_transaction_view() {
    let (mut store, _platform, _path) = store_fixture("snapshot");
    let processor = TaskCommandProcessor;
    for index in 0..3 {
        processor
            .execute(
                &mut store,
                &create(&format!("snap-{index}"), &format!("s{index}")),
                1_000 + index,
            )
            .expect("create");
    }
    // Advance one Task so its aggregate revision differs from the others.
    processor
        .execute(
            &mut store,
            &transition("snap-0", TaskStatus::Running, 1, "t1"),
            2_000,
        )
        .expect("transition");

    let snapshot = store.query_snapshot(None).expect("snapshot");
    assert_eq!(snapshot.total, Some(3));
    assert_eq!(snapshot.items.len(), 3);
    assert_eq!(
        snapshot.system_revision, 0,
        "no system revision bump on commits"
    );

    // Aggregate revisions are those of the same view.
    for item in &snapshot.items {
        let expected = store
            .query_task(&item.task_id)
            .expect("query")
            .expect("present")
            .revision;
        assert_eq!(item.revision, expected);
    }
    let snap0 = snapshot
        .items
        .iter()
        .find(|item| item.task_id == "snap-0")
        .expect("snap-0");
    assert_eq!(snap0.revision, 2);
    assert_eq!(snap0.status, "running");
}

#[test]
fn p24_snapshot_empty_core() {
    let (mut store, _platform, _path) = store_fixture("snapshot-empty");
    let snapshot = store.query_snapshot(None).expect("snapshot");
    assert_eq!(snapshot.total, Some(0));
    assert!(snapshot.items.is_empty());
    assert!(!snapshot.has_more);
}

#[test]
fn p24_query_is_read_only() {
    let (mut store, _platform, _path) = store_fixture("readonly");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("ro-1", "r1"), 1_000)
        .expect("create");
    let before_events = store.journal_events().expect("events").len();
    let before_outbox = store.outbox_entries().expect("outbox").len();
    let before_idem = store.lookup_idempotency("aether.task", "r1").expect("idem");
    let before_system = store.system_revision().expect("rev");
    let before_task = store.query_task("ro-1").expect("q").expect("present");

    let _ = store.query_task("ro-1").expect("q");
    let _ = store
        .query_tasks(&TaskPageQuery {
            status: None,
            page_size: None,
            cursor: None,
        })
        .expect("q");
    let _ = store.query_snapshot(None).expect("q");

    assert_eq!(store.journal_events().expect("events").len(), before_events);
    assert_eq!(store.outbox_entries().expect("outbox").len(), before_outbox);
    assert_eq!(
        store.lookup_idempotency("aether.task", "r1").expect("idem"),
        before_idem
    );
    assert_eq!(store.system_revision().expect("rev"), before_system);
    let after_task = store.query_task("ro-1").expect("q").expect("present");
    assert_eq!(after_task.status, before_task.status);
    assert_eq!(after_task.updated_at_ms, before_task.updated_at_ms);
    assert_eq!(after_task.revision, before_task.revision);
}

// --- Runtime ----------------------------------------------------------------

#[test]
fn p24_runtime_queries_through_handle() {
    let (handle, join) = spawn_loop(admitted_core("rt-query"));
    assert!(matches!(
        handle
            .submit_task(create("rt-1", "k1"), StdDuration::from_secs(10))
            .expect("submit"),
        super::runtime_loop::TaskSubmitOutcome::Committed(_)
    ));

    // GetTask
    match handle
        .submit_query(
            QueryRequest::Task {
                task_id: "rt-1".to_owned(),
            },
            StdDuration::from_secs(10),
        )
        .expect("admitted")
        .unwrap_observed()
    {
        QueryResponse::Task(item) => {
            assert_eq!(item.task_id, "rt-1");
            assert_eq!(item.revision, 1);
        }
        other => panic!("{other:?}"),
    }

    // ListTasks
    match handle
        .submit_query(
            QueryRequest::Tasks {
                query: TaskPageQuery {
                    status: None,
                    page_size: None,
                    cursor: None,
                },
            },
            StdDuration::from_secs(10),
        )
        .expect("admitted")
        .unwrap_observed()
    {
        QueryResponse::Tasks(page) => assert_eq!(page.items.len(), 1),
        other => panic!("{other:?}"),
    }

    // GetCoreSnapshot
    match handle
        .submit_query(
            QueryRequest::Snapshot { page_size: None },
            StdDuration::from_secs(10),
        )
        .expect("admitted")
        .unwrap_observed()
    {
        QueryResponse::Snapshot(snapshot) => {
            assert_eq!(snapshot.total, Some(1));
            assert_eq!(snapshot.items.len(), 1);
        }
        other => panic!("{other:?}"),
    }

    // Query does not change RuntimeState.
    assert_eq!(handle.status().state, RuntimeState::Running);

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);
}

#[test]
fn p24_read_after_write_ordering() {
    let (handle, join) = spawn_loop(admitted_core("rt-order"));
    for index in 0..3 {
        handle
            .submit_task(
                create(&format!("ord-{index}"), &format!("o{index}")),
                StdDuration::from_secs(10),
            )
            .expect("submit");
        // The query is admitted after the mutation; FIFO guarantees it observes it.
        match handle
            .submit_query(
                QueryRequest::Snapshot { page_size: None },
                StdDuration::from_secs(10),
            )
            .expect("admitted")
            .unwrap_observed()
        {
            QueryResponse::Snapshot(snapshot) => {
                assert_eq!(snapshot.total, Some(index + 1));
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(handle.request_shutdown("done").is_ok());
    let _ = join.join();
}

#[test]
fn p24_query_after_shutdown_rejected() {
    let (handle, join) = spawn_loop(admitted_core("rt-shutdown"));
    assert!(handle.request_shutdown("stop").is_ok());
    assert_eq!(
        handle.submit_query(
            QueryRequest::Task {
                task_id: "x".to_owned()
            },
            StdDuration::from_secs(1)
        ),
        Err(RuntimeRejection::ShuttingDown)
    );
    let _ = join.join();
}

#[test]
fn p24_query_not_found_is_typed() {
    let (handle, join) = spawn_loop(admitted_core("rt-notfound"));
    let result = handle
        .submit_query(
            QueryRequest::Task {
                task_id: "missing".to_owned(),
            },
            StdDuration::from_secs(10),
        )
        .expect("admitted")
        .unwrap_rejected();
    assert!(
        matches!(result, QueryError::TaskNotFound { .. }),
        "{result:?}"
    );
    assert!(handle.request_shutdown("done").is_ok());
    let _ = join.join();
}

#[test]
fn p24_invalid_query_through_runtime_is_typed() {
    let (handle, join) = spawn_loop(admitted_core("rt-invalid"));
    let result = handle
        .submit_query(
            QueryRequest::Tasks {
                query: TaskPageQuery {
                    status: None,
                    page_size: Some(0),
                    cursor: None,
                },
            },
            StdDuration::from_secs(10),
        )
        .expect("admitted")
        .unwrap_rejected();
    assert!(matches!(result, QueryError::InvalidQuery(_)), "{result:?}");
    assert_eq!(handle.status().state, RuntimeState::Running);
    assert!(handle.request_shutdown("done").is_ok());
    let _ = join.join();
}

#[test]
fn p24_query_after_rejected_mutation_observes_unchanged_state() {
    let (handle, join) = spawn_loop(admitted_core("rt-reject"));
    handle
        .submit_task(create("rj-1", "r1"), StdDuration::from_secs(10))
        .expect("create");
    // Invalid transition: rejected, no mutation.
    let rejected = handle
        .submit_task(
            transition("rj-1", TaskStatus::Review, 1, "bad"),
            StdDuration::from_secs(10),
        )
        .expect("submit");
    assert!(matches!(
        rejected,
        super::runtime_loop::TaskSubmitOutcome::Rejected(_)
    ));
    match handle
        .submit_query(
            QueryRequest::Task {
                task_id: "rj-1".to_owned(),
            },
            StdDuration::from_secs(10),
        )
        .expect("admitted")
        .unwrap_observed()
    {
        QueryResponse::Task(item) => {
            assert_eq!(item.status, "queued");
            assert_eq!(item.revision, 1);
        }
        other => panic!("{other:?}"),
    }
    assert!(handle.request_shutdown("done").is_ok());
    let _ = join.join();
}
