//! CP2-B1 proof that an external crate can consume the public Core Application
//! API without naming any internal Core Loop, Runtime or Persistence type.
//!
//! Everything in this file is compiled as part of `aether-host`, an external
//! crate. If any internal type leaked into the public facade, this file would
//! fail to compile.

#![cfg(windows)]

use std::sync::mpsc;
use std::time::{Duration, Instant};

use aether_core::host_api::{
    CommandOutcome, CoreApiError, CoreTaskApi, TaskCreateRequest, TaskEventDetail, TaskListQuery,
    TaskStatusView,
};
use aether_core::persistent_core::{start_application_runtime, PersistentCore};
use aether_platform_windows::WindowsPlatform;

fn unique_path(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("aether-b1-{label}-{nanos}.sqlite3"))
}

fn admitted_core(label: &str) -> (PersistentCore, std::path::PathBuf) {
    let path = unique_path(label);
    let platform = WindowsPlatform::new();
    PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
    (core, path)
}

fn create(api: &CoreTaskApi, task_id: &str, key: &str) -> CommandOutcome {
    api.create_task(TaskCreateRequest {
        task_id: task_id.to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: format!("Title {task_id}"),
        description: String::new(),
        idempotency_key: key.to_owned(),
        request_id: format!("req-{key}"),
    })
    .expect("create_task call")
}

/// One end-to-end scenario through the public facade only.
#[test]
fn cp2b1_external_crate_uses_the_public_application_api() {
    let (core, path) = admitted_core("api");
    let runtime = start_application_runtime(core);
    let api = runtime.api();

    let (tx, rx) = mpsc::channel();
    let shutdown_api = api.clone();
    let runner = std::thread::spawn(move || {
        let report = runtime.run();
        let _ = tx.send(report);
    });

    // 1. Wait for the runtime to accept business commands.
    let started = Instant::now();
    while !api.is_available() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "runtime never became available"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // 2. Create through the facade.
    let CommandOutcome::Committed { task, replayed } = create(&api, "task-api-1", "key-1") else {
        panic!("create did not commit");
    };
    assert!(!replayed);
    assert_eq!(task.task_id, "task-api-1");
    assert_eq!(task.status, Some(TaskStatusView::Queued));
    assert_eq!(task.status_wire, "queued");
    assert_eq!(task.revision, 1);

    // 3. Read it back through the authoritative query path.
    let fetched = api.get_task("task-api-1").expect("get_task");
    assert_eq!(fetched.status, Some(TaskStatusView::Queued));
    assert_eq!(fetched.revision, 1);

    // 4. List.
    let page = api
        .list_tasks(TaskListQuery {
            status: None,
            limit: Some(50),
            cursor: None,
        })
        .expect("list_tasks");
    assert_eq!(page.items.len(), 1);

    // 5. Start through the Core transition path.
    let CommandOutcome::Committed { task, .. } = api
        .start_task("task-api-1", 1, "start-key", "start-req")
        .expect("start_task")
    else {
        panic!("start did not commit");
    };
    assert_eq!(task.status, Some(TaskStatusView::Running));
    assert_eq!(task.revision, 2);

    // 6. Event history reads persisted journal records, task-scoped and ordered.
    let history = api.get_task_events("task-api-1", None).expect("events");
    assert_eq!(history.task_id, "task-api-1");
    assert!(
        history.events.len() >= 2,
        "expected at least two events, got {}",
        history.events.len()
    );
    assert!(history
        .events
        .iter()
        .any(|e| matches!(e.detail, TaskEventDetail::Created { .. })));
    assert!(history
        .events
        .iter()
        .any(|e| matches!(e.detail, TaskEventDetail::Transitioned { .. })));
    let sequences: Vec<u64> = history.events.iter().map(|e| e.global_sequence).collect();
    let mut sorted = sequences.clone();
    sorted.sort_unstable();
    assert_eq!(
        sequences, sorted,
        "events must be ordered by global sequence"
    );

    // 7. A second task's events never leak into the first task's history.
    //
    // P1-1G-R2: this used to assert `history_1.events.len() == history.events
    // .len()`, i.e. "task-api-1's event count does not change". That only held
    // while a queued Task never advanced on its own. The production runtime now
    // executes on the worker thread, so `task-api-1` is scheduled, run and
    // completed in the background and legitimately gains events.
    //
    // The intent of the check is *isolation*, not a stable count, so assert
    // isolation directly:
    //   * the page still describes task-api-1 (not the other task);
    //   * no event from task-api-2 appears in it (disjoint event ids, and every
    //     event still belongs to task-api-1's own contiguous aggregate stream);
    //   * the read for task-api-2 describes task-api-2 only.
    let _ = create(&api, "task-api-2", "key-2");
    let history_1 = api.get_task_events("task-api-1", None).expect("events 1");
    let history_2 = api.get_task_events("task-api-2", None).expect("events 2");

    assert_eq!(
        history_1.task_id, "task-api-1",
        "the first page must describe task-api-1"
    );
    assert_eq!(history_2.task_id, "task-api-2");

    assert!(
        !history_1.events.is_empty(),
        "task-api-1 must still have its own events"
    );

    // No event id is shared between the two tasks' histories.
    let ids_1: std::collections::HashSet<&str> = history_1
        .events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();
    assert!(
        history_2
            .events
            .iter()
            .all(|event| !ids_1.contains(event.event_id.as_str())),
        "task-api-2 events must not leak into task-api-1's history"
    );

    // Every event in task-api-1's page belongs to task-api-1's own aggregate
    // stream: per-task sequences start at 1 and stay contiguous.
    let mut expected_sequence = 1_u64;
    for event in &history_1.events {
        assert_eq!(
            event.aggregate_sequence, expected_sequence,
            "task-api-1 history must be one contiguous per-task aggregate stream"
        );
        expected_sequence += 1;
    }

    // 8. Revision conflicts are distinguishable while the Task is still queued.
    match api
        .start_task("task-api-2", 99, "stale-key", "stale-req")
        .expect("stale call")
    {
        CommandOutcome::Rejected(rejection) => {
            assert!(
                format!("{rejection:?}").contains("RevisionConflict"),
                "expected a revision conflict, got {rejection:?}"
            );
        }
        other => panic!("expected a rejection, got {other:?}"),
    }

    // 9. Cancel through the Core transition path.
    let CommandOutcome::Committed {
        task: cancelled, ..
    } = api
        .cancel_task("task-api-2", 1, "cancel-key", "cancel-req")
        .expect("cancel_task")
    else {
        panic!("cancel did not commit");
    };
    assert_eq!(cancelled.status, Some(TaskStatusView::Cancelled));

    // 9. Missing tasks are distinguishable from empty histories.
    assert!(matches!(
        api.get_task("nope").expect_err("missing"),
        CoreApiError::TaskNotFound { .. }
    ));
    assert!(matches!(
        api.get_task_events("nope", None)
            .expect_err("missing events"),
        CoreApiError::TaskNotFound { .. }
    ));

    // 11. Idempotent replay of an identical command.
    let CommandOutcome::Committed { replayed, .. } = create(&api, "task-api-1", "key-1") else {
        panic!("replay did not return committed");
    };
    assert!(replayed, "identical key + payload must replay");

    // 12. Invalid transitions are rejected.
    match api
        .start_task("task-api-2", 2, "after-cancel", "after-cancel-req")
        .expect("invalid call")
    {
        CommandOutcome::Rejected(rejection) => {
            assert!(format!("{rejection:?}").contains("InvalidTransition"));
        }
        other => panic!("expected a rejection, got {other:?}"),
    }

    // 13. Controlled shutdown through the owner.
    let shutdown = || shutdown_api.request_shutdown("test_complete");
    api_release(runner, rx, &path, &shutdown);
}

fn api_release(
    runner: std::thread::JoinHandle<()>,
    rx: mpsc::Receiver<aether_core::app_runtime::RuntimeReportView>,
    path: &std::path::Path,
    shutdown: &dyn Fn() -> bool,
) {
    // Controlled shutdown closes admission and drains through the existing path.
    assert!(shutdown(), "shutdown request rejected");
    let report = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("runtime report");
    runner.join().expect("runtime thread");
    assert!(
        report.accepted >= 5,
        "expected accepted commands, got {}",
        report.accepted
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn cp2b1_public_surface_is_the_only_application_boundary() {
    let lib = include_str!("../../aether-core/src/lib.rs");
    assert!(!lib.contains("pub mod core_loop"));
    assert!(!lib.contains("pub mod persistence"));
    assert!(!lib.contains("pub mod core_query"));
    assert!(lib.contains("pub mod host_api"));
    assert!(lib.contains("pub mod app_runtime"));
}

#[test]
fn cp2b1_shutdown_rejects_new_business_commands() {
    let (core, path) = admitted_core("shutdown");
    let runtime = start_application_runtime(core);
    let api = runtime.api();
    let (tx, rx) = mpsc::channel();
    let shutdown_api = api.clone();
    let runner = std::thread::spawn(move || {
        let report = runtime.run();
        let _ = tx.send(report);
    });

    let started = Instant::now();
    while !api.is_available() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "never available"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = create(&api, "task-shutdown", "shutdown-key");

    // Controlled shutdown: new business commands must then be refused.
    assert!(shutdown_api.request_shutdown("test_complete"));
    let report = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("runtime report");
    runner.join().expect("runtime thread");
    assert!(report.accepted >= 1, "expected the create to be accepted");

    let refused = api.create_task(TaskCreateRequest {
        task_id: "task-after-shutdown".to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "Refused".to_owned(),
        description: String::new(),
        idempotency_key: "after-key".to_owned(),
        request_id: "after-req".to_owned(),
    });
    assert!(
        matches!(refused, Err(CoreApiError::RuntimeUnavailable(_))),
        "expected RuntimeUnavailable after shutdown, got {refused:?}"
    );
    let _ = std::fs::remove_file(path);
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12: the Task description crosses the host API boundary             */
/* -------------------------------------------------------------------------- */
//
// The description must be *accepted* by the facade and *persisted*. It is read
// back from the store directly rather than through `TaskView`: the view is the
// wire contract for the UI, and widening it is a separate decision from making
// the executor able to see the description. Widening it here would change an API
// shape nothing in this phase needs.

fn create_with_description(
    api: &CoreTaskApi,
    task_id: &str,
    key: &str,
    description: &str,
) -> CommandOutcome {
    api.create_task(TaskCreateRequest {
        task_id: task_id.to_owned(),
        run_id: format!("run-{task_id}"),
        agent_id: "agent-1".to_owned(),
        title: format!("Title {task_id}"),
        description: description.to_owned(),
        idempotency_key: key.to_owned(),
        request_id: format!("req-{key}"),
    })
    .expect("create_task call")
}

#[test]
fn cp2b1_a_description_is_persisted_for_a_created_task() {
    let (core, path) = admitted_core("description");
    let runtime = start_application_runtime(core);
    let api = runtime.api();

    let (tx, rx) = mpsc::channel();
    let shutdown_api = api.clone();
    let runner = std::thread::spawn(move || {
        let report = runtime.run();
        let _ = tx.send(report);
    });

    let started = Instant::now();
    while !api.is_available() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "runtime never became available"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let body = "Explain the three checks for the local agent chain.";
    create_with_description(&api, "task-desc", "key-desc", body);

    assert!(shutdown_api.request_shutdown("test finished"));
    let _ = rx.recv_timeout(Duration::from_secs(20));
    runner.join().expect("runtime thread");

    // Read the row after the runtime has closed, so no write is in flight.
    let connection = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("read-only connection");
    let (title, description): (String, String) = connection
        .query_row(
            "SELECT title, description FROM task_state WHERE task_id = ?1",
            ["task-desc"],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the created Task row");
    assert_eq!(title, "Title task-desc");
    assert_eq!(
        description, body,
        "the description must be persisted, not dropped at the facade"
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12 phase 3: the description reads back through the API             */
/* -------------------------------------------------------------------------- */

#[test]
fn cp2b1_the_description_is_returned_by_a_task_query() {
    let (core, _path) = admitted_core("desc-read");
    let runtime = start_application_runtime(core);
    let api = runtime.api();

    let (tx, rx) = mpsc::channel();
    let shutdown_api = api.clone();
    let runner = std::thread::spawn(move || {
        let report = runtime.run();
        let _ = tx.send(report);
    });

    let started = Instant::now();
    while !api.is_available() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "runtime never became available"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let body = "第一行\nSecond line\n第三行";
    create_with_description(&api, "task-read", "key-read", body);

    let fetched = api.get_task("task-read").expect("get_task");
    assert_eq!(fetched.title, "Title task-read");
    assert_eq!(
        fetched.description, body,
        "the query path must return the stored description"
    );

    assert!(shutdown_api.request_shutdown("done"));
    let _ = rx.recv_timeout(Duration::from_secs(20));
    runner.join().expect("runtime thread");
}

#[test]
fn cp2b1_a_task_without_a_description_reads_back_empty() {
    let (core, _path) = admitted_core("desc-empty");
    let runtime = start_application_runtime(core);
    let api = runtime.api();

    let (tx, rx) = mpsc::channel();
    let shutdown_api = api.clone();
    let runner = std::thread::spawn(move || {
        let report = runtime.run();
        let _ = tx.send(report);
    });

    let started = Instant::now();
    while !api.is_available() {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }

    create_with_description(&api, "task-none", "key-none", "");

    let fetched = api.get_task("task-none").expect("get_task");
    assert_eq!(fetched.description, "", "an absent description stays empty");

    assert!(shutdown_api.request_shutdown("done"));
    let _ = rx.recv_timeout(Duration::from_secs(20));
    runner.join().expect("runtime thread");
}

#[test]
fn cp2b1_an_unknown_task_is_not_found() {
    let (core, _path) = admitted_core("desc-missing");
    let runtime = start_application_runtime(core);
    let api = runtime.api();

    let (tx, rx) = mpsc::channel();
    let shutdown_api = api.clone();
    let runner = std::thread::spawn(move || {
        let report = runtime.run();
        let _ = tx.send(report);
    });

    let started = Instant::now();
    while !api.is_available() {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }

    let error = api.get_task("no-such-task").expect_err("must not exist");
    assert!(
        matches!(error, CoreApiError::TaskNotFound { .. }),
        "an unknown task must be reported as not found, not as an empty one"
    );

    assert!(shutdown_api.request_shutdown("done"));
    let _ = rx.recv_timeout(Duration::from_secs(20));
    runner.join().expect("runtime thread");
}

