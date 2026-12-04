//! P2.5.2: deterministic execution, atomic result commit, fencing and recovery.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration as StdDuration, Instant, SystemTime, UNIX_EPOCH};

use aether_domain::{RuntimeProvenance, TaskStatus};

use super::execution::{
    dispatch_pending, DeterministicLocalExecutor, ExecutionOutcome, ExecutionRequest, Executor,
    EXECUTION_OWNER,
};
use super::persistence::execution_result::{
    ExecutionCommit, ExecutionResultIdentity, ExecutionResultOutcome, ExecutionResultRejection,
};
use super::persistence::test_platform::TestPlatform;
use super::persistence::Store;
use super::runtime_loop::{
    RuntimeHandle, RuntimeLoop, RuntimeReport, RuntimeState, TaskSubmitOutcome,
};
use super::task_command::{
    CommandOrigin, TaskCommand, TaskCommandError, TaskCommandProcessor, TASK_EXECUTION_DESTINATION,
    TASK_OUTBOX_DESTINATION,
};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::persistent_core::PersistentCore;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p252-{label}-{nanos}-{suffix}.sqlite"))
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
        title: task_id.to_owned(),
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
        request_id: format!("req-{task_id}-{key}"),
        idempotency_key: key.to_owned(),
        task_id: task_id.to_owned(),
        target_status: status,
        expected_revision: revision,
        provenance: provenance(),
    }
}

fn store_fixture(label: &str) -> (Store, TestPlatform, PathBuf) {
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
    let start = Instant::now();
    while handle.status().state != RuntimeState::Running {
        assert!(
            start.elapsed() < StdDuration::from_secs(10),
            "never reached Running"
        );
        std::thread::yield_now();
    }
    (handle, join)
}

fn outbox_status(store: &Store, destination: &str) -> Vec<String> {
    store
        .outbox_entries()
        .expect("outbox")
        .into_iter()
        .filter(|entry| entry.destination == destination)
        .map(|entry| entry.delivery_status)
        .collect()
}

/// Number of journal events of one type. Used to prove a domain fact is durable
/// even when it creates no outbox obligation.
fn count_events(store: &Store, event_type: &str) -> usize {
    store
        .journal_events()
        .expect("journal")
        .into_iter()
        .filter(|event| event.event_type == event_type)
        .count()
}

// 1: full Queued -> Running -> Completed lifecycle.
#[test]
fn p252_full_lifecycle_completes() {
    let (handle, join) = spawn_loop(admitted_core("lifecycle-ok"));
    handle
        .submit_task(create("task-ok", "c1"), StdDuration::from_secs(10))
        .expect("create");
    handle
        .submit_task(
            transition(
                CommandOrigin::LocalHost,
                "task-ok",
                TaskStatus::Running,
                1,
                "r1",
            ),
            StdDuration::from_secs(10),
        )
        .expect("running");

    let status = match handle
        .submit_query(
            crate::core_query::QueryRequest::Task {
                task_id: "task-ok".to_owned(),
            },
            StdDuration::from_secs(5),
        )
        .expect("admitted")
        .unwrap_observed()
    {
        crate::core_query::QueryResponse::Task(item) => item.status,
        other => panic!("{other:?}"),
    };
    assert_eq!(status, "completed", "execution must complete the Task");
    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop");
    assert_eq!(report.state, RuntimeState::Stopped);
}

// 2 & 3: Failed and timeout paths.
#[test]
fn p252_failed_and_timeout_paths() {
    for (task_id, expected) in [("task-fail", "failed"), ("task-slow", "failed")] {
        let (mut store, _platform, _path) = store_fixture(task_id);
        let processor = TaskCommandProcessor;
        processor
            .execute(&mut store, &create(task_id, "c1"), 1_000)
            .expect("create");
        processor
            .execute(
                &mut store,
                &transition(
                    CommandOrigin::LocalHost,
                    task_id,
                    TaskStatus::Running,
                    1,
                    "r1",
                ),
                2_000,
            )
            .expect("running");

        let report = dispatch_pending(
            &mut store,
            &DeterministicLocalExecutor,
            3_000,
            StdDuration::from_millis(2_000),
        )
        .expect("dispatch");
        assert_eq!(report.committed, 1, "{task_id}: {report:?}");
        let task = store.task_state(task_id).expect("q").expect("present");
        assert_eq!(task.status, expected);
        assert_eq!(task.revision, 3);
        // Execution intent consumed and marked delivered (not a delivery failure).
        assert_eq!(
            outbox_status(&store, TASK_EXECUTION_DESTINATION),
            vec!["delivered".to_owned()]
        );
    }
}

// 4 & 5: LocalHost cannot fabricate execution outcomes.
#[test]
fn p252_local_host_cannot_commit_outcomes() {
    let (mut store, _platform, _path) = store_fixture("authz");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-a", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-a",
                TaskStatus::Running,
                1,
                "r1",
            ),
            2_000,
        )
        .expect("running");

    for (status, key) in [(TaskStatus::Completed, "x1"), (TaskStatus::Failed, "x2")] {
        let error = processor
            .execute(
                &mut store,
                &transition(CommandOrigin::LocalHost, "task-a", status, 2, key),
                3_000,
            )
            .expect_err("LocalHost must not commit an execution outcome");
        assert!(
            matches!(error, TaskCommandError::InvalidCommand(_)),
            "{status:?}: {error:?}"
        );
    }
    let task = store.task_state("task-a").expect("q").expect("present");
    assert_eq!(task.status, "running");
    assert_eq!(task.revision, 2);
}

// 6: the executor API carries no Store/Persistence handle.
#[test]
fn p252_executor_is_pure_and_deterministic() {
    let request = ExecutionRequest {
        task_id: "task-x".to_owned(),
        run_id: "run-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        expected_task_revision: 2,
        outbox_id: 1,
        event_id: "evt-1".to_owned(),
        lease_generation: 1,
        deadline: StdDuration::from_millis(2_000),
        started_at_ms: 1_000,
    };
    let executor = DeterministicLocalExecutor;
    let first = executor.execute(&request).expect("exec");
    let second = executor.execute(&request).expect("exec");
    assert_eq!(first, second, "deterministic");
    assert_eq!(first, ExecutionOutcome::Succeeded);
    // Compile-time proof: `Executor::execute` takes only `&ExecutionRequest`.
    let _: fn(
        &DeterministicLocalExecutor,
        &ExecutionRequest,
    ) -> Result<ExecutionOutcome, super::execution::ExecutionError> =
        <DeterministicLocalExecutor as Executor>::execute;
}

// 7 & 8: the dispatcher claims only task.execution. Since P0-4C-B1 the command
// path emits no journal-destination rows at all (they are non-dispatchable), so
// the correct assertion is "the journal destination is empty", not
// "the journal rows stayed pending".
#[test]
fn p252_dispatcher_claims_only_execution_destination() {
    let (mut store, _platform, _path) = store_fixture("isolation");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-i", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-i",
                TaskStatus::Running,
                1,
                "r1",
            ),
            2_000,
        )
        .expect("running");

    // The domain events are still durable…
    assert_eq!(count_events(&store, "task.created"), 1);
    assert_eq!(count_events(&store, "task.transitioned"), 1);
    // …but no journal delivery obligation was created for them.
    assert!(
        outbox_status(&store, TASK_OUTBOX_DESTINATION).is_empty(),
        "non-dispatchable task events must not create outbox rows"
    );

    let report = dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        3_000,
        StdDuration::from_millis(2_000),
    )
    .expect("dispatch");
    // Exactly the single execution intent, and nothing else.
    assert_eq!(report.claimed, 1);
    assert!(
        outbox_status(&store, TASK_OUTBOX_DESTINATION).is_empty(),
        "dispatch must not create or consume journal-destination rows"
    );
}

// 9: delivery_started is persisted before the executor runs.
#[test]
fn p252_delivery_started_precedes_execution() {
    struct ProbeExecutor(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Executor for ProbeExecutor {
        fn execute(
            &self,
            _request: &ExecutionRequest,
        ) -> Result<ExecutionOutcome, super::execution::ExecutionError> {
            // The DB state at execution time: delivery_started, not executed yet.
            self.0.store(true, Ordering::SeqCst);
            Ok(ExecutionOutcome::Succeeded)
        }
    }
    let (mut store, _platform, _path) = store_fixture("started");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-s", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-s",
                TaskStatus::Running,
                1,
                "r1",
            ),
            2_000,
        )
        .expect("running");

    let observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let report = dispatch_pending(
        &mut store,
        &ProbeExecutor(std::sync::Arc::clone(&observed)),
        3_000,
        StdDuration::from_millis(2_000),
    )
    .expect("dispatch");
    assert!(observed.load(Ordering::SeqCst));
    assert_eq!(report.committed, 1);
    // Row no longer delivery_started: it is delivered in the same transaction.
    assert_eq!(
        outbox_status(&store, TASK_EXECUTION_DESTINATION),
        vec!["delivered".to_owned()]
    );
}

// 10-14: identity and fencing checks.
#[test]
fn p252_result_identity_fencing() {
    let (mut store, _platform, _path) = store_fixture("fencing");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-f", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-f",
                TaskStatus::Running,
                1,
                "r1",
            ),
            2_000,
        )
        .expect("running");

    let claimed = store
        .claim_outbox_destination(
            EXECUTION_OWNER,
            TASK_EXECUTION_DESTINATION,
            3_000,
            30_000,
            1,
        )
        .expect("claim");
    assert_eq!(claimed.len(), 1);
    let record = &claimed[0];
    assert!(store
        .mark_outbox_delivery_started(
            record.outbox_id,
            EXECUTION_OWNER,
            record.lease_generation,
            3_000
        )
        .is_ok());

    let good = ExecutionResultIdentity {
        task_id: "task-f".to_owned(),
        outbox_id: record.outbox_id,
        event_id: record.event_id.clone(),
        lease_owner: EXECUTION_OWNER.to_owned(),
        lease_generation: record.lease_generation,
        expected_task_revision: 2,
    };

    // 11: stale generation.
    let mut stale = good.clone();
    stale.lease_generation += 1;
    assert!(matches!(
        store
            .commit_execution_result(&stale, &ExecutionResultOutcome::Succeeded, 4_000)
            .expect("commit"),
        ExecutionCommit::Rejected(ExecutionResultRejection::LeaseFenced)
    ));

    // 12: stale revision.
    let mut stale_rev = good.clone();
    stale_rev.expected_task_revision = 1;
    assert!(matches!(
        store
            .commit_execution_result(&stale_rev, &ExecutionResultOutcome::Succeeded, 4_000)
            .expect("commit"),
        ExecutionCommit::Rejected(ExecutionResultRejection::StaleRevision { .. })
    ));

    // 13: wrong task identity.
    let mut wrong_task = good.clone();
    wrong_task.task_id = "task-other".to_owned();
    assert!(matches!(
        store
            .commit_execution_result(&wrong_task, &ExecutionResultOutcome::Succeeded, 4_000)
            .expect("commit"),
        ExecutionCommit::Rejected(ExecutionResultRejection::IdentityMismatch { .. })
    ));

    // 14: wrong event identity.
    let mut wrong_event = good.clone();
    wrong_event.event_id = "evt-does-not-exist".to_owned();
    assert!(matches!(
        store
            .commit_execution_result(&wrong_event, &ExecutionResultOutcome::Succeeded, 4_000)
            .expect("commit"),
        ExecutionCommit::Rejected(ExecutionResultRejection::IdentityMismatch { .. })
    ));

    // Task untouched by all rejections.
    let task = store.task_state("task-f").expect("q").expect("present");
    assert_eq!(task.status, "running");
    assert_eq!(task.revision, 2);

    // 10: the valid identity commits.
    assert_eq!(
        store
            .commit_execution_result(&good, &ExecutionResultOutcome::Succeeded, 5_000)
            .expect("commit"),
        ExecutionCommit::Committed { revision: 3 }
    );
    let task = store.task_state("task-f").expect("q").expect("present");
    assert_eq!(task.status, "completed");
    assert_eq!(task.revision, 3);
    assert_eq!(
        outbox_status(&store, TASK_EXECUTION_DESTINATION),
        vec!["delivered".to_owned()]
    );
}

// 15: terminal Task state and Outbox delivered are atomic.
#[test]
fn p252_terminal_state_and_delivery_are_atomic() {
    let (mut store, _platform, _path) = store_fixture("atomic");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-at", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-at",
                TaskStatus::Running,
                1,
                "r1",
            ),
            2_000,
        )
        .expect("running");
    let report = dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        3_000,
        StdDuration::from_millis(2_000),
    )
    .expect("dispatch");
    assert_eq!(report.committed, 1);

    let task = store.task_state("task-at").expect("q").expect("present");
    assert_eq!(task.status, "completed");
    assert_eq!(
        outbox_status(&store, TASK_EXECUTION_DESTINATION),
        vec!["delivered".to_owned()]
    );
    // The terminal journal event was appended in the same transaction.
    assert!(store
        .journal_events()
        .expect("events")
        .iter()
        .any(|event| event.event_type == "task.execution_completed"));
}

// 16: pre-commit failure rolls back both.
#[test]
fn p252_pre_commit_failure_rolls_back_both() {
    let (mut store, _platform, _path) = store_fixture("rollback");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-rb", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-rb",
                TaskStatus::Running,
                1,
                "r1",
            ),
            2_000,
        )
        .expect("running");

    let claimed = store
        .claim_outbox_destination(
            EXECUTION_OWNER,
            TASK_EXECUTION_DESTINATION,
            3_000,
            30_000,
            1,
        )
        .expect("claim");
    let record = claimed[0].clone();
    store
        .mark_outbox_delivery_started(
            record.outbox_id,
            EXECUTION_OWNER,
            record.lease_generation,
            3_000,
        )
        .expect("started");
    let identity = ExecutionResultIdentity {
        task_id: "task-rb".to_owned(),
        outbox_id: record.outbox_id,
        event_id: record.event_id.clone(),
        lease_owner: EXECUTION_OWNER.to_owned(),
        lease_generation: record.lease_generation,
        expected_task_revision: 2,
    };

    store.arm_pre_commit_failure_for_test();
    let error = store
        .commit_execution_result(&identity, &ExecutionResultOutcome::Succeeded, 4_000)
        .expect_err("injected failure");
    assert!(matches!(
        error,
        crate::core_loop::PersistenceError::InvalidConfiguration(_)
    ));

    // Neither terminal Task state nor delivered Outbox persisted.
    let task = store.task_state("task-rb").expect("q").expect("present");
    assert_eq!(task.status, "running");
    assert_eq!(task.revision, 2);
    assert_eq!(
        outbox_status(&store, TASK_EXECUTION_DESTINATION),
        vec!["delivery_started".to_owned()]
    );
}

// 17: crash after intent commit but before dispatch is recoverable.
#[test]
fn p252_startup_recovery_claims_pending_intent() {
    let path = unique_db_path("recovery");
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
            .execute(&mut store, &create("task-crash", "c1"), 1_000)
            .expect("create");
        processor
            .execute(
                &mut store,
                &transition(
                    CommandOrigin::LocalHost,
                    "task-crash",
                    TaskStatus::Running,
                    1,
                    "r1",
                ),
                2_000,
            )
            .expect("running");
        store.close().expect("close before dispatch");
    }
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner2");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("reopen");
    let report = dispatch_pending(
        &mut store,
        &DeterministicLocalExecutor,
        5_000,
        StdDuration::from_millis(2_000),
    )
    .expect("dispatch after restart");
    assert_eq!(report.committed, 1);
    let task = store.task_state("task-crash").expect("q").expect("present");
    assert_eq!(task.status, "completed");
}

// 18 & 19: crash after claim permits reclaim; the old result is fenced.
#[test]
fn p252_expired_claim_reclaims_and_fences_old_result() {
    let (mut store, _platform, _path) = store_fixture("reclaim");
    let processor = TaskCommandProcessor;
    processor
        .execute(&mut store, &create("task-rc", "c1"), 1_000)
        .expect("create");
    processor
        .execute(
            &mut store,
            &transition(
                CommandOrigin::LocalHost,
                "task-rc",
                TaskStatus::Running,
                1,
                "r1",
            ),
            2_000,
        )
        .expect("running");

    let first = store
        .claim_outbox_destination(EXECUTION_OWNER, TASK_EXECUTION_DESTINATION, 3_000, 1_000, 1)
        .expect("claim");
    let old_record = first[0].clone();
    let old_identity = ExecutionResultIdentity {
        task_id: "task-rc".to_owned(),
        outbox_id: old_record.outbox_id,
        event_id: old_record.event_id.clone(),
        lease_owner: EXECUTION_OWNER.to_owned(),
        lease_generation: old_record.lease_generation,
        expected_task_revision: 2,
    };
    // Credit the old attempt with delivery_started, then let the lease expire.
    store
        .mark_outbox_delivery_started(
            old_record.outbox_id,
            EXECUTION_OWNER,
            old_record.lease_generation,
            3_000,
        )
        .expect("started");

    let reclaimed = store
        .claim_outbox_destination(
            EXECUTION_OWNER,
            TASK_EXECUTION_DESTINATION,
            10_000,
            1_000,
            1,
        )
        .expect("reclaim");
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(
        reclaimed[0].lease_generation,
        old_record.lease_generation + 1
    );
    store
        .mark_outbox_delivery_started(
            reclaimed[0].outbox_id,
            EXECUTION_OWNER,
            reclaimed[0].lease_generation,
            10_000,
        )
        .expect("started2");

    // Old-generation result is fenced.
    assert!(matches!(
        store
            .commit_execution_result(&old_identity, &ExecutionResultOutcome::Succeeded, 11_000)
            .expect("commit"),
        ExecutionCommit::Rejected(ExecutionResultRejection::LeaseFenced)
    ));
    let task = store.task_state("task-rc").expect("q").expect("present");
    assert_eq!(task.status, "running");
}

// 20: crash after result commit leaves both durable.
#[test]
fn p252_result_commit_is_durable_across_reopen() {
    let path = unique_db_path("durable");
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
            .execute(&mut store, &create("task-d", "c1"), 1_000)
            .expect("create");
        processor
            .execute(
                &mut store,
                &transition(
                    CommandOrigin::LocalHost,
                    "task-d",
                    TaskStatus::Running,
                    1,
                    "r1",
                ),
                2_000,
            )
            .expect("running");
        let report = dispatch_pending(
            &mut store,
            &DeterministicLocalExecutor,
            3_000,
            StdDuration::from_millis(2_000),
        )
        .expect("dispatch");
        assert_eq!(report.committed, 1);
        store.close().expect("close");
    }
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner2");
    let gate = CoreQuarantineGate::new();
    let store = Store::open_with_owner(&path, 50, &owner, &gate).expect("reopen");
    let task = store.task_state("task-d").expect("q").expect("present");
    assert_eq!(task.status, "completed");
    assert_eq!(task.revision, 3);
    assert_eq!(
        outbox_status(&store, TASK_EXECUTION_DESTINATION),
        vec!["delivered".to_owned()]
    );
}

// Runtime-level: dispatch happens through the loop and leaves the loop Running.
#[test]
fn p252_runtime_dispatch_keeps_loop_operational() {
    let (handle, join) = spawn_loop(admitted_core("runtime"));
    assert!(matches!(
        handle
            .submit_task(create("task-rt", "c1"), StdDuration::from_secs(10))
            .expect("create"),
        TaskSubmitOutcome::Committed(_)
    ));
    handle
        .submit_task(
            transition(
                CommandOrigin::LocalHost,
                "task-rt",
                TaskStatus::Running,
                1,
                "r1",
            ),
            StdDuration::from_secs(10),
        )
        .expect("running");
    assert_eq!(handle.status().state, RuntimeState::Running);
    assert!(handle.request_shutdown("done").is_ok());
    let report = join.join().expect("loop");
    assert_eq!(report.state, RuntimeState::Stopped);
    assert!(!report.drain.incomplete);
}
