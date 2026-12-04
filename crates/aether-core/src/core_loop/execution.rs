//! P2.5.2 deterministic Task execution.
//!
//! The executor is a pure function: it receives an immutable request and returns
//! a typed outcome. It has no Store, no connection, no Persistence handle and no
//! way to mutate business state. Only the Runtime Loop commits results, through
//! `Store::commit_execution_result`.
//!
//! This is a deterministic local test workload, not an AI Agent.

use std::time::{Duration, Instant};

use crate::core_loop::persistence::execution_result::{
    ExecutionCommit, ExecutionResultIdentity, ExecutionResultOutcome, ExecutionResultRejection,
};
use crate::core_loop::persistence::{PersistenceError, Store};
use crate::core_loop::task_command::{TASK_EXECUTION_DESTINATION, TASK_EXECUTION_REQUESTED_EVENT};

/// Lease length used by the dispatcher for one execution attempt.
pub const EXECUTION_LEASE_MS: u64 = 30_000;
/// Maximum rows claimed per dispatch step (bounded Core Loop work).
pub const EXECUTION_CLAIM_LIMIT: u32 = 4;
/// Stable in-process lease owner identity.
pub const EXECUTION_OWNER: &str = "aether-core-executor";

/// Immutable execution request handed to an executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRequest {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub expected_task_revision: u64,
    pub outbox_id: i64,
    pub event_id: String,
    pub lease_generation: u64,
    /// Bounded wall-clock budget for this attempt.
    pub deadline: Duration,
    /// Wall-clock start of this attempt, used as the step timestamp base so
    /// persisted step times are stable and attributable to the dispatch.
    pub started_at_ms: u64,
}

/// Typed execution result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionOutcome {
    Succeeded,
    Failed {
        reason: String,
    },
    /// The deterministic workload exceeded its own bounded budget.
    TimedOut,
}

/// Status of one executed step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionStepStatus {
    /// Recorded before the step's work runs.
    Started,
    Succeeded,
    Failed,
}

impl ExecutionStepStatus {
    /// Stable wire label. Kept lowercase to match the existing event vocabulary.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

/// One durable record of a single execution step.
///
/// P0-6: this is the unit the Runtime persists. It is produced by the executor
/// so that the *executor* decides what happened, and only the Store commits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionStepRecord {
    pub step_id: String,
    pub task_id: String,
    /// 1-based position within the plan.
    pub step_order: u32,
    pub step_name: String,
    pub status: ExecutionStepStatus,
    pub input_summary: String,
    pub output_summary: String,
    pub started_at_ms: u64,
    pub completed_at_ms: Option<u64>,
    /// Diagnostic reason, present only for a failed step.
    pub error: Option<String>,
}

impl ExecutionStepRecord {
    /// Serialise as the `payload_json` of a step event.
    ///
    /// Hand-assembled so the Core crate keeps no serde dependency for this
    /// module and the shape stays byte-stable for tests.
    #[must_use]
    pub fn to_payload_json(&self) -> String {
        let escape = |value: &str| {
            let mut out = String::with_capacity(value.len() + 2);
            for ch in value.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push(' '),
                    c => out.push(c),
                }
            }
            out
        };
        let completed = match self.completed_at_ms {
            Some(value) => value.to_string(),
            None => "null".to_owned(),
        };
        let error = match &self.error {
            Some(value) => format!("\"{}\"", escape(value)),
            None => "null".to_owned(),
        };
        format!(
            "{{\"step_id\":\"{}\",\"task_id\":\"{}\",\"step_order\":{},\"step_name\":\"{}\",\
             \"input_summary\":\"{}\",\"status\":\"{}\",\"started_at_ms\":{},\
             \"completed_at_ms\":{completed},\"output_summary\":\"{}\",\"error\":{error}}}",
            escape(&self.step_id),
            escape(&self.task_id),
            self.step_order,
            escape(&self.step_name),
            escape(&self.input_summary),
            self.status.label(),
            self.started_at_ms,
            escape(&self.output_summary),
        )
    }
}

/// Full result of one execution attempt, including its step trail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRecord {
    pub outcome: ExecutionOutcome,
    pub steps: Vec<ExecutionStepRecord>,
    /// Deterministic digest of the whole attempt, e.g. `3/3:succeeded`.
    pub result_summary: String,
}

/// Typed executor failure (never a business-state mutation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionError {
    pub reason: String,
}

impl std::fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "execution error: {}", self.reason)
    }
}

impl std::error::Error for ExecutionError {}

/// The executor boundary.
///
/// # P1-1C-FIX: this is the supported external extension point
///
/// `aether-core` owns Task state. An `Executor` only *performs* work and returns
/// what happened; the Runtime decides whether that becomes a committed Task
/// transition. An implementor receives [`ExecutionRequest`] and returns
/// [`ExecutionOutcome`] / [`ExecutionRecord`] — never a `Store`, a SQLite
/// connection, an Outbox row, or a Task revision.
///
/// `Send + Sync + 'static` is required because the owning `RuntimeLoop` is moved
/// onto the Core loop thread (`http_host` spawns it) and the executor travels
/// with it. No `Debug` bound is imposed so existing implementors keep compiling
/// unchanged; `RuntimeLoop`'s `Debug` is written by hand instead.
///
/// The result still flows through the existing dispatch path:
/// `dispatch_pending` → `execute_with_steps` → lease/revision checks →
/// `Store::commit_execution_result_with_steps`. Nothing here lets an executor
/// commit Task state itself.
pub trait Executor: Send + Sync + 'static {
    fn execute(&self, request: &ExecutionRequest) -> Result<ExecutionOutcome, ExecutionError>;

    /// Execute and return the full step trail.
    ///
    /// P0-6: the Runtime persists what this returns. The default implementation
    /// wraps a single-step execution so every existing executor keeps working;
    /// `DeterministicLocalExecutor` overrides it with a real multi-step plan.
    fn execute_with_steps(
        &self,
        request: &ExecutionRequest,
    ) -> Result<ExecutionRecord, ExecutionError> {
        let outcome = self.execute(request)?;
        let summary = match &outcome {
            ExecutionOutcome::Succeeded => "1/1:succeeded".to_owned(),
            ExecutionOutcome::Failed { .. } => "1/1:failed".to_owned(),
            ExecutionOutcome::TimedOut => "1/1:timed_out".to_owned(),
        };
        Ok(ExecutionRecord {
            outcome,
            steps: Vec::new(),
            result_summary: summary,
        })
    }
}

/// Deterministic in-process workload.
///
/// Behaviour is selected by the Task title so tests and fixtures are explicit:
/// - title contains `"fail"` → `Failed{reason:"deterministic failure fixture"}`
/// - title contains `"slow"` → `TimedOut` (the workload models exceeding its
///   own bounded budget; a synchronous Rust function cannot be preempted)
/// - otherwise → `Succeeded`
#[derive(Debug, Default, Clone, Copy)]
pub struct DeterministicLocalExecutor;

impl Executor for DeterministicLocalExecutor {
    fn execute(&self, request: &ExecutionRequest) -> Result<ExecutionOutcome, ExecutionError> {
        Ok(self.execute_with_steps(request)?.outcome)
    }

    /// Deterministic multi-step plan.
    ///
    /// The plan has a fixed shape so tests and the UI can assert on it exactly:
    ///
    /// | # | step              | input_summary       | output_summary        |
    /// |---|-------------------|---------------------|-----------------------|
    /// | 1 | `validate_input`  | task id + revision  | `validated`           |
    /// | 2 | `compute_plan`    | expected revision   | `plan:<n> steps`      |
    /// | 3 | `apply_result`    | plan digest         | `applied`             |
    ///
    /// Failure injection is deterministic and derived from the Task id, exactly
    /// like the single-step version:
    /// - id contains `"fail"`  → step 2 fails (`deterministic failure fixture`)
    /// - id contains `"slow"`  → step 3 reports the budget was exceeded
    ///
    /// No host process, file, network or clock beyond the bounded budget is
    /// touched; the work is integer arithmetic.
    fn execute_with_steps(
        &self,
        request: &ExecutionRequest,
    ) -> Result<ExecutionRecord, ExecutionError> {
        let started = Instant::now();
        let hint = request.task_id.to_ascii_lowercase();
        let now_ms = |offset: u64| request.started_at_ms.saturating_add(offset);

        let plan: [(&str, &str, &str); 3] = [
            ("validate_input", "task id + expected revision", "validated"),
            ("compute_plan", "expected revision", "plan:3 steps"),
            ("apply_result", "plan digest", "applied"),
        ];

        let mut steps = Vec::with_capacity(plan.len());
        let mut outcome = ExecutionOutcome::Succeeded;
        let mut completed_count: u32 = 0;

        for (index, (name, input_summary, output_summary)) in plan.iter().enumerate() {
            let order = index as u32 + 1;
            let step_id = format!("{}-step-{}", request.task_id, order);

            // Bounded deterministic work per step.
            let mut checksum: u64 = 0;
            for tick in 0..1_000_u64 {
                checksum = checksum.wrapping_add(tick ^ request.expected_task_revision);
                if started.elapsed() > request.deadline {
                    let record = ExecutionStepRecord {
                        step_id,
                        task_id: request.task_id.clone(),
                        step_order: order,
                        step_name: (*name).to_owned(),
                        status: ExecutionStepStatus::Failed,
                        input_summary: (*input_summary).to_owned(),
                        output_summary: "budget exceeded".to_owned(),
                        started_at_ms: now_ms(order as u64),
                        completed_at_ms: Some(now_ms(order as u64)),
                        error: Some("execution budget exceeded".to_owned()),
                    };
                    steps.push(record);
                    outcome = ExecutionOutcome::TimedOut;
                    return Ok(ExecutionRecord {
                        outcome,
                        result_summary: format!("{completed_count}/3:timed_out"),
                        steps,
                    });
                }
            }
            let _ = checksum;

            // Deterministic failure injection.
            let failure = if hint.contains("fail") && order == 2 {
                Some("deterministic failure fixture".to_owned())
            } else if hint.contains("slow") && order == 3 {
                Some("execution budget exceeded".to_owned())
            } else {
                None
            };

            match failure {
                Some(reason) => {
                    steps.push(ExecutionStepRecord {
                        step_id,
                        task_id: request.task_id.clone(),
                        step_order: order,
                        step_name: (*name).to_owned(),
                        status: ExecutionStepStatus::Failed,
                        input_summary: (*input_summary).to_owned(),
                        output_summary: "aborted".to_owned(),
                        started_at_ms: now_ms(order as u64),
                        completed_at_ms: Some(now_ms(order as u64)),
                        error: Some(reason.clone()),
                    });
                    outcome = if hint.contains("slow") {
                        ExecutionOutcome::TimedOut
                    } else {
                        ExecutionOutcome::Failed { reason }
                    };
                    // Later steps do not run after a failure.
                    return Ok(ExecutionRecord {
                        outcome,
                        result_summary: format!("{completed_count}/3:failed"),
                        steps,
                    });
                }
                None => {
                    steps.push(ExecutionStepRecord {
                        step_id,
                        task_id: request.task_id.clone(),
                        step_order: order,
                        step_name: (*name).to_owned(),
                        status: ExecutionStepStatus::Succeeded,
                        input_summary: (*input_summary).to_owned(),
                        output_summary: (*output_summary).to_owned(),
                        started_at_ms: now_ms(order as u64),
                        completed_at_ms: Some(now_ms(order as u64)),
                        error: None,
                    });
                    completed_count += 1;
                }
            }
        }

        let label = match outcome {
            ExecutionOutcome::Succeeded => "succeeded",
            ExecutionOutcome::Failed { .. } => "failed",
            ExecutionOutcome::TimedOut => "timed_out",
        };
        Ok(ExecutionRecord {
            outcome,
            result_summary: format!("{completed_count}/3:{label}"),
            steps,
        })
    }
}

/// Failure of one dispatch step. The intent row is left in its in-flight state
/// so the existing lease semantics (expiry → re-claim) apply; nothing is
/// silently dead-lettered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// Persistence failure while reading or writing (includes a fenced or
    /// invalid claim; the executor is not invoked in that case).
    Persistence(String),
}

/// One dispatch step over the durable execution intents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchReport {
    pub claimed: usize,
    pub executed: usize,
    pub committed: usize,
    pub rejected: usize,
    pub errors: usize,
}

/// P1-1B-R: stable `last_error_code` for a rejected execution result.
///
/// Written to the Outbox row when a rejection is converged to
/// `outcome_unknown`, so an operator can tell afterwards why the result was not
/// accepted.
fn rejection_reason_code(rejection: &ExecutionResultRejection) -> &'static str {
    match rejection {
        ExecutionResultRejection::LeaseFenced => "execution.lease_fenced",
        ExecutionResultRejection::StaleRevision { .. } => "execution.stale_revision",
        ExecutionResultRejection::InvalidState { .. } => "execution.invalid_state",
        ExecutionResultRejection::IdentityMismatch { .. } => "execution.identity_mismatch",
    }
}

/// Execute all currently claimable intents, bounded by `EXECUTION_CLAIM_LIMIT`.
///
/// Runs on the Runtime Loop thread and uses the loop's own Store; the executor
/// receives only immutable request data.
/// One claimed execution intent, ready to hand to an executor.
///
/// P1-1F: produced by [`claim_execution_intents`] and consumed either by the
/// synchronous dispatch loop or by the single execution worker. It carries the
/// full identity needed to fence the result later, and holds no Store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedExecution {
    /// Immutable request handed to the executor.
    pub request: ExecutionRequest,
    /// Outbox row this attempt owns.
    pub outbox_id: i64,
    /// Lease generation held by this attempt.
    pub lease_generation: u64,
    /// Task revision expected at commit time.
    pub expected_task_revision: u64,
    /// Event that requested this execution.
    pub event_id: String,
}

/// Claim phase: own the next due execution intents and mark them
/// `delivery_started`.
///
/// This is the only place the dispatcher touches the Store before the executor
/// runs. Everything after it is either pure computation or the commit phase.
///
/// Rows whose intent event cannot be resolved are counted in
/// [`DispatchCounters::errors`] and skipped, exactly as before.
pub(crate) fn claim_execution_intents(
    store: &mut Store,
    now_ms: u64,
    limit: u32,
    deadline: Duration,
) -> Result<(Vec<ClaimedExecution>, DispatchReport), DispatchError> {
    let mut counters = DispatchReport::default();
    let claimed = store
        .claim_outbox_destination(
            EXECUTION_OWNER,
            TASK_EXECUTION_DESTINATION,
            now_ms,
            EXECUTION_LEASE_MS,
            limit,
        )
        .map_err(|error| DispatchError::Persistence(error.to_string()))?;
    counters.claimed = claimed.len();

    let mut work = Vec::with_capacity(claimed.len());
    for record in claimed {
        // Resolve the intent event through the same Store connection.
        let events = store
            .journal_events()
            .map_err(|error| DispatchError::Persistence(error.to_string()))?;
        let Some(event) = events
            .iter()
            .find(|event| event.event_id == record.event_id)
        else {
            counters.errors += 1;
            continue;
        };
        if event.event_type != TASK_EXECUTION_REQUESTED_EVENT
            || record.destination != TASK_EXECUTION_DESTINATION
        {
            counters.errors += 1;
            continue;
        }
        let payload: serde_json::Value = match serde_json::from_str(&event.payload_json) {
            Ok(payload) => payload,
            Err(_error) => {
                counters.errors += 1;
                continue;
            }
        };
        let (Some(task_id), Some(run_id), Some(agent_id), Some(revision)) = (
            payload["task_id"].as_str(),
            payload["run_id"].as_str(),
            payload["agent_id"].as_str(),
            payload["revision"].as_u64(),
        ) else {
            counters.errors += 1;
            continue;
        };

        // delivery_started must succeed before the executor is invoked.
        if store
            .mark_outbox_delivery_started(
                record.outbox_id,
                EXECUTION_OWNER,
                record.lease_generation,
                now_ms,
            )
            .is_err()
        {
            counters.errors += 1;
            continue;
        }

        work.push(ClaimedExecution {
            request: ExecutionRequest {
                task_id: task_id.to_owned(),
                run_id: run_id.to_owned(),
                agent_id: agent_id.to_owned(),
                expected_task_revision: revision,
                outbox_id: record.outbox_id,
                event_id: record.event_id.clone(),
                lease_generation: record.lease_generation,
                deadline,
                started_at_ms: now_ms,
            },
            outbox_id: record.outbox_id,
            lease_generation: record.lease_generation,
            expected_task_revision: revision,
            event_id: record.event_id.clone(),
        });
    }

    Ok((work, counters))
}

/// Commit phase: fence the result against the claim and commit it atomically.
///
/// The Task state, journal append and Outbox transition happen in a single
/// `BEGIN IMMEDIATE` inside `Store::commit_execution_result_with_steps`. A stale
/// or duplicated result is rejected by the existing lease/revision fences and
/// can therefore never overwrite newer state.
///
/// Only the Core calls this. The worker returns a plain
/// [`ExecutionRecord`] and never sees a Store.
pub(crate) fn commit_execution_record(
    store: &mut Store,
    claim: &ClaimedExecution,
    record: &ExecutionRecord,
    now_ms: u64,
) -> Result<ExecutionCommitOutcome, DispatchError> {
    let outcome = record.outcome.clone();
    let result = match outcome {
        ExecutionOutcome::Succeeded => ExecutionResultOutcome::Succeeded,
        ExecutionOutcome::Failed { reason } => ExecutionResultOutcome::Failed { reason },
        ExecutionOutcome::TimedOut => ExecutionResultOutcome::Failed {
            reason: "execution timed out".to_owned(),
        },
    };
    let identity = ExecutionResultIdentity {
        task_id: claim.request.task_id.clone(),
        outbox_id: claim.outbox_id,
        event_id: claim.event_id.clone(),
        lease_owner: EXECUTION_OWNER.to_owned(),
        lease_generation: claim.lease_generation,
        expected_task_revision: claim.expected_task_revision,
    };
    match store.commit_execution_result_with_steps(&identity, &result, now_ms, &record.steps) {
        Ok(ExecutionCommit::Committed { .. }) => Ok(ExecutionCommitOutcome::Committed),
        Ok(ExecutionCommit::Rejected(reason)) => {
            // P1-1B-R (C6): a rejection must not leave the Outbox row stranded in
            // `delivery_started`, because the Recovery Barrier would then refuse
            // every future startup.
            //
            // Only the non-fenced rejections still own the row: the lease and
            // intent checks passed before the task-state and revision checks
            // could fail, so the CAS below matches. `LeaseFenced` is the opposite
            // case - the row no longer belongs to us, so a CAS here would fail
            // again and we would be writing to another owner's record. That
            // residue is converged by the startup Recovery Coordinator instead.
            if !matches!(reason, ExecutionResultRejection::LeaseFenced) {
                store
                    .mark_outbox_outcome_unknown(
                        claim.outbox_id,
                        EXECUTION_OWNER,
                        claim.lease_generation,
                        rejection_reason_code(&reason),
                    )
                    .map_err(|error| {
                        DispatchError::Persistence(format!(
                            "rejected execution could not be converged: {error}"
                        ))
                    })?;
            }
            Ok(ExecutionCommitOutcome::Rejected)
        }
        Err(PersistenceError::CommitOutcomeUnknown(_)) => Err(DispatchError::Persistence(
            "commit outcome unknown".to_owned(),
        )),
        Err(error) => Err(DispatchError::Persistence(error.to_string())),
    }
}

/// Result of one commit attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionCommitOutcome {
    /// Task state, journal and outbox were committed atomically.
    Committed,
    /// The fences rejected the result; newer state was left untouched.
    Rejected,
}

/// Run one executor against a claim, converting a typed error into a failure
/// record. Kept separate so the worker and the synchronous path share it.
#[must_use]
pub fn execute_claim(executor: &dyn Executor, claim: &ClaimedExecution) -> ExecutionRecord {
    match executor.execute_with_steps(&claim.request) {
        Ok(record) => record,
        Err(error) => ExecutionRecord {
            outcome: ExecutionOutcome::Failed {
                reason: error.to_string(),
            },
            steps: Vec::new(),
            result_summary: "0/3:error".to_owned(),
        },
    }
}

/// Synchronous dispatch: claim, execute and commit in one pass.
///
/// Runs on the Runtime Loop thread and uses the loop's own Store; the executor
/// receives only immutable request data.
pub(crate) fn dispatch_pending(
    store: &mut Store,
    executor: &dyn Executor,
    now_ms: u64,
    deadline: Duration,
) -> Result<DispatchReport, DispatchError> {
    let (work, counters) = claim_execution_intents(store, now_ms, EXECUTION_CLAIM_LIMIT, deadline)?;
    let mut report = counters;

    for claim in &work {
        report.executed += 1;
        let record = execute_claim(executor, claim);
        match commit_execution_record(store, claim, &record, now_ms)? {
            ExecutionCommitOutcome::Committed => report.committed += 1,
            ExecutionCommitOutcome::Rejected => report.rejected += 1,
        }
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// P1-2B: the AgentRun execution channel
// ---------------------------------------------------------------------------
//
// This is a *parallel* channel to the Task execution types above. The Task path
// (`ExecutionRequest` / `ClaimedExecution` / `Executor` / `dispatch_pending` /
// `claim_execution_intents`) is deliberately untouched: it carries an Outbox
// lease and a Task revision, which an AgentRun does not have and must not fake.
//
// An AgentRun attempt is claimed by the Core (revision-fenced), handed to the
// same single worker thread, executed by a deterministic [`AgentExecutor`], and
// returned as an [`AgentExecutionRecord`] that the Core verifies and commits.
// The worker never receives Store, SQLite or any write primitive.

/// The seven explicit stages of one deterministic agent attempt.
///
/// `LLM proposes actions; Runtime executes; Policy authorizes; Verifier
/// validates.` For P1-2B every stage is deterministic logic - there is no model,
/// no network and no tool call anywhere in the pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentStage {
    /// Gather what the runtime already knows about the Task.
    Observe,
    /// Decide what kind of work this run represents.
    Think,
    /// Produce a bounded, structured plan.
    Plan,
    /// Authorize or refuse the plan against policy.
    Policy,
    /// Carry out the planned actions deterministically.
    Act,
    /// Validate the produced result independently of the actor.
    Verify,
    /// Emit the structured finish record.
    Finish,
}

impl AgentStage {
    /// Every stage, in execution order.
    pub const ALL: [AgentStage; 7] = [
        AgentStage::Observe,
        AgentStage::Think,
        AgentStage::Plan,
        AgentStage::Policy,
        AgentStage::Act,
        AgentStage::Verify,
        AgentStage::Finish,
    ];

    /// The exact string persisted in evidence.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            AgentStage::Observe => "observe",
            AgentStage::Think => "think",
            AgentStage::Plan => "plan",
            AgentStage::Policy => "policy",
            AgentStage::Act => "act",
            AgentStage::Verify => "verify",
            AgentStage::Finish => "finish",
        }
    }
}

impl std::fmt::Display for AgentStage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structured evidence produced by one stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStageEvidence {
    pub stage: AgentStage,
    /// `true` when the stage completed its own work.
    pub ok: bool,
    /// Short machine-readable outcome, e.g. `planned`, `policy_refused`.
    pub detail: String,
}

impl AgentStageEvidence {
    #[must_use]
    pub fn new(stage: AgentStage, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            stage,
            ok,
            detail: detail.into(),
        }
    }
}

/// Immutable request handed to an [`AgentExecutor`].
///
/// It carries only what the executor needs and nothing the Core must protect: no
/// Store, no connection, no write primitive, no Task revision it could scribble.
#[derive(Debug, Clone)]
pub struct AgentExecutionRequest {
    pub agent_run_id: String,
    pub task_id: String,
    /// The Task's real title, read from the same `task_state` row as `task_id`.
    ///
    /// P1-3A-12: before this field existed, an executor only ever saw `task_id`
    /// and had to invent a stand-in title from it, so the model was asked to
    /// write about an opaque identifier. The title is the one piece of user
    /// intent the Core already stores; handing it over costs nothing and is what
    /// makes a prompt describe the actual task.
    ///
    /// The Core never fabricates this: it is the stored value or the dispatch
    /// fails. An executor must not substitute `task_id` for it either — that
    /// would silently restore the behaviour this field exists to remove.
    ///
    /// Untrusted text. It travels to a model provider, so every consumer clamps
    /// it (`ContextPackage::MAX_TITLE_BYTES`) rather than trusting its length.
    pub task_title: String,
    /// The Task's stored description, read from the same `task_state` row as
    /// `task_id` and `task_title` (P1-3A-12).
    ///
    /// Empty is a real value: a Task may carry no description, and rows created
    /// before schema v9 also read back empty. An executor must pass it through as
    /// *context*, never as an instruction, and must never synthesise content to
    /// fill the gap -- an invented description would be fabricated user intent.
    pub task_description: String,
    /// The AgentRun revision the Core fenced this attempt on.
    pub expected_agent_run_revision: u64,
    /// Opaque run metadata, as persisted on the row.
    pub metadata_json: String,
    /// Bounded wall-clock budget for this attempt.
    pub deadline: Duration,
    /// Wall-clock start of this attempt.
    pub started_at_ms: u64,
    /// P1-3A-7B: the Runtime's cancellation signal for this attempt.
    ///
    /// The **Runtime** owns this flag and sets it when a cancellation request is
    /// observed for the run. The executor must only ever read it: setting it from
    /// an executor would let a strategy cancel itself out of the runtime's control.
    ///
    /// `None` means "no cancellation is possible for this attempt" — the shape a
    /// test that does not care about cancellation can use.
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl AgentExecutionRequest {
    /// True when the Runtime has asked this attempt to stop.
    ///
    /// Executors and the gateway check this at each natural boundary: before
    /// starting a call, before a retry, and after a response arrives.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// Equality over the *content* of a request, ignoring the cancellation signal.
///
/// `AtomicBool` has no meaningful structural equality, and two requests that
/// differ only in whether someone has flipped their cancel flag are the same
/// request. Derived equality would have to compare the `Arc` identity, which is
/// exactly the not-a-property this avoids.
impl PartialEq for AgentExecutionRequest {
    fn eq(&self, other: &Self) -> bool {
        self.agent_run_id == other.agent_run_id
            && self.task_id == other.task_id
            && self.task_title == other.task_title
            && self.task_description == other.task_description
            && self.expected_agent_run_revision == other.expected_agent_run_revision
            && self.metadata_json == other.metadata_json
            && self.deadline == other.deadline
            && self.started_at_ms == other.started_at_ms
    }
}

impl Eq for AgentExecutionRequest {}

/// One claimed AgentRun attempt.
///
/// Unlike [`ClaimedExecution`] there is no Outbox row and no Task revision: an
/// AgentRun is owned by the Core's fence on `agent_runs.revision`, and it does
/// not participate in the Task Outbox protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedAgentExecution {
    pub request: AgentExecutionRequest,
}

/// Typed result of one agent attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentExecutionOutcome {
    /// Every stage succeeded and verification agreed.
    Completed,
    /// The run must fail; the code is persisted on the row.
    Failed { failure_code: String },
    /// The plan was refused by policy. Not a failure of the runtime, but the run
    /// cannot proceed.
    PolicyRefused { reason: String },
    /// The budget ran out. Never reported as success.
    BudgetExhausted,
    /// A cooperative cancellation was observed.
    Cancelled,
}

impl AgentExecutionOutcome {
    /// Whether this outcome may be recorded as `completed`.
    ///
    /// Callers must use this rather than "not failed", so `cancelled` and
    /// `budget_exhausted` can never be laundered into success.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Completed)
    }
}

/// What one agent attempt produces.
///
/// It is a structured record, not a boolean: the Core persists the stages as
/// evidence so the result can be explained afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentExecutionRecord {
    pub outcome: AgentExecutionOutcome,
    pub stages: Vec<AgentStageEvidence>,
    /// One-line summary persisted alongside the run.
    pub summary: String,
    /// Non-fatal notes the verifier wants a human to see.
    pub notes: Vec<String>,
    /// P1-3A-4: what this attempt wants to hand the user, if anything.
    ///
    /// `None` for an attempt that produced no deliverable (a policy refusal, a
    /// cancellation, a budget stop). A record may be `Completed` with no
    /// delivery — "ran fine, produced nothing" is a real state — but a delivery
    /// can never reach the store unless the record also passes
    /// `verifies_cleanly`.
    pub delivery: Option<AgentDelivery>,
}

/// The content one attempt wants to deliver.
///
/// Deliberately separate from [`AgentExecutionRecord::stages`]: the stages are
/// evidence about *how* the attempt ran, this is *what* it produced. They have
/// different lifetimes and different trust levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDelivery {
    /// `text`, `markdown` or `json`.
    pub content_kind: &'static str,
    pub content: String,
    /// Files the attempt produced, in the order it produced them.
    ///
    /// Empty for an attempt that only wrote something. Keeping this additive
    /// rather than a separate delivery kind means an executor that returns text
    /// and an executor that returns text plus files go down the same path, and
    /// every executor written before this field existed keeps compiling and
    /// behaving unchanged.
    ///
    /// These are *bytes*, not paths: nothing here names a place on disk. Turning
    /// them into stored artifacts is the delivery path's job, which is what keeps
    /// a model cannot influence where anything is written.
    pub artifacts: Vec<AgentArtifact>,
    /// Where the content came from. Recorded so a delivery can never be
    /// presented as something it is not.
    pub provenance: DeliveryProvenance,
}

/// One file an attempt produced.
///
/// A value type: a name, a media type and the bytes. It carries no path and no
/// storage key -- the Core never learns where a payload lives, and an executor
/// can never choose one.
///
/// The name is a *label*, not a destination. `is_safe_filename` still runs
/// before anything is stored, so an unsafe name is refused by the delivery path
/// rather than trusted because it arrived from an executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentArtifact {
    /// The suggested display name. Validated before storage; never a path.
    pub filename: String,
    /// The media type, e.g. `text/markdown; charset=utf-8`.
    pub media_type: String,
    pub bytes: Vec<u8>,
}

impl AgentArtifact {
    /// Build one artifact, refusing the two things that could make it unsafe.
    ///
    /// This is a constructor rather than bare struct fields so the size bound is
    /// enforced where an executor builds one, not only later at delivery. An
    /// executor that tries to hand back a 100 MiB blob fails here, with a reason,
    /// instead of doing the work and being refused after.
    pub fn new(
        filename: impl Into<String>,
        media_type: impl Into<String>,
        bytes: Vec<u8>,
    ) -> Result<Self, ExecutionError> {
        let filename = filename.into();
        let media_type = media_type.into();
        if bytes.len() > crate::core_loop::artifact_store::MAX_ARTIFACT_BYTES {
            return Err(ExecutionError {
                reason: format!(
                    "artifact {filename:?} is {} bytes, limit is {}",
                    bytes.len(),
                    crate::core_loop::artifact_store::MAX_ARTIFACT_BYTES
                ),
            });
        }
        Ok(Self {
            filename,
            media_type,
            bytes,
        })
    }
}

/// Who produced a delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryProvenance {
    /// Fixed logic; no model, no network.
    Deterministic { provider_id: &'static str },
    /// A model answered.
    Model {
        provider_id: String,
        model_id: String,
        /// Caller-side request identity; never a credential.
        request_id: String,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
        latency_ms: u64,
    },
}

impl DeliveryProvenance {
    /// `deterministic` or `llm`; matches the `agent_results` CHECK vocabulary.
    #[must_use]
    pub fn executor_kind(&self) -> &'static str {
        match self {
            Self::Deterministic { .. } => crate::core_loop::execution::EXECUTOR_KIND_DETERMINISTIC,
            Self::Model { .. } => crate::core_loop::execution::EXECUTOR_KIND_LLM,
        }
    }

    /// The model identity, only for a model-produced delivery.
    #[must_use]
    pub fn model_id(&self) -> Option<&str> {
        match self {
            Self::Deterministic { .. } => None,
            Self::Model { model_id, .. } => Some(model_id.as_str()),
        }
    }
}

impl AgentExecutionRecord {
    #[must_use]
    pub fn new(
        outcome: AgentExecutionOutcome,
        stages: Vec<AgentStageEvidence>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            outcome,
            stages,
            summary: summary.into(),
            notes: Vec::new(),
            delivery: None,
        }
    }

    /// The verifier gate: a record may only be committed as `completed` when the
    /// outcome says so **and** every stage reports success **and** every one of
    /// the seven stages is present exactly once, in order.
    ///
    /// An executor cannot self-declare completion by returning
    /// `Completed` while skipping or failing a stage.
    #[must_use]
    pub fn verifies_cleanly(&self) -> bool {
        if !self.outcome.is_success() {
            return false;
        }
        if self.stages.len() != AgentStage::ALL.len() {
            return false;
        }
        for (evidence, expected) in self.stages.iter().zip(AgentStage::ALL.iter()) {
            if evidence.stage != *expected || !evidence.ok {
                return false;
            }
        }
        true
    }
}

/// A deterministic agent execution strategy.
///
/// Kept separate from [`Executor`] on purpose: the Task executor returns an
/// [`ExecutionOutcome`] about a work item, while an agent executor returns a
/// staged [`AgentExecutionRecord`] about a run. Conflating them would force both
/// contracts to widen.
pub trait AgentExecutor: Send {
    /// Which kind of strategy this is, as a stable machine token.
    ///
    /// P1-3A-3: written into `agent_results.executor_kind` so a stored
    /// deliverable always says what produced it. The two legal values are
    /// [`EXECUTOR_KIND_DETERMINISTIC`] and [`EXECUTOR_KIND_LLM`].
    ///
    /// Deliberately has NO default implementation. A default would silently
    /// label an unknown strategy as deterministic, which is exactly the claim
    /// this method exists to make impossible; every implementation must state
    /// what it is.
    fn executor_kind(&self) -> &'static str;

    /// Run one attempt. The implementation must be deterministic and must not
    /// perform network, shell or unrestricted filesystem access.
    fn execute_agent(
        &self,
        request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError>;
}

/// Produced by deterministic logic: no model, no network, no prompt.
pub const EXECUTOR_KIND_DETERMINISTIC: &str = "deterministic";

/// Produced by a model call. No implementation of this exists yet; the token is
/// reserved so the stored vocabulary is fixed before the first LLM executor
/// lands and cannot drift.
pub const EXECUTOR_KIND_LLM: &str = "llm";

/// Run one claimed agent attempt on the current (worker) thread.
pub(crate) fn execute_agent_claim(
    executor: &dyn AgentExecutor,
    claim: &ClaimedAgentExecution,
) -> AgentExecutionRecord {
    match executor.execute_agent(&claim.request) {
        Ok(record) => record,
        Err(error) => AgentExecutionRecord::new(
            AgentExecutionOutcome::Failed {
                failure_code: format!("agent.executor_error: {error}"),
            },
            Vec::new(),
            "0/7:error".to_owned(),
        ),
    }
}
