//! P0-4C-B2-C0-A1: structured Recovery Diagnostics (read-only, diagnostic only).
//!
//! Purpose
//! -------
//! When the Recovery Barrier refuses startup, the operator currently sees only a
//! fixed sentence ("recovery unresolved: outbox delivery obligation is
//! unresolved"). That sentence does not say *which* outbox rows block admission,
//! what their `destination`/`status`/`attempts` are, or whether their journal
//! event still exists.
//!
//! This module produces a structured, human- and machine-readable summary of the
//! blocking rows. It is **purely observational**:
//!
//! - It never participates in the `Ok`/`Err` decision. The Barrier result is
//!   computed elsewhere and is final before this module is consulted.
//! - It never writes. Only `outbox_entries()` / `journal_events()` are used, both
//!   plain `SELECT`s on the calling `Store` (no second connection).
//! - It never claims, dispatches, retries or releases anything.
//! - It **never reads `payload_json` or `provenance_json`**. Those columns can
//!   hold user content (titles, prompts, tool arguments) and provider identity.
//!   The DTO deliberately exposes only bounded, non-sensitive identifiers.
//!
//! Sensitive-data boundary (enforced by the field list below, not by filtering):
//! excluded are `payload_json`, `provenance_json`, `lease_owner`, the free-text
//! part of `last_error_code`, session tokens / `Authorization`, and any database
//! path. `database_identity` carries only `system_id`, `core_epoch` and
//! `schema_version`.

use serde::Serialize;

use super::persistence::schema::{EventRecord, OutboxRecord};

/// Version of the diagnostic payload shape. Bump when fields change meaning.
pub const DIAGNOSTIC_SCHEMA_VERSION: u32 = 1;

/// Destination values the production command path can legitimately produce.
/// Anything else is surfaced as [`Classification::UnknownDestination`].
const KNOWN_DESTINATIONS: [&str; 2] = ["task.journal", "task.execution"];

/// `delivery_status` values permitted by the v3 schema CHECK constraint.
const KNOWN_STATUSES: [&str; 7] = [
    "pending",
    "leased",
    "delivery_started",
    "delivered",
    "retry_scheduled",
    "dead_letter",
    "outcome_unknown",
];

/// Which outstanding duty a blocking row represents.
///
/// The variants map one-to-one onto the states that `decide()` treats as an
/// unresolved obligation, plus the anomaly cases that make evidence
/// contradictory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    /// `pending` — queued but never claimed.
    PendingObligation,
    /// `retry_scheduled` — previously attempted, awaiting another attempt.
    RetryScheduledObligation,
    /// `leased` — currently held by a worker.
    LeasedObligation,
    /// `delivery_started` — the executor has begun; an external effect may exist.
    DeliveryStartedObligation,
    /// A row whose stored fields contradict each other.
    IntegrityAnomaly,
    /// The row's `event_id` has no matching journal event.
    MissingJournalEvent,
    /// `delivery_status` outside the schema's permitted set.
    UnknownStatus,
    /// `destination` outside the set the production path can emit.
    UnknownDestination,
    /// Evidence elsewhere was contradictory (journal out of order, etc.).
    ContradictoryEvidence,
}

impl Classification {
    /// Stable machine-readable code for operators and log parsing.
    #[must_use]
    pub fn reason_code(self) -> &'static str {
        match self {
            Self::PendingObligation => "BLOCKED_PENDING_OBLIGATION",
            Self::RetryScheduledObligation => "BLOCKED_RETRY_SCHEDULED_OBLIGATION",
            Self::LeasedObligation => "BLOCKED_LEASED_OBLIGATION",
            Self::DeliveryStartedObligation => "BLOCKED_DELIVERY_STARTED_OBLIGATION",
            Self::IntegrityAnomaly => "BLOCKED_INTEGRITY_ANOMALY",
            Self::MissingJournalEvent => "BLOCKED_MISSING_JOURNAL_EVENT",
            Self::UnknownStatus => "BLOCKED_UNKNOWN_STATUS",
            Self::UnknownDestination => "BLOCKED_UNKNOWN_DESTINATION",
            Self::ContradictoryEvidence => "BLOCKED_CONTRADICTORY_EVIDENCE",
        }
    }
}

/// Non-sensitive database identity. **Never** contains a filesystem path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DatabaseIdentity {
    /// `system_meta.system_id` — an opaque identifier, not a path.
    pub system_id: String,
    /// `core_epoch.epoch` — the persistent Core epoch counter.
    pub core_epoch: u64,
    /// `PRAGMA user_version` — the applied schema version.
    pub schema_version: u32,
}

/// One outbox row that blocks admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockingRecord {
    /// `event_outbox.outbox_id`.
    pub outbox_record_id: i64,
    /// `event_outbox.destination` (raw value; validated against `KNOWN_DESTINATIONS`).
    pub destination: String,
    /// `event_outbox.delivery_status` (raw value).
    pub delivery_status: String,
    /// `event_outbox.attempt_count`.
    pub attempt_count: u32,
    /// `event_outbox.lease_generation`.
    pub lease_generation: u64,
    /// `event_outbox.lease_expires_at_ms`. Deliberately included: it tells the
    /// operator whether a lease may still be live. `lease_owner` is NOT included.
    pub lease_expires_at: Option<u64>,
    /// `event_outbox.delivery_started_at_ms`.
    pub delivery_started_at: Option<u64>,
    /// `event_outbox.created_at_ms`.
    pub created_at_ms: u64,
    /// `event_outbox.event_id`.
    pub event_id: String,
    /// `event_journal.event_type`, or `None` when the journal row is missing.
    pub event_type: Option<String>,
    /// `event_journal.aggregate_id` when `aggregate_type == "task"`.
    pub task_id: Option<String>,
    /// `event_journal.aggregate_type`, or `None` when the journal row is missing.
    pub aggregate_type: Option<String>,
    /// Derived classification.
    pub classification: Classification,
    /// `Classification::reason_code()` — stable string form.
    pub reason_code: &'static str,
}

/// Complete diagnostics for one refused startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoveryDiagnostics {
    /// [`DIAGNOSTIC_SCHEMA_VERSION`].
    pub diagnostic_schema_version: u32,
    /// Decision label the Barrier produced (`"Unresolved"` / `"Quarantined"`).
    pub decision: String,
    /// The Barrier's own reason sentence (unchanged from the classic error).
    pub reason: String,
    /// Non-sensitive database identity.
    pub database_identity: DatabaseIdentity,
    /// `diagnostics.len()` — convenience for log consumers.
    pub blocking_record_count: usize,
    /// Blocking rows, ordered by `outbox_record_id` ascending.
    pub diagnostics: Vec<BlockingRecord>,
}

/// Classify one outbox row, given whether its journal event was found.
fn classify(row: &OutboxRecord, event: Option<&EventRecord>) -> Classification {
    if !KNOWN_DESTINATIONS.contains(&row.destination.as_str()) {
        return Classification::UnknownDestination;
    }
    if !KNOWN_STATUSES.contains(&row.delivery_status.as_str()) {
        return Classification::UnknownStatus;
    }
    if event.is_none() {
        return Classification::MissingJournalEvent;
    }
    // Mirrors `outbox_integrity()`: a claimed-then-reset row is contradictory.
    if row.lease_generation > 0 && row.delivery_status == "pending" {
        return Classification::IntegrityAnomaly;
    }
    match row.delivery_status.as_str() {
        "pending" => Classification::PendingObligation,
        "retry_scheduled" => Classification::RetryScheduledObligation,
        "leased" => Classification::LeasedObligation,
        "delivery_started" => Classification::DeliveryStartedObligation,
        // The remaining known states are terminal and carry no outstanding duty.
        // They are never selected as blockers (see `blocks_startup`), so this arm
        // only exists for exhaustiveness.
        _ => Classification::IntegrityAnomaly,
    }
}

/// Whether a row represents an outstanding duty the Barrier refuses to ignore.
///
/// Kept in lock-step with `recovery_evidence::decide()`; duplicated here rather
/// than refactoring the Barrier so that this module stays purely additive.
///
/// Critical: terminal states (`delivered`, `dead_letter`, `outcome_unknown`) are
/// explicitly **not** blocking. They are classified above only for completeness.
fn blocks_startup(row: &OutboxRecord, event: Option<&EventRecord>) -> bool {
    // An unknown destination or status is itself an anomaly the operator must see.
    if !KNOWN_DESTINATIONS.contains(&row.destination.as_str())
        || !KNOWN_STATUSES.contains(&row.delivery_status.as_str())
    {
        return true;
    }
    // An unknown/terminal status never blocks.
    if event.is_none() {
        // A missing journal event for a live obligation is an anomaly worth
        // reporting; for a terminal row the journal link is not admission-critical.
        return matches!(row.delivery_status.as_str(), "pending" | "retry_scheduled" | "leased" | "delivery_started");
    }
    matches!(
        row.delivery_status.as_str(),
        "pending" | "retry_scheduled" | "leased" | "delivery_started"
    )
}

/// Build diagnostics from already-read rows.
///
/// Pure function over data: no IO, no store access, no mutation. Extracted so it
/// can be unit-tested exhaustively without a database.
#[must_use]
pub fn build_from_rows(
    decision: &str,
    reason: &str,
    identity: DatabaseIdentity,
    outbox_rows: &[OutboxRecord],
    journal_rows: &[EventRecord],
) -> RecoveryDiagnostics {
    let mut diagnostics: Vec<BlockingRecord> = outbox_rows
        .iter()
        .filter_map(|row| {
            let event = journal_rows.iter().find(|e| e.event_id == row.event_id);
            if !blocks_startup(row, event) {
                return None;
            }
            let classification = classify(row, event);
            Some(BlockingRecord {
                outbox_record_id: row.outbox_id,
                destination: row.destination.clone(),
                delivery_status: row.delivery_status.clone(),
                attempt_count: row.attempt_count,
                lease_generation: row.lease_generation,
                lease_expires_at: row.lease_expires_at_ms,
                delivery_started_at: row.delivery_started_at_ms,
                created_at_ms: row.created_at_ms,
                event_id: row.event_id.clone(),
                // Never synthesise event info for a missing journal row.
                event_type: event.map(|e| e.event_type.clone()),
                task_id: event
                    .filter(|e| e.aggregate_type == "task")
                    .map(|e| e.aggregate_id.clone()),
                aggregate_type: event.map(|e| e.aggregate_type.clone()),
                classification,
                reason_code: classification.reason_code(),
            })
        })
        .collect();

    // Stable ordering regardless of how the caller obtained the rows.
    diagnostics.sort_by_key(|record| record.outbox_record_id);

    RecoveryDiagnostics {
        diagnostic_schema_version: DIAGNOSTIC_SCHEMA_VERSION,
        decision: decision.to_owned(),
        reason: reason.to_owned(),
        database_identity: identity,
        blocking_record_count: diagnostics.len(),
        diagnostics,
    }
}

impl RecoveryDiagnostics {
    /// Serialise to compact JSON for a single log line.
    ///
    /// Returns `None` on serialisation failure; callers must treat that as "no
    /// diagnostics" and still report the original startup error.
    #[must_use]
    pub fn to_json(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }
}

/// Read-only collector over an existing `Store`.
///
/// Every method here is a plain read on the caller's own connection. There is no
/// second connection, no write, no claim and no dispatch.
pub struct RecoveryDiagnosticsCollector<'a> {
    store: &'a super::Store,
}

impl<'a> RecoveryDiagnosticsCollector<'a> {
    /// Borrow a Store for diagnostics. Makes no IO by itself.
    #[must_use]
    pub fn new(store: &'a super::Store) -> Self {
        Self { store }
    }

    /// Attempt to build diagnostics. Returns `None` whenever anything goes wrong.
    ///
    /// Failure is intentionally indistinguishable from "no diagnostics": callers
    /// must fall back to the classic `RecoveryUnresolved { reason }` error, so a
    /// diagnostic problem can never influence admission.
    #[must_use]
    pub fn collect(&self, decision: &str, reason: &str) -> Option<RecoveryDiagnostics> {
        let outbox_rows = self.store.outbox_entries().ok()?;
        let journal_rows = self.store.journal_events().ok()?;

        // Identity is best-effort: an unreadable epoch or schema version must not
        // discard the blocking rows, which are the operationally useful part.
        let system_id = match self.store.persisted_system_identity() {
            Ok(super::persistence::sqlite::PersistedSystemIdentity::Present(value)) => value,
            _ => "<unknown>".to_owned(),
        };
        let core_epoch = self.store.core_epoch().map_or(0, |epoch| epoch.value());
        let schema_version = self.store.schema_version().unwrap_or(0);

        Some(build_from_rows(
            decision,
            reason,
            DatabaseIdentity {
                system_id,
                core_epoch,
                schema_version,
            },
            &outbox_rows,
            &journal_rows,
        ))
    }
}
