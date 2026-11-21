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
    ExecutionCommit, ExecutionResultIdentity, ExecutionResultOutcome,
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
pub trait Executor {
    fn execute(&self, request: &ExecutionRequest) -> Result<ExecutionOutcome, ExecutionError>;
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
        let started = Instant::now();
        // Deterministic, side-effect free workload bounded by the request budget.
        let mut checksum: u64 = 0;
        for index in 0..1_000_u64 {
            checksum = checksum.wrapping_add(index ^ request.expected_task_revision);
            if started.elapsed() > request.deadline {
                return Ok(ExecutionOutcome::TimedOut);
            }
        }
        let hint = request.task_id.to_ascii_lowercase();
        if hint.contains("fail") {
            return Ok(ExecutionOutcome::Failed {
                reason: "deterministic failure fixture".to_owned(),
            });
        }
        if hint.contains("slow") {
            return Ok(ExecutionOutcome::TimedOut);
        }
        let _ = checksum;
        Ok(ExecutionOutcome::Succeeded)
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

/// Execute all currently claimable intents, bounded by `EXECUTION_CLAIM_LIMIT`.
///
/// Runs on the Runtime Loop thread and uses the loop's own Store; the executor
/// receives only immutable request data.
pub(crate) fn dispatch_pending(
    store: &mut Store,
    executor: &dyn Executor,
    now_ms: u64,
    deadline: Duration,
) -> Result<DispatchReport, DispatchError> {
    let mut report = DispatchReport::default();
    let claimed = store
        .claim_outbox_destination(
            EXECUTION_OWNER,
            TASK_EXECUTION_DESTINATION,
            now_ms,
            EXECUTION_LEASE_MS,
            EXECUTION_CLAIM_LIMIT,
        )
        .map_err(|error| DispatchError::Persistence(error.to_string()))?;
    report.claimed = claimed.len();

    for record in claimed {
        // Resolve the intent event through the same Store connection.
        let events = store
            .journal_events()
            .map_err(|error| DispatchError::Persistence(error.to_string()))?;
        let Some(event) = events
            .iter()
            .find(|event| event.event_id == record.event_id)
        else {
            report.errors += 1;
            continue;
        };
        if event.event_type != TASK_EXECUTION_REQUESTED_EVENT
            || record.destination != TASK_EXECUTION_DESTINATION
        {
            report.errors += 1;
            continue;
        }
        let payload: serde_json::Value = match serde_json::from_str(&event.payload_json) {
            Ok(payload) => payload,
            Err(error) => {
                report.errors += 1;
                let _ = error;
                continue;
            }
        };
        let (Some(task_id), Some(run_id), Some(agent_id), Some(revision)) = (
            payload["task_id"].as_str(),
            payload["run_id"].as_str(),
            payload["agent_id"].as_str(),
            payload["revision"].as_u64(),
        ) else {
            report.errors += 1;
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
            report.errors += 1;
            continue;
        }

        let request = ExecutionRequest {
            task_id: task_id.to_owned(),
            run_id: run_id.to_owned(),
            agent_id: agent_id.to_owned(),
            expected_task_revision: revision,
            outbox_id: record.outbox_id,
            event_id: record.event_id.clone(),
            lease_generation: record.lease_generation,
            deadline,
        };
        report.executed += 1;

        let outcome = match executor.execute(&request) {
            Ok(outcome) => outcome,
            Err(error) => ExecutionOutcome::Failed {
                reason: error.to_string(),
            },
        };
        let result = match outcome {
            ExecutionOutcome::Succeeded => ExecutionResultOutcome::Succeeded,
            ExecutionOutcome::Failed { reason } => ExecutionResultOutcome::Failed { reason },
            ExecutionOutcome::TimedOut => ExecutionResultOutcome::Failed {
                reason: "execution timed out".to_owned(),
            },
        };
        let identity = ExecutionResultIdentity {
            task_id: request.task_id.clone(),
            outbox_id: record.outbox_id,
            event_id: record.event_id.clone(),
            lease_owner: EXECUTION_OWNER.to_owned(),
            lease_generation: record.lease_generation,
            expected_task_revision: request.expected_task_revision,
        };
        match store.commit_execution_result(&identity, &result, now_ms) {
            Ok(ExecutionCommit::Committed { .. }) => report.committed += 1,
            Ok(ExecutionCommit::Rejected(_)) => report.rejected += 1,
            Err(PersistenceError::CommitOutcomeUnknown(_)) => {
                return Err(DispatchError::Persistence(
                    "commit outcome unknown".to_owned(),
                ))
            }
            Err(error) => return Err(DispatchError::Persistence(error.to_string())),
        }
    }
    Ok(report)
}
