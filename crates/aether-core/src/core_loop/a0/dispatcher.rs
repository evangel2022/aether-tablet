//! Test-only simulated Outbox Dispatcher. No network or provider call exists.

use crate::core_loop::persistence::{OutboxRecord, PersistenceError, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SimulatedOutcome {
    Delivered,
    Retryable,
    Permanent,
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DispatchReport {
    pub claimed: usize,
    pub delivered: usize,
    pub retried: usize,
    pub dead_lettered: usize,
    pub outcome_unknown: usize,
}

#[derive(Debug, Clone)]
pub(super) struct SimulatedDispatcher {
    owner: String,
    lease_ms: u64,
    batch_size: u32,
}

impl SimulatedDispatcher {
    pub(super) fn new(owner: impl Into<String>, lease_ms: u64, batch_size: u32) -> Self {
        Self {
            owner: owner.into(),
            lease_ms,
            batch_size,
        }
    }

    pub(super) fn owner(&self) -> &str {
        &self.owner
    }

    pub(super) fn run_once(
        &self,
        store: &mut Store,
        now_ms: u64,
        outcome: SimulatedOutcome,
    ) -> Result<DispatchReport, PersistenceError> {
        let claimed = store.claim_outbox(&self.owner, now_ms, self.lease_ms, self.batch_size)?;
        let mut report = DispatchReport {
            claimed: claimed.len(),
            ..DispatchReport::default()
        };
        for record in claimed {
            store.mark_outbox_delivery_started(
                record.outbox_id,
                &self.owner,
                record.lease_generation,
                now_ms,
            )?;
            match outcome {
                SimulatedOutcome::Delivered => {
                    store.mark_outbox_delivered(
                        record.outbox_id,
                        &self.owner,
                        record.lease_generation,
                        now_ms,
                    )?;
                    report.delivered += 1;
                }
                SimulatedOutcome::Retryable => {
                    store.mark_outbox_retry_scheduled(
                        record.outbox_id,
                        &self.owner,
                        record.lease_generation,
                        now_ms.saturating_add(1_000),
                        "SIMULATED_RETRY",
                    )?;
                    report.retried += 1;
                }
                SimulatedOutcome::Permanent => {
                    store.mark_outbox_dead_letter(
                        record.outbox_id,
                        &self.owner,
                        record.lease_generation,
                        "SIMULATED_PERMANENT",
                    )?;
                    report.dead_lettered += 1;
                }
                SimulatedOutcome::Unknown => {
                    store.mark_outbox_outcome_unknown(
                        record.outbox_id,
                        &self.owner,
                        record.lease_generation,
                        "SIMULATED_UNKNOWN",
                    )?;
                    report.outcome_unknown += 1;
                }
            }
        }
        Ok(report)
    }

    pub(super) fn claim(
        &self,
        store: &mut Store,
        now_ms: u64,
    ) -> Result<Vec<OutboxRecord>, PersistenceError> {
        store.claim_outbox(&self.owner, now_ms, self.lease_ms, self.batch_size)
    }
}
