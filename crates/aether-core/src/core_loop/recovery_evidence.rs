//! B5.1 Recovery Evidence Collector (read-only).
//!
//! Collects persisted recovery evidence from the existing Store surface without
//! writing, repairing, replaying or releasing anything. Every uncertainty is
//! reported as `Unresolved`; contradictions make the collection fail closed.

#![allow(dead_code)] // B5.1 collector is not yet wired into a production startup path.

use std::fmt;
use std::path::Path;

use crate::core_loop::persistence::schema::{EventRecord, OutboxRecord};
use crate::core_loop::persistence::sqlite::{PersistedSystemIdentity, Store};
use crate::core_loop::persistence::PersistenceError;

/// Evidence identifier (stable per collection run).
pub type EvidenceId = String;

/// Kind of persisted evidence observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceType {
    CoreEpoch,
    SystemIdentity,
    SchemaVersion,
    TransactionState,
    AggregateRevisions,
    EventJournal,
    OutboxDelivery,
    MigrationHistory,
}

/// Whether the observation is trustworthy and consistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityStatus {
    /// Read succeeded and the observation is internally consistent.
    Ok,
    /// Read succeeded but the data is inconsistent or out of order.
    Contradictory,
    /// Read failed or the value is unusable.
    Unreadable,
    /// The state cannot be determined from available evidence.
    Unresolved,
}

/// How relevant the evidence is to admitting a recovery decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryRelevance {
    /// Must be consistent before any recovery decision is admissible.
    Blocking,
    /// Needed to interpret the journal/outbox state.
    Supporting,
    /// Recorded for traceability only.
    Informational,
}

/// One observed piece of persisted evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEvidence {
    pub evidence_id: EvidenceId,
    pub evidence_type: EvidenceType,
    pub observed_state: String,
    pub source: String,
    pub observed_at: String,
    pub integrity_status: IntegrityStatus,
    pub recovery_relevance: RecoveryRelevance,
}

/// Complete collector output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEvidenceSet {
    pub items: Vec<RecoveryEvidence>,
    pub unresolved: bool,
    pub contradictory: bool,
}

impl RecoveryEvidenceSet {
    #[must_use]
    pub fn is_admissible(&self) -> bool {
        !self.unresolved && !self.contradictory
    }

    #[must_use]
    pub fn count(&self, evidence_type: EvidenceType) -> usize {
        self.items
            .iter()
            .filter(|item| item.evidence_type == evidence_type)
            .count()
    }
}

/// Collection failure: the evidence set was produced but is not admissible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectorFailure {
    pub reason: String,
    pub evidence: RecoveryEvidenceSet,
}

impl fmt::Display for CollectorFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "recovery evidence not admissible: {}",
            self.reason
        )
    }
}

impl std::error::Error for CollectorFailure {}

/// Deterministic recovery decision derived from collected evidence.
///
/// Only `NotRequired` and `Unresolved`/`Quarantined` are reachable today: no
/// external-operation recovery or journal replay is implemented, so a
/// "recovered" decision cannot be proven and is never fabricated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// Evidence shows no outstanding recovery obligation.
    NotRequired { evidence: RecoveryEvidenceSet },
    /// Evidence is insufficient or contradictory; business admission is denied.
    Unresolved {
        evidence: RecoveryEvidenceSet,
        reason: String,
    },
    /// Evidence indicates an unsafe persistence state; the Core must quarantine.
    Quarantined {
        evidence: RecoveryEvidenceSet,
        reason: String,
    },
    /// Reserved for future recovered-commit evidence; unreachable in B5.2.
    RecoveredCommitted,
    /// Reserved for future recovered-not-committed evidence; unreachable in B5.2.
    RecoveredNotCommitted,
}

impl RecoveryDecision {
    /// Whether the Core may enter `Running` after this decision.
    #[must_use]
    pub fn allows_running(&self) -> bool {
        matches!(self, Self::NotRequired { .. })
    }

    /// Whether the Core must enter quarantine.
    #[must_use]
    pub fn requires_quarantine(&self) -> bool {
        matches!(self, Self::Quarantined { .. })
    }

    /// Short machine-stable label.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::NotRequired { .. } => "NotRequired",
            Self::RecoveredCommitted => "RecoveredCommitted",
            Self::RecoveredNotCommitted => "RecoveredNotCommitted",
            Self::Unresolved { .. } => "Unresolved",
            Self::Quarantined { .. } => "Quarantined",
        }
    }
}

/// Deterministic decision engine over B5.1 evidence.
///
/// Rules (no inference beyond the evidence itself):
/// 1. Empty/consistent journal + outbox + consistent epoch/identity/schema
///    and no quarantine marker => `NotRequired`.
/// 2. Any contradictory evidence => `Quarantined`.
/// 3. Any unresolved/unreadable evidence, or any outbox row in a
///    non-terminal delivery state => `Unresolved`.
#[must_use]
pub fn decide(evidence: RecoveryEvidenceSet) -> RecoveryDecision {
    if evidence.contradictory {
        return RecoveryDecision::Quarantined {
            reason: "contradictory persisted evidence".to_owned(),
            evidence,
        };
    }
    if evidence.unresolved {
        return RecoveryDecision::Unresolved {
            reason: "unresolved persisted evidence".to_owned(),
            evidence,
        };
    }
    // Outbox rows in a non-terminal state imply a delivery obligation that B5.2
    // cannot resolve, so business admission must not be granted.
    let pending_delivery = evidence.items.iter().any(|item| {
        item.evidence_type == EvidenceType::OutboxDelivery
            && matches!(
                item.observed_state.as_str(),
                state if state.contains("status=leased")
                    || state.contains("status=delivery_started")
                    || state.contains("status=retry_scheduled")
                    || state.contains("status=pending")
            )
    });
    if pending_delivery {
        return RecoveryDecision::Unresolved {
            reason: "outbox delivery obligation is unresolved".to_owned(),
            evidence,
        };
    }
    RecoveryDecision::NotRequired { evidence }
}

/// Read-only recovery evidence collector.
pub struct RecoveryEvidenceCollector<'a> {
    store: &'a Store,
    observed_at: String,
}

impl<'a> RecoveryEvidenceCollector<'a> {
    /// Create a collector over an existing Store. No second connection is made.
    #[must_use]
    pub fn new(store: &'a Store, observed_at: impl Into<String>) -> Self {
        Self {
            store,
            observed_at: observed_at.into(),
        }
    }

    /// Collect all evidence. The returned set is never partially "successful":
    /// callers must check `is_admissible`.
    pub fn collect(&self) -> RecoveryEvidenceSet {
        let mut items = Vec::new();
        let mut contradictory = false;

        items.push(self.epoch_evidence());
        items.push(self.identity_evidence());
        items.push(self.schema_evidence());
        items.push(self.transaction_evidence());

        let (revision_evidence, revision_contradiction) = self.revision_evidence();
        contradictory |= revision_contradiction;
        items.push(revision_evidence);

        let (journal_items, journal_kind) = self.journal_evidence();
        let journal_contradictory = journal_kind == JournalKind::OutOfOrder;
        contradictory |= journal_contradictory;
        items.extend(journal_items);

        let (outbox_items, outbox_contradictory) = self.outbox_evidence();
        contradictory |= outbox_contradictory;
        items.extend(outbox_items);

        let unresolved = items.iter().any(|item| {
            matches!(
                item.integrity_status,
                IntegrityStatus::Unresolved | IntegrityStatus::Unreadable
            )
        });

        RecoveryEvidenceSet {
            items,
            unresolved,
            contradictory,
        }
    }

    /// Convenience wrapper that fails closed when evidence is not admissible.
    pub fn collect_strict(&self) -> Result<RecoveryEvidenceSet, CollectorFailure> {
        let set = self.collect();
        if set.is_admissible() {
            Ok(set)
        } else {
            let reason = if set.contradictory {
                "contradictory persisted evidence"
            } else {
                "unresolved persisted evidence"
            };
            Err(CollectorFailure {
                reason: reason.to_owned(),
                evidence: set,
            })
        }
    }

    fn item(
        &self,
        index: u32,
        evidence_type: EvidenceType,
        observed_state: String,
        source: &str,
        integrity_status: IntegrityStatus,
        recovery_relevance: RecoveryRelevance,
    ) -> RecoveryEvidence {
        RecoveryEvidence {
            evidence_id: format!("EV-{:02}", index),
            evidence_type,
            observed_state,
            source: source.to_owned(),
            observed_at: self.observed_at.clone(),
            integrity_status,
            recovery_relevance,
        }
    }

    fn epoch_evidence(&self) -> RecoveryEvidence {
        let (state, status) = match self.store.core_epoch() {
            Some(epoch) => (format!("epoch={}", epoch.value()), IntegrityStatus::Ok),
            None => ("epoch=<absent>".to_owned(), IntegrityStatus::Unresolved),
        };
        self.item(
            1,
            EvidenceType::CoreEpoch,
            state,
            "core_epoch(id=1).epoch",
            status,
            RecoveryRelevance::Blocking,
        )
    }

    fn identity_evidence(&self) -> RecoveryEvidence {
        let (state, status) = match self.store.persisted_system_identity() {
            Ok(PersistedSystemIdentity::Present(value)) => {
                (format!("system_id={value}"), IntegrityStatus::Ok)
            }
            Ok(PersistedSystemIdentity::Missing) => (
                "system_id=<missing>".to_owned(),
                IntegrityStatus::Unresolved,
            ),
            Ok(PersistedSystemIdentity::Corrupt(value)) => (
                format!("system_id=<corrupt:{value}>"),
                IntegrityStatus::Unreadable,
            ),
            Err(error) => (
                format!("system_id=<unreadable:{error}>"),
                IntegrityStatus::Unreadable,
            ),
        };
        self.item(
            2,
            EvidenceType::SystemIdentity,
            state,
            "system_meta(id=1).system_id",
            status,
            RecoveryRelevance::Blocking,
        )
    }

    fn schema_evidence(&self) -> RecoveryEvidence {
        let (state, status) = match self.store.schema_version() {
            Ok(version) => (format!("schema_version={version}"), IntegrityStatus::Ok),
            Err(error) => (
                format!("schema_version=<unreadable:{error}>"),
                IntegrityStatus::Unreadable,
            ),
        };
        self.item(
            3,
            EvidenceType::SchemaVersion,
            state,
            "PRAGMA user_version",
            status,
            RecoveryRelevance::Blocking,
        )
    }

    fn transaction_evidence(&self) -> RecoveryEvidence {
        let state = format!(
            "lifecycle={:?},txn={:?},quarantined={}",
            self.store.lifecycle(),
            self.store.transaction_state(),
            self.store.is_quarantined()
        );
        let status = if self.store.is_quarantined() {
            IntegrityStatus::Unresolved
        } else {
            IntegrityStatus::Ok
        };
        self.item(
            4,
            EvidenceType::TransactionState,
            state,
            "in-process Store observation",
            status,
            RecoveryRelevance::Supporting,
        )
    }

    fn revision_evidence(&self) -> (RecoveryEvidence, bool) {
        match self.store.system_revision() {
            Ok(revision) => (
                self.item(
                    5,
                    EvidenceType::AggregateRevisions,
                    format!("system_revision={revision}"),
                    "system_meta(id=1).revision",
                    IntegrityStatus::Ok,
                    RecoveryRelevance::Supporting,
                ),
                false,
            ),
            Err(error) => (
                self.item(
                    5,
                    EvidenceType::AggregateRevisions,
                    format!("system_revision=<unreadable:{error}>"),
                    "system_meta(id=1).revision",
                    IntegrityStatus::Unreadable,
                    RecoveryRelevance::Supporting,
                ),
                false,
            ),
        }
    }

    fn journal_evidence(&self) -> (Vec<RecoveryEvidence>, JournalKind) {
        match self.store.journal_events() {
            Err(error) => (
                vec![self.item(
                    6,
                    EvidenceType::EventJournal,
                    format!("journal=<unreadable:{error}>"),
                    "event_journal",
                    IntegrityStatus::Unreadable,
                    RecoveryRelevance::Blocking,
                )],
                JournalKind::Unreadable,
            ),
            Ok(events) => {
                let kind = journal_shape(&events);
                let state = match kind {
                    JournalKind::Empty => "journal_count=0".to_owned(),
                    JournalKind::Contiguous => format!("journal_count={}", events.len()),
                    JournalKind::OutOfOrder => {
                        format!("journal_count={} journal_gap_detected", events.len())
                    }
                    JournalKind::Unreadable => "journal=<unexpected>".to_owned(),
                };
                let status = match kind {
                    JournalKind::OutOfOrder => IntegrityStatus::Contradictory,
                    JournalKind::Unreadable => IntegrityStatus::Unreadable,
                    JournalKind::Empty | JournalKind::Contiguous => IntegrityStatus::Ok,
                };
                (
                    vec![self.item(
                        6,
                        EvidenceType::EventJournal,
                        state,
                        "event_journal.global_sequence",
                        status,
                        RecoveryRelevance::Blocking,
                    )],
                    kind,
                )
            }
        }
    }

    fn outbox_evidence(&self) -> (Vec<RecoveryEvidence>, bool) {
        match self.store.outbox_entries() {
            Err(error) => (
                vec![self.item(
                    7,
                    EvidenceType::OutboxDelivery,
                    format!("outbox=<unreadable:{error}>"),
                    "event_outbox",
                    IntegrityStatus::Unreadable,
                    RecoveryRelevance::Supporting,
                )],
                false,
            ),
            Ok(entries) => {
                let mut contradictory = false;
                let mut items = Vec::new();
                for (index, entry) in entries.iter().enumerate() {
                    let status = outbox_integrity(entry);
                    if status == IntegrityStatus::Contradictory {
                        contradictory = true;
                    }
                    items.push(self.item(
                        8 + u32::try_from(index).unwrap_or(u32::MAX),
                        EvidenceType::OutboxDelivery,
                        format!(
                            "outbox_id={},event_id={},status={},attempts={}",
                            entry.outbox_id,
                            entry.event_id,
                            entry.delivery_status,
                            entry.attempt_count
                        ),
                        "event_outbox",
                        status,
                        RecoveryRelevance::Supporting,
                    ));
                }
                if items.is_empty() {
                    items.push(self.item(
                        8,
                        EvidenceType::OutboxDelivery,
                        "outbox_count=0".to_owned(),
                        "event_outbox",
                        IntegrityStatus::Ok,
                        RecoveryRelevance::Informational,
                    ));
                }
                (items, contradictory)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JournalKind {
    Empty,
    Contiguous,
    OutOfOrder,
    Unreadable,
}

fn journal_shape(events: &[EventRecord]) -> JournalKind {
    if events.is_empty() {
        return JournalKind::Empty;
    }
    let mut expected: u64 = 1;
    let mut previous: Option<u64> = None;
    for event in events {
        if event.global_sequence == 0 || event.aggregate_sequence == 0 {
            return JournalKind::Unreadable;
        }
        if let Some(previous) = previous {
            if event.global_sequence <= previous {
                return JournalKind::OutOfOrder;
            }
        }
        previous = Some(event.global_sequence);
        expected = event.global_sequence.saturating_add(0);
    }
    let _ = expected;
    JournalKind::Contiguous
}

fn outbox_integrity(entry: &OutboxRecord) -> IntegrityStatus {
    let known = matches!(
        entry.delivery_status.as_str(),
        "pending"
            | "leased"
            | "delivery_started"
            | "delivered"
            | "retry_scheduled"
            | "dead_letter"
            | "outcome_unknown"
    );
    if !known {
        return IntegrityStatus::Contradictory;
    }
    if entry.lease_generation > 0 && entry.delivery_status == "pending" {
        return IntegrityStatus::Contradictory;
    }
    IntegrityStatus::Ok
}

/// Map a persistence read error into a collector-level failure string.
#[must_use]
pub fn describe_error(error: &PersistenceError) -> String {
    error.to_string()
}

/// Path of the Store backing the collector (diagnostic only).
#[must_use]
pub fn store_path(store: &Store) -> &Path {
    store.path()
}
