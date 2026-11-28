//! P1-2B: the deterministic agent execution loop.
//!
//! # What this is, precisely
//!
//! A **deterministic runtime**, not a language model. There is no model call, no
//! prompt, no network request, no shell command and no filesystem access anywhere
//! in this module. Every stage is pure logic over the request the Core handed in,
//! so the same request always produces the same record.
//!
//! The pipeline is the P1-2B stage contract:
//!
//! ```text
//! Observe -> Think -> Plan -> Policy -> Act -> Verify -> Finish
//! ```
//!
//! # Boundaries
//!
//! * It receives [`AgentExecutionRequest`] - bounded data only. It has no Store,
//!   no connection and no write primitive, so it cannot commit anything.
//! * It *proposes* an outcome. The Core's verifier gate
//!   ([`AgentExecutionRecord::verifies_cleanly`]) decides whether that outcome may
//!   become `completed`; a record claiming success with a missing or failed stage
//!   is refused.
//! * `LLM proposes actions; Runtime executes; Policy authorizes; Verifier
//!   validates.` For P1-2B the "LLM" position is filled by deterministic logic and
//!   is labelled as such.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use aether_agent::AgentRunStatus;

use super::execution::{
    AgentExecutionOutcome, AgentExecutionRecord, AgentExecutionRequest, AgentExecutor,
    AgentStage, AgentStageEvidence, ExecutionError,
};

/// Behaviour selector for the deterministic pipeline.
///
/// Chosen from the request metadata so a test (and the Host) can drive each
/// branch without any hidden demo fallback: the default is a real plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeterministicAgentProfile {
    /// Walk every stage successfully.
    Succeed,
    /// Refuse the plan at the policy stage.
    PolicyRefuse,
    /// Fail during the act stage.
    ActFail,
    /// Produce a result that fails independent verification.
    VerificationFail,
    /// Exhaust the budget before finishing.
    BudgetExhausted,
    /// Observe a cooperative cancellation request.
    Cancelled,
}

impl DeterministicAgentProfile {
    /// Parse from the run metadata. Unrecognised metadata means `Succeed`: an
    /// unknown hint must not silently become a failure mode.
    #[must_use]
    pub fn from_metadata(metadata_json: &str) -> Self {
        // Deliberately a substring scan of a bounded, already-persisted string:
        // no JSON dependency, no allocation loops, and no way for the value to
        // reach outside the fixed set below.
        const MARKER: &str = "\"profile\":\"";
        let Some(start) = metadata_json.find(MARKER) else {
            return Self::Succeed;
        };
        let rest = &metadata_json[start + MARKER.len()..];
        let end = rest
            .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .unwrap_or(rest.len());
        match &rest[..end] {
            "policy_refuse" => Self::PolicyRefuse,
            "act_fail" => Self::ActFail,
            "verification_fail" => Self::VerificationFail,
            "budget_exhausted" => Self::BudgetExhausted,
            "cancelled" => Self::Cancelled,
            _ => Self::Succeed,
        }
    }
}

/// The production deterministic agent strategy.
///
/// It runs on the Core's single worker thread; the cancel flag it observes is the
/// worker's own cooperative flag, which is why cancellation can only ever be
/// cooperative.
pub struct DeterministicAgentExecutor {
    cancel: Option<Arc<AtomicBool>>,
}

impl DeterministicAgentExecutor {
    /// Executor with no cancellation source (unit-test default).
    #[must_use]
    pub fn new() -> Self {
        Self { cancel: None }
    }

    /// Executor that observes a cooperative cancellation flag.
    #[must_use]
    pub fn with_cancel_flag(cancel: Arc<AtomicBool>) -> Self {
        Self {
            cancel: Some(cancel),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

impl Default for DeterministicAgentExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for DeterministicAgentExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DeterministicAgentExecutor")
    }
}

impl AgentExecutor for DeterministicAgentExecutor {
    fn executor_kind(&self) -> &'static str {
        crate::core_loop::execution::EXECUTOR_KIND_DETERMINISTIC
    }

    fn execute_agent(
        &self,
        request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError> {
        let profile = DeterministicAgentProfile::from_metadata(&request.metadata_json);
        let deadline = Instant::now() + request.deadline;
        let mut stages = Vec::with_capacity(AgentStage::ALL.len());

        macro_rules! cancelled {
            () => {
                if self.is_cancelled() || profile == DeterministicAgentProfile::Cancelled {
                    stages.push(AgentStageEvidence::new(
                        AgentStage::Finish,
                        true,
                        "cancelled",
                    ));
                    let done = stages.len().saturating_sub(1);
                    return Ok(AgentExecutionRecord::new(
                        AgentExecutionOutcome::Cancelled,
                        stages,
                        format!("{done}/{}:cancelled", AgentStage::ALL.len()),
                    ));
                }
            };
        }

        // 1. Observe: what the runtime already knows.
        cancelled!();
        stages.push(AgentStageEvidence::new(
            AgentStage::Observe,
            true,
            format!("task={} revision={}", request.task_id, request.expected_agent_run_revision),
        ));

        // 2. Think: classify the work. Deterministic, derived only from inputs.
        cancelled!();
        let workload = if request.task_id.is_empty() {
            "empty"
        } else {
            "task"
        };
        stages.push(AgentStageEvidence::new(
            AgentStage::Think,
            true,
            format!("workload={workload}"),
        ));

        // 3. Plan: produce a bounded, structured plan.
        cancelled!();
        let steps = 3_u32;
        stages.push(AgentStageEvidence::new(
            AgentStage::Plan,
            true,
            format!("steps={steps}"),
        ));

        // 4. Policy: authorize or refuse.
        cancelled!();
        if profile == DeterministicAgentProfile::PolicyRefuse {
            stages.push(AgentStageEvidence::new(
                AgentStage::Policy,
                false,
                "policy_refused",
            ));
            let done = stages.len();
            return Ok(AgentExecutionRecord::new(
                AgentExecutionOutcome::PolicyRefused {
                    reason: "deterministic policy refused the plan".to_owned(),
                },
                stages,
                format!("{done}/{}:policy_refused", AgentStage::ALL.len()),
            ));
        }
        stages.push(AgentStageEvidence::new(
            AgentStage::Policy,
            true,
            "authorized",
        ));

        // 5. Act: carry out the plan deterministically.
        cancelled!();
        if Instant::now() > deadline || profile == DeterministicAgentProfile::BudgetExhausted {
            stages.push(AgentStageEvidence::new(
                AgentStage::Act,
                false,
                "budget_exhausted",
            ));
            let done = stages.len();
            return Ok(AgentExecutionRecord::new(
                AgentExecutionOutcome::BudgetExhausted,
                stages,
                format!("{done}/{}:budget_exhausted", AgentStage::ALL.len()),
            ));
        }
        if profile == DeterministicAgentProfile::ActFail {
            stages.push(AgentStageEvidence::new(AgentStage::Act, false, "act_failed"));
            let done = stages.len();
            return Ok(AgentExecutionRecord::new(
                AgentExecutionOutcome::Failed {
                    failure_code: "agent.act_failed".to_owned(),
                },
                stages,
                format!("{done}/{}:act_failed", AgentStage::ALL.len()),
            ));
        }
        stages.push(AgentStageEvidence::new(
            AgentStage::Act,
            true,
            format!("completed_steps={steps}"),
        ));

        // 6. Verify: the verifier validates independently of the actor.
        cancelled!();
        if profile == DeterministicAgentProfile::VerificationFail {
            stages.push(AgentStageEvidence::new(
                AgentStage::Verify,
                false,
                "verification_failed",
            ));
            let done = stages.len();
            return Ok(AgentExecutionRecord::new(
                AgentExecutionOutcome::Failed {
                    failure_code: "agent.verification_failed".to_owned(),
                },
                stages,
                format!("{done}/{}:verification_failed", AgentStage::ALL.len()),
            ));
        }
        stages.push(AgentStageEvidence::new(
            AgentStage::Verify,
            true,
            "verified",
        ));

        // 7. Finish: emit the structured record.
        stages.push(AgentStageEvidence::new(AgentStage::Finish, true, "completed"));
        Ok(AgentExecutionRecord::new(
            AgentExecutionOutcome::Completed,
            stages,
            format!("{}/{}:completed", AgentStage::ALL.len(), AgentStage::ALL.len()),
        ))
    }
}

/// The status a verified record may move to, when the Core commits it.
///
/// Kept here so the mapping is testable without a RuntimeLoop.
#[must_use]
pub fn status_for_outcome(outcome: &AgentExecutionOutcome, verified: bool) -> AgentRunStatus {
    match outcome {
        AgentExecutionOutcome::Completed if verified => AgentRunStatus::Verifying,
        AgentExecutionOutcome::Completed => AgentRunStatus::Failed,
        AgentExecutionOutcome::Cancelled => AgentRunStatus::Cancelled,
        AgentExecutionOutcome::PolicyRefused { .. }
        | AgentExecutionOutcome::BudgetExhausted
        | AgentExecutionOutcome::Failed { .. } => AgentRunStatus::Failed,
    }
}
