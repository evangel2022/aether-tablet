//! P2.5.2 atomic execution-result commit.
//!
//! One IMMEDIATE transaction commits the Task terminal state, the aggregate
//! revision advance, the terminal Journal event AND the execution Outbox row's
//! `delivered` mark together. There is no window where the Task is terminal but
//! the execution intent remains in flight.

use rusqlite::OptionalExtension;

use super::error::{PersistenceError, Result};
use super::schema::{EventDraft, MutationPlan, TaskStateDraft};
use super::sqlite::{to_i64, WriteTransaction};
use crate::core_loop::task_command::{
    TASK_AGGREGATE_TYPE, TASK_EXECUTION_DESTINATION, TASK_EXECUTION_REQUESTED_EVENT,
};

/// Terminal Journal event type emitted when an execution result is committed.
pub const TASK_EXECUTION_COMPLETED_EVENT: &str = "task.execution_completed";

/// Journal event type emitted for every finished execution step.
///
/// P0-6: the schema has no `execution_step` table and Migration SQL is frozen,
/// so a step is persisted as a Journal event whose `payload_json` carries the
/// full `ExecutionStepRecord`. This reuses the existing durable event log, the
/// existing `aggregate_sequence` ordering and the existing per-Task aggregate,
/// so steps are ordered, durable and tenant-scoped exactly like the events they
/// sit beside. No new storage is introduced.
pub const TASK_EXECUTION_STEP_EVENT: &str = "task.execution_step";

/// Identity of one execution attempt, derived from the claimed Outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionResultIdentity {
    pub task_id: String,
    pub outbox_id: i64,
    pub event_id: String,
    pub lease_owner: String,
    pub lease_generation: u64,
    pub expected_task_revision: u64,
}

/// What the executor reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionResultOutcome {
    Succeeded,
    Failed { reason: String },
}

/// Why an execution result was rejected. Nothing is mutated in any case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionResultRejection {
    /// The Outbox row no longer belongs to this owner/generation/status.
    LeaseFenced,
    /// The Task is not at the revision the result was produced for.
    StaleRevision { expected: u64, actual: u64 },
    /// The Task is not in `running` any more.
    InvalidState { actual: String },
    /// The intent event / outbox pairing does not match the result.
    IdentityMismatch { detail: String },
}

/// Result of attempting to commit an execution result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionCommit {
    Committed { revision: u64 },
    Rejected(ExecutionResultRejection),
}

fn validate_intent(
    writable: &WriteTransaction<'_>,
    identity: &ExecutionResultIdentity,
) -> std::result::Result<(), String> {
    let row: Option<(String, String, String, Option<String>)> = writable
        .transaction_ref()
        .query_row(
            "SELECT o.event_id, o.destination, j.event_type, j.aggregate_id
             FROM event_outbox o LEFT JOIN event_journal j ON j.event_id = o.event_id
             WHERE o.outbox_id = ?1",
            [identity.outbox_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((event_id, destination, event_type, aggregate_id)) = row else {
        return Err("execution outbox row not found".to_owned());
    };
    if event_id != identity.event_id {
        return Err("execution event id mismatch".to_owned());
    }
    if destination != TASK_EXECUTION_DESTINATION {
        return Err("execution outbox destination mismatch".to_owned());
    }
    if event_type != TASK_EXECUTION_REQUESTED_EVENT {
        return Err("execution intent event type mismatch".to_owned());
    }
    if aggregate_id.as_deref() != Some(identity.task_id.as_str()) {
        return Err("execution intent task id mismatch".to_owned());
    }
    Ok(())
}

/// Commit one execution result atomically.
///
/// Verifies the lease, the intent pairing, the Task revision and the Task
/// status, then commits the terminal Task state, the terminal Journal event and
/// the Outbox `delivered` mark in a single IMMEDIATE transaction.
pub(crate) fn commit_execution_result(
    writable: &mut WriteTransaction<'_>,
    identity: &ExecutionResultIdentity,
    outcome: &ExecutionResultOutcome,
    now_ms: u64,
) -> Result<std::result::Result<ExecutionCommit, ExecutionResultRejection>> {
    commit_execution_result_with_steps(writable, identity, outcome, now_ms, &[])
}

/// P0-6: commit a result together with its execution step trail.
///
/// The step events are appended inside the SAME IMMEDIATE transaction as the
/// terminal Task state, so a Task can never be terminal while its steps are
/// missing, and a step can never be durable without its attempt committing.
pub(crate) fn commit_execution_result_with_steps(
    writable: &mut WriteTransaction<'_>,
    identity: &ExecutionResultIdentity,
    outcome: &ExecutionResultOutcome,
    now_ms: u64,
    steps: &[crate::core_loop::execution::ExecutionStepRecord],
) -> Result<std::result::Result<ExecutionCommit, ExecutionResultRejection>> {
    let expected_status = match outcome {
        ExecutionResultOutcome::Succeeded => "completed",
        ExecutionResultOutcome::Failed { .. } => "failed",
    };

    // 1-3: lease owner, generation and in-flight status.
    let lease: Option<(Option<String>, i64, String)> = writable
        .transaction_ref()
        .query_row(
            "SELECT lease_owner, lease_generation, delivery_status
             FROM event_outbox WHERE outbox_id = ?1",
            [identity.outbox_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((owner, generation, status)) = lease else {
        return Ok(Err(ExecutionResultRejection::IdentityMismatch {
            detail: "outbox row missing".to_owned(),
        }));
    };
    if owner.as_deref() != Some(identity.lease_owner.as_str())
        || u64::try_from(generation).unwrap_or(u64::MAX) != identity.lease_generation
        || status != "delivery_started"
    {
        return Ok(Err(ExecutionResultRejection::LeaseFenced));
    }

    // 4: intent event/outbox pairing.
    if let Err(detail) = validate_intent(writable, identity) {
        return Ok(Err(ExecutionResultRejection::IdentityMismatch { detail }));
    }

    // 5-6: Task revision and status.
    let task = writable.task_state(&identity.task_id)?;
    let Some(task) = task else {
        return Ok(Err(ExecutionResultRejection::IdentityMismatch {
            detail: "task missing".to_owned(),
        }));
    };
    if task.status != "running" {
        return Ok(Err(ExecutionResultRejection::InvalidState {
            actual: task.status,
        }));
    }
    if task.revision != identity.expected_task_revision {
        return Ok(Err(ExecutionResultRejection::StaleRevision {
            expected: identity.expected_task_revision,
            actual: task.revision,
        }));
    }

    // 7-9: terminal Task state + revision + journal event.
    let next_revision = identity.expected_task_revision.saturating_add(1);
    let payload = match outcome {
        ExecutionResultOutcome::Succeeded => serde_json::json!({
            "task_id": identity.task_id,
            "from": "running",
            "to": expected_status,
            "revision": next_revision,
        }),
        ExecutionResultOutcome::Failed { reason } => serde_json::json!({
            "task_id": identity.task_id,
            "from": "running",
            "to": expected_status,
            "revision": next_revision,
            "reason": reason,
        }),
    };
    let plan = MutationPlan::new()
        .bump_aggregate_revision(
            TASK_AGGREGATE_TYPE,
            &identity.task_id,
            identity.expected_task_revision,
            now_ms,
        )
        .upsert_task_state(TaskStateDraft {
            task_id: task.task_id.clone(),
            run_id: task.run_id.clone(),
            agent_id: task.agent_id.clone(),
            title: task.title.clone(),
            description: task.description.clone(),
            status: expected_status.to_owned(),
            provenance_json: task.provenance_json.clone(),
            created_at_ms: task.created_at_ms,
            updated_at_ms: now_ms.max(task.updated_at_ms),
        })
        .append_event(EventDraft::new(
            TASK_AGGREGATE_TYPE,
            &identity.task_id,
            TASK_EXECUTION_COMPLETED_EVENT,
            1,
            payload.to_string(),
            task.provenance_json.clone(),
            now_ms,
        ));
    // P0-6: append one durable event per executed step, in step order, in the
    // same transaction as the terminal state.
    let mut plan = plan;
    for step in steps {
        plan = plan.append_event(EventDraft::new(
            TASK_AGGREGATE_TYPE,
            &identity.task_id,
            TASK_EXECUTION_STEP_EVENT,
            1,
            step.to_payload_json(),
            task.provenance_json.clone(),
            step.completed_at_ms.unwrap_or(now_ms),
        ));
    }
    writable.execute_plan_internal(&plan)?;

    // 10: mark the execution intent delivered in the same transaction.
    let changed = writable.execute_raw(
        "UPDATE event_outbox
         SET delivery_status = 'delivered',
             delivered_at_ms = ?1,
             lease_owner = NULL,
             lease_expires_at_ms = NULL,
             last_error_code = NULL
         WHERE outbox_id = ?2 AND lease_owner = ?3
           AND lease_generation = ?4 AND delivery_status = 'delivery_started'",
        (
            to_i64(now_ms)?,
            identity.outbox_id,
            &identity.lease_owner,
            to_i64(identity.lease_generation)?,
        ),
    )?;
    if changed != 1 {
        return Err(PersistenceError::OutboxLeaseFenced);
    }
    Ok(Ok(ExecutionCommit::Committed {
        revision: next_revision,
    }))
}
