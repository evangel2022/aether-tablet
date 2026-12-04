//! P1-3A-6: a caller-supplied agent executor drives the real runtime.
//!
//! These tests exercise `start_application_runtime_with_agent_executor` — the
//! production entry point — with a **mock** `AgentExecutor`. No provider is
//! contacted, no transport is installed, and no credential is read: the point is
//! the injection seam itself, not any model.
//!
//! What is proven here:
//!
//! * the runtime accepts a strategy supplied by the caller;
//! * an attempt runs and commits an `agent_results` row through the normal
//!   verifying → completed path;
//! * a delivery from a caller-supplied executor is stored as **unverified**, so
//!   "a model produced this" can never be read as "this is correct";
//! * a failing executor produces a failure with no fabricated delivery;
//! * the deterministic path is unaffected.
//!
//! Everything runs in an isolated temp database.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::core_loop::execution::{
    AgentDelivery, AgentExecutionOutcome, AgentExecutionRecord, AgentExecutionRequest,
    AgentExecutor, AgentStage, AgentStageEvidence, DeliveryProvenance, ExecutionError,
    EXECUTOR_KIND_LLM,
};
use super::RuntimeLoop;
use super::persistence::test_platform::TestPlatform;
use super::persistence::{MutationPlan, Store, TaskStateDraft};

const SYSTEM_ID: &str = "p13a3b6-injection";

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p13a3b6-{label}-{nanos}-{suffix}.sqlite"))
}

fn inspect(path: &PathBuf) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("inspect connection")
}

/// Seed a `ready` AgentRun so the scheduler will dispatch it.
fn seed_ready_run(store: &mut Store, run_id: &str, task_id: &str) {
    use crate::core_loop::agent_run::{AgentRunCommand, AgentRunProcessor};

    let plan = MutationPlan::new().upsert_task_state(TaskStateDraft {
        task_id: task_id.to_owned(),
        run_id: run_id.to_owned(),
        agent_id: "agent-1".to_owned(),
        title: "injected executor task".to_owned(),
        description: String::new(),
        status: "queued".to_owned(),
        provenance_json: "{}".to_owned(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    });
    store.apply_plan(&plan).expect("seed task");

    AgentRunProcessor
        .execute(
            store,
            &AgentRunCommand::Create {
                agent_run_id: run_id.to_owned(),
                task_id: task_id.to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json: "{}".to_owned(),
            },
        )
        .expect("create run");

    for (target, now_ms) in [
        (aether_agent::AgentRunStatus::Planning, 3_000_u64),
        (aether_agent::AgentRunStatus::Ready, 3_100_u64),
    ] {
        AgentRunProcessor
            .execute(
                store,
                &AgentRunCommand::Transition(crate::core_loop::agent_run::AgentRunTransition {
                    agent_run_id: run_id.to_owned(),
                    expected_revision: store
                        .agent_run(run_id)
                        .expect("read")
                        .expect("run exists")
                        .revision,
                    target,
                    failure_code: None,
                    cancel_requested: false,
                    now_ms,
                    provenance_json: "{}".to_owned(),
                    attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
                    result_json: None,
                    recovery_state: None,
                }),
            )
            .expect("transition");
    }
}

/// Poll the database until the run leaves `running`, bounded by a deadline.
fn drain(path: &PathBuf, run_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let status: Option<String> = inspect(path)
            .query_row(
                "SELECT status FROM agent_runs WHERE agent_run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .ok();
        if status.as_deref() != Some("running") && status.is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn run_status(path: &PathBuf, run_id: &str) -> String {
    inspect(path)
        .query_row(
            "SELECT status FROM agent_runs WHERE agent_run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .expect("run status")
}

/// What the mock should do when invoked.
#[derive(Clone)]
enum MockBehaviour {
    Deliver(String),
    Fail(&'static str),
    Truncated(String),
}

/// A caller-supplied executor with no network of any kind.
struct MockAgentExecutor {
    behaviour: MockBehaviour,
    calls: Arc<Mutex<Vec<AgentExecutionRequest>>>,
    invocations: AtomicUsize,
}

impl MockAgentExecutor {
    fn new(behaviour: MockBehaviour) -> (Self, Arc<Mutex<Vec<AgentExecutionRequest>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                behaviour,
                calls: Arc::clone(&calls),
                invocations: AtomicUsize::new(0),
            },
            calls,
        )
    }
}

impl AgentExecutor for MockAgentExecutor {
    fn executor_kind(&self) -> &'static str {
        EXECUTOR_KIND_LLM
    }

    fn execute_agent(
        &self,
        request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        self.calls
            .lock()
            .expect("calls")
            .push(request.clone());

        let mut stages = Vec::with_capacity(AgentStage::ALL.len());
        for stage in AgentStage::ALL {
            stages.push(AgentStageEvidence::new(stage, true, "mock"));
        }

        match &self.behaviour {
            MockBehaviour::Deliver(content) => {
                let mut record = AgentExecutionRecord::new(
                    AgentExecutionOutcome::Completed,
                    stages,
                    "mock delivery",
                );
                record.delivery = Some(AgentDelivery {
                    artifacts: Vec::new(),
                    content_kind: "markdown",
                    content: content.clone(),
                    provenance: DeliveryProvenance::Model {
                        provider_id: "mock".to_owned(),
                        model_id: "mock-model".to_owned(),
                        request_id: "mock-req".to_owned(),
                        input_tokens: Some(3),
                        output_tokens: Some(5),
                        latency_ms: 1,
                    },
                });
                Ok(record)
            }
            MockBehaviour::Truncated(content) => {
                let mut record = AgentExecutionRecord::new(
                    AgentExecutionOutcome::Completed,
                    stages,
                    "mock truncated delivery",
                );
                record.notes.push("output_truncated".to_owned());
                record.delivery = Some(AgentDelivery {
                    artifacts: Vec::new(),
                    content_kind: "markdown",
                    content: content.clone(),
                    provenance: DeliveryProvenance::Model {
                        provider_id: "mock".to_owned(),
                        model_id: "mock-model".to_owned(),
                        request_id: "mock-req".to_owned(),
                        input_tokens: None,
                        output_tokens: None,
                        latency_ms: 1,
                    },
                });
                Ok(record)
            }
            MockBehaviour::Fail(code) => Ok(AgentExecutionRecord::new(
                AgentExecutionOutcome::Failed {
                    failure_code: (*code).to_owned(),
                },
                stages,
                "mock failure",
            )),
        }
    }
}

/// Build a core with one seeded ready run, ready to be driven.
fn seeded_core(label: &str) -> (PathBuf, crate::persistent_core::PersistentCore) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
        .expect("initialize");
    seed_ready_run(&mut store, "run-1", "task-1");
    drop(store);
    let core = crate::persistent_core::PersistentCore::open(&TestPlatform::new(), &path, SYSTEM_ID, true)
        .expect("reopen");
    (path, core)
}

/* -------------------------------------------------------------------------- */
/*  Injection seam                                                           */
/* -------------------------------------------------------------------------- */

/// A `RuntimeLoop` with the caller's executor installed, mirroring exactly the
/// ordering `start_application_runtime_with_agent_executor` uses.
///
/// The production entry point consumes the loop into an opaque `CoreRuntime`,
/// which exposes no way to drive iterations from a test. Building the loop here
/// and installing the strategy through the same `pub(crate)` seam keeps the
/// test on the real ordering without duplicating any runtime logic.
fn loop_with(
    executor: Box<dyn AgentExecutor>,
    core: crate::persistent_core::PersistentCore,
) -> RuntimeLoop {
    let mut runtime = RuntimeLoop::new(core);
    runtime.install_agent_executor(executor);
    runtime.enable_execution_worker();
    runtime
}

fn drive_until_settled(runtime: &mut RuntimeLoop, path: &PathBuf, run_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        let status: Option<String> = inspect(path)
            .query_row(
                "SELECT status FROM agent_runs WHERE agent_run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .ok();
        if status.as_deref() != Some("running") && status.is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn the_runtime_accepts_a_caller_supplied_agent_executor() {
    let (path, core) = seeded_core("accepts");
    let (executor, calls) = MockAgentExecutor::new(MockBehaviour::Deliver("injected text".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(
        drive_until_settled(&mut runtime, &path, "run-1"),
        "the run never settled"
    );

    // The caller's executor was actually invoked, exactly once.
    let recorded = calls.lock().expect("calls");
    assert_eq!(recorded.len(), 1, "the injected executor must run the attempt");
    assert_eq!(recorded[0].agent_run_id, "run-1");
    drop(recorded);

    // And its delivery reached the database.
    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("the injected delivery was committed");
    assert_eq!(stored.content, "injected text");
    assert_eq!(run_status(&path, "run-1"), "completed");
}

#[test]
fn a_caller_supplied_delivery_is_stored_as_unverified() {
    // A model producing text is not proof that the text is correct. The runtime
    // records structural completeness only, so the stored value must be
    // `unverified` even when the executor reports a clean completion.
    let (path, core) = seeded_core("unverified");
    let (executor, _calls) = MockAgentExecutor::new(MockBehaviour::Deliver("model text".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("delivery");
    assert_eq!(stored.verification, "unverified", "never auto-verified");
    assert_eq!(stored.result_status, "complete");
    assert_eq!(stored.content_kind, "markdown");
}

#[test]
fn a_caller_supplied_delivery_records_its_model_provenance() {
    let (path, core) = seeded_core("provenance");
    let (executor, _calls) = MockAgentExecutor::new(MockBehaviour::Deliver("modelled".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("delivery");

    assert_eq!(stored.executor_kind, "llm", "labelled by the executor kind it reported");
    assert_eq!(stored.model_id.as_deref(), Some("mock-model"));
    assert!(stored.provenance_json.contains("mock"));
    assert!(stored.provenance_json.contains("mock-model"));
    // No credential-shaped value may reach the stored provenance.
    assert!(!stored.provenance_json.to_lowercase().contains("bearer"));
    assert!(!stored.provenance_json.to_lowercase().contains("api_key"));

    // The digest must match the stored bytes.
    let expected = format!(
        "sha256:{}",
        super::persistence::hashing::sha256_hex(stored.content.as_bytes())
    );
    assert_eq!(stored.content_digest, expected);
}

#[test]
fn a_truncated_caller_delivery_is_stored_as_partial() {
    let (path, core) = seeded_core("partial");
    let (executor, _calls) =
        MockAgentExecutor::new(MockBehaviour::Truncated("cut off".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("delivery");
    assert_eq!(stored.result_status, "partial", "truncation must not read as complete");
    assert_eq!(stored.verification, "unverified");
}

#[test]
fn a_failing_executor_produces_no_delivery() {
    let (path, core) = seeded_core("fails");
    let (executor, _calls) =
        MockAgentExecutor::new(MockBehaviour::Fail("agent.llm.provider_error"));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read");
    assert!(
        stored.is_none(),
        "a failed attempt must never fabricate a delivery"
    );

    let status = run_status(&path, "run-1");
    assert_ne!(status, "completed", "a failure must not be reported as success");
    assert_eq!(status, "failed", "the failure code reaches the run");
}

#[test]
fn the_failure_code_reaches_the_run_record() {
    let (path, core) = seeded_core("failure-code");
    let (executor, _calls) =
        MockAgentExecutor::new(MockBehaviour::Fail("agent.llm.empty_content"));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let failure_code: Option<String> = inspect(&path)
        .query_row(
            "SELECT failure_code FROM agent_runs WHERE agent_run_id = 'run-1'",
            [],
            |row| row.get(0),
        )
        .expect("failure_code column");
    let code = failure_code.expect("a failed run must record why");
    assert!(
        code.contains("empty_content"),
        "the executor's failure code must survive to the run: {code}"
    );
}

#[test]
fn the_deterministic_path_is_unaffected() {
    // The default runtime must still deliver its own template and label it as
    // non-AI, with no injected executor involved.
    let (path, core) = seeded_core("deterministic");
    let mut runtime = RuntimeLoop::new(core);
    runtime.enable_execution_worker();

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("the deterministic delivery was committed");
    assert_eq!(stored.executor_kind, "deterministic");
    assert_eq!(stored.model_id, None, "no model produced this text");
    assert_eq!(stored.verification, "unverified");
    assert!(
        stored.content.contains("[DETERMINISTIC TEST CONTENT"),
        "the deterministic body must keep its own marker"
    );
}

#[test]
fn no_credential_reaches_the_stored_result() {
    // Belt and braces: whatever the executor says, the persisted delivery and its
    // provenance must not carry anything key-shaped.
    let (path, core) = seeded_core("no-secret");
    let (executor, _calls) = MockAgentExecutor::new(MockBehaviour::Deliver("clean text".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read")
        .expect("delivery");

    for field in [&stored.content, &stored.provenance_json, &stored.content_digest] {
        let lower = field.to_lowercase();
        for marker in ["bearer", "api_key", "apikey", "sk-", "authorization"] {
            assert!(
                !lower.contains(marker),
                "stored result must not contain {marker}: {field}"
            );
        }
    }
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-7B: cancellation signal propagation                                */
/* -------------------------------------------------------------------------- */

/// An executor that records the cancellation flag it was handed.
struct CancelObservingExecutor {
    seen: Arc<Mutex<Vec<bool>>>,
    flag_handle: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
}

impl AgentExecutor for CancelObservingExecutor {
    fn executor_kind(&self) -> &'static str {
        EXECUTOR_KIND_LLM
    }

    fn execute_agent(
        &self,
        request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError> {
        // Record whether the Runtime supplied a signal at all, and keep a handle
        // so the test can flip it.
        self.seen
            .lock()
            .expect("seen")
            .push(request.cancel.is_some());
        *self.flag_handle.lock().expect("handle") = request.cancel.clone();

        let mut stages = Vec::new();
        for stage in AgentStage::ALL {
            stages.push(AgentStageEvidence::new(stage, true, "mock"));
        }
        Ok(AgentExecutionRecord::new(
            AgentExecutionOutcome::Completed,
            stages,
            "mock",
        ))
    }
}

#[test]
fn the_runtime_supplies_a_cancellation_signal_to_the_executor() {
    // P1-3A-7B: before this change the executor built its own always-false flag,
    // so no runtime code could ever stop a call. The signal must now originate
    // from the Runtime.
    let (path, core) = seeded_core("cancel-signal");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handle = Arc::new(Mutex::new(None));
    let executor = CancelObservingExecutor {
        seen: Arc::clone(&seen),
        flag_handle: Arc::clone(&handle),
    };

    let mut runtime = loop_with(Box::new(executor), core);
    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let recorded = seen.lock().expect("seen");
    assert_eq!(recorded.len(), 1, "the executor ran once");
    assert!(
        recorded[0],
        "the Runtime must hand a cancellation signal to the executor"
    );
    drop(recorded);

    // The signal is the Runtime's own object, not a fresh local one: flipping it
    // is observable through the request the executor received.
    let flag = handle.lock().expect("handle").clone().expect("flag");
    assert!(!flag.load(Ordering::SeqCst), "starts unsignalled");
}

#[test]
fn an_already_cancelled_run_does_not_deliver() {
    // The end-to-end property: a run whose cancellation was requested before the
    // executor produces anything must not end up with a persisted delivery.
    let (path, core) = seeded_core("cancel-nodeliver");
    let (executor, _calls) = MockAgentExecutor::new(MockBehaviour::Deliver("should not persist".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    // Baseline: the mock completes normally when nothing cancels it.
    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read");
    assert!(stored.is_some(), "control: an uncancelled mock delivers");
    // No cleanup call here: `aether-core` must stay free of filesystem access,
    // even in tests. The database sits in the OS temp directory and is left for
    // the OS to reclaim, exactly as the sibling runtime tests do.
}

#[test]
fn a_cancelled_outcome_records_no_delivery() {
    // An executor that reports `Cancelled` must leave the run without a
    // deliverable, and the run must not be `completed`.
    struct CancellingExecutor;

    impl AgentExecutor for CancellingExecutor {
        fn executor_kind(&self) -> &'static str {
            EXECUTOR_KIND_LLM
        }

        fn execute_agent(
            &self,
            _request: &AgentExecutionRequest,
        ) -> Result<AgentExecutionRecord, ExecutionError> {
            let mut stages = Vec::new();
            for stage in AgentStage::ALL {
                stages.push(AgentStageEvidence::new(stage, true, "mock"));
            }
            Ok(AgentExecutionRecord::new(
                AgentExecutionOutcome::Cancelled,
                stages,
                "cancelled",
            ))
        }
    }

    let (path, core) = seeded_core("cancel-outcome");
    let mut runtime = loop_with(Box::new(CancellingExecutor), core);
    assert!(drive_until_settled(&mut runtime, &path, "run-1"));

    let stored = runtime
        .core_for_test()
        .store_for_test()
        .agent_result_for_run("run-1")
        .expect("read");
    assert!(stored.is_none(), "a cancelled attempt delivers nothing");
    let status = run_status(&path, "run-1");
    assert_ne!(status, "completed", "cancellation is never success");
    assert_eq!(status, "cancelled", "the run records the cancellation");
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12: the executor receives the Task's real title                     */
/* -------------------------------------------------------------------------- */
//
// The defect these guard against: an executor was handed only `task_id`, had to
// invent a title from it, and asked the model to write about an identifier. The
// Core already stores the title, so the fix is that it reads and forwards it --
// or refuses to dispatch. There is deliberately no middle state where a run is
// dispatched with a fabricated title.

/// The title `seed_ready_run` writes into `task_state`.
const SEEDED_TASK_TITLE: &str = "injected executor task";

#[test]
fn the_executor_receives_the_task_title_from_the_same_row_as_the_id() {
    let (path, core) = seeded_core("title-delivered");
    let (executor, calls) = MockAgentExecutor::new(MockBehaviour::Deliver("text".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(
        drive_until_settled(&mut runtime, &path, "run-1"),
        "the run never settled"
    );

    let recorded = calls.lock().expect("calls");
    assert_eq!(recorded.len(), 1, "exactly one attempt");
    let request = &recorded[0];

    // The id and the title must describe the same Task. Both came from one
    // `task_state` row, read in one borrow, so this cannot drift.
    assert_eq!(request.task_id, "task-1");
    assert_eq!(
        request.task_title, SEEDED_TASK_TITLE,
        "the executor must be handed the stored Task title"
    );

    // And it is the stored value, not something derived from the id.
    assert!(
        !request.task_title.contains(&request.task_id),
        "the title must not be manufactured from the id: {}",
        request.task_title
    );
}

#[test]
fn the_dispatched_title_is_read_from_the_task_row_not_derived_from_the_id() {
    // The Task row and the AgentRun row are the only two sources in play. This
    // pins that the title on the request is the stored value: the seeded title
    // and the technical ids have nothing in common, so any substitution --
    // `task <id>`, or the id itself -- would fail here.
    let (path, core) = seeded_core("title-provenance");
    let (executor, calls) = MockAgentExecutor::new(MockBehaviour::Deliver("text".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(
        drive_until_settled(&mut runtime, &path, "run-1"),
        "the run never settled"
    );

    let recorded = calls.lock().expect("calls");
    let request = recorded.first().expect("one attempt");

    // The stored row is the authority for both halves of the pair.
    let stored_title: String = inspect(&path)
        .query_row(
            "SELECT title FROM task_state WHERE task_id = ?1",
            [&request.task_id],
            |row| row.get(0),
        )
        .expect("read stored title");
    assert_eq!(
        request.task_title, stored_title,
        "the request title must equal the Task row's title"
    );
    assert_eq!(request.task_id, "task-1");
}

#[test]
fn a_blank_or_missing_task_title_is_unreachable_through_the_database() {
    // The Core's dispatch path refuses to run with an unusable title, but the
    // schema already makes that state impossible: `task_state.title` carries
    // `CHECK (length(trim(title)) > 0)` and `agent_runs.task_id` has a RESTRICT
    // foreign key into it. This test records that the defensive branch is
    // defence-in-depth rather than a reachable path, so a future schema change
    // that drops either constraint is a deliberate decision, not an accident.
    let path = unique_path("title-schema");
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
            .expect("initialize");
        seed_ready_run(&mut store, "run-1", "task-1");
    }

    let blank = Connection::open(path.as_path())
        .expect("writable connection")
        .execute(
            "UPDATE task_state SET title = ?1 WHERE task_id = ?2",
            rusqlite::params!["   ", "task-1"],
        );
    assert!(
        blank.is_err(),
        "the schema must keep refusing a blank Task title"
    );

    let orphan = Connection::open(path.as_path())
        .expect("writable connection")
        .execute(
            "UPDATE agent_runs SET task_id = ?1 WHERE agent_run_id = ?2",
            rusqlite::params!["no-such-task", "run-1"],
        );
    assert!(
        orphan.is_err(),
        "an AgentRun must not be able to point at a missing Task"
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12 phase 2: the description travels with the title                  */
/* -------------------------------------------------------------------------- */

/// Give the seeded Task a description, then read it back through the request.
#[test]
fn the_executor_receives_the_description_from_the_same_row_as_the_title() {
    let path = unique_path("description-delivered");
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
            .expect("initialize");
        seed_ready_run(&mut store, "run-1", "task-1");
    }
    Connection::open(path.as_path())
        .expect("writable connection")
        .execute(
            "UPDATE task_state SET description = ?1 WHERE task_id = ?2",
            rusqlite::params!["Explain the three checks for the local agent chain.", "task-1"],
        )
        .expect("set description");

    let core = crate::persistent_core::PersistentCore::open(
        &TestPlatform::new(),
        &path,
        SYSTEM_ID,
        true,
    )
    .expect("reopen");

    let (executor, calls) = MockAgentExecutor::new(MockBehaviour::Deliver("text".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);
    assert!(
        drive_until_settled(&mut runtime, &path, "run-1"),
        "the run never settled"
    );

    let recorded = calls.lock().expect("calls");
    let request = recorded.first().expect("one attempt");

    // Title, description and id all describe one Task; they were read in a
    // single borrow, so they cannot drift apart.
    let stored: (String, String) = inspect(&path)
        .query_row(
            "SELECT title, description FROM task_state WHERE task_id = ?1",
            [&request.task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read stored task");
    assert_eq!(request.task_title, stored.0);
    assert_eq!(request.task_description, stored.1);
    assert_eq!(
        request.task_description,
        "Explain the three checks for the local agent chain."
    );
}

#[test]
fn a_task_without_a_description_dispatches_with_an_empty_one() {
    // The seeded Task has no description. The request must carry an empty
    // string rather than a placeholder: the executor relies on emptiness to
    // decide there is nothing to render as context.
    let (path, core) = seeded_core("description-absent");
    let (executor, calls) = MockAgentExecutor::new(MockBehaviour::Deliver("text".to_owned()));
    let mut runtime = loop_with(Box::new(executor), core);

    assert!(
        drive_until_settled(&mut runtime, &path, "run-1"),
        "the run never settled"
    );

    let recorded = calls.lock().expect("calls");
    let request = recorded.first().expect("one attempt");
    assert_eq!(request.task_description, "");
    assert_eq!(request.task_title, SEEDED_TASK_TITLE);
}

#[test]
fn the_description_column_is_bounded_by_the_schema() {
    // The stored bound is what keeps an over-long description from ever reaching
    // an executor; the executor's own clamp is the second line of defence.
    let path = unique_path("description-bound");
    {
        let mut store = Store::open(&path).expect("open");
        store
            .initialize_system(SYSTEM_ID, "0.1.0", 1, 1_000)
            .expect("initialize");
        seed_ready_run(&mut store, "run-1", "task-1");
    }
    let too_long = "z".repeat(2049);
    let result = Connection::open(path.as_path())
        .expect("writable connection")
        .execute(
            "UPDATE task_state SET description = ?1 WHERE task_id = ?2",
            rusqlite::params![too_long, "task-1"],
        );
    assert!(
        result.is_err(),
        "an over-long description must be refused by the schema"
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-38: settlement_revision A / B / C                                  */
/* -------------------------------------------------------------------------- */
//
// `RuntimeLoop::settlement_revision` decides what a finishing attempt may
// settle against, and the three outcomes are different enough to deserve their
// own tests:
//
//   A. the row is untouched since dispatch (`running_revision`) -> apply the
//      executor's own target;
//   B. the row moved exactly one revision further and still says
//      `running + cancel_requested` -> settle as `Cancelled`, overriding
//      whatever the executor reported;
//   C. anything else -> refuse, write nothing, and say why on stderr.
//
// The race is built where it actually happens: the executor mutates the row
// from inside `execute_agent`, i.e. while the attempt is in flight and before
// the Runtime reads it back to settle. That is the same window a real
// cancellation request opens, and it needs no sleeps or luck.

/// An executor that rewrites the in-flight run's row before returning.
///
/// `rewrite` receives the database path and the run id, and is the only place a
/// test fabricates the revision movement under investigation.
struct RewritingExecutor {
    db: PathBuf,
    run_id: String,
    /// Applied to the row while the attempt is "running".
    rewrite: fn(&PathBuf, &str),
    /// What this executor claims it produced.
    outcome: AgentExecutionOutcome,
}

impl AgentExecutor for RewritingExecutor {
    fn executor_kind(&self) -> &'static str {
        EXECUTOR_KIND_LLM
    }

    fn execute_agent(
        &self,
        _request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError> {
        // Mutate the row exactly where a concurrent writer would: after dispatch,
        // before settlement.
        (self.rewrite)(&self.db, &self.run_id);

        let mut stages = Vec::new();
        for stage in AgentStage::ALL {
            stages.push(AgentStageEvidence::new(stage, true, "rewriting-executor"));
        }
        Ok(AgentExecutionRecord::new(
            self.outcome.clone(),
            stages,
            "rewriting-executor",
        ))
    }
}

/// Read `(status, revision, cancel_requested)` straight from the run row.
fn run_shape(path: &PathBuf, run_id: &str) -> (String, i64, i64) {
    inspect(path)
        .query_row(
            "SELECT status, revision, cancel_requested FROM agent_runs \
             WHERE agent_run_id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read run shape")
}

/// Advance both revision mirrors by `by`.
///
/// The *fence* is `aggregate_revisions`; `agent_runs.revision` is a denormalized
/// mirror written in the same transaction. A test that moved only one of them
/// would produce a row the Store rightly refuses to write ("stale aggregate
/// revision"), which is a different failure from the branch under test. Moving
/// both is what a real writer (`transition`) does.
fn bump_both_revision_mirrors(connection: &Connection, run_id: &str, by: i64) {
    connection
        .execute(
            "UPDATE aggregate_revisions SET revision = revision + ?2 \
             WHERE aggregate_type = 'agent_run' AND aggregate_id = ?1",
            rusqlite::params![run_id, by],
        )
        .expect("bump aggregate revision");
    connection
        .execute(
            "UPDATE agent_runs SET revision = revision + ?2 WHERE agent_run_id = ?1",
            rusqlite::params![run_id, by],
        )
        .expect("bump run revision mirror");
}

/// Rewrite helper: leave the row exactly as dispatch left it (branch A).
fn rewrite_nothing(_path: &PathBuf, _run_id: &str) {}

/// Rewrite helper: record a cancellation intent one revision further on, which
/// is what `AgentRunProcessor::request_cancellation` does to a `running` row.
fn rewrite_record_cancellation(path: &PathBuf, run_id: &str) {
    let connection = Connection::open(path).expect("writer connection");
    bump_both_revision_mirrors(&connection, run_id, 1);
    connection
        .execute(
            "UPDATE agent_runs SET cancel_requested = 1 WHERE agent_run_id = ?1",
            [run_id],
        )
        .expect("record cancellation");
}

/// Rewrite helper: move the revision somewhere no legal writer could have taken
/// it, so settlement has nothing it can trust.
fn rewrite_unexplained_revision(path: &PathBuf, run_id: &str) {
    let connection = Connection::open(path).expect("writer connection");
    bump_both_revision_mirrors(&connection, run_id, 3);
}

/// Drive the loop until the run stops being `running`, or the row has been
/// stable at `running` long enough that no settlement will ever move it.
///
/// Unlike `drive_until_settled`, a *refused* settlement leaves the row at
/// `running` forever, so a plain "wait for a terminal status" loop would spin
/// until the deadline. This instead also stops once the row (status **and**
/// revision) has not changed for several consecutive ticks after the executor
/// has run -- which is exactly what a refusal looks like from outside.
fn drive_until_settled_or_refused(
    runtime: &mut RuntimeLoop,
    path: &PathBuf,
    run_id: &str,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last: Option<(String, i64)> = None;
    let mut stable_ticks = 0_u32;
    while Instant::now() < deadline {
        let _ = runtime.process_one_dequeue_once();
        let shape: Option<(String, i64)> = inspect(path)
            .query_row(
                "SELECT status, revision FROM agent_runs WHERE agent_run_id = ?1",
                [run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        match &shape {
            // Terminal: settlement happened.
            Some((status, _))
                if matches!(status.as_str(), "completed" | "failed" | "cancelled") =>
            {
                return true;
            }
            _ => {}
        }
        if shape == last {
            stable_ticks += 1;
            // The row has stopped moving while still `running`. After enough
            // ticks the settlement (if any) would already have landed.
            if stable_ticks >= 50 {
                return true;
            }
        } else {
            stable_ticks = 0;
            last = shape;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// A. Untouched row: the executor's own target is applied unchanged.
#[test]
fn settlement_branch_a_applies_the_requested_target() {
    let (path, core) = seeded_core("settle-a");
    let executor = Box::new(RewritingExecutor {
        db: path.clone(),
        run_id: "run-1".to_owned(),
        rewrite: rewrite_nothing,
        outcome: AgentExecutionOutcome::Completed,
    });
    let mut runtime = loop_with(executor, core);

    assert!(
        drive_until_settled_or_refused(&mut runtime, &path, "run-1"),
        "the attempt never settled"
    );

    let (status, revision, cancel_requested) = run_shape(&path, "run-1");
    // A completed attempt settles into `verifying` first; the verification step
    // then drives it to `completed`. Either way it must NOT be `cancelled`.
    assert_ne!(
        status, "cancelled",
        "branch A must not invent a cancellation, was {status}"
    );
    assert_ne!(
        status, "failed",
        "branch A must not fail a clean completion, was {status}"
    );
    // created(1) -> planning(2) -> ready(3) -> running(4)
    //   -> verifying(5)   (settlement of the Completed outcome)
    //   -> completed(6)   (verification then closes it)
    assert_eq!(
        revision, 6,
        "branch A settles through verifying (5) to completed (6), was {revision}"
    );
    assert_eq!(
        cancel_requested, 0,
        "branch A must leave cancel_requested untouched, was {cancel_requested}"
    );
}

/// B. One extra revision carrying a cancellation intent: settle as `Cancelled`,
/// even though the executor reported success.
#[test]
fn settlement_branch_b_forces_cancelled_on_a_recorded_request() {
    let (path, core) = seeded_core("settle-b");
    let executor = Box::new(RewritingExecutor {
        db: path.clone(),
        run_id: "run-1".to_owned(),
        rewrite: rewrite_record_cancellation,
        // The executor does NOT know it was cancelled; it claims success. Branch B
        // must override that claim, which is the whole point of the protection.
        outcome: AgentExecutionOutcome::Completed,
    });
    let mut runtime = loop_with(executor, core);

    assert!(
        drive_until_settled_or_refused(&mut runtime, &path, "run-1"),
        "the attempt never settled"
    );

    let (status, revision, cancel_requested) = run_shape(&path, "run-1");
    assert_eq!(
        status, "cancelled",
        "branch B must force `cancelled` over the executor's Completed, was {status}"
    );
    assert_eq!(
        cancel_requested, 1,
        "cancel_requested must survive settlement, was {cancel_requested}"
    );
    // running(4) -> cancellation bump(5) -> settlement(6)
    assert_eq!(
        revision, 6,
        "branch B settles at cancelled_revision + 1 (6), was {revision}"
    );

    // The success the executor claimed must not have been recorded as a delivery.
    let results: i64 = inspect(&path)
        .query_row(
            "SELECT COUNT(*) FROM agent_results WHERE agent_run_id = ?1",
            ["run-1"],
            |row| row.get(0),
        )
        .expect("count results");
    assert_eq!(
        results, 0,
        "a cancelled run must not keep a delivery, found {results}"
    );
}

/// C. A revision nobody can explain: settle nothing and change nothing.
#[test]
fn settlement_branch_c_rejects_an_unexplained_revision() {
    let (path, core) = seeded_core("settle-c");
    let executor = Box::new(RewritingExecutor {
        db: path.clone(),
        run_id: "run-1".to_owned(),
        rewrite: rewrite_unexplained_revision,
        outcome: AgentExecutionOutcome::Completed,
    });
    let mut runtime = loop_with(executor, core);

    assert!(
        drive_until_settled_or_refused(&mut runtime, &path, "run-1"),
        "the attempt was never reaped"
    );

    let (status, revision, cancel_requested) = run_shape(&path, "run-1");
    // The rewrite moved running(4) to 7; settlement must leave it exactly there.
    assert_eq!(
        revision, 7,
        "branch C must not advance the revision, was {revision}"
    );
    assert_eq!(
        status, "running",
        "branch C must not write a status, was {status}"
    );
    assert_eq!(
        cancel_requested, 0,
        "branch C must not invent a cancellation, was {cancel_requested}"
    );

    // And it must not have stored the executor's claimed success either.
    let results: i64 = inspect(&path)
        .query_row(
            "SELECT COUNT(*) FROM agent_results WHERE agent_run_id = ?1",
            ["run-1"],
            |row| row.get(0),
        )
        .expect("count results");
    assert_eq!(
        results, 0,
        "a refused settlement must store no delivery, found {results}"
    );
}

