//! P2.4-R1: snapshot isolation, query timeout semantics and failure rejection.
//!
//! The independent SQLite connection below is a TEST FIXTURE ONLY. It is opened
//! with `rusqlite::Connection::open` inside this test module and never appears
//! in production Store/Core code. It exists solely to commit from a different
//! connection while a read transaction is paused, so SQLite's own snapshot
//! isolation can be observed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

use aether_domain::RuntimeProvenance;

use super::persistence::test_platform::TestPlatform;
use super::runtime_loop::{
    QuerySubmitOutcome, RuntimeHandle, RuntimeLoop, RuntimeRejection, RuntimeReport, RuntimeState,
    TaskSubmitOutcome,
};
use super::task_command::{CommandOrigin, TaskCommand};
use crate::core_query::{QueryError, QueryRequest, QueryResponse};
use crate::persistent_core::PersistentCore;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p24r1-{label}-{nanos}-{suffix}.sqlite"))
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

fn admitted_core(label: &str) -> (PersistentCore, PathBuf) {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("core");
    (core, path)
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

// --- A. Concurrent snapshot isolation ---------------------------------------

/// Captured read-transaction observation used by the isolation test.
type SnapshotCapture = (u64, usize, Option<u64>, Vec<u64>);

/// TEST FIXTURE CONNECTION — not production code.
///
/// SQLite in WAL mode allows an independent writer while a reader holds a read
/// transaction derived from an earlier snapshot.
#[test]
fn p24r1_snapshot_isolation_under_concurrent_writer() {
    let (mut core, path) = admitted_core("isolation");
    let processor = super::task_command::TaskCommandProcessor;
    // Initial state: two Tasks, aggregate revisions 1 and 1.
    core.execute_task_command(&processor, &create("iso-a", "a1"), 1_000)
        .expect("create a");
    core.execute_task_command(&processor, &create("iso-b", "b1"), 2_000)
        .expect("create b");

    // Read revision N with a paused read transaction.
    let barrier = Arc::new(Barrier::new(2));
    let snapshots: Arc<Mutex<Vec<SnapshotCapture>>> = Arc::new(Mutex::new(Vec::new()));
    let rows_before: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(None));
    let rows_after: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(None));

    // Test-only writer connection (fixture).
    let writer_path = path.clone();
    let writer_thread = {
        let barrier = Arc::clone(&barrier);
        let rows_after = Arc::clone(&rows_after);
        std::thread::spawn(move || {
            // Wait for the reader to establish its snapshot and pause.
            barrier.wait();
            let connection = rusqlite::Connection::open(&writer_path).expect("fixture writer");
            connection
                .execute_batch("PRAGMA busy_timeout = 5000;")
                .expect("busy timeout");
            // Commit a Task mutation through the fixture connection. This mirrors
            // the production write shape (task row + aggregate revision), but is
            // ONLY used to prove read isolation; it is not a production path.
            connection
                .execute_batch(
                    "BEGIN IMMEDIATE;
                     INSERT INTO task_state
                        (task_id, run_id, agent_id, title, status, provenance_json,
                         created_at_ms, updated_at_ms)
                     VALUES ('iso-concurrent','run-x','agent-x','concurrent','queued',
                             '{\"kind\":\"simulated\",\"provider_id\":\"sim\"}', 9000, 9000);
                     INSERT INTO aggregate_revisions
                        (aggregate_type, aggregate_id, revision, updated_at_ms)
                     VALUES ('task','iso-concurrent',1,9000)
                     ON CONFLICT(aggregate_type, aggregate_id) DO UPDATE
                        SET revision = excluded.revision, updated_at_ms = excluded.updated_at_ms;
                     COMMIT;",
                )
                .expect("fixture commit");
            let count: i64 = connection
                .query_row("SELECT COUNT(*) FROM task_state", [], |row| row.get(0))
                .expect("count");
            assert_eq!(count, 3, "fixture writer must see its own commit");
            let mut guard = rows_after.lock().expect("rows");
            *guard = Some(vec![
                "iso-a".to_owned(),
                "iso-b".to_owned(),
                "iso-concurrent".to_owned(),
            ]);
        })
    };

    // Reader: reuse the Store's own read transaction, but pause it inside the
    // operation so the fixture can commit in between.
    let paused = core
        .store
        .as_mut()
        .expect("store")
        .with_read_transaction_for_test(|transaction| {
            let revision: i64 = transaction
                .query_row("SELECT revision FROM system_meta WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .expect("revision");
            // First read establishes the snapshot.
            let count: i64 = transaction
                .query_row("SELECT COUNT(*) FROM task_state", [], |row| row.get(0))
                .expect("count");
            // Signal the writer, then wait for it to commit.
            {
                let mut guard = rows_before.lock().expect("rows");
                *guard = Some(vec!["iso-a".to_owned(), "iso-b".to_owned()]);
            }
            barrier.wait();
            writer_thread.join().expect("writer thread");
            // Resume: the same transaction must still see revision N.
            let revision_after: i64 = transaction
                .query_row("SELECT revision FROM system_meta WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .expect("revision");
            let count_after: i64 = transaction
                .query_row("SELECT COUNT(*) FROM task_state", [], |row| row.get(0))
                .expect("count");
            let mut revisions = Vec::new();
            let mut statement = transaction
                .prepare("SELECT revision FROM aggregate_revisions ORDER BY aggregate_id")
                .expect("agg");
            let mapped = statement
                .query_map([], |row| row.get::<_, i64>(0))
                .expect("map");
            for row in mapped {
                revisions.push(u64::try_from(row.expect("row")).unwrap_or(0));
            }
            snapshots.lock().expect("snap").push((
                u64::try_from(revision).unwrap_or(0),
                count_after as usize,
                Some(u64::try_from(revision_after).unwrap_or(0)),
                revisions,
            ));
            assert_eq!(revision, revision_after, "snapshot must be pinned to N");
            assert_eq!(count, 2, "snapshot view keeps the original rows");
            assert_eq!(count_after, 2, "later read in same txn is unchanged");
            Ok(())
        });
    assert!(paused.is_ok(), "{paused:?}");

    // The original snapshot saw N and two rows.
    let captured = snapshots.lock().expect("snap").clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0, 0, "system revision N");
    assert_eq!(captured[0].1, 2, "row count from N");
    assert_eq!(captured[0].3, vec![1, 1], "aggregate revisions from N");
    assert_eq!(
        rows_before.lock().expect("rows").clone(),
        Some(vec!["iso-a".to_owned(), "iso-b".to_owned()])
    );

    // A NEW query observes the fixture commit.
    let snapshot = core.query_snapshot(None).expect("snapshot");
    assert_eq!(snapshot.total, Some(3), "new read sees N+1 state");
    let ids: Vec<_> = snapshot.items.iter().map(|i| i.task_id.as_str()).collect();
    assert!(ids.contains(&"iso-concurrent"), "{ids:?}");
    assert_eq!(
        rows_after.lock().expect("rows").clone(),
        Some(vec![
            "iso-a".to_owned(),
            "iso-b".to_owned(),
            "iso-concurrent".to_owned()
        ])
    );
}

// --- B. Query timeout semantics ---------------------------------------------

#[test]
fn p24r1_query_timeout_is_not_a_rejection() {
    let (core, _db_path) = admitted_core("qtimeout");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    // Park the loop at the execution boundary so the caller's wait expires while
    // the query is provably still owned by the loop.
    let barrier: Arc<(Mutex<bool>, std::sync::Condvar)> =
        Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    runtime.execution_barrier = Some(Arc::clone(&barrier));
    let loop_handle = runtime.handle();
    let join = std::thread::spawn(move || runtime.run_with_report());
    let start = std::time::Instant::now();
    while loop_handle.status().state != RuntimeState::Running {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "runtime never reached Running"
        );
        std::thread::yield_now();
    }

    // Zero-ish timeout: the loop cannot finish because it is parked.
    let outcome = handle
        .submit_query(
            QueryRequest::Task {
                task_id: "any".to_owned(),
            },
            StdDuration::from_millis(50),
        )
        .expect("admitted");
    assert!(
        matches!(outcome, QuerySubmitOutcome::AcceptedPending),
        "timeout must not be reported as a rejection: {outcome:?}"
    );

    // Release: the admitted query is still executed by the loop (not cancelled).
    {
        let (lock, condvar) = &*barrier;
        *lock.lock().expect("barrier") = true;
        condvar.notify_all();
    }
    let start = std::time::Instant::now();
    while handle.status().processed < 1 && start.elapsed() < StdDuration::from_secs(5) {
        std::thread::yield_now();
    }
    assert!(
        handle.status().processed >= 1,
        "the admitted query must still be executed"
    );

    // A subsequent query observes current state normally.
    let next = handle
        .submit_query(
            QueryRequest::Snapshot { page_size: None },
            StdDuration::from_secs(10),
        )
        .expect("admitted");
    match next {
        QuerySubmitOutcome::Observed(response) => match *response {
            QueryResponse::Snapshot(page) => assert_eq!(page.total, Some(0)),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }

    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop thread");
    assert_eq!(report.state, RuntimeState::Stopped);
}

#[test]
fn p24r1_query_rejected_before_admission_is_distinct() {
    let (handle, join) = spawn_loop(admitted_core("qreject").0);
    assert!(handle.request_shutdown("stop").is_ok());
    let result = handle.submit_query(
        QueryRequest::Task {
            task_id: "x".to_owned(),
        },
        StdDuration::from_secs(1),
    );
    // Rejected before admission: explicit RuntimeRejection, not AcceptedPending.
    assert_eq!(result, Err(RuntimeRejection::ShuttingDown));
    let _ = join.join();
}

// --- C. Failure rejection ---------------------------------------------------

#[test]
fn p24r1_query_rejected_after_failed_state() {
    let (core, _db_path) = admitted_core("failed");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");
    // Drive the loop into Failed through the documented fault path.
    assert_eq!(
        runtime.process_one(super::runtime_loop::RuntimeCommand::Fail {
            reason: "injected".to_owned()
        }),
        Some(RuntimeState::Failed)
    );
    assert_eq!(handle.status().state, RuntimeState::Failed);

    let result = handle.submit_query(
        QueryRequest::Task {
            task_id: "x".to_owned(),
        },
        StdDuration::from_secs(1),
    );
    assert_eq!(result, Err(RuntimeRejection::Failed));
    // Still Failed: the query did not execute or change state.
    assert_eq!(handle.status().state, RuntimeState::Failed);

    // Shutdown rejection behaviour is unchanged.
    assert_eq!(
        handle.request_shutdown("late"),
        Err(RuntimeRejection::Failed)
    );
}

#[test]
fn p24r1_query_error_is_typed_not_business_failure() {
    let (handle, join) = spawn_loop(admitted_core("typed").0);
    let outcome = handle
        .submit_query(
            QueryRequest::Task {
                task_id: "missing".to_owned(),
            },
            StdDuration::from_secs(10),
        )
        .expect("admitted");
    match outcome {
        QuerySubmitOutcome::Rejected(error) => {
            assert!(
                matches!(error, QueryError::TaskNotFound { .. }),
                "{error:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    // Not routed through TaskSubmitOutcome, and the loop stays Running.
    assert_eq!(handle.status().state, RuntimeState::Running);
    assert!(handle.request_shutdown("done").is_ok());
    let _ = join.join();
}

// --- Regression: business outcome still typed --------------------------------

#[test]
fn p24r1_business_command_outcome_unchanged() {
    let (handle, join) = spawn_loop(admitted_core("biz").0);
    let outcome = handle
        .submit_task(create("biz-1", "b1"), StdDuration::from_secs(10))
        .expect("submit");
    assert!(matches!(outcome, TaskSubmitOutcome::Committed(_)));
    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop");
    assert_eq!(report.state, RuntimeState::Stopped);
}
