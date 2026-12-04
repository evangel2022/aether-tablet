//! P1-2A: AgentRun commands, revision fencing and the deterministic runtime slice.
//!
//! # Authority
//!
//! The **Task remains the top-level business status authority**. Nothing here
//! ever writes `task_state`; an AgentRun command reads the Task only to prove it
//! exists, and refuses to create a run for a Task that does not. The Task's own
//! state machine, protocol and Outbox are untouched by this module.
//!
//! # Persistence
//!
//! Every mutation goes through one `Store::apply_plan`, so the `agent_runs` row,
//! the `aggregate_revisions` fence and the lifecycle journal event commit or roll
//! back **together**. There is no code path that writes a status without its
//! event, or an event without its status.
//!
//! # Determinism
//!
//! [`AgentRunRuntime`] is a deterministic slice: it drives the lifecycle through
//! the same public command API a future real agent would use. It is **not** a
//! language-model agent and does not claim to be one.

use std::fmt;

use aether_agent::{is_allowed, AgentRun, AgentRunStatus, TransitionError};

use super::persistence::error::PersistenceError;
use super::persistence::schema::{
    AgentRunStateDraft, EventDraft, EventRecord, MutationPlan, TaskState,
};
use super::persistence::sqlite::Store;

/// P1-2E-B2-2: re-exported so the runtime can name the attempt directive
/// without reaching into the private `persistence` module.
pub use super::persistence::schema::AttemptDirective;

/// P1-2E-B2-2 test fixtures shared by the persistence and runtime tests.
///
/// The production path always encodes a real `AgentExecutionRecord`; these
/// helpers only build documents that decode, digest-check and verify, so a test
/// can drive the `verifying` transition without reproducing the codec.
#[cfg(test)]
pub(crate) mod test_fixture {
    /// A verifiable result document naming the given attempt.
    pub(crate) fn verifying_result(attempt_id: &str) -> String {
        use crate::core_loop::execution::{
            AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
        };
        let stages = AgentStage::ALL
            .iter()
            .map(|stage| AgentStageEvidence::new(*stage, true, "ok"))
            .collect();
        let record =
            AgentExecutionRecord::new(AgentExecutionOutcome::Completed, stages, "7/7:ok");
        crate::core_loop::agent_result_codec::encode(attempt_id, &record)
            .expect("fixture result encodes")
    }
}
/// Journal aggregate type for AgentRun lifecycle events.
pub const AGENT_RUN_AGGREGATE_TYPE: &str = "agent_run";

/// Schema version stamped on every AgentRun lifecycle event.
pub const AGENT_RUN_EVENT_SCHEMA_VERSION: u32 = 1;

/// Failure of one AgentRun command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRunCommandError {
    /// The target Task does not exist. An AgentRun may never be an orphan.
    TaskNotFound { task_id: String },
    /// The AgentRun does not exist.
    AgentRunNotFound { agent_run_id: String },
    /// The caller's expected revision does not match the stored one.
    RevisionConflict { expected: u64, actual: u64 },
    /// The transition is not in the legal matrix.
    IllegalTransition(TransitionError),
    /// The Task already has a live AgentRun (single-run policy).
    ActiveRunExists {
        task_id: String,
        agent_run_id: String,
    },
    /// P1-2D-B: the id already belongs to a different Task.
    ///
    /// Creation is idempotent per id, but ownership is not negotiable: returning
    /// another Task's run as a successful creation would let a caller believe it
    /// created the run beneath a Task it does not belong to.
    AgentRunOwnershipConflict {
        agent_run_id: String,
        expected_task_id: String,
        actual_task_id: String,
    },
    /// A cancellation was requested while the target is not `cancelled`.
    /// Cancellation must never be recorded as success.
    CancellationNotCancelled { to: AgentRunStatus },
    /// `failed` needs a failure code; other statuses must not carry one.
    FailureCodeMismatch { to: AgentRunStatus },
    /// Persistence failed.
    Persistence(String),
    /// P1-2E-B2-4B: the worker holds this attempt, so its record is live.
    WorkerActive { agent_run_id: String },
    /// P1-2E-B2-4B: the status does not allow this decision.
    NotRecoverable {
        agent_run_id: String,
        status: String,
        decision: String,
    },
    /// P1-2E-B2-4B: the evidence does not establish what was decided.
    EvidenceInsufficient {
        agent_run_id: String,
        reason: String,
    },
    /// P1-2E-B2-4B: this decision is already recorded.
    AlreadyDecided { agent_run_id: String },
}

impl fmt::Display for AgentRunCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TaskNotFound { task_id } => write!(formatter, "task not found: {task_id}"),
            Self::AgentRunNotFound { agent_run_id } => {
                write!(formatter, "agent run not found: {agent_run_id}")
            }
            Self::RevisionConflict { expected, actual } => write!(
                formatter,
                "agent run revision conflict: expected {expected}, actual {actual}"
            ),
            Self::IllegalTransition(error) => write!(formatter, "{error}"),
            Self::ActiveRunExists {
                task_id,
                agent_run_id,
            } => write!(
                formatter,
                "task {task_id} already has an active agent run ({agent_run_id})"
            ),
            Self::AgentRunOwnershipConflict {
                agent_run_id,
                expected_task_id,
                actual_task_id,
            } => write!(
                formatter,
                "agent run {agent_run_id} belongs to task {actual_task_id}, not {expected_task_id}"
            ),
            Self::CancellationNotCancelled { to } => write!(
                formatter,
                "cancellation was requested but the target is {to}, not cancelled"
            ),
            Self::FailureCodeMismatch { to } => write!(
                formatter,
                "failure code presence does not match target status {to}"
            ),
            Self::WorkerActive { agent_run_id } => write!(
                formatter,
                "agent run {agent_run_id} is still executing on the worker"
            ),
            Self::NotRecoverable {
                agent_run_id,
                status,
                decision,
            } => write!(
                formatter,
                "agent run {agent_run_id} in {status} cannot be decided as {decision}"
            ),
            Self::EvidenceInsufficient {
                agent_run_id,
                reason,
            } => write!(
                formatter,
                "agent run {agent_run_id} has insufficient evidence: {reason}"
            ),
            Self::AlreadyDecided { agent_run_id } => write!(
                formatter,
                "agent run {agent_run_id} already records this decision"
            ),
            Self::Persistence(reason) => write!(formatter, "persistence failure: {reason}"),
        }
    }
}

impl std::error::Error for AgentRunCommandError {}

/// P1-2A: bridges a persistence failure into the read-side API error.
///
/// This lives here because `persistence` is a private module of `core_loop`:
/// only a `core_loop` sibling can name `PersistenceError`.
impl From<PersistenceError> for crate::persistent_core::AgentRunApiError {
    fn from(error: PersistenceError) -> Self {
        Self::Persistence(format!("{error}"))
    }
}

impl From<PersistenceError> for AgentRunCommandError {
    fn from(error: PersistenceError) -> Self {
        Self::Persistence(format!("{error}"))
    }
}

/// P1-2C: transport-facing wrapper around an AgentRun command failure.
///
/// It distinguishes "the command was refused" from "the runtime is gone" and
/// "the command is still owned by the loop", which the HTTP layer must map to
/// different statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRunCommandWireError {
    /// The runtime refused admission (queue full, shutting down, failed).
    Unavailable(String),
    /// The command ran and was refused by the lifecycle rules.
    Rejected(AgentRunCommandError),
    /// The command was admitted but did not answer in time; it is still owned by
    /// the loop and its outcome is unknown to the caller.
    Pending,
}

impl fmt::Display for AgentRunCommandWireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(formatter, "runtime unavailable: {reason}"),
            Self::Rejected(error) => write!(formatter, "{error}"),
            Self::Pending => formatter.write_str("agent run command still pending"),
        }
    }
}

impl std::error::Error for AgentRunCommandWireError {}
/// Result of one committed AgentRun command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunCommandSuccess {
    pub agent_run: AgentRun,
    /// `true` when an identical command had already been applied and this call
    /// replayed the stored result instead of transitioning again.
    pub replayed: bool,
}

/// One requested transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunTransition {
    pub agent_run_id: String,
    /// The revision the caller observed. The command fails closed on mismatch.
    pub expected_revision: u64,
    pub target: AgentRunStatus,
    /// Required exactly for [`AgentRunStatus::Failed`], forbidden otherwise.
    pub failure_code: Option<String>,
    /// `true` when the runtime is *observing* a cancellation request.
    pub cancel_requested: bool,
    pub now_ms: u64,
    pub provenance_json: String,
    /// P1-2E-B2-2: what this transition does with the attempt identity.
    pub attempt: AttemptDirective,
    /// P1-2E-B2-2: the encoded execution result, set exactly when moving to
    /// `verifying`. Committed in the same transaction as the status change.
    pub result_json: Option<String>,
    /// P1-2E-B2-2: recovery marker to set/clear with this transition.
    pub recovery_state: Option<String>,
}

/// Commands the Core accepts for AgentRuns.
/// P1-2E-B2-4B: wall-clock milliseconds, used to stamp a human decision.
fn now_ms_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}
/// P1-2E-B2-4B: one human recovery decision, as submitted to the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanRecoveryCommand {
    pub agent_run_id: String,
    pub decision: crate::core_loop::agent_run_recovery::HumanDecision,
    pub expected_revision: u64,
    pub reason: String,
    pub evidence_json: Option<String>,
    /// Filled in by the Core, never by a caller.
    pub operator: String,
}

/// Commands the Core accepts for AgentRuns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRunCommand {
    /// Create the run for an existing Task at revision 1 in `created`.
    Create {
        agent_run_id: String,
        task_id: String,
        metadata_json: String,
        now_ms: u64,
        provenance_json: String,
    },
    /// Move the run, fenced on `expected_revision`.
    Transition(AgentRunTransition),
    /// Record the cooperative cancellation intent without moving the status.
    RequestCancellation {
        agent_run_id: String,
        expected_revision: u64,
        now_ms: u64,
        provenance_json: String,
    },

    /// P1-2E-B2-4B: record a human recovery decision about an unsettled run.
    ///
    /// Routed through this channel so the decision is serialised against every
    /// other Core write on the loop thread, and so the `operator` is filled in by
    /// the Core rather than accepted from a caller.
    HumanRecovery(HumanRecoveryCommand),
}

/// Applies AgentRun commands to a `Store`.
///
/// The Core is the only writer; this type never escapes the crate root except
/// through the `host_api` facade.
#[derive(Debug, Default, Clone, Copy)]
pub struct AgentRunProcessor;

impl AgentRunProcessor {
    /// P1-3A-3-B1: run one transition and commit a deliverable with it.
    ///
    /// The only entry point that writes both a status change and an
    /// `agent_results` row, and it does so in ONE plan: if either half is
    /// refused, neither is written. Nothing else in the crate can produce a
    /// delivery, which is what keeps "completed" and "has an article" from ever
    /// drifting apart.
    pub fn transition_with_result(
        &self,
        store: &mut Store,
        transition: &AgentRunTransition,
        delivery: &crate::core_loop::persistence::AgentResultDraft,
    ) -> Result<AgentRunCommandSuccess, AgentRunCommandError> {
        self.transition_with_delivery(store, transition, Some(delivery))
    }

    /// Execute one command.
    pub fn execute(
        &self,
        store: &mut Store,
        command: &AgentRunCommand,
    ) -> Result<AgentRunCommandSuccess, AgentRunCommandError> {
        match command {
            AgentRunCommand::Create {
                agent_run_id,
                task_id,
                metadata_json,
                now_ms,
                provenance_json,
            } => self.create(
                store,
                agent_run_id,
                task_id,
                metadata_json,
                *now_ms,
                provenance_json,
            ),
            AgentRunCommand::Transition(transition) => self.transition(store, transition),
            AgentRunCommand::RequestCancellation {
                agent_run_id,
                expected_revision,
                now_ms,
                provenance_json,
            } => {
                self.request_cancellation(store, agent_run_id, *expected_revision, *now_ms, provenance_json)
            }
            AgentRunCommand::HumanRecovery(command) => {
                self.human_recovery(store, command)
            }
        }
    }

    /// P1-2E-B2-4B: apply one human recovery decision.
    ///
    /// Delegates to the recovery module so the decision rules live in one place,
    /// and translates its refusal into this command's error type so the host can
    /// map it to a status.
    fn human_recovery(
        &self,
        store: &mut Store,
        command: &HumanRecoveryCommand,
    ) -> Result<AgentRunCommandSuccess, AgentRunCommandError> {
        use crate::core_loop::agent_run_recovery::HumanRecoveryRejection;
        let result = crate::core_loop::agent_run_recovery::decide_agent_run_recovery(
            store,
            &command.agent_run_id,
            command.decision,
            command.expected_revision,
            &command.reason,
            command.evidence_json.as_deref(),
            &command.operator,
            now_ms_epoch(),
        );
        match result {
            Ok(()) => {
                let agent_run = store
                    .agent_run(&command.agent_run_id)?
                    .ok_or_else(|| AgentRunCommandError::AgentRunNotFound {
                        agent_run_id: command.agent_run_id.clone(),
                    })?;
                Ok(AgentRunCommandSuccess {
                    agent_run,
                    replayed: false,
                })
            }
            Err(HumanRecoveryRejection::NotFound) => {
                Err(AgentRunCommandError::AgentRunNotFound {
                    agent_run_id: command.agent_run_id.clone(),
                })
            }
            Err(HumanRecoveryRejection::RevisionConflict { expected, actual }) => {
                Err(AgentRunCommandError::RevisionConflict { expected, actual })
            }
            Err(HumanRecoveryRejection::WorkerActive) => {
                Err(AgentRunCommandError::WorkerActive {
                    agent_run_id: command.agent_run_id.clone(),
                })
            }
            Err(HumanRecoveryRejection::NotRecoverable { status, decision }) => {
                Err(AgentRunCommandError::NotRecoverable {
                    agent_run_id: command.agent_run_id.clone(),
                    status,
                    decision: decision.to_owned(),
                })
            }
            Err(HumanRecoveryRejection::EvidenceInsufficient(reason)) => {
                Err(AgentRunCommandError::EvidenceInsufficient {
                    agent_run_id: command.agent_run_id.clone(),
                    reason,
                })
            }
            Err(HumanRecoveryRejection::AlreadyDecided) => {
                Err(AgentRunCommandError::AlreadyDecided {
                    agent_run_id: command.agent_run_id.clone(),
                })
            }
            Err(HumanRecoveryRejection::Persistence(reason)) => {
                Err(AgentRunCommandError::Persistence(reason))
            }
        }
    }

    fn create(
        &self,
        store: &mut Store,
        agent_run_id: &str,
        task_id: &str,
        metadata_json: &str,
        now_ms: u64,
        provenance_json: &str,
    ) -> Result<AgentRunCommandSuccess, AgentRunCommandError> {
        if agent_run_id.trim().is_empty() || task_id.trim().is_empty() {
            return Err(AgentRunCommandError::Persistence(
                "agent_run_id and task_id must not be empty".to_owned(),
            ));
        }
        // The Task is the authority: an AgentRun may only exist beneath a real
        // Task. Reading it here turns the FK into an explained refusal.
        if store.task_state(task_id)?.is_none() {
            return Err(AgentRunCommandError::TaskNotFound {
                task_id: task_id.to_owned(),
            });
        }
        // Idempotent replay: creating the same run twice is not a transition.
        //
        // P1-2D-B: the id is only replayable for the Task it actually belongs to.
        // Returning another Task's run here would report a creation that never
        // happened beneath the requested Task.
        if let Some(existing) = store.agent_run(agent_run_id)? {
            if existing.task_id != task_id {
                return Err(AgentRunCommandError::AgentRunOwnershipConflict {
                    agent_run_id: agent_run_id.to_owned(),
                    expected_task_id: task_id.to_owned(),
                    actual_task_id: existing.task_id.clone(),
                });
            }
            return Ok(AgentRunCommandSuccess {
                agent_run: existing,
                replayed: true,
            });
        }
        // Single active run per Task, checked before the unique index so the
        // caller gets an explained error rather than a constraint failure.
        if let Some(active) = store.active_agent_run_id_for_task(task_id)? {
            return Err(AgentRunCommandError::ActiveRunExists {
                task_id: task_id.to_owned(),
                agent_run_id: active,
            });
        }

        let draft = AgentRunStateDraft {
            agent_run_id: agent_run_id.to_owned(),
            task_id: task_id.to_owned(),
            status: AgentRunStatus::Created.as_str().to_owned(),
            revision: 1,
            cancel_requested: false,
            started_at_ms: None,
            finished_at_ms: None,
            failure_code: None,
            metadata_json: metadata_json.to_owned(),
            provenance_json: provenance_json.to_owned(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            // P1-2E-B: creation never claims an attempt.
            attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
            result_json: None,
            recovery_state: None,
        };
        let event = agent_run_event(
            agent_run_id,
            "agent_run.created",
            now_ms,
            serde_json::json!({
                "agent_run_id": agent_run_id,
                "task_id": task_id,
                "status": AgentRunStatus::Created.as_str(),
                "revision": 1,
            }),
            provenance_json,
        );
        let plan = MutationPlan::new()
            .allocate_sequences(AGENT_RUN_AGGREGATE_TYPE, agent_run_id, now_ms)
            .bump_aggregate_revision(AGENT_RUN_AGGREGATE_TYPE, agent_run_id, 0, now_ms)
            .push_agent_run(draft.clone())
            .append_event(event);

        store.apply_plan(&plan)?;
        Ok(AgentRunCommandSuccess {
            agent_run: draft_into_value(&draft)?,
            replayed: false,
        })
    }

    fn transition(
        &self,
        store: &mut Store,
        transition: &AgentRunTransition,
    ) -> Result<AgentRunCommandSuccess, AgentRunCommandError> {
        self.transition_with_delivery(store, transition, None)
    }

    /// P1-3A-3-B1: commit a transition together with the deliverable it produced.
    ///
    /// The delivery is not a field on [`AgentRunTransition`] on purpose: that
    /// struct has dozens of construction sites, most of which never produce
    /// content, and adding a required field would force every one of them to say
    /// `None`. A separate entry point keeps the common path untouched while still
    /// guaranteeing the atomicity that matters here -- one plan, one transaction.
    fn transition_with_delivery(
        &self,
        store: &mut Store,
        transition: &AgentRunTransition,
        delivery: Option<&crate::core_loop::persistence::AgentResultDraft>,
    ) -> Result<AgentRunCommandSuccess, AgentRunCommandError> {
        let current = store
            .agent_run(&transition.agent_run_id)?
            .ok_or_else(|| AgentRunCommandError::AgentRunNotFound {
                agent_run_id: transition.agent_run_id.clone(),
            })?;

        // The revision fence comes first: a stale writer changes nothing.
        if current.revision != transition.expected_revision {
            return Err(AgentRunCommandError::RevisionConflict {
                expected: transition.expected_revision,
                actual: current.revision,
            });
        }
        // P1-2E-B2-2: the recovery marker, read alongside the row so the replay
        // check below can tell "nothing to do" from "only the marker moves".
        let current_recovery_state = store
            .agent_run_recovery_state(&transition.agent_run_id)
            .ok()
            .flatten();

        // Re-requesting the status a run already holds is an idempotent replay,
        // never a second transition.
        //
        // P1-2E-B2-2 exception: marking a run `outcome_unknown` restates the
        // status it already has (`running`) while moving only the recovery
        // marker. That is a real write, not a replay, so it falls through to the
        // ordinary path below instead of returning early.
        let recovery_changes = transition.recovery_state.as_deref()
            != current_recovery_state.as_deref();
        if current.status == transition.target && !recovery_changes {
            return Ok(AgentRunCommandSuccess {
                agent_run: current,
                replayed: true,
            });
        }
        if current.status.is_terminal() {
            return Err(AgentRunCommandError::IllegalTransition(
                TransitionError::TerminalState {
                    from: current.status,
                },
            ));
        }
        // The only same-status write is a recovery-marker update; the matrix
        // governs status moves, so it is skipped for that case.
        let same_status_marker_only = current.status == transition.target;
        if !same_status_marker_only && !is_allowed(current.status, transition.target) {
            return Err(AgentRunCommandError::IllegalTransition(
                TransitionError::IllegalTransition {
                    from: current.status,
                    to: transition.target,
                },
            ));
        }
        // Recording a cancellation as anything but `cancelled` would turn a
        // stop into a success.
        if transition.cancel_requested && transition.target != AgentRunStatus::Cancelled {
            return Err(AgentRunCommandError::CancellationNotCancelled {
                to: transition.target,
            });
        }
        let has_failure_code = transition.failure_code.is_some();
        if (transition.target == AgentRunStatus::Failed) != has_failure_code {
            return Err(AgentRunCommandError::FailureCodeMismatch {
                to: transition.target,
            });
        }

        // ------------------------------------------------------------------
        // P1-2E-B2-2: state invariants A1-A5.
        //
        // They are enforced here, at the single write path, rather than as
        // SQLite CHECKs: SQLite cannot add a constraint to an existing table
        // without rebuilding it, and a rebuild of `agent_runs` would put every
        // existing row at risk.
        // ------------------------------------------------------------------
        let next_status = transition.target;
        let terminal_next = next_status.is_terminal();
        // What the attempt columns will hold after this transition.
        // `AgentRun` intentionally carries no attempt columns, so the live
        // identity is read from the store under the same write lock.
        let current_attempt = store.agent_run_attempt(&current.agent_run_id)?;
        let attempt_after: Option<String> = match &transition.attempt {
            AttemptDirective::Preserve => current_attempt.0.clone(),
            AttemptDirective::Set { attempt_id, .. } => Some(attempt_id.clone()),
            AttemptDirective::Clear => None,
            AttemptDirective::ClearIf(expected) => {
                if current_attempt.0.as_deref() == Some(expected.as_str()) {
                    None
                } else {
                    // The caller wanted to clear an attempt it no longer owns.
                    return Err(AgentRunCommandError::RevisionConflict {
                        expected: transition.expected_revision,
                        actual: current.revision,
                    });
                }
            }
        };

        // A1: the pair moves together. `Set` supplies both; `Clear` removes both;
        // `Preserve` keeps whatever the row already had.
        if attempt_after.as_deref().is_some_and(|id| id.trim().is_empty()) {
            return Err(AgentRunCommandError::Persistence(
                "attempt_id must not be empty".to_owned(),
            ));
        }

        // A2: a live attempt may only exist while the run is running, verifying
        // or paused. Any other target with an attempt attached is a bug.
        if attempt_after.is_some()
            && !matches!(
                next_status,
                AgentRunStatus::Running | AgentRunStatus::Verifying | AgentRunStatus::Paused
            )
        {
            return Err(AgentRunCommandError::Persistence(format!(
                "attempt cannot survive a transition to {next_status}"
            )));
        }

        // A5: a terminal run never keeps a live attempt.
        if terminal_next && attempt_after.is_some() {
            return Err(AgentRunCommandError::Persistence(
                "a terminal run cannot keep an attempt".to_owned(),
            ));
        }

        // A3 + A4: entering `verifying` requires a result that belongs to the
        // attempt being preserved, and that result must decode, digest-check and
        // pass the existing verifier.
        if next_status == AgentRunStatus::Verifying {
            let encoded = transition.result_json.as_deref().ok_or_else(|| {
                AgentRunCommandError::Persistence(
                    "entering verifying requires a persisted result".to_owned(),
                )
            })?;
            let attempt_for_result = attempt_after.as_deref().ok_or_else(|| {
                AgentRunCommandError::Persistence(
                    "entering verifying requires a live attempt".to_owned(),
                )
            })?;
            let record = crate::core_loop::agent_result_codec::decode(encoded, attempt_for_result)
                .map_err(|error| {
                    AgentRunCommandError::Persistence(format!(
                        "persisted result rejected: {error}"
                    ))
                })?;
            let _ = record;
        }

        // A3 (historical): an existing `verifying` row is expected to carry a
        // result, but rows written before this schema can legitimately not.
        // They are left untouched for startup recovery to classify; nothing here
        // fabricates or overwrites their evidence.
        let _ = ();
        let next_revision = current.revision + 1;
        let terminal = transition.target.is_terminal();
        // Leaving `created` means the run has started.
        let started_at_ms = current.started_at_ms.or(Some(transition.now_ms));
        let finished_at_ms = terminal.then_some(transition.now_ms);

        let draft = AgentRunStateDraft {
            agent_run_id: current.agent_run_id.clone(),
            task_id: current.task_id.clone(),
            status: transition.target.as_str().to_owned(),
            revision: next_revision,
            cancel_requested: current.cancel_requested || transition.cancel_requested,
            started_at_ms,
            finished_at_ms,
            failure_code: transition.failure_code.clone(),
            metadata_json: current.metadata_json.clone(),
            provenance_json: transition.provenance_json.clone(),
            created_at_ms: current.created_at_ms,
            updated_at_ms: transition.now_ms,
            attempt: transition.attempt.clone(),
            result_json: transition.result_json.clone(),
            recovery_state: transition.recovery_state.clone(),
        };
        let event = agent_run_event(
            &current.agent_run_id,
            "agent_run.transitioned",
            transition.now_ms,
            serde_json::json!({
                "agent_run_id": current.agent_run_id,
                "task_id": current.task_id,
                "from_status": current.status.as_str(),
                "to_status": transition.target.as_str(),
                "from_revision": current.revision,
                "to_revision": next_revision,
                "cancel_requested": transition.cancel_requested,
                "failure_code": transition.failure_code,
            }),
            &transition.provenance_json,
        );
        let plan = MutationPlan::new()
            .bump_aggregate_revision(
                AGENT_RUN_AGGREGATE_TYPE,
                &current.agent_run_id,
                current.revision,
                transition.now_ms,
            )
            .push_agent_run(draft.clone())
            .append_event(event);
        // P1-3A-3-B1: the deliverable, when this transition carries one, joins
        // the SAME plan, so the status change and the article commit or roll
        // back together.
        let plan = match delivery {
            Some(result) => plan.insert_agent_result(result.clone()),
            None => plan,
        };

        store.apply_plan(&plan)?;
        Ok(AgentRunCommandSuccess {
            agent_run: draft_into_value(&draft)?,
            replayed: false,
        })
    }

    fn request_cancellation(
        &self,
        store: &mut Store,
        agent_run_id: &str,
        expected_revision: u64,
        now_ms: u64,
        provenance_json: &str,
    ) -> Result<AgentRunCommandSuccess, AgentRunCommandError> {
        let current = store.agent_run(agent_run_id)?.ok_or_else(|| {
            AgentRunCommandError::AgentRunNotFound {
                agent_run_id: agent_run_id.to_owned(),
            }
        })?;
        if current.revision != expected_revision {
            return Err(AgentRunCommandError::RevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }
        if current.cancel_requested {
            return Ok(AgentRunCommandSuccess {
                agent_run: current,
                replayed: true,
            });
        }
        if current.status.is_terminal() {
            return Err(AgentRunCommandError::IllegalTransition(
                TransitionError::TerminalState {
                    from: current.status,
                },
            ));
        }

        // P1-3A-17-FIX-001: a run that has no executor can be terminated here.
        //
        // Cancellation is cooperative: the route records the intent and the
        // Runtime signals whichever attempt is in flight. That works only while
        // an attempt exists. `created` (never submitted) and `planning` (submit
        // stopped between `planning` and `ready`) have no attempt: the Runtime
        // dispatches only `ready` runs (runtime_loop::dispatch_agent_run), and
        // `observe_agent_cancellation` returns immediately when nothing is in
        // flight. Recording the intent alone therefore left the row at
        // `created + cancel_requested = true` forever, and no later submit could
        // ever move it -- the run was stuck claiming it would execute.
        //
        // Both states are provably attempt-free:
        //   * `created` is written once at creation with `started_at_ms = None`,
        //     and `started_at_ms` is set by the first transition
        //     (`transition`, below), which cannot happen before submit.
        //   * `planning` is only reachable inside `submit_agent_run`
        //     (host_api::submit_agent_run transitions created -> planning ->
        //     ready), so reaching it means a submit was attempted, but the run
        //     was never made `ready` and so was never dispatched.
        // Every other non-terminal status keeps the cooperative path: `ready`
        // may be picked by the dispatcher at any moment, and `running` /
        // `verifying` have a live attempt whose own outcome must be the thing
        // that writes the terminal state.
        //
        // The transition goes through the same `MutationPlan` as every other
        // write, so revision fencing, the aggregate bump and the journal event
        // all behave exactly as they do for a cooperative cancellation.
        if matches!(
            current.status,
            AgentRunStatus::Created | AgentRunStatus::Planning
        ) {
            let transition = AgentRunTransition {
                agent_run_id: current.agent_run_id.clone(),
                expected_revision: current.revision,
                target: AgentRunStatus::Cancelled,
                failure_code: None,
                // The invariant in `transition` refuses to record a cancellation
                // whose target is not `cancelled`; this target is, so the flag is
                // both legal and the honest description of what happened.
                cancel_requested: true,
                now_ms,
                provenance_json: provenance_json.to_owned(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
                result_json: None,
                recovery_state: None,
            };
            return self.transition(store, &transition);
        }

        let next_revision = current.revision + 1;
        let draft = AgentRunStateDraft {
            agent_run_id: current.agent_run_id.clone(),
            task_id: current.task_id.clone(),
            status: current.status.as_str().to_owned(),
            revision: next_revision,
            cancel_requested: true,
            started_at_ms: current.started_at_ms,
            finished_at_ms: None,
            failure_code: None,
            metadata_json: current.metadata_json.clone(),
            provenance_json: provenance_json.to_owned(),
            created_at_ms: current.created_at_ms,
            updated_at_ms: now_ms,
            // P1-2E-B: a cancellation request never touches the attempt.
            attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,
            result_json: None,
            recovery_state: None,
        };
        let event = agent_run_event(
            &current.agent_run_id,
            "agent_run.cancellation_requested",
            now_ms,
            serde_json::json!({
                "agent_run_id": current.agent_run_id,
                "status": current.status.as_str(),
                "from_revision": current.revision,
                "to_revision": next_revision,
            }),
            provenance_json,
        );
        let plan = MutationPlan::new()
            .bump_aggregate_revision(
                AGENT_RUN_AGGREGATE_TYPE,
                &current.agent_run_id,
                current.revision,
                now_ms,
            )
            .push_agent_run(draft.clone())
            .append_event(event);
        store.apply_plan(&plan)?;
        Ok(AgentRunCommandSuccess {
            agent_run: draft_into_value(&draft)?,
            replayed: false,
        })
    }
}

fn agent_run_event(
    agent_run_id: &str,
    event_type: &str,
    now_ms: u64,
    payload: serde_json::Value,
    provenance_json: &str,
) -> EventDraft {
    EventDraft::new(
        AGENT_RUN_AGGREGATE_TYPE,
        agent_run_id,
        event_type,
        AGENT_RUN_EVENT_SCHEMA_VERSION,
        payload.to_string(),
        provenance_json,
        now_ms,
    )
}

fn draft_into_value(draft: &AgentRunStateDraft) -> Result<AgentRun, AgentRunCommandError> {
    let status = AgentRunStatus::parse(&draft.status).ok_or_else(|| {
        AgentRunCommandError::Persistence(format!("unknown agent run status {:?}", draft.status))
    })?;
    Ok(AgentRun {
        agent_run_id: draft.agent_run_id.clone(),
        task_id: draft.task_id.clone(),
        status,
        revision: draft.revision,
        cancel_requested: draft.cancel_requested,
        started_at_ms: draft.started_at_ms,
        finished_at_ms: draft.finished_at_ms,
        failure_code: draft.failure_code.clone(),
        metadata_json: draft.metadata_json.clone(),
        provenance_json: draft.provenance_json.clone(),
        created_at_ms: draft.created_at_ms,
        updated_at_ms: draft.updated_at_ms,
    })
}

/// P1-2A deterministic runtime slice.
///
/// It walks the lifecycle using the same [`AgentRunCommand`] API a real runtime
/// would. **It is not an LLM agent**: there is no model, no prompt, no tool and
/// no network call anywhere in this type. It exists to prove the state machine
/// and the persistence contract.
#[derive(Debug, Clone)]
// P1-2A: constructed by the deterministic slice tests and available to the
// future agent runtime; there is no production caller yet.
#[cfg_attr(not(test), allow(dead_code))]
pub struct AgentRunRuntime {
    agent_run_id: String,
    task_id: String,
    revision: u64,
    now_ms: u64,
    provenance_json: String,
}

#[cfg_attr(not(test), allow(dead_code))]
impl AgentRunRuntime {
    /// Create the run for an existing Task and return a runtime bound to it.
    pub fn start(
        store: &mut Store,
        agent_run_id: &str,
        task_id: &str,
        now_ms: u64,
        provenance_json: &str,
    ) -> Result<Self, AgentRunCommandError> {
        let outcome = AgentRunProcessor.execute(
            store,
            &AgentRunCommand::Create {
                agent_run_id: agent_run_id.to_owned(),
                task_id: task_id.to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms,
                provenance_json: provenance_json.to_owned(),
            },
        )?;
        Ok(Self {
            agent_run_id: agent_run_id.to_owned(),
            task_id: task_id.to_owned(),
            revision: outcome.agent_run.revision,
            now_ms,
            provenance_json: provenance_json.to_owned(),
        })
    }

    /// Rebind a runtime to an AgentRun that already exists, without creating a
    /// second row.
    ///
    /// Used after a restart, and by tests that seed a run first and then drive it
    /// through the public command API.
    pub fn resume(
        store: &mut Store,
        agent_run_id: &str,
        task_id: &str,
        revision: u64,
        now_ms: u64,
        provenance_json: &str,
    ) -> Result<Self, AgentRunCommandError> {
        // Confirm the run exists so a typo cannot silently start a phantom runtime.
        if store.agent_run(agent_run_id)?.is_none() {
            return Err(AgentRunCommandError::AgentRunNotFound {
                agent_run_id: agent_run_id.to_owned(),
            });
        }
        Ok(Self {
            agent_run_id: agent_run_id.to_owned(),
            task_id: task_id.to_owned(),
            revision,
            now_ms,
            provenance_json: provenance_json.to_owned(),
        })
    }

    /// The Task this run belongs to.
    #[must_use]
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// The AgentRun id.
    #[must_use]
    pub fn agent_run_id(&self) -> &str {
        &self.agent_run_id
    }

    /// Current fence value this runtime holds.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Advance by one `now_ms` tick.
    fn tick(&mut self) -> u64 {
        self.now_ms += 1;
        self.now_ms
    }

    /// Request a transition, keeping the runtime's fence in sync.
    pub fn transition(
        &mut self,
        store: &mut Store,
        target: AgentRunStatus,
        failure_code: Option<String>,
    ) -> Result<AgentRun, AgentRunCommandError> {
        let now_ms = self.tick();
        let outcome = AgentRunProcessor.execute(
            store,
            &AgentRunCommand::Transition(AgentRunTransition {
                agent_run_id: self.agent_run_id.clone(),
                expected_revision: self.revision,
                target,
                failure_code,
                cancel_requested: false,
                now_ms,
                provenance_json: self.provenance_json.clone(),
                // P1-2E-B2-2: entering `verifying` requires a live attempt and a
                // committed result, so this test driver supplies both.
                attempt: if target == AgentRunStatus::Verifying {
                    crate::core_loop::agent_run::AttemptDirective::Set {
                        attempt_id: format!("{}:{}", self.agent_run_id, self.revision),
                        reserved_at_ms: now_ms,
                    }
                } else if target.is_terminal() {
                    crate::core_loop::agent_run::AttemptDirective::Clear
                } else {
                    crate::core_loop::agent_run::AttemptDirective::Preserve
                },
                result_json: if target == AgentRunStatus::Verifying {
                    // Built inline: the deterministic test driver needs a document
                    // that decodes, digest-checks and passes `verifies_cleanly`.
                    let stages = crate::core_loop::execution::AgentStage::ALL
                        .iter()
                        .map(|stage| {
                            crate::core_loop::execution::AgentStageEvidence::new(
                                *stage,
                                true,
                                "ok",
                            )
                        })
                        .collect();
                    let fixture = crate::core_loop::execution::AgentExecutionRecord::new(
                        crate::core_loop::execution::AgentExecutionOutcome::Completed,
                        stages,
                        "7/7:ok",
                    );
                    let fixture_attempt =
                        format!("{}:{}", self.agent_run_id, self.revision);
                    Some(
                        crate::core_loop::agent_result_codec::encode(
                            &fixture_attempt,
                            &fixture,
                        )
                        .expect("fixture result encodes"),
                    )
                } else {
                    None
                },
                recovery_state: None,
            }),
        )?;
        self.revision = outcome.agent_run.revision;
        Ok(outcome.agent_run)
    }

    /// Record cancellation intent without moving the status.
    pub fn request_cancellation(&mut self, store: &mut Store) -> Result<AgentRun, AgentRunCommandError> {
        let now_ms = self.tick();
        let outcome = AgentRunProcessor.execute(
            store,
            &AgentRunCommand::RequestCancellation {
                agent_run_id: self.agent_run_id.clone(),
                expected_revision: self.revision,
                now_ms,
                provenance_json: self.provenance_json.clone(),
            },
        )?;
        self.revision = outcome.agent_run.revision;
        Ok(outcome.agent_run)
    }

    /// The happy path: created -> planning -> ready -> running -> verifying ->
    /// completed.
    pub fn run_to_completion(&mut self, store: &mut Store) -> Result<AgentRun, AgentRunCommandError> {
        for target in [
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
            AgentRunStatus::Verifying,
            AgentRunStatus::Completed,
        ] {
            self.transition(store, target, None)?;
        }
        self.transition(store, AgentRunStatus::Completed, None)
    }

    /// planning -> failed.
    pub fn fail_during_planning(
        &mut self,
        store: &mut Store,
        code: &str,
    ) -> Result<AgentRun, AgentRunCommandError> {
        self.transition(store, AgentRunStatus::Planning, None)?;
        self.transition(store, AgentRunStatus::Failed, Some(code.to_owned()))
    }

    /// running -> paused, then paused -> running (resume).
    pub fn pause_and_resume(&mut self, store: &mut Store) -> Result<AgentRun, AgentRunCommandError> {
        for target in [
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ] {
            self.transition(store, target, None)?;
        }
        self.transition(store, AgentRunStatus::Paused, None)?;
        self.transition(store, AgentRunStatus::Running, None)
    }

    /// running -> cancelled, observing a prior cancellation request.
    pub fn cancel_while_running(&mut self, store: &mut Store) -> Result<AgentRun, AgentRunCommandError> {
        for target in [
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ] {
            self.transition(store, target, None)?;
        }
        self.request_cancellation(store)?;
        let now_ms = self.tick();
        let outcome = AgentRunProcessor.execute(
            store,
            &AgentRunCommand::Transition(AgentRunTransition {
                agent_run_id: self.agent_run_id.clone(),
                expected_revision: self.revision,
                target: AgentRunStatus::Cancelled,
                failure_code: None,
                cancel_requested: true,
                now_ms,
                provenance_json: self.provenance_json.clone(),
                attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,                 result_json: None,                 recovery_state: None,
            }),
        )?;
        self.revision = outcome.agent_run.revision;
        Ok(outcome.agent_run)
    }

    /// running -> failed.
    pub fn fail_while_running(
        &mut self,
        store: &mut Store,
        code: &str,
    ) -> Result<AgentRun, AgentRunCommandError> {
        for target in [
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ] {
            self.transition(store, target, None)?;
        }
        self.transition(store, AgentRunStatus::Failed, Some(code.to_owned()))
    }
}


/// P1-2B: read one Task's materialized state (test and diagnostics helper).
///
/// Lives here because `persistence` is private to `core_loop`; only a sibling of
/// that module can name `TaskState`.
#[cfg(test)]
pub(crate) fn task_state_for_test(store: &Store, task_id: &str) -> Option<TaskState> {
    store.task_state(task_id).expect("task state")
}

/// P1-2B: the lifecycle events of one AgentRun (test and diagnostics helper).
#[cfg(test)]
pub(crate) fn agent_run_events_for_test(
    store: &Store,
    agent_run_id: &str,
) -> Vec<EventRecord> {
    store
        .journal_events()
        .expect("journal")
        .into_iter()
        .filter(|event| {
            event.aggregate_type == AGENT_RUN_AGGREGATE_TYPE && event.aggregate_id == agent_run_id
        })
        .collect()
}

#[cfg(test)]
mod p12a_agent_run_tests {

    //! P1-2A: AgentRun persistence, state machine, isolation and recovery.
    //!
    //! Every test drives the real `Store` through the real command API against a
    //! real SQLite file, and reads the result back from disk. Nothing here
    //! asserts against an in-memory model of what should have happened.

    /// P1-2E-B2-2 fixture: a verifiable result document for one attempt.
    fn verifying_fixture_result(agent_run_id: &str, revision: u64) -> String {
        use crate::core_loop::execution::{
            AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
        };
        let stages = AgentStage::ALL
            .iter()
            .map(|stage| AgentStageEvidence::new(*stage, true, "ok"))
            .collect();
        let record =
            AgentExecutionRecord::new(AgentExecutionOutcome::Completed, stages, "7/7:ok");
        let attempt_id = format!("{agent_run_id}:{revision}");
        crate::core_loop::agent_result_codec::encode(&attempt_id, &record)
            .expect("fixture result encodes")
    }

    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aether_agent::{allowed_targets, is_allowed, AgentRunStatus, TransitionError};

    use super::{
        AgentRunCommand, AgentRunCommandError, AgentRunProcessor, AgentRunRuntime,
        AgentRunTransition, AGENT_RUN_AGGREGATE_TYPE,
    };
    use crate::core_gate::CoreQuarantineGate;
    use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
    use crate::core_loop::persistence::test_platform::TestPlatform;
    use crate::core_loop::Store;
    use crate::persistent_core::PersistentCore;

    fn unique_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-p12a-{tag}-{nanos}.sqlite"))
    }

    fn provenance() -> &'static str {
        r#"{"kind":"simulated","provider_id":"aether.core.test"}"#
    }

    /// Open a Store the same way the Core does, with the Task rows already in
    /// place.
    fn with_store<R>(path: &std::path::Path, body: impl FnOnce(&mut Store) -> R) -> R {
        with_store_seed(path, &[], body)
    }

    /// Same, but first materializes the given Task ids via the Task command
    /// path, so the AgentRun foreign key has something real to point at.
    fn with_store_seed<R>(
        path: &std::path::Path,
        task_ids: &[&str],
        body: impl FnOnce(&mut Store) -> R,
    ) -> R {
        let platform = TestPlatform::new();
        // The Store refuses to open an uninitialized database, so seed the
        // schema/system identity through the real initialization path first.
        if !path.exists() {
            PersistentCore::initialize(&platform, path, "system-a", "0.1.0", 1)
                .expect("initialize");
        }
        let owner = ProcessWriterOwner::acquire(&platform, path).expect("writer owner");
        let gate = CoreQuarantineGate::new();
        let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("open store");
        for task_id in task_ids {
            create_task(&mut store, task_id);
        }
        let out = body(&mut store);
        drop(store);
        drop(owner);
        out
    }

    fn create_task(store: &mut Store, task_id: &str) {
        use crate::core_loop::task_command::{
            CommandOrigin, TaskCommand, TaskCommandProcessor,
        };
        use aether_domain::RuntimeProvenance;
        TaskCommandProcessor
            .execute(
                store,
                &TaskCommand::CreateTask {
                    origin: CommandOrigin::LocalHost,
                    request_id: format!("req-{task_id}"),
                    idempotency_key: format!("k-{task_id}"),
                    task_id: task_id.to_owned(),
                    run_id: "run-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: task_id.to_owned(),
                    description: String::new(),
                    provenance: RuntimeProvenance::simulated("aether.core.test")
                        .expect("provenance"),
                },
                1_000,
            )
            .expect("create task");
    }

    /// Every journal event for one AgentRun, in order.
    fn agent_run_events(
        store: &mut Store,
        run_id: &str,
    ) -> Vec<crate::core_loop::persistence::EventRecord> {
        store
            .journal_events()
            .expect("journal")
            .into_iter()
            .filter(|event| {
                event.aggregate_type == AGENT_RUN_AGGREGATE_TYPE && event.aggregate_id == run_id
            })
            .collect()
    }

    fn create_run(store: &mut Store, run_id: &str, task_id: &str) -> aether_agent::AgentRun {
        AgentRunProcessor
            .execute(
                store,
                &AgentRunCommand::Create {
                    agent_run_id: run_id.to_owned(),
                    task_id: task_id.to_owned(),
                    metadata_json: "{}".to_owned(),
                    now_ms: 2_000,
                    provenance_json: provenance().to_owned(),
                },
            )
            .expect("create agent run")
            .agent_run
    }

    fn transition(
        store: &mut Store,
        run_id: &str,
        expected: u64,
        target: AgentRunStatus,
    ) -> Result<aether_agent::AgentRun, AgentRunCommandError> {
        AgentRunProcessor
            .execute(
                store,
                &AgentRunCommand::Transition(AgentRunTransition {
                    agent_run_id: run_id.to_owned(),
                    expected_revision: expected,
                    target,
                    failure_code: (target == AgentRunStatus::Failed)
                        .then(|| "test.failure".to_owned()),
                    cancel_requested: false,
                    now_ms: 3_000 + expected,
                    provenance_json: provenance().to_owned(),
                    attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,                     result_json: None,                     recovery_state: None,
                }),
            )
            .map(|success| success.agent_run)
    }

    // ---------------------------------------------------------------- persistence

    #[test]
    fn agent_run_is_created_and_reads_back_from_disk() {
        let path = unique_path("create");
        with_store_seed(&path, &["task-1"], |store| {
            let created = create_run(store, "run-1", "task-1");
            assert_eq!(created.status, AgentRunStatus::Created);
            assert_eq!(created.revision, 1);
            assert_eq!(created.task_id, "task-1");
            assert!(!created.cancel_requested);
            assert!(created.started_at_ms.is_none());
            assert!(created.finished_at_ms.is_none());
        });

        // Reopen: the row must be durable, not a Store-local cache.
        with_store(&path, |store| {
            let read = store.agent_run("run-1").expect("read").expect("exists");
            assert_eq!(read.status, AgentRunStatus::Created);
            assert_eq!(read.revision, 1);
            assert_eq!(read.task_id, "task-1");
        });
    }

    #[test]
    fn agent_run_requires_a_real_task() {
        let path = unique_path("fk");
        with_store(&path, |store| {
            let error = AgentRunProcessor
                .execute(
                    store,
                    &AgentRunCommand::Create {
                        agent_run_id: "run-orphan".to_owned(),
                        task_id: "task-does-not-exist".to_owned(),
                        metadata_json: "{}".to_owned(),
                        now_ms: 2_000,
                        provenance_json: provenance().to_owned(),
                    },
                )
                .expect_err("an orphan AgentRun must be refused");
            assert_eq!(
                error,
                AgentRunCommandError::TaskNotFound {
                    task_id: "task-does-not-exist".to_owned()
                }
            );
            // Nothing was written.
            assert!(store.agent_run("run-orphan").expect("read").is_none());
        });
    }

    #[test]
    fn lifecycle_event_is_committed_with_the_status() {
        let path = unique_path("atomic");
        with_store_seed(&path, &["task-1"], |store| {
            create_run(store, "run-1", "task-1");
            transition(store, "run-1", 1, AgentRunStatus::Planning).expect("planning");
        });
        with_store(&path, |store| {
            let events = agent_run_events(store, "run-1");
            assert_eq!(events.len(), 2, "created + planning");
            assert_eq!(events[0].event_type, "agent_run.created");
            assert_eq!(events[1].event_type, "agent_run.transitioned");
            // The event carries the same revision the row holds.
            assert!(events[1].payload_json.contains("\"to_revision\":2"));
        });
    }

    #[test]
    fn revision_conflict_fails_closed_and_writes_nothing() {
        let path = unique_path("conflict");
        with_store_seed(&path, &["task-1"], |store| {
            create_run(store, "run-1", "task-1");
            transition(store, "run-1", 1, AgentRunStatus::Planning).expect("planning");
            // A stale writer still believes revision 1.
            let error = transition(store, "run-1", 1, AgentRunStatus::Ready)
                .expect_err("stale revision must be refused");
            assert_eq!(
                error,
                AgentRunCommandError::RevisionConflict {
                    expected: 1,
                    actual: 2
                }
            );
            let current = store.agent_run("run-1").expect("read").expect("exists");
            assert_eq!(current.revision, 2, "the fence did not move");
            assert_eq!(current.status, AgentRunStatus::Planning);
            let events = agent_run_events(store, "run-1");
            assert_eq!(events.len(), 2, "a refused command writes no event");
        });
    }

    #[test]
    fn duplicate_create_is_an_idempotent_replay() {
        let path = unique_path("idem");
        with_store_seed(&path, &["task-1"], |store| {
            create_run(store, "run-1", "task-1");
            let again = AgentRunProcessor
                .execute(
                    store,
                    &AgentRunCommand::Create {
                        agent_run_id: "run-1".to_owned(),
                        task_id: "task-1".to_owned(),
                        metadata_json: "{}".to_owned(),
                        now_ms: 2_500,
                        provenance_json: provenance().to_owned(),
                    },
                )
                .expect("replay");
            assert!(again.replayed, "the second create is a replay");
            assert_eq!(again.agent_run.revision, 1, "no second transition");
            let events = agent_run_events(store, "run-1");
            assert_eq!(events.len(), 1, "a replay writes no second event");
        });
    }

    #[test]
    fn run_survives_restart() {
        let path = unique_path("restart");
        with_store_seed(&path, &["task-1"], |store| {
            create_run(store, "run-1", "task-1");
            transition(store, "run-1", 1, AgentRunStatus::Planning).expect("planning");
            transition(store, "run-1", 2, AgentRunStatus::Ready).expect("ready");
        });
        // Full Core restart: reopen through the real admission path.
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let run = core
            .agent_run("run-1")
            .expect("read")
            .expect("run survived restart");
        assert_eq!(run.status, AgentRunStatus::Ready);
        assert_eq!(run.revision, 3);
        assert_eq!(
            core.agent_runs_for_task("task-1").expect("list").len(),
            1
        );
        drop(core);
    }

    // -------------------------------------------------------------- state machine

    #[test]
    fn every_legal_transition_commits() {
        for (from, to) in all_legal_pairs() {
            let path = unique_path(&format!("legal-{}-{}", from.as_str(), to.as_str()));
            with_store_seed(&path, &["task-1"], |store| {
                let run = AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance())
                    .expect("start");
                let mut runtime = walk_to(store, run, from);
                let result = runtime.transition(
                    store,
                    to,
                    (to == AgentRunStatus::Failed).then(|| "x".to_owned()),
                );
                assert!(
                    result.is_ok(),
                    "{from} -> {to} must be legal, got {:?}",
                    result.err()
                );
                assert_eq!(result.expect("ok").status, to);
            });
        }
    }

    #[test]
    fn every_illegal_transition_is_rejected() {
        for status in AgentRunStatus::ALL {
            for target in AgentRunStatus::ALL {
                if is_allowed(status, target) || status == target {
                    continue;
                }
                let path = unique_path(&format!("illegal-{}-{}", status.as_str(), target.as_str()));
                with_store_seed(&path, &["task-1"], |store| {
                    let run = AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance())
                        .expect("start");
                    let mut runtime = walk_to(store, run, status);
                    let before = store.agent_run("run-1").expect("read").expect("exists");
                    let attempted_revision = runtime.revision();
                    let result = runtime.transition(
                        store,
                        target,
                        (target == AgentRunStatus::Failed).then(|| "x".to_owned()),
                    );
                    assert!(
                        result.is_err(),
                        "{status} -> {target} must be rejected but committed"
                    );
                    let after = store.agent_run("run-1").expect("read").expect("exists");
                    assert_eq!(after.status, before.status, "{status} -> {target} moved");
                    assert_eq!(after.revision, attempted_revision, "fence moved");
                });
            }
        }
    }

    #[test]
    fn terminal_states_can_never_be_reopened() {
        for terminal in [
            AgentRunStatus::Completed,
            AgentRunStatus::Failed,
            AgentRunStatus::Cancelled,
        ] {
            for target in AgentRunStatus::ALL {
                if target == terminal {
                    continue;
                }
                let path = unique_path(&format!("term-{}-{}", terminal.as_str(), target.as_str()));
                with_store_seed(&path, &["task-1"], |store| {
                    let run = AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance())
                        .expect("start");
                    let mut runtime = walk_to(store, run, terminal);
                    let error = runtime
                        .transition(
                            store,
                            target,
                            (target == AgentRunStatus::Failed).then(|| "x".to_owned()),
                        )
                        .expect_err("a terminal run must be frozen");
                    assert!(
                        matches!(
                            error,
                            AgentRunCommandError::IllegalTransition(
                                TransitionError::TerminalState { .. }
                            )
                        ),
                        "expected TerminalState for {terminal} -> {target}, got {error:?}"
                    );
                });
            }
        }
    }

    #[test]
    fn cancellation_is_not_completion() {
        let path = unique_path("cancel-not-complete");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            let run = runtime.cancel_while_running(store).expect("cancel");
            assert_eq!(run.status, AgentRunStatus::Cancelled);
            assert!(!run.is_completed(), "cancelled must never read as completed");
            assert!(run.is_terminal());
        });
    }

    #[test]
    fn cancellation_requested_cannot_be_recorded_as_success() {
        let path = unique_path("cancel-launder");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            for target in [AgentRunStatus::Planning, AgentRunStatus::Ready, AgentRunStatus::Running]
            {
                runtime.transition(store, target, None).expect("advance");
            }
            let revision = runtime.revision();
            let error = AgentRunProcessor
                .execute(
                    store,
                    &AgentRunCommand::Transition(AgentRunTransition {
                        agent_run_id: "run-1".to_owned(),
                        expected_revision: revision,
                        target: AgentRunStatus::Completed,
                        failure_code: None,
                        cancel_requested: true,
                        now_ms: 9_000,
                        provenance_json: provenance().to_owned(),
                        attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,                         result_json: None,                         recovery_state: None,
                    }),
                )
                .expect_err("cancellation must not be recorded as completion");
            assert_eq!(
                error,
                AgentRunCommandError::CancellationNotCancelled {
                    to: AgentRunStatus::Completed
                }
            );
            let after = store.agent_run("run-1").expect("read").expect("exists");
            assert_eq!(after.status, AgentRunStatus::Running);
        });
    }

    #[test]
    fn paused_is_not_completion() {
        let path = unique_path("paused");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            let run = runtime.pause_and_resume(store).expect("pause and resume");
            assert_eq!(run.status, AgentRunStatus::Running, "resumed");
            let paused = AgentRunRuntime::start(store, "run-2", "task-1", 1_000, provenance());
            // run-1 is active, so run-2 creation is refused; verify the paused
            // status separately on a second Task.
            assert!(paused.is_err(), "single active run policy");
        });
        let path2 = unique_path("paused2");
        with_store_seed(&path2, &["task-2"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-p", "task-2", 1_000, provenance()).expect("start");
            for target in [AgentRunStatus::Planning, AgentRunStatus::Ready, AgentRunStatus::Running]
            {
                runtime.transition(store, target, None).expect("advance");
            }
            let paused = runtime.transition(store, AgentRunStatus::Paused, None).expect("pause");
            assert_eq!(paused.status, AgentRunStatus::Paused);
            assert!(!paused.is_completed(), "paused must never read as completed");
            assert!(!paused.is_terminal(), "paused is resumable");
            assert!(paused.finished_at_ms.is_none());
        });
    }

    #[test]
    fn verifying_is_not_completion() {
        let path = unique_path("verifying");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            for target in [
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Verifying,
            ] {
                runtime.transition(store, target, None).expect("advance");
            }
            let verifying = store.agent_run("run-1").expect("read").expect("exists");
            assert_eq!(verifying.status, AgentRunStatus::Verifying);
            assert!(!verifying.is_completed());
            assert!(!verifying.is_terminal());
        });
    }

    #[test]
    fn failed_requires_a_failure_code() {
        let path = unique_path("failcode");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            runtime.transition(store, AgentRunStatus::Planning, None).expect("planning");
            let revision = runtime.revision();
            let error = AgentRunProcessor
                .execute(
                    store,
                    &AgentRunCommand::Transition(AgentRunTransition {
                        agent_run_id: "run-1".to_owned(),
                        expected_revision: revision,
                        target: AgentRunStatus::Failed,
                        failure_code: None,
                        cancel_requested: false,
                        now_ms: 8_000,
                        provenance_json: provenance().to_owned(),
                        attempt: crate::core_loop::agent_run::AttemptDirective::Preserve,                         result_json: None,                         recovery_state: None,
                    }),
                )
                .expect_err("failed without a code must be refused");
            assert_eq!(
                error,
                AgentRunCommandError::FailureCodeMismatch {
                    to: AgentRunStatus::Failed
                }
            );
        });
    }

    #[test]
    fn deterministic_slice_covers_the_required_lifecycles() {
        // Happy path.
        let path = unique_path("slice-happy");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            let done = runtime.run_to_completion(store).expect("complete");
            assert_eq!(done.status, AgentRunStatus::Completed);
            assert!(done.is_completed());
            assert!(done.finished_at_ms.is_some());
        });
        // planning -> failed
        let path = unique_path("slice-failplan");
        with_store_seed(&path, &["task-fp"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-fp", "task-fp", 1_000, provenance()).expect("start");
            let failed = runtime
                .fail_during_planning(store, "planning.failed")
                .expect("fail planning");
            assert_eq!(failed.status, AgentRunStatus::Failed);
            assert_eq!(failed.failure_code.as_deref(), Some("planning.failed"));
        });
        // running -> paused -> running
        let path = unique_path("slice-pause");
        with_store_seed(&path, &["task-p"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-p", "task-p", 1_000, provenance()).expect("start");
            let resumed = runtime.pause_and_resume(store).expect("pause+resume");
            assert_eq!(resumed.status, AgentRunStatus::Running);
        });
        // running -> cancelled
        let path = unique_path("slice-cancel");
        with_store_seed(&path, &["task-c"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-c", "task-c", 1_000, provenance()).expect("start");
            let cancelled = runtime.cancel_while_running(store).expect("cancel");
            assert_eq!(cancelled.status, AgentRunStatus::Cancelled);
            assert!(cancelled.cancel_requested);
        });
        // running -> failed
        let path = unique_path("slice-failrun");
        with_store_seed(&path, &["task-fr"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-fr", "task-fr", 1_000, provenance()).expect("start");
            let failed = runtime
                .fail_while_running(store, "running.failed")
                .expect("fail running");
            assert_eq!(failed.status, AgentRunStatus::Failed);
        });
    }

    // ------------------------------------------------------------------ isolation

    #[test]
    fn agent_run_never_changes_the_task_status() {
        let path = unique_path("task-authority");
        with_store_seed(&path, &["task-1"], |store| {
            let before = store.task_state("task-1").expect("read").expect("exists");
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            runtime.run_to_completion(store).expect("complete");
            let after = store.task_state("task-1").expect("read").expect("exists");
            assert_eq!(
                before.status, after.status,
                "AgentRun activity must not move the Task status"
            );
            assert_eq!(before.revision, after.revision, "Task revision untouched");
        });
    }

    #[test]
    fn single_active_run_per_task_is_enforced() {
        let path = unique_path("single-run");
        with_store_seed(&path, &["task-1"], |store| {
            create_run(store, "run-1", "task-1");
            let error = AgentRunProcessor
                .execute(
                    store,
                    &AgentRunCommand::Create {
                        agent_run_id: "run-2".to_owned(),
                        task_id: "task-1".to_owned(),
                        metadata_json: "{}".to_owned(),
                        now_ms: 2_100,
                        provenance_json: provenance().to_owned(),
                    },
                )
                .expect_err("a second active run must be refused");
            assert_eq!(
                error,
                AgentRunCommandError::ActiveRunExists {
                    task_id: "task-1".to_owned(),
                    agent_run_id: "run-1".to_owned()
                }
            );
        });
    }

    #[test]
    fn a_terminal_run_frees_the_task_slot() {
        let path = unique_path("slot-free");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            runtime.run_to_completion(store).expect("complete");
            // Now a fresh run may start on the same Task.
            let second =
                AgentRunRuntime::start(store, "run-2", "task-1", 5_000, provenance()).expect("second");
            assert_eq!(second.revision(), 1);
            let runs = store.agent_runs_for_task("task-1").expect("list");
            assert_eq!(runs.len(), 2);
            assert_eq!(runs[0].agent_run_id, "run-1");
            assert_eq!(runs[1].agent_run_id, "run-2");
        });
    }

    #[test]
    fn agent_run_crate_cannot_reach_the_store() {
        // The isolation is structural, not asserted at runtime: `aether-agent`
        // declares no dependencies at all, so there is no import path from it to
        // rusqlite, the Store, a write transaction or any I/O primitive. This
        // test compiles only because the pure domain crate is reachable here,
        // and the dependency direction is Core -> agent.
        //
        // The manifest contract itself is enforced by the architecture boundary
        // check (`unreviewed workspace edge`, `feature policy`).
        assert_eq!(
            std::mem::size_of::<aether_agent::AgentRunStatus>(),
            1,
            "AgentRunStatus stays a scalar enum; the domain crate remains pure data"
        );
        // `AgentRun` carries no handle, connection or closure: it is plain data
        // the Core copies in and out.
        let run_id = String::from("run-x");
        let status = AgentRunStatus::parse("paused").expect("paused parses");
        assert_eq!(status, AgentRunStatus::Paused);
        assert_eq!(run_id, "run-x");
    }

    // ------------------------------------------------------------------- recovery

    #[test]
    fn restart_during_planning_does_not_fabricate_completion() {
        let path = unique_path("rec-planning");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            runtime.transition(store, AgentRunStatus::Planning, None).expect("planning");
        });
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let run = core.agent_run("run-1").expect("read").expect("exists");
        assert_eq!(run.status, AgentRunStatus::Planning);
        assert!(!run.is_completed(), "restart must not fabricate completion");
        assert!(run.finished_at_ms.is_none());
        drop(core);
    }

    #[test]
    fn restart_during_running_does_not_fabricate_completion() {
        let path = unique_path("rec-running");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            for target in [AgentRunStatus::Planning, AgentRunStatus::Ready, AgentRunStatus::Running]
            {
                runtime.transition(store, target, None).expect("advance");
            }
        });
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let run = core.agent_run("run-1").expect("read").expect("exists");
        assert_eq!(run.status, AgentRunStatus::Running);
        assert!(!run.is_completed());
        assert!(run.started_at_ms.is_some(), "it had started");
        assert!(run.finished_at_ms.is_none(), "and had not finished");
        drop(core);
    }

    #[test]
    fn restart_during_verifying_does_not_fabricate_completion() {
        let path = unique_path("rec-verifying");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            for target in [
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Verifying,
            ] {
                runtime.transition(store, target, None).expect("advance");
            }
        });
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let run = core.agent_run("run-1").expect("read").expect("exists");
        assert_eq!(run.status, AgentRunStatus::Verifying);
        assert!(!run.is_completed(), "verifying is not completion");
        drop(core);
    }

    #[test]
    fn restart_does_not_replay_or_duplicate_transitions() {
        let path = unique_path("rec-noreplay");
        with_store_seed(&path, &["task-1"], |store| {
            let mut runtime =
                AgentRunRuntime::start(store, "run-1", "task-1", 1_000, provenance()).expect("start");
            runtime
                .transition(store, AgentRunStatus::Planning, None)
                .expect("planning");
        });
        let platform = TestPlatform::new();
        PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit");
        let revision_after_first = core.agent_run("run-1").expect("read").expect("exists").revision;
        assert_eq!(revision_after_first, 2);
        drop(core);

        // A second restart must not advance anything.
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("admit 2");
        let run = core.agent_run("run-1").expect("read").expect("exists");
        assert_eq!(run.revision, revision_after_first, "no replay on restart");
        assert_eq!(run.status, AgentRunStatus::Planning);
        drop(core);
    }

    // -------------------------------------------------------------------- helpers

    /// Every legal `from -> to` pair, excluding self-transitions (which are
    /// idempotent replays, not transitions).
    fn all_legal_pairs() -> Vec<(AgentRunStatus, AgentRunStatus)> {
        let mut pairs = Vec::new();
        for from in AgentRunStatus::ALL {
            for to in allowed_targets(from) {
                if *to != from {
                    pairs.push((from, *to));
                }
            }
        }
        pairs
    }

    /// Drive a freshly created run up to `status` along a legal path.
    fn walk_to(store: &mut Store, mut runtime: AgentRunRuntime, status: AgentRunStatus) -> AgentRunRuntime {
        let path: &[AgentRunStatus] = match status {
            AgentRunStatus::Created => &[],
            AgentRunStatus::Planning => &[AgentRunStatus::Planning],
            AgentRunStatus::AwaitingConfirmation => {
                &[AgentRunStatus::Planning, AgentRunStatus::AwaitingConfirmation]
            }
            AgentRunStatus::Ready => &[AgentRunStatus::Planning, AgentRunStatus::Ready],
            AgentRunStatus::Running => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
            ],
            AgentRunStatus::Verifying => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Verifying,
            ],
            AgentRunStatus::Paused => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Paused,
            ],
            AgentRunStatus::Completed => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Ready,
                AgentRunStatus::Running,
                AgentRunStatus::Verifying,
                AgentRunStatus::Completed,
            ],
            AgentRunStatus::Failed => &[
                AgentRunStatus::Planning,
                AgentRunStatus::Failed,
            ],
            AgentRunStatus::Cancelled => &[AgentRunStatus::Planning, AgentRunStatus::Cancelled],
        };
        for target in path {
            runtime
                .transition(
                    store,
                    *target,
                    (*target == AgentRunStatus::Failed).then(|| "walk.failed".to_owned()),
                )
                .expect("walk transition");
        }
        runtime
    }

    // Silence an unused warning for the duration type in case a future helper
    // needs it; cheap and keeps the import list stable.
    #[allow(dead_code)]
    const _TIMEOUT: Duration = Duration::from_secs(10);
    #[allow(dead_code)]
    fn _instant_now() -> Instant {
        Instant::now()
    }
}
