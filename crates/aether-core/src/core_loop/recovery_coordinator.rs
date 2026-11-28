//! P1-1B-R: startup Recovery Coordinator.
//!
//! # Why this exists
//!
//! The Recovery Barrier (`core_loop::recovery_evidence`) refuses to admit the
//! Core while any `event_outbox` row sits in a non-terminal delivery state
//! (`pending`, `leased`, `delivery_started`, `retry_scheduled`). That rule is a
//! safety property and is **deliberately left untouched**: this module never
//! changes what the Barrier decides. It only makes the database genuinely
//! terminal *before* the Barrier looks at it.
//!
//! Before this module, production code had no path that moved a stranded row
//! forward. The only functions that did (`mark_outbox_retry_scheduled`,
//! `mark_outbox_dead_letter`, `mark_outbox_outcome_unknown`) were called solely
//! from the `#[cfg(test)]` `a0::dispatcher`, and all three require the row to be
//! in `delivery_started` while holding that exact lease. A crash mid-dispatch
//! therefore made every subsequent startup fail, with no built-in remedy.
//!
//! # Placement
//!
//! Runs **after** process ownership, identity, schema and integrity checks and
//! **before** the Barrier collects evidence, so the Barrier judges a genuinely
//! converged state. See `persistent_core::open_inner`.
//!
//! Running after `acquire_process_owner` is what makes the matrix below sound:
//! we hold the writer lock, so no other process can be executing. Any row that
//! still claims a live lease is residue from a process that no longer exists.
//!
//! # Safety boundary (read before extending)
//!
//! * `outcome_unknown` written here is a **conservative terminal state**. It
//!   means "we do not know whether the external side effect happened, and we
//!   will not replay it." It is **not** a human recovery workflow: P1-1B-R ships
//!   no `AgentRun`, no `recovery_required`, no review API and no review UI.
//! * **Do not use this mechanism as a production recovery story for external
//!   side effects.** Until real tools land (P1-2) with per-operation records and
//!   a human resolution path, anything converged here needs a human to decide
//!   what actually happened outside the process.
//! * This module never writes `task_state`. A Task left in `running` stays
//!   `running`; hiding an outbox inconsistency by rewriting Task state is
//!   exactly what this must not do.
//! * A `Task` in `running` whose execution intent was converged to
//!   `outcome_unknown` is stuck in `running` until a human intervenes. That is
//!   the known limitation of this phase, not an accident.

use super::persistence::sqlite::{RecoveryCasOutcome, RecoveryFence, RecoveryTarget};
use super::persistence::Store;

/// Convergence reasons. Persisted as `last_error_code` and echoed into the audit
/// event so an operator can tell the cases apart afterwards.
pub(crate) const REASON_PENDING_ORPHAN: &str = "recovery.pending_orphan";
pub(crate) const REASON_LEASED_EXPIRED: &str = "recovery.leased_expired";
pub(crate) const REASON_LEASED_ACTIVE: &str = "recovery.leased_active_at_startup";
pub(crate) const REASON_DELIVERY_STARTED: &str = "recovery.delivery_started_unknown";
pub(crate) const REASON_RETRY_SCHEDULED: &str = "recovery.retry_scheduled_orphan";

/// One row the Coordinator changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReconciledRow {
    pub outbox_id: i64,
    pub event_id: String,
    pub destination: String,
    pub previous_status: String,
    pub new_status: String,
    pub reason: &'static str,
}

/// What the Coordinator did; used for diagnostics and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecoveryReport {
    pub reconciled: Vec<ReconciledRow>,
    /// Rows that moved between read and CAS and were therefore left alone.
    pub deferred: usize,
}

/// Convergence failure. Never swallowed: `PersistentCore::open` turns this into
/// a startup error and refuses to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoordinatorError(pub String);

impl std::fmt::Display for CoordinatorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Terminal states. The Coordinator never touches a row in one of these, which
/// is what makes repeated startups idempotent.
const TERMINAL_STATUSES: [&str; 3] = ["delivered", "dead_letter", "outcome_unknown"];

/// Decide the convergence for one non-terminal row.
///
/// | status             | lease        | target            | reason |
/// |--------------------|--------------|-------------------|--------|
/// | `pending`          | gen = 0      | `dead_letter`     | never claimed by an executor |
/// | `pending`          | gen > 0      | **none** — integrity contradiction, left to the Barrier |
/// | `leased`           | expired      | `dead_letter`     | never reached `delivery_started` |
/// | `leased`           | still "live" | `outcome_unknown` | holder is gone; cannot prove unused |
/// | `delivery_started` | —            | `outcome_unknown` | side effect unknown |
/// | `retry_scheduled`  | —            | `dead_letter`     | orphaned retry |
///
/// A `pending` row carrying a non-zero `lease_generation` is **not** recovery
/// residue: it is an integrity contradiction. The Recovery Barrier classifies it
/// as `Contradictory` and quarantines the database. Converging it here would
/// rewrite the row into a terminal state before admission inspects it, so the
/// Barrier would observe `Ok` and admit a database it should have refused.
///
/// Returning `None` leaves the row exactly as it is, so it reaches
/// `RecoveryEvidenceCollector` unchanged. `mark_outbox_recovered` enforces the
/// same rule in SQL, so this is the first of two independent gates.
///
/// The "still live" lease case deliberately does **not** wait for the 30 s lease
/// to expire. We already hold the writer lock, so the process that took the lease
/// is gone; waiting would only delay startup without adding information.
fn plan(
    status: &str,
    lease_generation: u64,
    lease_expires_at_ms: Option<u64>,
    now_ms: u64,
) -> Option<(RecoveryTarget, &'static str)> {
    match status {
        "pending" => {
            if lease_generation > 0 {
                // Integrity contradiction: never converge, let the Barrier see it.
                None
            } else {
                Some((RecoveryTarget::DeadLetter, REASON_PENDING_ORPHAN))
            }
        }
        "leased" => match lease_expires_at_ms {
            // A lease that already ran out can never be honoured: no executor
            // reached `delivery_started`, so nothing ran.
            Some(expires) if expires <= now_ms => {
                Some((RecoveryTarget::DeadLetter, REASON_LEASED_EXPIRED))
            }
            // The row claims a live lease, but its owner cannot exist. We cannot
            // prove the executor never started, so the outcome is unknown.
            _ => Some((RecoveryTarget::OutcomeUnknown, REASON_LEASED_ACTIVE)),
        },
        // The executor was invoked and we cannot know whether the external side
        // effect happened. Never auto-retry; never claim failure.
        "delivery_started" => Some((RecoveryTarget::OutcomeUnknown, REASON_DELIVERY_STARTED)),
        "retry_scheduled" => Some((RecoveryTarget::DeadLetter, REASON_RETRY_SCHEDULED)),
        _ => None,
    }
}

/// Converge every stranded outbox row.
///
/// Each row goes through [`Store::mark_outbox_recovered`], which fences on
/// status + generation + owner and commits the state change together with its
/// audit event in one `BEGIN IMMEDIATE` transaction. A row that moved underneath
/// us is reported as deferred, never overwritten.
pub(crate) fn reconcile(store: &mut Store, now_ms: u64) -> Result<RecoveryReport, CoordinatorError> {
    let entries = store
        .outbox_entries()
        .map_err(|error| CoordinatorError(format!("recovery outbox read failed: {error}")))?;

    let mut report = RecoveryReport::default();
    for entry in entries {
        if TERMINAL_STATUSES.contains(&entry.delivery_status.as_str()) {
            continue;
        }
        let Some((target, reason)) = plan(
            &entry.delivery_status,
            entry.lease_generation,
            entry.lease_expires_at_ms,
            now_ms,
        ) else {
            continue;
        };

        let fence = RecoveryFence {
            outbox_id: entry.outbox_id,
            expected_status: entry.delivery_status.clone(),
            expected_generation: entry.lease_generation,
            expected_owner: entry.lease_owner.clone(),
        };

        match store
            .mark_outbox_recovered(&fence, target, reason, now_ms)
            .map_err(|error| CoordinatorError(format!("recovery convergence failed: {error}")))?
        {
            RecoveryCasOutcome::Converged => {
                report.reconciled.push(ReconciledRow {
                    outbox_id: entry.outbox_id,
                    event_id: entry.event_id,
                    destination: entry.destination,
                    previous_status: entry.delivery_status,
                    new_status: target_status(target).to_owned(),
                    reason,
                });
            }
            RecoveryCasOutcome::Fenced => {
                // Row moved between read and CAS. Leave it for the next startup;
                // crucially we do not fabricate a success.
                report.deferred += 1;
            }
        }
    }

    Ok(report)
}

const fn target_status(target: RecoveryTarget) -> &'static str {
    match target {
        RecoveryTarget::DeadLetter => "dead_letter",
        RecoveryTarget::OutcomeUnknown => "outcome_unknown",
    }
}
