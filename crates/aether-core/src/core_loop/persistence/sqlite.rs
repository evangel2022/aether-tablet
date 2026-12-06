//! SQLite connection ownership, migration, transaction and backup primitives.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_agent::AgentRun;
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};

use aether_platform_api::PlatformError;
#[cfg(test)]
use aether_platform_api::PlatformProvider;
use serde_json::Value;

use super::core_epoch::CoreEpoch;
use super::error::{PersistenceError, Result};
use super::process_owner::{LeaseError, ProcessWriterOwner, WriterLeaseView};
use crate::core_gate::{CoreGateError, CoreQuarantineGate};

fn map_core_gate_error(error: CoreGateError) -> PersistenceError {
    match error {
        CoreGateError::Quarantined => PersistenceError::CoreQuarantined,
        CoreGateError::ShuttingDown => PersistenceError::CoreShuttingDown,
    }
}

fn map_lease_error(error: LeaseError) -> PersistenceError {
    match error {
        LeaseError::AlreadyLeased => PersistenceError::WriterLockUnavailable(
            "a Store already holds this process writer lease".to_owned(),
        ),
    }
}

fn map_platform_error(error: PlatformError) -> PersistenceError {
    match error {
        PlatformError::AlreadyHeld { .. } => PersistenceError::WriterLockHeld,
        PlatformError::Unavailable(source) => {
            PersistenceError::WriterLockUnavailable(source.to_string())
        }
        PlatformError::UnsupportedPlatform => {
            PersistenceError::WriterLockUnavailable("unsupported platform".to_owned())
        }
    }
}
use super::lifecycle::{
    CloseFailure, CloseReceipt, CommitOutcome, ConnectionGeneration, ObservedTxnState,
    StoreLifecycle, TransactionState,
};
use super::migrations::{migrate, schema_version, validate_history};
use super::schema::{
    payload_fingerprint, AppendedEvent, BackupReport, CommandOutcome, CommandRequest,
    ConfigurationReport, EventDraft, EventRecord, IdempotencyRecord, IdempotentCommand,
    MigrationReport, Mutation, MutationOutcome, MutationPlan, OutboxRecord, SequenceAllocation,
    AgentRunStateDraft, TaskState, TaskStateDraft, CANONICALIZATION_VERSION,
    CURRENT_SCHEMA_VERSION,
    AttemptDirective, RecoveryDecisionDraft, DEFAULT_BUSY_TIMEOUT_MS, FINGERPRINT_VERSION,
    AgentResultDraft,
    AgentResultRecord,
    AgentRunRecoveryRow, RecoveryAuditRecord, RecoveryHistoryPage,
    FOREIGN_KEYS_ON, MAX_EVENT_PAYLOAD_BYTES,
    RESPONSE_SCHEMA_VERSION, SINGLETON_ID, SYNCHRONOUS_FULL, TEST_DATABASE_APPLICATION_ID,
    WAL_AUTOCHECKPOINT_PAGES, RECOVERY_HISTORY_LIMIT,
};

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartupEpochFault {
    None,
    PanicBeforeCommit,
    PanicAfterCommit,
    UnknownAfterCommit,
}

/// Persisted application-level identity observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PersistedSystemIdentity {
    Present(String),
    Missing,
    Corrupt(String),
}

/// P1-1B-R: the ownership facts a recovery convergence is fenced on.
///
/// Captured when the Coordinator reads a stranded row, and re-checked by
/// [`Store::mark_outbox_recovered`] before anything is written. Every field must
/// still match, otherwise the row moved and the convergence is abandoned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryFence {
    pub outbox_id: i64,
    /// The `delivery_status` observed when the row was read.
    pub expected_status: String,
    pub expected_generation: u64,
    /// The observed lease owner. `None` represents SQL NULL and is compared with
    /// `IS NULL` semantics — never coerced to an empty string.
    pub expected_owner: Option<String>,
}

/// P1-1B-R: the only two statuses startup recovery may converge a row into.
///
/// Deliberately a closed enum rather than a `&str`: recovery can move work out of
/// the retry path (`dead_letter`) or record that the outcome cannot be known
/// (`outcome_unknown`). It must never be able to mark work delivered or
/// re-schedulable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryTarget {
    /// The row will never be delivered automatically.
    DeadLetter,
    /// The outcome is unknowable; automatic replay is forbidden.
    OutcomeUnknown,
}

impl RecoveryTarget {
    const fn as_status(self) -> &'static str {
        match self {
            Self::DeadLetter => "dead_letter",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// P1-1B-R: result of a fenced recovery convergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryCasOutcome {
    /// The row matched the fence and was converged; the audit event is committed.
    Converged,
    /// The row no longer matched the fence. Nothing was written.
    Fenced,
}

/// P1-1B-R: build the `recovery.reconciled` audit event for one convergence.
///
/// `EventDraft::new` leaves `outbox_destination` as `None`, and this function
/// never calls `with_outbox`, so the audit record creates no delivery
/// obligation. If it did, the Recovery Barrier would deadlock on its own audit
/// trail.
fn recovery_audit_event(
    fence: &RecoveryFence,
    target: RecoveryTarget,
    reason: &str,
    now_ms: u64,
) -> Result<EventDraft> {
    let payload = serde_json::json!({
        "outbox_id": fence.outbox_id,
        "from_status": fence.expected_status,
        "to_status": target.as_status(),
        "reason": reason,
        "lease_generation": fence.expected_generation,
        "observed_at_ms": now_ms,
    });
    let provenance = aether_domain::RuntimeProvenance::simulated("aether-recovery-coordinator")
        .map_err(|error| {
            PersistenceError::InvalidArgument(format!("recovery provenance: {error}"))
        })?;
    let provenance_json = serde_json::to_string(&provenance).map_err(|error| {
        PersistenceError::InvalidArgument(format!("recovery provenance is not serializable: {error}"))
    })?;
    Ok(EventDraft::new(
        "recovery",
        fence.outbox_id.to_string(),
        "recovery.reconciled",
        1,
        payload.to_string(),
        provenance_json,
        now_ms,
    ))
}

/// Owns one SQLite connection and exposes only persistence primitives.
///
/// The connection is not a general-purpose SQL doorway: no method accepts
/// caller-provided SQL.
pub struct Store {
    pub(super) connection: Connection,
    path: PathBuf,
    migration: MigrationReport,
    lifecycle: StoreLifecycle,
    transaction_state: TransactionState,
    commit_outcome: Option<CommitOutcome>,
    generation: ConnectionGeneration,
    quarantine_reason: Option<String>,
    test_database_marker: bool,
    #[cfg(test)]
    simulate_commit_unknown: bool,
    #[cfg(test)]
    simulate_commit_autocommit_false: bool,
    #[cfg(test)]
    simulate_rollback_failure: bool,
    #[cfg(test)]
    simulate_close_failure: bool,
    #[cfg(test)]
    panic_after_mutations: bool,
    /// Test-only: fail the next idempotent write inside the transaction.
    #[cfg(test)]
    pre_commit_failure_armed: bool,
    /// Non-owning lease on the process-level WriterLock owner. Declared last so
    /// the SQLite connection closes before the lease reference is dropped.
    writer_lease: Option<WriterLeaseView>,
    core_epoch: Option<CoreEpoch>,
    #[cfg(test)]
    startup_epoch_fault: StartupEpochFault,
}

impl fmt::Debug for Store {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Store")
            .field("path", &self.path)
            .field("migration", &self.migration)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Open or create a writable store, configure it and apply migrations.
    #[cfg(test)]
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_busy_timeout(path, DEFAULT_BUSY_TIMEOUT_MS)
    }

    /// Test-only writable constructor. Production writable Stores must use
    /// [`Store::open_with_platform`].
    #[cfg(test)]
    pub fn open_with_busy_timeout(path: impl AsRef<Path>, busy_timeout_ms: u64) -> Result<Self> {
        Self::open_with_busy_timeout_internal(path, busy_timeout_ms, false, None)
    }

    /// Test-only legacy constructor. Production B4c open is
    /// `open_with_owner`; this path is kept only for existing test fixtures.
    #[cfg(test)]
    pub(crate) fn open_with_platform(
        path: impl AsRef<Path>,
        busy_timeout_ms: u64,
        platform: &dyn PlatformProvider,
    ) -> Result<Self> {
        let path = path.as_ref();
        let owner = ProcessWriterOwner::acquire(platform, path).map_err(map_platform_error)?;
        let writer_lease = owner.try_lease().map_err(map_lease_error)?;
        let mut store = Self::open_with_busy_timeout_internal(
            path,
            busy_timeout_ms,
            false,
            Some(writer_lease),
        )?;
        store.startup_core_epoch()?;
        Ok(store)
    }

    /// B4c process-owned writable Store constructor.
    ///
    /// The external `ProcessWriterOwner` holds the final guard; the Store only
    /// holds a non-owning lease. Closing/dropping the Store cannot release the
    /// process lock while the owner is alive.
    pub(crate) fn open_with_owner(
        path: impl AsRef<Path>,
        busy_timeout_ms: u64,
        owner: &Arc<ProcessWriterOwner>,
        gate: &CoreQuarantineGate,
    ) -> Result<Self> {
        gate.check_store_open().map_err(map_core_gate_error)?;
        let writer_lease = owner.try_lease().map_err(map_lease_error)?;
        let mut store = Self::open_with_busy_timeout_internal(
            path.as_ref(),
            busy_timeout_ms,
            false,
            Some(writer_lease),
        )?;
        store.startup_core_epoch()?;
        Ok(store)
    }

    /// Test-only startup constructor with injected platform and epoch fault.
    #[cfg(test)]
    pub(crate) fn open_with_platform_for_test(
        path: impl AsRef<Path>,
        busy_timeout_ms: u64,
        platform: &dyn PlatformProvider,
        fault: StartupEpochFault,
    ) -> Result<Self> {
        let path = path.as_ref();
        let owner = ProcessWriterOwner::acquire(platform, path).map_err(map_platform_error)?;
        let writer_lease = owner.try_lease().map_err(map_lease_error)?;
        let mut store = Self::open_with_busy_timeout_internal(
            path,
            busy_timeout_ms,
            false,
            Some(writer_lease),
        )?;
        store.startup_epoch_fault = fault;
        if fault == StartupEpochFault::UnknownAfterCommit {
            store.simulate_commit_autocommit_false = true;
        }
        store.startup_core_epoch()?;
        Ok(store)
    }

    /// Test-only secondary connection used by transaction-boundary tests. It
    /// bypasses only the test-database marker check in test builds so a second
    /// writable connection can observe/attempt a claim while the primary
    /// transaction is open. It is absent from production builds.
    #[cfg(test)]
    pub(super) fn open_test_secondary(
        path: impl AsRef<Path>,
        busy_timeout_ms: u64,
    ) -> Result<Self> {
        Self::open_with_busy_timeout_internal(path, busy_timeout_ms, true, None)
    }

    fn open_with_busy_timeout_internal(
        path: impl AsRef<Path>,
        busy_timeout_ms: u64,
        allow_test_database: bool,
        writer_lease: Option<WriterLeaseView>,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();

        // Ownership was acquired before this constructor was entered. Test-only
        // constructors deliberately pass None and are excluded from production
        // writable Store enforcement.

        // Read the version before changing any persistent connection setting.
        // A read-only probe avoids journal-mode/WAL writes for an existing DB.
        if let Some(preflight_version) = preflight_user_version(&path)? {
            if preflight_version > CURRENT_SCHEMA_VERSION {
                return Err(PersistenceError::UnsupportedSchemaVersion {
                    found: preflight_version,
                    supported: CURRENT_SCHEMA_VERSION,
                });
            }
        }

        let mut connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )?;
        if !allow_test_database {
            reject_test_database(&connection)?;
        }
        // Re-check immediately after opening and before configuration. This is
        // the path for a database that could not be opened read-only (for
        // example, a WAL database without a usable read-only sidecar).
        let opened_version = schema_version(&connection)?;
        if opened_version > CURRENT_SCHEMA_VERSION {
            return Err(PersistenceError::UnsupportedSchemaVersion {
                found: opened_version,
                supported: CURRENT_SCHEMA_VERSION,
            });
        }
        configure_writable_connection(&connection, busy_timeout_ms)?;
        // AETHER-DB-PRE-MIGRATION-BACKUP-1: snapshot the database before any DDL
        // runs. Fail-closed: if this returns Err the open fails and nothing is
        // migrated. A file that is already at the current version, or that does
        // not exist yet, needs no copy and the guard says so.
        let _backup = backup_before_migration(&connection, &path)?;
        let migration = migrate(&mut connection)?;
        validate_schema_version(&connection)?;
        validate_schema_objects(&connection)?;
        quick_check_connection(&connection)?;
        let test_database_marker = allow_test_database && is_test_database_marker(&connection)?;
        Ok(Self {
            connection,
            path,
            migration,
            lifecycle: StoreLifecycle::Open,
            transaction_state: TransactionState::Idle,
            commit_outcome: Some(CommitOutcome::NotStarted),
            generation: ConnectionGeneration::next(),
            quarantine_reason: None,
            test_database_marker,
            #[cfg(test)]
            simulate_commit_unknown: false,
            #[cfg(test)]
            simulate_commit_autocommit_false: false,
            #[cfg(test)]
            simulate_rollback_failure: false,
            #[cfg(test)]
            simulate_close_failure: false,
            #[cfg(test)]
            panic_after_mutations: false,
            #[cfg(test)]
            pre_commit_failure_armed: false,
            writer_lease,
            core_epoch: None,
            #[cfg(test)]
            startup_epoch_fault: StartupEpochFault::None,
        })
    }

    /// Open an existing database read-only, without running migrations.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        reject_test_database(&connection)?;
        configure_read_only_connection(&connection)?;
        validate_schema_version(&connection)?;
        validate_history(&connection)?;
        validate_schema_objects(&connection)?;
        quick_check_connection(&connection)?;
        Ok(Self {
            connection,
            path,
            migration: MigrationReport {
                from_version: CURRENT_SCHEMA_VERSION,
                to_version: CURRENT_SCHEMA_VERSION,
                applied: false,
                checksum: 0,
            },
            lifecycle: StoreLifecycle::Open,
            transaction_state: TransactionState::Idle,
            commit_outcome: Some(CommitOutcome::NotStarted),
            generation: ConnectionGeneration::next(),
            quarantine_reason: None,
            test_database_marker: false,
            #[cfg(test)]
            simulate_commit_unknown: false,
            #[cfg(test)]
            simulate_commit_autocommit_false: false,
            #[cfg(test)]
            simulate_rollback_failure: false,
            #[cfg(test)]
            simulate_close_failure: false,
            #[cfg(test)]
            panic_after_mutations: false,
            #[cfg(test)]
            pre_commit_failure_armed: false,
            writer_lease: None,
            core_epoch: None,
            #[cfg(test)]
            startup_epoch_fault: StartupEpochFault::None,
        })
    }

    /// Open a test-marked Store. This method exists only in test builds; it
    /// marks the database after opening so production opens of the same path
    /// fail closed.
    #[cfg(test)]
    pub fn open_test(path: impl AsRef<Path>) -> Result<Self> {
        let mut store = Self::open(path)?;
        store.mark_test_database()?;
        Ok(store)
    }

    /// Mark the current test database and remember that it is test-only.
    #[cfg(test)]
    pub fn mark_test_database(&mut self) -> Result<()> {
        self.connection
            .pragma_update(None, "application_id", TEST_DATABASE_APPLICATION_ID)?;
        self.test_database_marker = true;
        Ok(())
    }

    /// Test-only observation injection for the commit-uncertain state machine.
    #[cfg(test)]
    pub fn set_simulate_commit_unknown(&mut self, enabled: bool) {
        self.simulate_commit_unknown = enabled;
    }

    /// Test-only hook: panic after mutations/idempotency are applied but before
    /// COMMIT is requested. The transaction Drop performs rollback, but the
    /// caller must treat the outcome as unknown and quarantine the Store.
    #[cfg(test)]
    pub fn set_panic_after_mutations(&mut self, enabled: bool) {
        self.panic_after_mutations = enabled;
    }

    /// Quarantine this Store. This is deliberately not a recovery operation and
    /// makes no claim that the current transaction terminated.
    pub fn quarantine(&mut self, reason: impl Into<String>) {
        if self.lifecycle == StoreLifecycle::Open
            && self
                .lifecycle
                .can_transition_to(StoreLifecycle::Quarantined)
        {
            self.lifecycle = StoreLifecycle::Quarantined;
        }
        self.quarantine_reason = Some(reason.into());
    }

    /// Whether this Store has been quarantined.
    #[must_use]
    pub fn is_quarantined(&self) -> bool {
        self.lifecycle.is_quarantined()
    }

    /// Current memory-only Store lifecycle (diagnostics/tests).
    #[must_use]
    pub(crate) fn lifecycle(&self) -> StoreLifecycle {
        self.lifecycle
    }

    /// Current transaction phase (diagnostics/tests).
    #[must_use]
    pub(crate) fn transaction_state(&self) -> TransactionState {
        self.transaction_state
    }

    /// Last established transaction-scoped CommitOutcome, if any.
    #[must_use]
    pub(crate) fn commit_outcome(&self) -> Option<CommitOutcome> {
        self.commit_outcome
    }

    /// Process-local connection generation.
    #[must_use]
    pub(crate) fn generation(&self) -> ConnectionGeneration {
        self.generation
    }

    /// Core Epoch bound to this Store, if it is a production writable Store.
    #[must_use]
    pub(crate) fn core_epoch(&self) -> Option<CoreEpoch> {
        self.core_epoch
    }

    #[cfg(test)]
    pub fn set_simulate_commit_autocommit_false(&mut self, enabled: bool) {
        self.simulate_commit_autocommit_false = enabled;
    }

    #[cfg(test)]
    pub fn set_simulate_close_failure(&mut self, enabled: bool) {
        self.simulate_close_failure = enabled;
    }

    #[cfg(test)]
    /// Test-only: arm a deterministic pre-COMMIT persistence failure.
    #[cfg(test)]
    pub(crate) fn arm_pre_commit_failure_for_test(&mut self) {
        self.pre_commit_failure_armed = true;
    }

    /// Test-only: whether the pre-COMMIT failure is armed.
    #[cfg(test)]
    pub(crate) fn pre_commit_failure_armed_for_test(&self) -> bool {
        self.pre_commit_failure_armed
    }

    /// Test-only: consume the armed pre-COMMIT failure flag.
    #[cfg(test)]
    pub(crate) fn take_pre_commit_failure_for_test(&mut self) -> bool {
        std::mem::take(&mut self.pre_commit_failure_armed)
    }

    #[cfg(test)]
    pub fn set_simulate_rollback_failure(&mut self, enabled: bool) {
        self.simulate_rollback_failure = enabled;
    }

    #[cfg(test)]
    fn note_simulated_commit_unknown(&mut self, reason: &str) {
        self.transaction_state = TransactionState::TerminationUnknown;
        self.commit_outcome = Some(CommitOutcome::OutcomeUnknown);
        self.quarantine(reason);
    }

    #[cfg(test)]
    fn note_simulated_rollback_failure(&mut self) {
        self.transaction_state = TransactionState::TerminationUnknown;
        self.commit_outcome = Some(CommitOutcome::OutcomeUnknown);
        self.quarantine("simulated rollback failure after Core Epoch fencing rejection");
    }

    /// Test-only real COMMIT failure using a deferred foreign-key violation.
    /// This exercises SQLite's actual COMMIT error path; it is not a fake error.
    #[cfg(test)]
    pub(crate) fn test_deferred_foreign_key_commit_error(&mut self) -> Result<()> {
        self.with_immediate_transaction(|transaction| {
            transaction.execute_batch("PRAGMA defer_foreign_keys = ON")?;
            transaction.execute(
                "INSERT INTO event_outbox
                    (event_id, destination, delivery_status, created_at_ms)
                 VALUES ('missing-event-for-b2', 'test', 'pending', 0)",
                [],
            )?;
            Ok(())
        })
    }

    fn record_commit_result(&mut self, result: rusqlite::Result<()>) -> Result<()> {
        let autocommit = self.connection.is_autocommit();
        #[cfg(test)]
        let autocommit = if self.simulate_commit_autocommit_false {
            false
        } else {
            autocommit
        };
        let commit_ok = result.is_ok();
        let (transaction_state, commit_outcome, quarantine) =
            classify_commit_observation(commit_ok, autocommit);
        self.transaction_state = transaction_state;
        self.commit_outcome = Some(commit_outcome);
        match result {
            Ok(()) if !quarantine => Ok(()),
            Ok(()) => {
                self.quarantine("commit returned ok but autocommit observation was false");
                Err(PersistenceError::CommitOutcomeUnknown(
                    "committed transaction but autocommit observation was false".to_owned(),
                ))
            }
            Err(error) => {
                self.quarantine(format!("commit failed: {error}"));
                Err(PersistenceError::CommitOutcomeUnknown(error.to_string()))
            }
        }
    }

    fn record_rollback_result(&mut self, result: rusqlite::Result<()>) -> Result<()> {
        match result {
            Ok(()) if self.connection.is_autocommit() => {
                self.transaction_state = TransactionState::Finalized;
                self.commit_outcome = Some(CommitOutcome::DefinitelyNotCommitted);
                Ok(())
            }
            Ok(()) => {
                self.transaction_state = TransactionState::TerminationUnknown;
                self.commit_outcome = Some(CommitOutcome::OutcomeUnknown);
                self.quarantine("rollback returned ok but autocommit observation was false");
                Err(PersistenceError::CommitOutcomeUnknown(
                    "rollback could not prove transaction termination".to_owned(),
                ))
            }
            Err(error) => {
                self.transaction_state = TransactionState::TerminationUnknown;
                self.commit_outcome = Some(CommitOutcome::OutcomeUnknown);
                self.quarantine(format!("rollback failed: {error}"));
                Err(PersistenceError::CommitOutcomeUnknown(format!(
                    "rollback failed: {error}"
                )))
            }
        }
    }

    fn with_startup_transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.ensure_writable()?;
        let transaction = match self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
        {
            Ok(transaction) => transaction,
            Err(error) => {
                self.transaction_state = TransactionState::Idle;
                self.commit_outcome = Some(CommitOutcome::NotStarted);
                return Err(PersistenceError::from(error));
            }
        };
        self.transaction_state = TransactionState::Active;
        self.commit_outcome = None;
        let mut transaction = transaction;
        match operation(&mut transaction) {
            Ok(value) => {
                self.transaction_state = TransactionState::CommitRequested;
                let result = transaction.commit();
                self.record_commit_result(result)?;
                Ok(value)
            }
            Err(error) => {
                let result = transaction.rollback();
                self.record_rollback_result(result)?;
                Err(error)
            }
        }
    }

    fn startup_core_epoch(&mut self) -> Result<()> {
        #[cfg(test)]
        let startup_fault = self.startup_epoch_fault;
        let next_epoch = self.with_startup_transaction(|transaction| {
            let row: Option<(i64, Option<String>)> = transaction
                .query_row(
                    "SELECT epoch, system_id FROM core_epoch WHERE id = ?1",
                    params![SINGLETON_ID],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(map_epoch_row_error)?;
            let (raw_epoch, bound_system_id) = row.ok_or(PersistenceError::CoreEpochMissing)?;
            let current = u64::try_from(raw_epoch).map_err(|_| {
                PersistenceError::CoreEpochMalformed("epoch is not a non-negative u64".to_owned())
            })?;

            let initialized_system: Option<String> = transaction
                .query_row(
                    "SELECT system_id FROM system_meta WHERE id = ?1",
                    params![SINGLETON_ID],
                    |row| row.get(0),
                )
                .optional()?;
            match (bound_system_id.as_deref(), initialized_system.as_deref()) {
                (None, None) => {}
                (Some(bound), Some(initialized)) if bound == initialized => {}
                _ => return Err(PersistenceError::CoreEpochSystemMismatch),
            }

            let next = current
                .checked_add(1)
                .ok_or(PersistenceError::CoreEpochOverflow)?;
            #[cfg(test)]
            if startup_fault == StartupEpochFault::PanicBeforeCommit {
                panic!("injected Core Epoch startup panic before COMMIT");
            }
            let updated_at_ms = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
            let changed = transaction.execute(
                "UPDATE core_epoch SET epoch = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![
                    i64::try_from(next).map_err(|_| PersistenceError::CoreEpochOverflow)?,
                    updated_at_ms,
                    SINGLETON_ID
                ],
            )?;
            if changed != 1 {
                return Err(PersistenceError::CoreEpochMissing);
            }
            Ok(CoreEpoch::from_persisted(next))
        })?;
        self.core_epoch = Some(next_epoch);
        #[cfg(test)]
        if startup_fault == StartupEpochFault::PanicAfterCommit {
            panic!("injected Core Epoch startup panic after COMMIT");
        }
        Ok(())
    }

    pub(super) fn with_immediate_transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.ensure_writable()?;
        let transaction = match self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
        {
            Ok(transaction) => transaction,
            Err(error) => {
                self.transaction_state = TransactionState::Idle;
                self.commit_outcome = Some(CommitOutcome::NotStarted);
                return Err(PersistenceError::from(error));
            }
        };
        self.transaction_state = TransactionState::Active;
        self.commit_outcome = None;
        let mut transaction = transaction;
        if let Err(error) = check_epoch_fence(&transaction, self.core_epoch) {
            let result = transaction.rollback();
            #[cfg(test)]
            if self.simulate_rollback_failure {
                self.note_simulated_rollback_failure();
                return Err(PersistenceError::CommitOutcomeUnknown(
                    "simulated rollback failure after Core Epoch fencing rejection".to_owned(),
                ));
            }
            self.record_rollback_result(result)?;
            self.quarantine(format!("Core Epoch fence rejected write: {error}"));
            return Err(error);
        }
        match operation(&mut transaction) {
            Ok(value) => {
                self.transaction_state = TransactionState::CommitRequested;
                let result = transaction.commit();
                self.record_commit_result(result)?;
                Ok(value)
            }
            Err(error) => {
                let result = transaction.rollback();
                self.record_rollback_result(result)?;
                Err(error)
            }
        }
    }

    pub(crate) fn with_write_transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut WriteTransaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.ensure_writable()?;
        // Read the test-only flag before the connection borrows `self`.
        #[cfg(test)]
        let pre_commit_failure = self.take_pre_commit_failure_for_test();
        let transaction = match self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
        {
            Ok(transaction) => transaction,
            Err(error) => {
                self.transaction_state = TransactionState::Idle;
                self.commit_outcome = Some(CommitOutcome::NotStarted);
                return Err(PersistenceError::from(error));
            }
        };
        self.transaction_state = TransactionState::Active;
        self.commit_outcome = None;
        let mut writable = WriteTransaction { transaction };
        if let Err(error) = check_epoch_fence(writable.connection(), self.core_epoch) {
            let transaction = writable.into_transaction();
            let result = transaction.rollback();
            #[cfg(test)]
            if self.simulate_rollback_failure {
                self.note_simulated_rollback_failure();
                return Err(PersistenceError::CommitOutcomeUnknown(
                    "simulated rollback failure after Core Epoch fencing rejection".to_owned(),
                ));
            }
            self.record_rollback_result(result)?;
            self.quarantine(format!("Core Epoch fence rejected write: {error}"));
            return Err(error);
        }
        let operation_result = operation(&mut writable);
        let transaction = writable.into_transaction();
        #[cfg(test)]
        if pre_commit_failure {
            // Known pre-COMMIT failure: roll back through the normal path.
            let result = transaction.rollback();
            self.record_rollback_result(result)?;
            return Err(PersistenceError::InvalidConfiguration(
                "injected pre-commit persistence failure".to_owned(),
            ));
        }
        match operation_result {
            Ok(value) => {
                self.transaction_state = TransactionState::CommitRequested;
                let result = transaction.commit();
                self.record_commit_result(result)?;
                Ok(value)
            }
            Err(error) => {
                let result = transaction.rollback();
                self.record_rollback_result(result)?;
                Err(error)
            }
        }
    }

    /// Consume the Store and release the SQLite connection.
    ///
    /// On error the Store is returned so the caller retains the connection and
    /// the established CommitOutcome. Close failure never rewrites a Committed
    /// outcome.
    #[allow(clippy::result_large_err)] // B2 contract requires returning the Store on failure.
    pub(crate) fn close(mut self) -> std::result::Result<CloseReceipt, (Self, CloseFailure)> {
        if matches!(
            self.transaction_state,
            TransactionState::Active | TransactionState::CommitRequested
        ) {
            return Err((self, CloseFailure::ActiveTransaction));
        }
        if self.transaction_state == TransactionState::TerminationUnknown {
            return Err((self, CloseFailure::TransactionTerminationUnknown));
        }
        if !self.lifecycle.can_transition_to(StoreLifecycle::Closing) {
            return Err((self, CloseFailure::ActiveTransaction));
        }
        self.lifecycle = StoreLifecycle::Closing;
        #[cfg(test)]
        if self.simulate_close_failure {
            self.lifecycle = StoreLifecycle::CloseFailed;
            return Err((self, CloseFailure::Simulated));
        }

        let closed_at_ms = now_unix_ms();
        let observed = ObservedTxnState::from(self.transaction_state);
        let commit_outcome = self.commit_outcome.unwrap_or(CommitOutcome::NotStarted);

        let Self {
            connection,
            path,
            migration,
            lifecycle,
            transaction_state,
            commit_outcome: retained_commit_outcome,
            generation,
            quarantine_reason,
            test_database_marker,
            #[cfg(test)]
            simulate_commit_unknown,
            #[cfg(test)]
            simulate_commit_autocommit_false,
            #[cfg(test)]
            simulate_rollback_failure,
            #[cfg(test)]
            simulate_close_failure,
            #[cfg(test)]
            panic_after_mutations,
            #[cfg(test)]
            pre_commit_failure_armed,
            writer_lease,
            core_epoch,
            #[cfg(test)]
            startup_epoch_fault,
        } = self;

        match connection.close() {
            Ok(()) => {
                // The lease is dropped after SQLite close. It never owns the
                // final WriterLock: an external ProcessWriterOwner keeps it live.
                Ok(CloseReceipt {
                    generation,
                    transaction_state: observed,
                    commit_outcome,
                    closed_at_ms,
                })
            }
            Err((connection, error)) => {
                let store = Self {
                    connection,
                    path,
                    migration,
                    lifecycle: StoreLifecycle::CloseFailed,
                    transaction_state,
                    commit_outcome: retained_commit_outcome,
                    generation,
                    quarantine_reason,
                    test_database_marker,
                    #[cfg(test)]
                    simulate_commit_unknown,
                    #[cfg(test)]
                    simulate_commit_autocommit_false,
                    #[cfg(test)]
                    simulate_rollback_failure,
                    #[cfg(test)]
                    simulate_close_failure,
                    #[cfg(test)]
                    panic_after_mutations,
                    #[cfg(test)]
                    pre_commit_failure_armed,
                    writer_lease,
                    core_epoch,
                    #[cfg(test)]
                    startup_epoch_fault,
                };
                let _ = lifecycle;
                Err((store, CloseFailure::Sqlite(error)))
            }
        }
    }

    /// Owner identity of the Store's non-owning lease, if any.
    pub(crate) fn writer_lease_owner_id(&self) -> Option<u64> {
        self.writer_lease.as_ref().map(WriterLeaseView::owner_id)
    }

    /// Human-readable quarantine reason, if any.    #[must_use]
    pub fn quarantine_reason(&self) -> Option<&str> {
        self.quarantine_reason.as_deref()
    }

    pub(super) fn ensure_writable(&self) -> Result<()> {
        self.ensure_readable()?;
        #[cfg(not(test))]
        if self.writer_lease.is_none() {
            return Err(PersistenceError::WriterLockUnavailable(
                "writable Store has no live writer lock".to_owned(),
            ));
        }
        Ok(())
    }

    /// Quarantined connections are not valid recovery or business-read
    /// evidence. Only truly local diagnostics may bypass this guard.
    pub(super) fn ensure_readable(&self) -> Result<()> {
        if !self.lifecycle.permits_business_io() {
            return Err(PersistenceError::Quarantined);
        }
        Ok(())
    }

    /// Database file path used to open this store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Migration report produced when this store was opened.
    #[must_use]
    pub fn migration_report(&self) -> &MigrationReport {
        &self.migration
    }

    /// Current schema version.
    pub fn schema_version(&self) -> Result<u32> {
        self.ensure_readable()?;
        schema_version(&self.connection)
    }

    /// Verified connection configuration.
    pub fn configuration_report(&self) -> Result<ConfigurationReport> {
        self.ensure_readable()?;
        configuration_report(&self.connection)
    }

    /// User tables currently present in the database.
    pub fn table_names(&self) -> Result<Vec<String>> {
        self.ensure_readable()?;
        let mut statement = self
            .connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(PersistenceError::from)
    }

    /// Read the persisted application-level system identity.
    pub(crate) fn persisted_system_identity(&self) -> Result<PersistedSystemIdentity> {
        self.ensure_readable()?;
        let value: Option<String> = self
            .connection
            .query_row(
                "SELECT system_id FROM system_meta WHERE id = ?1",
                params![SINGLETON_ID],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match value {
            None => PersistedSystemIdentity::Missing,
            Some(value) if value.trim().is_empty() || value.len() > 256 => {
                PersistedSystemIdentity::Corrupt(value)
            }
            Some(value) => PersistedSystemIdentity::Present(value),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_system_identity_for_test(&mut self, value: &str) -> Result<()> {
        self.ensure_writable()?;
        self.connection.execute(
            "UPDATE system_meta SET system_id = ?1 WHERE id = ?2",
            params![value, SINGLETON_ID],
        )?;
        self.connection.execute(
            "UPDATE core_epoch SET system_id = ?1 WHERE id = ?2",
            params![value, SINGLETON_ID],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn corrupt_extra_index_for_integrity_test(&mut self) -> Result<()> {
        self.ensure_writable()?;
        self.connection.execute_batch(
            "CREATE TABLE integrity_probe(a INTEGER, b INTEGER);
             CREATE INDEX integrity_probe_idx ON integrity_probe(a);
             INSERT INTO integrity_probe(a,b) VALUES (1,10),(2,20),(3,30);
             PRAGMA writable_schema=ON;
             UPDATE sqlite_schema
                SET sql = 'CREATE INDEX integrity_probe_idx ON integrity_probe(b)'
              WHERE name = 'integrity_probe_idx';
             PRAGMA writable_schema=OFF;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn drop_schema_table_for_test(&mut self, table: &str) -> Result<()> {
        self.ensure_writable()?;
        let sql = format!("DROP TABLE {table}");
        self.connection.execute_batch(&sql)?;
        Ok(())
    }

    pub(crate) fn set_user_version_for_test(&mut self, value: u32) -> Result<()> {
        self.ensure_writable()?;
        self.connection
            .pragma_update(None, "user_version", i64::from(value))?;
        Ok(())
    }

    /// Insert the singleton system metadata and ensure the global counter row.
    pub fn initialize_system(
        &mut self,
        system_id: &str,
        core_version: &str,
        protocol_version: u32,
        now_ms: u64,
    ) -> Result<()> {
        if self.test_database_marker {
            return Err(PersistenceError::TestDatabaseRejected);
        }
        self.ensure_writable()?;
        if system_id.trim().is_empty() {
            return Err(PersistenceError::InvalidArgument(
                "system_id must not be empty".to_owned(),
            ));
        }
        if core_version.trim().is_empty() {
            return Err(PersistenceError::InvalidArgument(
                "core_version must not be empty".to_owned(),
            ));
        }
        let now = to_i64(now_ms)?;
        self.with_write_transaction(|writable| {
            let connection = writable.connection();
            let existing: Option<(String, String, i64)> = connection
                .query_row(
                    "SELECT system_id, core_version, protocol_version FROM system_meta WHERE id = ?1",
                    params![SINGLETON_ID],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((existing_id, existing_core, existing_protocol)) = existing {
                if existing_id == system_id
                    && existing_core == core_version
                    && existing_protocol == i64::from(protocol_version)
                {
                    // F-10: matching metadata does not prove sequence integrity.
                    ensure_global_sequence(connection)?;
                    bind_core_epoch_system(connection, system_id)?;
                    return Ok(());
                }
                return Err(PersistenceError::AlreadyInitialized);
            }
            // P0-4C-B2-A6-P1-R2: `system_meta` is empty. Before this fix the
            // caller's `system_id` was inserted unconditionally, which silently
            // attributed any surviving business data to whatever identity the
            // caller happened to pass. That is unprovable, so require the
            // database to be genuinely empty first.
            //
            // Runs inside the same BEGIN IMMEDIATE transaction as the INSERT, so
            // a concurrent first initializer cannot interleave between the check
            // and the write.
            assert_unbound_identity_is_safe_to_bind(connection)?;
            connection.execute(
                "INSERT INTO system_meta
                    (id, system_id, core_version, protocol_version, revision, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?5)",
                params![
                    SINGLETON_ID,
                    system_id,
                    core_version,
                    i64::from(protocol_version),
                    now
                ],
            )?;
            ensure_global_sequence(connection)?;
            bind_core_epoch_system(connection, system_id)?;
            Ok(())
        })
    }

    /// Execute one data-only mutation plan inside a single `BEGIN IMMEDIATE`
    /// transaction.
    ///
    /// There is no closure in this API. Only the constrained [`Mutation`]
    /// variants can run inside the transaction; external effects are not
    /// representable as a mutation.
    pub fn apply_plan(&mut self, plan: &MutationPlan) -> Result<MutationOutcome> {
        self.ensure_writable()?;
        #[cfg(test)]
        if self.simulate_commit_unknown {
            self.note_simulated_commit_unknown("injected commit outcome unknown");
            return Err(PersistenceError::CommitOutcomeUnknown(
                "injected commit outcome unknown".to_owned(),
            ));
        }
        self.with_write_transaction(|writable| writable.execute_plan(plan))
    }

    /// Test-only synchronization hook. It is not part of the production API and
    /// exists so process/thread fault tests can hold an open transaction.
    #[cfg(test)]
    pub(super) fn apply_plan_with_test_hook(
        &mut self,
        plan: &MutationPlan,
        hook: impl FnOnce(),
    ) -> Result<MutationOutcome> {
        self.with_write_transaction(|writable| {
            let outcome = writable.execute_plan(plan)?;
            hook();
            Ok(outcome)
        })
    }

    /// Allocate one global and one aggregate sequence in a single transaction.
    pub fn allocate_sequences(
        &mut self,
        aggregate_type: &str,
        aggregate_id: &str,
        now_ms: u64,
    ) -> Result<SequenceAllocation> {
        let plan = MutationPlan::new().allocate_sequences(aggregate_type, aggregate_id, now_ms);
        self.apply_plan(&plan)?
            .sequence_allocations
            .into_iter()
            .next()
            .ok_or(PersistenceError::InvalidArgument(
                "plan did not allocate a sequence".to_owned(),
            ))
    }

    /// Bump the global system revision with optimistic concurrency.
    pub fn bump_system_revision(&mut self, expected: u64, now_ms: u64) -> Result<u64> {
        self.apply_plan(&MutationPlan::new().bump_system_revision(expected, now_ms))?
            .system_revision
            .ok_or(PersistenceError::InvalidArgument(
                "plan did not bump the system revision".to_owned(),
            ))
    }

    /// Read the global system revision.
    pub fn system_revision(&self) -> Result<u64> {
        self.ensure_readable()?;
        let raw: i64 = self
            .connection
            .query_row(
                "SELECT revision FROM system_meta WHERE id = ?1",
                params![SINGLETON_ID],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(PersistenceError::NotInitialized)?;
        to_u64(raw)
    }

    /// Execute an idempotent command from a data-only command and plan.
    ///
    /// The constrained mutation plan and the idempotency row commit atomically.
    /// A replay with matching versions, key, payload and identity returns the
    /// stored response without executing the plan. Incompatible versions or
    /// different payloads fail explicitly; no record is overwritten.
    pub fn execute_idempotent(
        &mut self,
        command: &IdempotentCommand,
        now_ms: u64,
    ) -> Result<CommandOutcome> {
        self.ensure_writable()?;
        #[cfg(test)]
        if self.simulate_commit_unknown {
            self.note_simulated_commit_unknown("injected commit outcome unknown");
            return Err(PersistenceError::CommitOutcomeUnknown(
                "injected commit outcome unknown".to_owned(),
            ));
        }
        #[cfg(test)]
        let panic_after_mutations = self.panic_after_mutations;
        let request = &command.request;
        validate_command_request(request)?;
        let fingerprint = payload_fingerprint(&request.payload);
        self.with_write_transaction(|writable| {
            let connection = writable.connection();
            let existing: Option<ExistingIdempotencyRow> = connection
                .query_row(
                    "SELECT command_identity, request_fingerprint, response_json,
                            committed_revision, status, fingerprint_version,
                            canonicalization_version, response_schema_version
                     FROM command_idempotency
                     WHERE scope = ?1 AND idempotency_key = ?2",
                    params![request.scope, request.idempotency_key],
                    |row| {
                        Ok(ExistingIdempotencyRow {
                            command_identity: row.get(0)?,
                            request_fingerprint: row.get(1)?,
                            response_json: row.get(2)?,
                            committed_revision: row.get(3)?,
                            status: row.get(4)?,
                            fingerprint_version: row.get(5)?,
                            canonicalization_version: row.get(6)?,
                            response_schema_version: row.get(7)?,
                        })
                    },
                )
                .optional()?;

            if let Some(existing) = existing {
                let ExistingIdempotencyRow {
                    command_identity: identity,
                    request_fingerprint: stored_fingerprint,
                    response_json,
                    committed_revision: revision,
                    status,
                    fingerprint_version: stored_fingerprint_version,
                    canonicalization_version: stored_canonicalization_version,
                    response_schema_version: stored_response_version,
                } = existing;
                if stored_fingerprint_version != i64::from(FINGERPRINT_VERSION)
                    || stored_canonicalization_version != i64::from(CANONICALIZATION_VERSION)
                    || stored_response_version != i64::from(RESPONSE_SCHEMA_VERSION)
                {
                    return Err(PersistenceError::IdempotencyVersionMismatch(format!(
                        "stored versions ({stored_fingerprint_version}, {stored_canonicalization_version}, {stored_response_version}) do not match current versions ({FINGERPRINT_VERSION}, {CANONICALIZATION_VERSION}, {RESPONSE_SCHEMA_VERSION})"
                    )));
                }
                if identity != request.command_identity
                    || stored_fingerprint != fingerprint
                    || status != "committed"
                {
                    return Err(PersistenceError::IdempotencyConflict {
                        scope: request.scope.clone(),
                        key: request.idempotency_key.clone(),
                    });
                }
                return Ok(CommandOutcome {
                    response_json,
                    committed_revision: to_u64(revision)?,
                    replayed: true,
                });
            }

            writable.execute_plan(&command.plan)?;
            let committed_revision = writable.system_revision()?;
            writable.insert_idempotency(&IdempotencyValues {
                scope: &request.scope,
                idempotency_key: &request.idempotency_key,
                command_identity: &request.command_identity,
                request_fingerprint: &fingerprint,
                response_json: &command.response_json,
                committed_revision,
                created_at_ms: now_ms,
                fingerprint_version: FINGERPRINT_VERSION,
                canonicalization_version: CANONICALIZATION_VERSION,
                response_schema_version: RESPONSE_SCHEMA_VERSION,
            })?;
            #[cfg(test)]
            if panic_after_mutations {
                panic!("injected panic after mutations before commit");
            }
            Ok(CommandOutcome {
                response_json: command.response_json.clone(),
                committed_revision,
                replayed: false,
            })
        })
    }

    /// Read a stored idempotency row, if present.
    pub fn lookup_idempotency(
        &self,
        scope: &str,
        idempotency_key: &str,
    ) -> Result<Option<IdempotencyRecord>> {
        self.ensure_readable()?;
        let row = self
            .connection
            .query_row(
                "SELECT scope, idempotency_key, command_identity, request_fingerprint,
                        response_json, committed_revision, status, created_at_ms,
                        fingerprint_version, canonicalization_version,
                        response_schema_version
                 FROM command_idempotency
                 WHERE scope = ?1 AND idempotency_key = ?2",
                params![scope, idempotency_key],
                |row| {
                    Ok(StoredIdempotencyRow {
                        scope: row.get(0)?,
                        idempotency_key: row.get(1)?,
                        command_identity: row.get(2)?,
                        request_fingerprint: row.get(3)?,
                        response_json: row.get(4)?,
                        committed_revision: row.get(5)?,
                        status: row.get(6)?,
                        created_at_ms: row.get(7)?,
                        fingerprint_version: row.get(8)?,
                        canonicalization_version: row.get(9)?,
                        response_schema_version: row.get(10)?,
                    })
                },
            )
            .optional()?;
        row.map(|row| {
            Ok(IdempotencyRecord {
                scope: row.scope,
                idempotency_key: row.idempotency_key,
                command_identity: row.command_identity,
                request_fingerprint: row.request_fingerprint,
                response_json: row.response_json,
                committed_revision: to_u64(row.committed_revision)?,
                status: row.status,
                created_at_ms: to_u64(row.created_at_ms)?,
                fingerprint_version: to_u32(row.fingerprint_version)?,
                canonicalization_version: to_u32(row.canonicalization_version)?,
                response_schema_version: to_u32(row.response_schema_version)?,
            })
        })
        .transpose()
    }

    /// Read the current aggregate revision without mutating it.
    pub fn aggregate_revision(&self, aggregate_type: &str, aggregate_id: &str) -> Result<u64> {
        self.ensure_readable()?;
        let raw: Option<i64> = self
            .connection
            .query_row(
                "SELECT revision FROM aggregate_revisions
                 WHERE aggregate_type = ?1 AND aggregate_id = ?2",
                params![aggregate_type, aggregate_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map_or(Ok(0), to_u64)
    }

    /// Read all journal events in sequence order, for internal verification.
    pub fn journal_events(&self) -> Result<Vec<EventRecord>> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT event_id, aggregate_type, aggregate_id, aggregate_sequence,
                    global_sequence, event_type, schema_version, payload_json,
                    provenance_json, correlation_id, causation_id, created_at_ms
             FROM event_journal ORDER BY global_sequence",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, i64>(11)?,
            ))
        })?;
        let mut events = Vec::new();
        for row in rows {
            let (
                event_id,
                aggregate_type,
                aggregate_id,
                aggregate_sequence,
                global_sequence,
                event_type,
                schema_version,
                payload_json,
                provenance_json,
                correlation_id,
                causation_id,
                created_at_ms,
            ) = row?;
            events.push(EventRecord {
                event_id,
                aggregate_type,
                aggregate_id,
                aggregate_sequence: to_u64(aggregate_sequence)?,
                global_sequence: to_u64(global_sequence)?,
                event_type,
                schema_version: to_u32(schema_version)?,
                payload_json,
                provenance_json,
                correlation_id,
                causation_id,
                created_at_ms: to_u64(created_at_ms)?,
            });
        }
        Ok(events)
    }

    /// Read a Task's current materialized state plus its authoritative aggregate
    /// revision. The revision always comes from `aggregate_revisions`.
    pub fn task_state(&self, task_id: &str) -> Result<Option<TaskState>> {
        self.ensure_readable()?;
        let row = self
            .connection
            .query_row(
                // P1-3A-12: `description` is selected LAST. The schema self-check
                // compares against PRAGMA's physical column order, and the column
                // was appended by migration v9, so it must sit at the end here too.
                "SELECT task_id, run_id, agent_id, title, status, provenance_json,
                        created_at_ms, updated_at_ms, description
                 FROM task_state WHERE task_id = ?1",
                params![task_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, String>(8)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            task_id,
            run_id,
            agent_id,
            title,
            status,
            provenance_json,
            created_at_ms,
            updated_at_ms,
            description,
        )) = row
        else {
            return Ok(None);
        };
        let revision = self.aggregate_revision("task", &task_id)?;
        Ok(Some(TaskState {
            task_id,
            run_id,
            agent_id,
            title,
            description,
            status,
            provenance_json,
            created_at_ms: to_u64(created_at_ms)?,
            updated_at_ms: to_u64(updated_at_ms)?,
            revision,
        }))
    }
    /// P1-2A: read one AgentRun.
    ///
    /// The revision reported here is the mirrored `agent_runs.revision`, which
    /// is written in the same transaction as the `aggregate_revisions` fence.
    pub fn agent_run(&self, agent_run_id: &str) -> Result<Option<AgentRun>> {
        self.ensure_readable()?;
        self.query_agent_runs(
            "SELECT agent_run_id, task_id, status, revision, cancel_requested,
                    started_at_ms, finished_at_ms, failure_code, metadata_json,
                    provenance_json, created_at_ms, updated_at_ms
             FROM agent_runs WHERE agent_run_id = ?1",
            params![agent_run_id],
        )
        .map(|mut rows| rows.pop())
    }

    /// P1-2E-B2-2: the live attempt identity of one AgentRun, if any.
    ///
    /// `AgentRun` deliberately does not carry the attempt columns: the agent
    /// domain type is unchanged by the recovery work, so the two extra facts are
    /// read here instead. Returns `(attempt_id, attempt_reserved_at_ms)`.
    pub fn agent_run_attempt(&self, agent_run_id: &str) -> Result<(Option<String>, Option<u64>)> {
        self.ensure_readable()?;
        let (attempt_id, reserved): (Option<String>, Option<i64>) = self
            .connection
            .query_row(
                "SELECT attempt_id, attempt_reserved_at_ms
                   FROM agent_runs WHERE agent_run_id = ?1",
                params![agent_run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((None, None));
        Ok((attempt_id, reserved.map(|value| value.max(0) as u64)))
    }
    /// P1-3A-3-B1: the AgentResult a reader should show for one AgentRun.
    ///
    /// Selection is explicit rather than "whatever SQLite returns first": the
    /// newest `verified` result wins, and only if there is none does an
    /// `unverified` one, then the newest of any kind. A retry can leave several
    /// rows behind, and a reader must never get an older attempt's text just
    /// because it happened to be stored first.
    pub fn agent_result_for_run(&self, agent_run_id: &str) -> Result<Option<AgentResultRecord>> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT result_id, agent_run_id, task_id, attempt_id,
                    result_status, content_kind, content, content_digest,
                    verification, executor_kind, model_id, provenance_json,
                    created_at_ms, schema_version
               FROM agent_results
              WHERE agent_run_id = ?1
              ORDER BY CASE verification
                         WHEN 'verified' THEN 0
                         WHEN 'unverified' THEN 1
                         ELSE 2
                       END,
                       created_at_ms DESC,
                       result_id DESC
              LIMIT 1",
        )?;
        let mut rows = statement.query([agent_run_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let created_at_ms: i64 = row.get(12)?;
        let schema_version: i64 = row.get(13)?;
        Ok(Some(AgentResultRecord {
            result_id: row.get(0)?,
            agent_run_id: row.get(1)?,
            task_id: row.get(2)?,
            attempt_id: row.get(3)?,
            result_status: row.get(4)?,
            content_kind: row.get(5)?,
            content: row.get(6)?,
            content_digest: row.get(7)?,
            verification: row.get(8)?,
            executor_kind: row.get(9)?,
            model_id: row.get(10)?,
            provenance_json: row.get(11)?,
            created_at_ms: to_u64(created_at_ms)?,
            schema_version: u32::try_from(schema_version).map_err(|_| {
                PersistenceError::InvalidArgument("result schema_version out of range".to_owned())
            })?,
        }))
    }

    /// P1-3A-3-B1: one AgentRun row by id, whatever its status.
    ///
    /// The runtime needs the current row when it commits a delivery, because the
    /// `agent_runs` upsert overwrites every column: building the write from a
    /// fresh read is what stops a delivery from blanking the metadata or the
    /// execution evidence it is supposed to sit beside.
    pub fn agent_run_row(&self, agent_run_id: &str) -> Result<Option<AgentRunRecoveryRow>> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT agent_run_id, task_id, status, revision, cancel_requested,
                    started_at_ms, metadata_json, provenance_json, created_at_ms,
                    attempt_id, result_json, recovery_state
               FROM agent_runs
              WHERE agent_run_id = ?1",
        )?;
        let mut rows = statement.query([agent_run_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let revision: i64 = row.get(3)?;
        let cancel_requested: i64 = row.get(4)?;
        let started_at_ms: Option<i64> = row.get(5)?;
        let created_at_ms: i64 = row.get(8)?;
        Ok(Some(AgentRunRecoveryRow {
            agent_run_id: row.get(0)?,
            task_id: row.get(1)?,
            status: row.get(2)?,
            revision: to_u64(revision)?,
            cancel_requested: cancel_requested != 0,
            started_at_ms: started_at_ms.map(|value| value.max(0) as u64),
            metadata_json: row.get(6)?,
            provenance_json: row.get(7)?,
            created_at_ms: to_u64(created_at_ms)?,
            attempt_id: row.get(9)?,
            result_json: row.get(10)?,
            recovery_state: row.get(11)?,
        }))
    }

    /// P1-2E-B2-3: every unsettled AgentRun, oldest first.
    ///
    /// "Unsettled" is exactly the three statuses the scheduler will never pick up
    /// again on its own: `running`, `verifying` and `paused`. `ready` is excluded
    /// because the scheduler already owns it, and terminal statuses are excluded
    /// because nothing is left to decide.
    pub fn scan_unsettled_agent_runs(&self) -> Result<Vec<AgentRunRecoveryRow>> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT agent_run_id, task_id, status, revision, cancel_requested,
                    started_at_ms, metadata_json, provenance_json, created_at_ms,
                    attempt_id, result_json, recovery_state
               FROM agent_runs
              WHERE status IN ('running', 'verifying', 'paused')
              ORDER BY created_at_ms, agent_run_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })?;
        let mut collected = Vec::new();
        for row in rows {
            let (
                agent_run_id,
                task_id,
                status,
                revision,
                cancel_requested,
                started_at_ms,
                metadata_json,
                provenance_json,
                created_at_ms,
                attempt_id,
                result_json,
                recovery_state,
            ) = row?;
            collected.push(AgentRunRecoveryRow {
                agent_run_id,
                task_id,
                status,
                revision: to_u64(revision)?,
                cancel_requested: cancel_requested != 0,
                started_at_ms: started_at_ms.map(|value| value.max(0) as u64),
                metadata_json,
                provenance_json,
                created_at_ms: to_u64(created_at_ms)?,
                attempt_id,
                result_json,
                recovery_state,
            });
        }
        Ok(collected)
    }

    /// P1-2E-B2-3: the automatic recovery decisions already recorded for one run.
    ///
    /// This is the audit-completeness fact, deliberately separate from
    /// `recovery_state`: a run may already be `outcome_unknown` while its audit
    /// row was never written (the B2-2-R1 "marker written, audit missing" case).
    ///
    /// P1-2E-B2-7: also the read-only decision-history projection. Returns every
    /// column so the UI can show who decided, what they decided, why, and when.
    /// Ordering is newest-first and, because `recovery_id` is the primary key,
    /// total: two rows sharing a millisecond still come back in a stable order.
    /// Reads only: no audit row is written and no run state is touched.
    pub fn recovery_audits_for_run(&self, agent_run_id: &str) -> Result<Vec<RecoveryAuditRecord>> {
        Ok(self.recovery_history_page(agent_run_id)?.records)
    }

    /// P1-2E-B2-7-CLOSE: the history page, with an honest truncation flag.
    ///
    /// Reads at most `RECOVERY_HISTORY_LIMIT + 1` rows. The extra row is never
    /// returned; it exists only to answer "is there more?" without a second
    /// query, and without the off-by-one that `len >= LIMIT` suffers from:
    /// a run with exactly `RECOVERY_HISTORY_LIMIT` decisions is NOT truncated.
    pub fn recovery_history_page(
        &self,
        agent_run_id: &str,
    ) -> Result<RecoveryHistoryPage> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT recovery_id, agent_run_id, attempt_id, from_status, to_status,
                    actor, decision, reason, evidence_json, operator,
                    from_revision, decided_at_ms
               FROM agent_run_recovery
              WHERE agent_run_id = ?1
              ORDER BY decided_at_ms DESC, recovery_id DESC
              LIMIT ?2",
        )?;
        let rows = statement.query_map(
            params![agent_run_id, RECOVERY_HISTORY_LIMIT + 1],
            |row| {
                Ok(RecoveryAuditRecord {
                    recovery_id: row.get(0)?,
                    agent_run_id: row.get(1)?,
                    attempt_id: row.get(2)?,
                    from_status: row.get(3)?,
                    to_status: row.get(4)?,
                    actor: row.get(5)?,
                    decision: row.get(6)?,
                    reason: row.get(7)?,
                    evidence_json: row.get(8)?,
                    operator: row.get(9)?,
                    from_revision: row.get::<_, i64>(10)?.max(0) as u64,
                    decided_at_ms: row.get::<_, i64>(11)?.max(0) as u64,
                })
            },
        )?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row?);
        }
        // Keep at most the documented page size; the extra row only proves there
        // is more. `truncated` is therefore true exactly when the read filled
        // the probe, never merely because the page is full.
        let truncated = collected.len() > RECOVERY_HISTORY_LIMIT as usize;
        if truncated {
            collected.truncate(RECOVERY_HISTORY_LIMIT as usize);
        }
        Ok(RecoveryHistoryPage {
            records: collected,
            truncated,
        })
    }

    /// P1-2E-B2-2: the recovery marker of one AgentRun, if any.
    ///
    /// Used by the runtime and by tests to observe `outcome_unknown` without
    /// exposing the recovery columns on the domain `AgentRun` type.
    pub fn agent_run_recovery_state(&self, agent_run_id: &str) -> Result<Option<String>> {
        self.ensure_readable()?;
        let state: Option<Option<String>> = self
            .connection
            .query_row(
                "SELECT recovery_state FROM agent_runs WHERE agent_run_id = ?1",
                params![agent_run_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(state.flatten())
    }
    /// P1-2A: every AgentRun belonging to one Task, oldest first.
    pub fn agent_runs_for_task(&self, task_id: &str) -> Result<Vec<AgentRun>> {
        self.ensure_readable()?;
        self.query_agent_runs(
            "SELECT agent_run_id, task_id, status, revision, cancel_requested,
                    started_at_ms, finished_at_ms, failure_code, metadata_json,
                    provenance_json, created_at_ms, updated_at_ms
             FROM agent_runs WHERE task_id = ?1 ORDER BY created_at_ms, agent_run_id",
            params![task_id],
        )
    }

    /// P1-2B: every AgentRun in one status, oldest first.
    ///
    /// Used by the scheduler to find the next eligible `ready` run.
    pub fn agent_runs_by_status(&self, status: &str) -> Result<Vec<AgentRun>> {
        self.ensure_readable()?;
        self.query_agent_runs(
            "SELECT agent_run_id, task_id, status, revision, cancel_requested,
                    started_at_ms, finished_at_ms, failure_code, metadata_json,
                    provenance_json, created_at_ms, updated_at_ms
             FROM agent_runs WHERE status = ?1
             ORDER BY created_at_ms, agent_run_id",
            params![status],
        )
    }

    /// P1-2A: the id of the Task's single active AgentRun, if any.
    ///
    /// "Active" is every status that is not terminal, so `paused` counts: a
    /// paused run still owns the Task's execution slot.
    pub fn active_agent_run_id_for_task(&self, task_id: &str) -> Result<Option<String>> {
        self.ensure_readable()?;
        let found: Option<String> = self
            .connection
            .query_row(
                "SELECT agent_run_id FROM agent_runs
                 WHERE task_id = ?1
                   AND status NOT IN ('completed', 'failed', 'cancelled')
                 LIMIT 1",
                params![task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(found)
    }

    fn query_agent_runs(&self, sql: &str, parameters: &[&dyn rusqlite::ToSql]) -> Result<Vec<AgentRun>> {
        let mut statement = self.connection.prepare(sql)?;
        let rows = statement.query_map(parameters, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                agent_run_id,
                task_id,
                status,
                revision,
                cancel_requested,
                started_at_ms,
                finished_at_ms,
                failure_code,
                metadata_json,
                provenance_json,
                created_at_ms,
                updated_at_ms,
            ) = row?;
            let status = aether_agent::AgentRunStatus::parse(&status).ok_or_else(|| {
                PersistenceError::InvalidArgument(format!(
                    "unknown agent run status {status:?} for {agent_run_id}"
                ))
            })?;
            out.push(AgentRun {
                agent_run_id,
                task_id,
                status,
                revision: to_u64(revision)?,
                cancel_requested: cancel_requested != 0,
                started_at_ms: started_at_ms.map(to_u64).transpose()?,
                finished_at_ms: finished_at_ms.map(to_u64).transpose()?,
                failure_code,
                metadata_json,
                provenance_json,
                created_at_ms: to_u64(created_at_ms)?,
                updated_at_ms: to_u64(updated_at_ms)?,
            });
        }
        Ok(out)
    }

    /// Read all outbox rows, for internal verification.
    pub fn outbox_entries(&self) -> Result<Vec<OutboxRecord>> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT outbox_id, event_id, destination, delivery_status,
                    attempt_count, next_attempt_at_ms, lease_owner,
                    lease_generation, lease_expires_at_ms, delivery_started_at_ms,
                    last_error_code, created_at_ms, delivered_at_ms
             FROM event_outbox ORDER BY outbox_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, Option<i64>>(12)?,
            ))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            let (
                outbox_id,
                event_id,
                destination,
                delivery_status,
                attempt_count,
                next_attempt_at_ms,
                lease_owner,
                lease_generation,
                lease_expires_at_ms,
                delivery_started_at_ms,
                last_error_code,
                created_at_ms,
                delivered_at_ms,
            ) = row?;
            entries.push(OutboxRecord {
                outbox_id,
                event_id,
                destination,
                delivery_status,
                attempt_count: to_u32(attempt_count)?,
                next_attempt_at_ms: to_u64(next_attempt_at_ms)?,
                lease_owner,
                lease_generation: to_u64(lease_generation)?,
                lease_expires_at_ms: lease_expires_at_ms.map(to_u64).transpose()?,
                delivery_started_at_ms: delivery_started_at_ms.map(to_u64).transpose()?,
                last_error_code,
                created_at_ms: to_u64(created_at_ms)?,
                delivered_at_ms: delivered_at_ms.map(to_u64).transpose()?,
            });
        }
        Ok(entries)
    }

    /// Commit one execution result atomically (Task terminal state + Journal
    /// event + Outbox delivered) in a single IMMEDIATE transaction.
    pub fn commit_execution_result(
        &mut self,
        identity: &super::execution_result::ExecutionResultIdentity,
        outcome: &super::execution_result::ExecutionResultOutcome,
        now_ms: u64,
    ) -> Result<super::execution_result::ExecutionCommit> {
        self.commit_execution_result_with_steps(identity, outcome, now_ms, &[])
    }

    /// P0-6: commit an execution result together with its step trail.
    ///
    /// The terminal Task state, the terminal event and one event per executed
    /// step are written in a single IMMEDIATE transaction, so steps and the
    /// terminal state can never disagree after a crash.
    pub fn commit_execution_result_with_steps(
        &mut self,
        identity: &super::execution_result::ExecutionResultIdentity,
        outcome: &super::execution_result::ExecutionResultOutcome,
        now_ms: u64,
        steps: &[crate::core_loop::execution::ExecutionStepRecord],
    ) -> Result<super::execution_result::ExecutionCommit> {
        self.ensure_writable()?;
        let mut committed = None;
        let mut rejected = None;
        self.with_write_transaction(|writable| {
            let result = super::execution_result::commit_execution_result_with_steps(
                writable, identity, outcome, now_ms, steps,
            )?;
            match result {
                Ok(commit) => committed = Some(commit),
                Err(rejection) => rejected = Some(rejection),
            }
            Ok(())
        })?;
        if let Some(commit) = committed {
            return Ok(commit);
        }
        Ok(super::execution_result::ExecutionCommit::Rejected(
            rejected.expect("rejection recorded"),
        ))
    }

    /// Claim due/expired outbox rows for one destination with a lease
    /// generation fence.
    ///
    /// The destination filter is applied inside SQL, so a claimant never sees
    /// rows belonging to another destination.
    pub fn claim_outbox_destination(
        &mut self,
        owner: &str,
        destination: &str,
        now_ms: u64,
        lease_ms: u64,
        limit: u32,
    ) -> Result<Vec<OutboxRecord>> {
        if destination.trim().is_empty() {
            return Err(PersistenceError::InvalidArgument(
                "outbox destination must not be empty".to_owned(),
            ));
        }
        self.claim_outbox_rows(owner, Some(destination), now_ms, lease_ms, limit)
    }

    /// Claim due/expired outbox rows with a lease generation fence.
    ///
    /// Claims across all destinations. Callers that own a single destination
    /// must use [`Store::claim_outbox_destination`] so they cannot consume rows
    /// belonging to another destination.
    pub fn claim_outbox(
        &mut self,
        owner: &str,
        now_ms: u64,
        lease_ms: u64,
        limit: u32,
    ) -> Result<Vec<OutboxRecord>> {
        self.claim_outbox_rows(owner, None, now_ms, lease_ms, limit)
    }

    fn claim_outbox_rows(
        &mut self,
        owner: &str,
        destination: Option<&str>,
        now_ms: u64,
        lease_ms: u64,
        limit: u32,
    ) -> Result<Vec<OutboxRecord>> {
        if owner.trim().is_empty() || limit == 0 {
            return Err(PersistenceError::InvalidArgument(
                "outbox owner must be non-empty and limit positive".to_owned(),
            ));
        }
        let now = to_i64(now_ms)?;
        let lease_expires = now_ms
            .checked_add(lease_ms)
            .ok_or(PersistenceError::NumericOverflow)?;
        self.with_immediate_transaction(|transaction| {
            let ids = {
                let mut statement = if destination.is_some() {
                    transaction.prepare(
                        "SELECT outbox_id FROM event_outbox
                         WHERE ((delivery_status IN ('pending', 'retry_scheduled')
                                 AND next_attempt_at_ms <= ?1)
                             OR (delivery_status IN ('leased', 'delivery_started')
                                 AND lease_expires_at_ms IS NOT NULL
                                 AND lease_expires_at_ms <= ?1))
                           AND destination = ?3
                         ORDER BY next_attempt_at_ms, outbox_id
                         LIMIT ?2",
                    )?
                } else {
                    transaction.prepare(
                        "SELECT outbox_id FROM event_outbox
                         WHERE (delivery_status IN ('pending', 'retry_scheduled')
                                 AND next_attempt_at_ms <= ?1)
                             OR (delivery_status IN ('leased', 'delivery_started')
                                 AND lease_expires_at_ms IS NOT NULL
                                 AND lease_expires_at_ms <= ?1)
                         ORDER BY next_attempt_at_ms, outbox_id
                         LIMIT ?2",
                    )?
                };
                let ids: Vec<i64> = if let Some(destination) = destination {
                    let rows = statement
                        .query_map(params![now, i64::from(limit), destination], |row| {
                            row.get::<_, i64>(0)
                        })?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                } else {
                    let rows = statement
                        .query_map(params![now, i64::from(limit)], |row| row.get::<_, i64>(0))?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                };
                ids
            };
            let mut claimed = Vec::new();
            for id in ids {
                let changed = transaction.execute(
                    "UPDATE event_outbox
                     SET delivery_status = 'leased',
                         lease_owner = ?1,
                         lease_generation = lease_generation + 1,
                         lease_expires_at_ms = ?2,
                         attempt_count = attempt_count + 1
                     WHERE outbox_id = ?3",
                    params![owner, to_i64(lease_expires)?, id],
                )?;
                if changed == 1 {
                    claimed.push(read_outbox_by_id(transaction, id)?);
                }
            }
            Ok(claimed)
        })
    }

    /// Mark the beginning of a simulated delivery attempt.
    pub fn mark_outbox_delivery_started(
        &mut self,
        outbox_id: i64,
        owner: &str,
        generation: u64,
        now_ms: u64,
    ) -> Result<()> {
        self.with_immediate_transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE event_outbox
                 SET delivery_status = 'delivery_started',
                     delivery_started_at_ms = ?1
                 WHERE outbox_id = ?2 AND lease_owner = ?3
                   AND lease_generation = ?4 AND delivery_status = 'leased'",
                params![to_i64(now_ms)?, outbox_id, owner, to_i64(generation)?],
            )?;
            if changed != 1 {
                return Err(PersistenceError::OutboxLeaseFenced);
            }
            Ok(())
        })
    }

    /// Mark a fenced delivery as delivered.
    pub fn mark_outbox_delivered(
        &mut self,
        outbox_id: i64,
        owner: &str,
        generation: u64,
        delivered_at_ms: u64,
    ) -> Result<()> {
        self.with_immediate_transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE event_outbox
                 SET delivery_status = 'delivered',
                     delivered_at_ms = ?1,
                     lease_owner = NULL,
                     lease_expires_at_ms = NULL,
                     last_error_code = NULL
                 WHERE outbox_id = ?2 AND lease_owner = ?3
                   AND lease_generation = ?4 AND delivery_status = 'delivery_started'",
                params![
                    to_i64(delivered_at_ms)?,
                    outbox_id,
                    owner,
                    to_i64(generation)?
                ],
            )?;
            if changed != 1 {
                return Err(PersistenceError::OutboxLeaseFenced);
            }
            Ok(())
        })
    }

    /// Schedule a fenced retry.
    pub fn mark_outbox_retry_scheduled(
        &mut self,
        outbox_id: i64,
        owner: &str,
        generation: u64,
        next_attempt_at_ms: u64,
        error_code: &str,
    ) -> Result<()> {
        self.with_immediate_transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE event_outbox
                 SET delivery_status = 'retry_scheduled',
                     next_attempt_at_ms = ?1,
                     lease_owner = NULL,
                     lease_expires_at_ms = NULL,
                     last_error_code = ?2
                 WHERE outbox_id = ?3 AND lease_owner = ?4
                   AND lease_generation = ?5 AND delivery_status = 'delivery_started'",
                params![
                    to_i64(next_attempt_at_ms)?,
                    error_code,
                    outbox_id,
                    owner,
                    to_i64(generation)?
                ],
            )?;
            if changed != 1 {
                return Err(PersistenceError::OutboxLeaseFenced);
            }
            Ok(())
        })
    }

    /// Move a fenced attempt to dead letter.
    pub fn mark_outbox_dead_letter(
        &mut self,
        outbox_id: i64,
        owner: &str,
        generation: u64,
        error_code: &str,
    ) -> Result<()> {
        self.with_immediate_transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE event_outbox
                 SET delivery_status = 'dead_letter',
                     lease_owner = NULL,
                     lease_expires_at_ms = NULL,
                     last_error_code = ?1
                 WHERE outbox_id = ?2 AND lease_owner = ?3
                   AND lease_generation = ?4 AND delivery_status = 'delivery_started'",
                params![error_code, outbox_id, owner, to_i64(generation)?],
            )?;
            if changed != 1 {
                return Err(PersistenceError::OutboxLeaseFenced);
            }
            Ok(())
        })
    }

    /// Mark a fenced delivery outcome unknown. No automatic retry is allowed.
    pub fn mark_outbox_outcome_unknown(
        &mut self,
        outbox_id: i64,
        owner: &str,
        generation: u64,
        error_code: &str,
    ) -> Result<()> {
        self.with_immediate_transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE event_outbox
                 SET delivery_status = 'outcome_unknown',
                     lease_owner = NULL,
                     lease_expires_at_ms = NULL,
                     last_error_code = ?1
                 WHERE outbox_id = ?2 AND lease_owner = ?3
                   AND lease_generation = ?4 AND delivery_status = 'delivery_started'",
                params![error_code, outbox_id, owner, to_i64(generation)?],
            )?;
            if changed != 1 {
                return Err(PersistenceError::OutboxLeaseFenced);
            }
            Ok(())
        })
    }

    /// P1-1B-R: converge one stranded Outbox row during startup recovery.
    ///
    /// Every other `mark_outbox_*` helper starts from
    /// `delivery_status = 'delivery_started'` and requires a held lease. A crash
    /// can strand a row in `pending`, `leased` or `retry_scheduled` where no
    /// lease is held at all, so recovery needs its own fenced transition.
    ///
    /// # Fencing
    ///
    /// The row is updated only when **all** of these still match what the
    /// Coordinator observed: `outbox_id`, `delivery_status`, `lease_generation`
    /// and `lease_owner` (see [`RecoveryFence`]). A mismatch is reported as
    /// [`RecoveryCasOutcome::Fenced`] and **nothing is written** — not the row
    /// and not the audit event.
    ///
    /// # Atomicity
    ///
    /// The status update and the `recovery.reconciled` journal event are applied
    /// inside single `BEGIN IMMEDIATE` transaction. If either write fails the
    /// whole transaction rolls back, so there is no path where the Outbox moved
    /// without a matching audit record.
    ///
    /// # Scope
    ///
    /// The target status is a closed enum: only `dead_letter` and
    /// `outcome_unknown` can be produced. This is a recovery convergence
    /// primitive, not a general purpose status setter.
    pub fn mark_outbox_recovered(
        &mut self,
        fence: &RecoveryFence,
        target: RecoveryTarget,
        error_code: &str,
        now_ms: u64,
    ) -> Result<RecoveryCasOutcome> {
        let event = recovery_audit_event(fence, target, error_code, now_ms)?;
        let plan = MutationPlan::new().append_event(event);
        let mut fenced = false;

        self.with_write_transaction(|writable| {
            // Fenced on identity + observed status + generation + owner. A
            // NULL owner is matched as NULL (`IS ?`), never as an empty string.
            //
            // P1-1B-G: the final integrity gate. `pending` with a non-zero
            // lease generation is the one combination the Recovery Barrier
            // classifies as `Contradictory` (see
            // `core_loop::recovery_evidence::outbox_integrity`). Converging such
            // a row would rewrite it into a terminal state *before* admission
            // inspects it, permanently hiding the anomaly — the Barrier would
            // then observe `Ok` and admit a database it should have quarantined.
            //
            // The condition lives here, in the data layer, so it holds for every
            // present and future caller of this method: no convergence path can
            // launder an integrity-contradictory row. A row that fails this
            // predicate matches zero rows like any other fence mismatch, so it
            // is reported as `Fenced`, no audit event is written, and the row
            // reaches the Barrier untouched.
            let changed = writable.execute_raw(
                "UPDATE event_outbox
                 SET delivery_status = ?1,
                     lease_owner = NULL,
                     lease_expires_at_ms = NULL,
                     last_error_code = ?2
                 WHERE outbox_id = ?3
                   AND delivery_status = ?4
                   AND lease_generation = ?5
                   AND lease_owner IS ?6
                   AND NOT (delivery_status = 'pending' AND lease_generation > 0)",
                params![
                    target.as_status(),
                    error_code,
                    fence.outbox_id,
                    fence.expected_status,
                    to_i64(fence.expected_generation)?,
                    fence.expected_owner.as_deref(),
                ],
            )?;
            if changed != 1 {
                // Row moved beneath us. Signal the caller and skip the audit
                // event entirely: a fenced CAS must not claim success.
                fenced = true;
                return Ok(());
            }
            writable.execute_plan_internal(&plan)?;
            Ok(())
        })?;

        Ok(if fenced {
            RecoveryCasOutcome::Fenced
        } else {
            RecoveryCasOutcome::Converged
        })
    }

    /// Run SQLite `integrity_check`; every result row must be `ok`.
    pub fn integrity_check(&self) -> Result<()> {
        self.ensure_readable()?;
        check_pragma(&self.connection, "integrity_check")
    }

    /// P1-1B-R test-only: run a closure inside a write transaction.
    ///
    /// Lets `outbox_test_helpers` place rows into crash residue states that
    /// production code cannot reach on demand.
    #[cfg(test)]
    pub(crate) fn with_immediate_transaction_for_test<T>(
        &mut self,
        operation: impl FnOnce(&mut Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_immediate_transaction(operation)
    }

    /// P1-1B-R test-only: read one Outbox row's raw delivery columns.
    #[cfg(test)]
    pub(crate) fn query_raw_outbox_row_for_test(
        &self,
        outbox_id: i64,
    ) -> Result<Option<crate::core_loop::outbox_test_helpers::RawOutboxRow>> {
        use aether_agent::AgentRun;
use rusqlite::OptionalExtension as _;
        self.ensure_readable()?;
        let row = self
            .connection
            .query_row(
                "SELECT delivery_status, lease_owner, lease_generation,
                        lease_expires_at_ms, last_error_code
                 FROM event_outbox WHERE outbox_id = ?1",
                [outbox_id],
                |row| {
                    Ok(crate::core_loop::outbox_test_helpers::RawOutboxRow {
                        delivery_status: row.get(0)?,
                        lease_owner: row.get(1)?,
                        lease_generation: row.get::<_, i64>(2)?.max(0) as u64,
                        lease_expires_at_ms: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
                        last_error_code: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// P1-1B-R test-only: single scalar aggregate.
    #[cfg(test)]
    pub(crate) fn scalar_for_test(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<i64> {
        self.ensure_readable()?;
        let value = self
            .connection
            .query_row(sql, params, |row| row.get::<_, i64>(0))?;
        Ok(value)
    }

    /// Run SQLite `quick_check`; every result row must be `ok`.
    pub fn quick_check(&self) -> Result<()> {
        self.ensure_readable()?;
        quick_check_connection(&self.connection)
    }

    /// Create a consistent backup using SQLite `VACUUM INTO`, then verify it.
    ///
    /// `VACUUM INTO` is an official SQLite snapshot operation and does not
    /// require the optional rusqlite `backup` feature.
    pub fn backup_to(&self, target: impl AsRef<Path>) -> Result<BackupReport> {
        self.ensure_readable()?;
        self.quick_check()?;
        let target = target.as_ref();
        let target_string = path_for_sqlite(target);
        self.connection
            .execute("VACUUM INTO ?1", params![target_string.clone()])
            .map_err(|error| PersistenceError::BackupFailed(error.to_string()))?;
        let backup = Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| PersistenceError::BackupFailed(error.to_string()))?;
        check_pragma(&backup, "quick_check")
            .map_err(|error| PersistenceError::BackupFailed(error.to_string()))?;
        Ok(BackupReport {
            backup_path: target_string,
            integrity_verified: true,
        })
    }

    /// Restore a verified backup into a new database path.
    ///
    /// The target must not already exist: `VACUUM INTO` fails rather than
    /// overwriting an existing database.
    #[cfg(test)]
    pub fn restore_to_new(
        backup_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
        platform: &dyn PlatformProvider,
    ) -> Result<Self> {
        let backup_path = backup_path.as_ref();
        let new_path = new_path.as_ref();
        let backup = Connection::open_with_flags(backup_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| PersistenceError::BackupFailed(error.to_string()))?;
        reject_test_database(&backup)?;
        check_pragma(&backup, "quick_check")
            .map_err(|error| PersistenceError::BackupFailed(error.to_string()))?;
        backup
            .execute("VACUUM INTO ?1", params![path_for_sqlite(new_path)])
            .map_err(|error| PersistenceError::BackupFailed(error.to_string()))?;
        drop(backup);
        let store = Self::open_with_platform(new_path, DEFAULT_BUSY_TIMEOUT_MS, platform)?;
        store.integrity_check()?;
        Ok(store)
    }
}

/* -------------------------------------------------------------------------- */
/*  AETHER-DB-PRE-MIGRATION-BACKUP-1                                          */
/* -------------------------------------------------------------------------- */

/// Directory, next to the database, that holds pre-migration backups.
pub(super) fn pre_migration_backup_dir(db_path: &Path) -> PathBuf {
    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    parent.join("backups")
}

/// What a pre-migration backup attempt produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PreMigrationBackup {
    /// Nothing was backed up: the file does not exist yet, or it is already at
    /// [`CURRENT_SCHEMA_VERSION`] so `migrate()` will apply nothing.
    NotNeeded(NotNeededReason),
    /// A verified snapshot is on disk at this path.
    Created { path: PathBuf, pages: i64 },
}

/// Why no backup was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotNeededReason {
    /// `user_version` already equals [`CURRENT_SCHEMA_VERSION`].
    AlreadyCurrent,
    /// The caller asked to skip the guard (tests that are not about the guard).
    Disabled,
}

/// Back up the database before this open is allowed to run migrations.
/// **Fail-closed: returns `Err` and the caller must not migrate.**
///
/// # Where this sits, and why
///
/// `open_with_busy_timeout_internal` reads the file's version with a read-only
/// probe, opens the writable connection, rejects an unsupported target, then
/// configures the connection and calls `migrate()`. This runs after the
/// version is known and *before* `migrate()`, so nothing here can be looking at
/// a half-migrated file. The DDL has not run yet at this point.
///
/// # Why not `Store::backup_to`
///
/// `backup_to` is an `&self` method: it needs a finished `Store`, and a `Store`
/// only exists after `migrate()` has already changed the schema. The snapshot is
/// therefore taken through a second, read-only connection opened here.
///
/// # Why not copy the file
///
/// These databases run in WAL mode, and committed rows can still live in `-wal`
/// until a checkpoint -- the live Core database has a `-wal` larger than its
/// main file. A plain copy would open cleanly and silently be missing data.
/// `VACUUM INTO` reads the database (main file plus WAL) under one transaction
/// and writes a self-contained file with no sidecar.
///
/// # What is verified before the snapshot counts as a backup
///
/// 1. `PRAGMA quick_check` on the snapshot.
/// 2. Its `user_version` equals the source's.
/// 3. Its `schema_migrations` rows equal the source's, so the backup provably
///    describes the same schema state.
///
/// The snapshot is written under a `.partial` name and renamed into place only
/// after those checks pass, so an interrupted run cannot leave a file that looks
/// like a usable backup.
///
/// # Errors
///
/// [`PersistenceError::BackupFailed`] for any I/O, SQLite or verification
/// failure: an unreadable source, a backup directory that cannot be created, a
/// name that already exists, or insufficient disk space. `VACUUM INTO` fails
/// rather than overwriting, so an existing valid backup is never replaced.
pub(super) fn backup_before_migration(
    connection: &Connection,
    db_path: &Path,
) -> Result<PreMigrationBackup> {
    let from_version = schema_version(connection)?;
    if from_version == CURRENT_SCHEMA_VERSION {
        return Ok(PreMigrationBackup::NotNeeded(
            NotNeededReason::AlreadyCurrent,
        ));
    }

    // Read the source through the connection the caller already holds, so the
    // history compared below is the history this open is about to extend.
    let source_history = read_history_signature(connection, from_version)?;

    let dir = pre_migration_backup_dir(db_path);
    std::fs::create_dir_all(&dir).map_err(|error| {
        PersistenceError::BackupFailed(format!(
            "create backup directory {}: {}",
            dir.display(),
            error.kind()
        ))
    })?;

    let file_name = format!(
        "{}.v{from_version}-to-v{}.{}.pid{}.{}.sqlite3",
        db_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "state.sqlite3".to_owned()),
        CURRENT_SCHEMA_VERSION,
        utc_stamp(),
        std::process::id(),
        backup_nonce()
    );
    let final_path = dir.join(&file_name);
    if final_path.exists() {
        return Err(PersistenceError::BackupFailed(format!(
            "a backup already exists at {}",
            final_path.display()
        )));
    }
    let staging_path = dir.join(format!("{file_name}.partial"));
    if staging_path.exists() {
        std::fs::remove_file(&staging_path).map_err(|error| {
            PersistenceError::BackupFailed(format!(
                "remove stale partial {}: {}",
                staging_path.display(),
                error.kind()
            ))
        })?;
    }

    // `VACUUM INTO` on a read-only second connection: it reads main file plus
    // WAL under one transaction and refuses to overwrite an existing target.
    let snapshot = (|| -> Result<()> {
        let reader = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| {
                PersistenceError::BackupFailed(format!("open source read-only: {error}"))
            })?;
        reader
            .busy_timeout(Duration::from_millis(DEFAULT_BUSY_TIMEOUT_MS))
            .map_err(|error| PersistenceError::BackupFailed(error.to_string()))?;
        reader
            .execute("VACUUM INTO ?1", params![path_for_sqlite(&staging_path)])
            .map_err(|error| {
                PersistenceError::BackupFailed(format!(
                    "VACUUM INTO {}: {error}",
                    staging_path.display()
                ))
            })?;
        Ok(())
    })();
    if let Err(error) = snapshot {
        let _ = std::fs::remove_file(&staging_path);
        return Err(error);
    }

    let verification = (|| -> Result<i64> {
        let backup = Connection::open_with_flags(&staging_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| PersistenceError::BackupFailed(format!("open snapshot: {error}")))?;
        check_pragma(&backup, "quick_check").map_err(|error| {
            PersistenceError::BackupFailed(format!("snapshot quick_check: {error}"))
        })?;
        let backup_version = schema_version(&backup)?;
        if backup_version != from_version {
            return Err(PersistenceError::BackupFailed(format!(
                "snapshot user_version {backup_version} does not match source {from_version}"
            )));
        }
        if read_history_signature(&backup, backup_version)? != source_history {
            return Err(PersistenceError::BackupFailed(
                "snapshot migration history does not match the source".to_owned(),
            ));
        }
        backup
            .query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
            .map_err(|error| PersistenceError::BackupFailed(format!("page_count: {error}")))
    })();

    let pages = match verification {
        Ok(pages) => pages,
        Err(error) => {
            let _ = std::fs::remove_file(&staging_path);
            return Err(error);
        }
    };

    std::fs::rename(&staging_path, &final_path).map_err(|error| {
        let _ = std::fs::remove_file(&staging_path);
        PersistenceError::BackupFailed(format!(
            "publish backup to {}: {}",
            final_path.display(),
            error.kind()
        ))
    })?;

    Ok(PreMigrationBackup::Created {
        path: final_path,
        pages,
    })
}

/// `(version, name, checksum)` for every history row, ordered by version.
///
/// A v1 database has no `schema_migrations` table at all; that is reported as an
/// empty vector so a v1 source and a v1 snapshot compare equal.
pub(super) fn read_history_signature(
    connection: &Connection,
    version: u32,
) -> Result<Vec<(i64, String, String)>> {
    let has_table: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
        [],
        |row| row.get(0),
    )?;
    if has_table == 0 {
        if version >= 2 {
            return Err(PersistenceError::BackupFailed(format!(
                "user_version is {version} but schema_migrations is missing"
            )));
        }
        return Ok(Vec::new());
    }
    let mut statement =
        connection.prepare("SELECT version, name, checksum FROM schema_migrations ORDER BY version")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// `YYYY-MM-DDTHH-MM-SSZ` for the current time, without a date crate.
fn utc_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}Z",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a civil date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let m = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A per-process discriminator so two backups in the same second cannot collide.
///
/// The Core has no RNG dependency and this task must not add one. Uniqueness
/// comes from the process id in the name plus a monotonic counter and the
/// sub-second clock.
fn backup_nonce() -> String {
    static BACKUP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = BACKUP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    format!("{nanos:09x}{seq:04x}")
}



/// A write transaction wrapper exposing controlled persistence primitives.
pub struct WriteTransaction<'a> {
    transaction: Transaction<'a>,
}

impl<'a> WriteTransaction<'a> {
    pub(super) fn connection(&self) -> &Connection {
        &self.transaction
    }

    pub(super) fn transaction_ref(&self) -> &Transaction<'a> {
        &self.transaction
    }

    pub(super) fn execute_plan_internal(&mut self, plan: &MutationPlan) -> Result<MutationOutcome> {
        self.execute_plan(plan)
    }

    pub(super) fn execute_raw(&self, sql: &str, params: impl rusqlite::Params) -> Result<usize> {
        self.transaction
            .execute(sql, params)
            .map_err(PersistenceError::from)
    }

    /// Read the current Task state inside the write transaction.
    pub(super) fn task_state(&self, task_id: &str) -> Result<Option<TaskState>> {
        let row = self
            .transaction
            .query_row(
                // P1-3A-12: `description` last, matching PRAGMA's physical order.
                "SELECT task_id, run_id, agent_id, title, status, provenance_json,
                        created_at_ms, updated_at_ms, description
                 FROM task_state WHERE task_id = ?1",
                [task_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, String>(8)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            task_id,
            run_id,
            agent_id,
            title,
            status,
            provenance_json,
            created_at_ms,
            updated_at_ms,
            description,
        )) = row
        else {
            return Ok(None);
        };
        let revision: Option<i64> = self
            .transaction
            .query_row(
                "SELECT revision FROM aggregate_revisions
                 WHERE aggregate_type = ?1 AND aggregate_id = ?2",
                ("task", &task_id),
                |row| row.get(0),
            )
            .optional()?;
        Ok(Some(TaskState {
            task_id,
            run_id,
            agent_id,
            title,
            description,
            status,
            provenance_json,
            created_at_ms: to_u64(created_at_ms)?,
            updated_at_ms: to_u64(updated_at_ms)?,
            revision: revision.map_or(Ok(0), to_u64)?,
        }))
    }

    fn into_transaction(self) -> Transaction<'a> {
        self.transaction
    }

    fn execute_plan(&mut self, plan: &MutationPlan) -> Result<MutationOutcome> {
        let mut outcome = MutationOutcome::default();
        for mutation in &plan.mutations {
            match mutation {
                Mutation::AllocateSequences {
                    aggregate_type,
                    aggregate_id,
                    now_ms,
                } => {
                    outcome.sequence_allocations.push(self.allocate_sequences(
                        aggregate_type,
                        aggregate_id,
                        *now_ms,
                    )?);
                }
                Mutation::BumpSystemRevision { expected, now_ms } => {
                    outcome.system_revision = Some(self.bump_system_revision(*expected, *now_ms)?);
                }
                Mutation::BumpAggregateRevision {
                    aggregate_type,
                    aggregate_id,
                    expected,
                    now_ms,
                } => {
                    outcome
                        .aggregate_revisions
                        .push(self.bump_aggregate_revision(
                            aggregate_type,
                            aggregate_id,
                            *expected,
                            *now_ms,
                        )?);
                }
                Mutation::AppendEvent { event } => {
                    outcome.events.push(self.append_event(event)?);
                }
                Mutation::UpsertTaskState { task } => {
                    self.upsert_task_state(task)?;
                }
                Mutation::UpsertAgentRun { agent_run } => {
                    self.upsert_agent_run(agent_run)?;
                }
                Mutation::InsertRecoveryDecision { decision } => {
                    self.insert_recovery_decision(decision)?;
                }
                 Mutation::InsertAgentResult { result } => {
                     self.insert_agent_result(result)?;
                 }
            }
        }
        Ok(outcome)
    }

    fn upsert_task_state(&mut self, task: &TaskStateDraft) -> Result<()> {
        if task.task_id.trim().is_empty()
            || task.run_id.trim().is_empty()
            || task.agent_id.trim().is_empty()
            || task.title.trim().is_empty()
            || task.status.trim().is_empty()
            || task.provenance_json.trim().is_empty()
        {
            return Err(PersistenceError::InvalidArgument(
                "task state fields must not be empty".to_owned(),
            ));
        }
        if task.updated_at_ms < task.created_at_ms {
            return Err(PersistenceError::InvalidArgument(
                "task updated_at_ms must not precede created_at_ms".to_owned(),
            ));
        }
        self.transaction.execute(
            // P1-3A-12 (D3): `description` is written on INSERT. Without it the
            // column would silently stay '' for every Task, which is exactly the
            // bug an end-to-end test -- not a unit test -- is needed to catch.
            //
            // The ON CONFLICT branch deliberately does NOT update it: lifecycle
            // transitions preserve what the user wrote, and description is not
            // editable after creation.
            "INSERT INTO task_state
                (task_id, run_id, agent_id, title, status, provenance_json,
                 created_at_ms, updated_at_ms, description)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(task_id) DO UPDATE SET
                title = excluded.title,
                status = excluded.status,
                provenance_json = excluded.provenance_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                task.task_id,
                task.run_id,
                task.agent_id,
                task.title,
                task.status,
                task.provenance_json,
                to_i64(task.created_at_ms)?,
                to_i64(task.updated_at_ms)?,
                task.description,
            ],
        )?;
        Ok(())
    }

    /// P1-2A: materialize one `agent_runs` row inside the enclosing write
    /// transaction.
    ///
    /// Only the shape a row can express is validated here; the lifecycle rules
    /// (which status may follow which) live in `aether_agent` and in the command
    /// layer, and the Task relationship is enforced by the foreign key. This
    /// function is the storage primitive, not a policy gate.
    fn upsert_agent_run(&mut self, agent_run: &AgentRunStateDraft) -> Result<()> {
        if agent_run.agent_run_id.trim().is_empty()
            || agent_run.task_id.trim().is_empty()
            || agent_run.status.trim().is_empty()
            || agent_run.provenance_json.trim().is_empty()
        {
            return Err(PersistenceError::InvalidArgument(
                "agent run fields must not be empty".to_owned(),
            ));
        }
        if agent_run.updated_at_ms < agent_run.created_at_ms {
            return Err(PersistenceError::InvalidArgument(
                "agent run updated_at_ms must not precede created_at_ms".to_owned(),
            ));
        }
        let terminal = matches!(
            agent_run.status.as_str(),
            "completed" | "failed" | "cancelled"
        );
        if terminal != agent_run.finished_at_ms.is_some() {
            return Err(PersistenceError::InvalidArgument(
                "agent run finished_at_ms must be present exactly for terminal statuses"
                    .to_owned(),
            ));
        }
        let failed = agent_run.status == "failed";
        if failed != agent_run.failure_code.is_some() {
            return Err(PersistenceError::InvalidArgument(
                "agent run failure_code must be present exactly for failed status".to_owned(),
            ));
        }

        // P1-2E-B: validate the attempt directive before touching the row.
        let (attempt_id, attempt_reserved_at_ms) = match &agent_run.attempt {
            AttemptDirective::Preserve => (None, None),
            AttemptDirective::Set {
                attempt_id,
                reserved_at_ms,
            } => {
                if attempt_id.trim().is_empty() {
                    return Err(PersistenceError::InvalidArgument(
                        "attempt_id must not be empty when set".to_owned(),
                    ));
                }
                (
                    Some(attempt_id.clone()),
                    Some(to_i64(*reserved_at_ms)?),
                )
            }
            AttemptDirective::Clear | AttemptDirective::ClearIf(_) => (None, None),
        };

        // `Preserve` must OMIT the two attempt columns from the update list: the
        // statement below reuses one SQL body for every directive, so the columns
        // are only listed when the directive actually writes them.
        let updates_attempt = matches!(
            agent_run.attempt,
            AttemptDirective::Set { .. } | AttemptDirective::Clear | AttemptDirective::ClearIf(_)
        );
        let attempt_update = if updates_attempt {
            ", attempt_id = excluded.attempt_id,
                attempt_reserved_at_ms = excluded.attempt_reserved_at_ms"
        } else {
            ""
        };
        // `ClearIf` only applies when the stored id still matches, so a late
        // writer cannot clear an attempt it does not own.
        let clear_guard = match &agent_run.attempt {
            AttemptDirective::ClearIf(expected) => Some(expected.clone()),
            _ => None,
        };

        let sql = format!(
            "INSERT INTO agent_runs
                (agent_run_id, task_id, status, revision, cancel_requested,
                 started_at_ms, finished_at_ms, failure_code, metadata_json,
                 provenance_json, created_at_ms, updated_at_ms,
                 attempt_id, attempt_reserved_at_ms, result_json, recovery_state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(agent_run_id) DO UPDATE SET
                status = excluded.status,
                revision = excluded.revision,
                cancel_requested = excluded.cancel_requested,
                started_at_ms = excluded.started_at_ms,
                finished_at_ms = excluded.finished_at_ms,
                failure_code = excluded.failure_code,
                metadata_json = excluded.metadata_json,
                provenance_json = excluded.provenance_json,
                updated_at_ms = excluded.updated_at_ms,
                result_json = excluded.result_json,
                recovery_state = excluded.recovery_state{attempt_update}
             WHERE {guard}",
            guard = match clear_guard {
                Some(_) => "?17 IS NOT NULL AND agent_runs.attempt_id = ?17",
                None => "1",
            }
        );

        // `ClearIf` binds one extra parameter (?17) for its WHERE guard; passing
        // it unconditionally would make every other directive fail SQLite's
        // parameter count check.
        // P1-2E-B2-2: `ClearIf` is an UPDATE-only directive. The statement below
        // is an upsert, so on a missing row it would take the INSERT branch and
        // fabricate a run the caller never asked to create. A guarded clear is
        // meaningless without a row, so it is refused before touching the table.
        if matches!(agent_run.attempt, AttemptDirective::ClearIf(_)) {
            let exists = self
                .transaction
                .query_row(
                    "SELECT 1 FROM agent_runs WHERE agent_run_id = ?1",
                    params![agent_run.agent_run_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !exists {
                return Err(PersistenceError::InvalidArgument(
                    "ClearIf requires an existing AgentRun".to_owned(),
                ));
            }
        }

        let changed = match &clear_guard {
            Some(guard) => self.transaction.execute(
                &sql,
                params![
                    agent_run.agent_run_id,
                    agent_run.task_id,
                    agent_run.status,
                    to_i64(agent_run.revision)?,
                    i64::from(agent_run.cancel_requested),
                    agent_run.started_at_ms.map(to_i64).transpose()?,
                    agent_run.finished_at_ms.map(to_i64).transpose()?,
                    agent_run.failure_code,
                    agent_run.metadata_json,
                    agent_run.provenance_json,
                    to_i64(agent_run.created_at_ms)?,
                    to_i64(agent_run.updated_at_ms)?,
                    attempt_id,
                    attempt_reserved_at_ms,
                    agent_run.result_json,
                    agent_run.recovery_state,
                    guard,
                ],
            )?,
            None => self.transaction.execute(
                &sql,
                params![
                    agent_run.agent_run_id,
                    agent_run.task_id,
                    agent_run.status,
                    to_i64(agent_run.revision)?,
                    i64::from(agent_run.cancel_requested),
                    agent_run.started_at_ms.map(to_i64).transpose()?,
                    agent_run.finished_at_ms.map(to_i64).transpose()?,
                    agent_run.failure_code,
                    agent_run.metadata_json,
                    agent_run.provenance_json,
                    to_i64(agent_run.created_at_ms)?,
                    to_i64(agent_run.updated_at_ms)?,
                    attempt_id,
                    attempt_reserved_at_ms,
                    agent_run.result_json,
                    agent_run.recovery_state,
                ],
            )?,
        };

        // A guarded update that matched nothing must not pass silently as a
        // successful write: the caller asked to clear a specific attempt and it
        // was already replaced. The surrounding transaction rolls back.
        if matches!(agent_run.attempt, AttemptDirective::ClearIf(_)) && changed == 0 {
            return Err(PersistenceError::InvalidArgument(
                "attempt identity changed before ClearIf could apply".to_owned(),
            ));
        }
        Ok(())
    }

    /// P1-2E-B: append one recovery decision row inside the enclosing write
    /// transaction.
    fn insert_recovery_decision(&mut self, decision: &RecoveryDecisionDraft) -> Result<()> {
        if decision.recovery_id.trim().is_empty()
            || decision.agent_run_id.trim().is_empty()
            || decision.from_status.trim().is_empty()
            || decision.to_status.trim().is_empty()
            || decision.actor.trim().is_empty()
            || decision.decision.trim().is_empty()
            || decision.reason.trim().is_empty()
            || decision.operator.trim().is_empty()
        {
            return Err(PersistenceError::InvalidArgument(
                "recovery decision fields must not be empty".to_owned(),
            ));
        }
        if decision.from_revision == 0 {
            return Err(PersistenceError::InvalidArgument(
                "recovery from_revision must be >= 1".to_owned(),
            ));
        }
        self.transaction.execute(
            "INSERT INTO agent_run_recovery
                (recovery_id, agent_run_id, attempt_id, from_status, to_status,
                 actor, decision, reason, evidence_json, operator,
                 from_revision, decided_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                decision.recovery_id,
                decision.agent_run_id,
                decision.attempt_id,
                decision.from_status,
                decision.to_status,
                decision.actor,
                decision.decision,
                decision.reason,
                decision.evidence_json,
                decision.operator,
                to_i64(decision.from_revision)?,
                to_i64(decision.decided_at_ms)?,
            ],
        )?;
        Ok(())
    }

    /// P1-3A-3-B1: insert one AgentResult delivery row.
    ///
    /// Deliberately a plain INSERT, never an upsert: the unique index on
    /// `(agent_run_id, attempt_id)` is what makes a retry idempotent. Rewriting
    /// an existing result would let a second attempt silently replace the text a
    /// reader already saw, so a duplicate is an error the caller must handle, not
    /// something to paper over.
    fn insert_agent_result(&mut self, result: &AgentResultDraft) -> Result<()> {
        if result.result_id.trim().is_empty()
            || result.agent_run_id.trim().is_empty()
            || result.task_id.trim().is_empty()
            || result.attempt_id.trim().is_empty()
        {
            return Err(PersistenceError::InvalidArgument(
                "agent result identity fields must not be empty".to_owned(),
            ));
        }
        if result.content_digest.trim().is_empty() {
            return Err(PersistenceError::InvalidArgument(
                "agent result content_digest must not be empty".to_owned(),
            ));
        }
        self.transaction.execute(
            "INSERT INTO agent_results
                (result_id, agent_run_id, task_id, attempt_id,
                 result_status, content_kind, content, content_digest,
                 verification, executor_kind, model_id, provenance_json,
                 created_at_ms, schema_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                result.result_id,
                result.agent_run_id,
                result.task_id,
                result.attempt_id,
                result.result_status,
                result.content_kind,
                result.content,
                result.content_digest,
                result.verification,
                result.executor_kind,
                result.model_id,
                result.provenance_json,
                to_i64(result.created_at_ms)?,
                i64::from(result.schema_version),
            ],
        )?;
        Ok(())
    }

    fn append_event(&mut self, event: &EventDraft) -> Result<AppendedEvent> {
        validate_event_draft(event)?;
        let allocation = self.allocate_sequences(
            &event.aggregate_type,
            &event.aggregate_id,
            event.occurred_at_ms,
        )?;
        let event_id = format!("evt-{}", allocation.global_sequence);
        self.transaction.execute(
            "INSERT INTO event_journal
                (event_id, aggregate_type, aggregate_id, aggregate_sequence,
                 global_sequence, event_type, schema_version, payload_json,
                 provenance_json, correlation_id, causation_id, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                event_id,
                event.aggregate_type,
                event.aggregate_id,
                to_i64(allocation.aggregate_sequence)?,
                to_i64(allocation.global_sequence)?,
                event.event_type,
                i64::from(event.schema_version),
                event.payload_json,
                event.provenance_json,
                event.correlation_id,
                event.causation_id,
                to_i64(event.occurred_at_ms)?
            ],
        )?;
        let outbox_id = if let Some(destination) = &event.outbox_destination {
            if destination.trim().is_empty() {
                return Err(PersistenceError::InvalidArgument(
                    "outbox destination must not be empty".to_owned(),
                ));
            }
            self.transaction.execute(
                "INSERT INTO event_outbox
                    (event_id, destination, delivery_status, attempt_count,
                     next_attempt_at_ms, lease_generation, created_at_ms)
                 VALUES (?1, ?2, 'pending', 0, ?3, 0, ?4)",
                params![
                    event_id,
                    destination,
                    to_i64(event.occurred_at_ms)?,
                    to_i64(event.occurred_at_ms)?
                ],
            )?;
            Some(self.transaction.last_insert_rowid())
        } else {
            None
        };
        Ok(AppendedEvent {
            event_id,
            global_sequence: allocation.global_sequence,
            aggregate_sequence: allocation.aggregate_sequence,
            outbox_id,
        })
    }

    /// Read the current global system revision inside the transaction.
    pub fn system_revision(&self) -> Result<u64> {
        let raw: i64 = self
            .transaction
            .query_row(
                "SELECT revision FROM system_meta WHERE id = ?1",
                params![SINGLETON_ID],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(PersistenceError::NotInitialized)?;
        to_u64(raw)
    }

    /// Allocate one global and one aggregate sequence.
    pub fn allocate_sequences(
        &mut self,
        aggregate_type: &str,
        aggregate_id: &str,
        now_ms: u64,
    ) -> Result<SequenceAllocation> {
        if aggregate_type.is_empty() || aggregate_id.is_empty() {
            return Err(PersistenceError::InvalidArgument(
                "aggregate_type and aggregate_id must not be empty".to_owned(),
            ));
        }
        let global_next: Option<i64> = self
            .transaction
            .query_row(
                "SELECT next_global_sequence FROM global_sequence WHERE id = ?1",
                params![SINGLETON_ID],
                |row| row.get(0),
            )
            .optional()?;
        let global_next = global_next.ok_or(PersistenceError::NotInitialized)?;
        let aggregate_next: Option<i64> = self
            .transaction
            .query_row(
                "SELECT next_sequence FROM aggregate_sequences
                 WHERE aggregate_type = ?1 AND aggregate_id = ?2",
                params![aggregate_type, aggregate_id],
                |row| row.get(0),
            )
            .optional()?;
        let aggregate_next = aggregate_next.unwrap_or(1);
        let allocation = SequenceAllocation {
            global_sequence: to_u64(global_next)?,
            aggregate_sequence: to_u64(aggregate_next)?,
        };
        let next_global = global_next
            .checked_add(1)
            .ok_or(PersistenceError::NumericOverflow)?;
        let next_aggregate = aggregate_next
            .checked_add(1)
            .ok_or(PersistenceError::NumericOverflow)?;
        let now = to_i64(now_ms)?;
        self.transaction.execute(
            "UPDATE global_sequence
             SET next_global_sequence = ?1, updated_at_ms = ?2
             WHERE id = ?3",
            params![next_global, now, SINGLETON_ID],
        )?;
        self.transaction.execute(
            "INSERT INTO aggregate_sequences
                (aggregate_type, aggregate_id, next_sequence, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(aggregate_type, aggregate_id) DO UPDATE SET
                next_sequence = excluded.next_sequence,
                updated_at_ms = excluded.updated_at_ms",
            params![aggregate_type, aggregate_id, next_aggregate, now],
        )?;
        Ok(allocation)
    }

    /// Bump the global system revision if the expected revision matches.
    pub fn bump_system_revision(&mut self, expected: u64, now_ms: u64) -> Result<u64> {
        let actual = self.system_revision()?;
        if actual != expected {
            return Err(PersistenceError::StaleRevision { expected, actual });
        }
        let next = actual
            .checked_add(1)
            .ok_or(PersistenceError::NumericOverflow)?;
        self.transaction.execute(
            "UPDATE system_meta
             SET revision = ?1, updated_at_ms = ?2
             WHERE id = ?3",
            params![to_i64(next)?, to_i64(now_ms)?, SINGLETON_ID],
        )?;
        Ok(next)
    }

    /// Bump an aggregate revision if the expected revision matches.
    pub fn bump_aggregate_revision(
        &mut self,
        aggregate_type: &str,
        aggregate_id: &str,
        expected: u64,
        now_ms: u64,
    ) -> Result<u64> {
        if aggregate_type.is_empty() || aggregate_id.is_empty() {
            return Err(PersistenceError::InvalidArgument(
                "aggregate_type and aggregate_id must not be empty".to_owned(),
            ));
        }
        let existing: Option<i64> = self
            .transaction
            .query_row(
                "SELECT revision FROM aggregate_revisions
                 WHERE aggregate_type = ?1 AND aggregate_id = ?2",
                params![aggregate_type, aggregate_id],
                |row| row.get(0),
            )
            .optional()?;
        let actual = existing.map_or(Ok(0_u64), to_u64)?;
        if actual != expected {
            return Err(PersistenceError::StaleAggregateRevision {
                aggregate_type: aggregate_type.to_owned(),
                aggregate_id: aggregate_id.to_owned(),
                expected,
                actual,
            });
        }
        let next = actual
            .checked_add(1)
            .ok_or(PersistenceError::NumericOverflow)?;
        self.transaction.execute(
            "INSERT INTO aggregate_revisions
                (aggregate_type, aggregate_id, revision, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(aggregate_type, aggregate_id) DO UPDATE SET
                revision = excluded.revision,
                updated_at_ms = excluded.updated_at_ms",
            params![aggregate_type, aggregate_id, to_i64(next)?, to_i64(now_ms)?],
        )?;
        Ok(next)
    }

    pub(crate) fn insert_idempotency(&mut self, values: &IdempotencyValues<'_>) -> Result<()> {
        self.transaction.execute(
            "INSERT INTO command_idempotency
                (scope, idempotency_key, command_identity, request_fingerprint,
                 response_json, committed_revision, status, created_at_ms,
                 fingerprint_version, canonicalization_version, response_schema_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'committed', ?7, ?8, ?9, ?10)",
            params![
                values.scope,
                values.idempotency_key,
                values.command_identity,
                values.request_fingerprint,
                values.response_json,
                to_i64(values.committed_revision)?,
                to_i64(values.created_at_ms)?,
                i64::from(values.fingerprint_version),
                i64::from(values.canonicalization_version),
                i64::from(values.response_schema_version)
            ],
        )?;
        Ok(())
    }
}

struct ExistingIdempotencyRow {
    command_identity: String,
    request_fingerprint: String,
    response_json: String,
    committed_revision: i64,
    status: String,
    fingerprint_version: i64,
    canonicalization_version: i64,
    response_schema_version: i64,
}

struct StoredIdempotencyRow {
    scope: String,
    idempotency_key: String,
    command_identity: String,
    request_fingerprint: String,
    response_json: String,
    committed_revision: i64,
    status: String,
    created_at_ms: i64,
    fingerprint_version: i64,
    canonicalization_version: i64,
    response_schema_version: i64,
}

pub(crate) struct IdempotencyValues<'a> {
    pub scope: &'a str,
    pub idempotency_key: &'a str,
    pub command_identity: &'a str,
    pub request_fingerprint: &'a str,
    pub response_json: &'a str,
    pub committed_revision: u64,
    pub created_at_ms: u64,
    pub fingerprint_version: u32,
    pub canonicalization_version: u32,
    pub response_schema_version: u32,
}

fn validate_event_draft(event: &EventDraft) -> Result<()> {
    for (label, value) in [
        ("aggregate_type", event.aggregate_type.as_str()),
        ("aggregate_id", event.aggregate_id.as_str()),
        ("event_type", event.event_type.as_str()),
        ("provenance_json", event.provenance_json.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(PersistenceError::InvalidArgument(format!(
                "{label} must not be empty"
            )));
        }
    }
    if event.schema_version == 0 {
        return Err(PersistenceError::InvalidArgument(
            "event schema_version must be positive".to_owned(),
        ));
    }
    if event.payload_json.len() > MAX_EVENT_PAYLOAD_BYTES {
        return Err(PersistenceError::InvalidArgument(
            "event payload exceeds maximum size".to_owned(),
        ));
    }
    serde_json::from_str::<Value>(&event.payload_json).map_err(|error| {
        PersistenceError::InvalidArgument(format!("event payload must be valid JSON: {error}"))
    })?;
    serde_json::from_str::<Value>(&event.provenance_json).map_err(|error| {
        PersistenceError::InvalidArgument(format!("event provenance must be valid JSON: {error}"))
    })?;
    for (label, value) in [
        ("correlation_id", event.correlation_id.as_deref()),
        ("causation_id", event.causation_id.as_deref()),
    ] {
        if value.is_some_and(|value| value.trim().is_empty()) {
            return Err(PersistenceError::InvalidArgument(format!(
                "{label} must not be empty when present"
            )));
        }
    }
    Ok(())
}

fn validate_command_request(request: &CommandRequest) -> Result<()> {
    if request.scope.trim().is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "scope must not be empty".to_owned(),
        ));
    }
    if request.idempotency_key.trim().is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "idempotency_key must not be empty".to_owned(),
        ));
    }
    if request.command_identity.trim().is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "command_identity must not be empty".to_owned(),
        ));
    }
    if matches!(request.payload, Value::Null) {
        return Err(PersistenceError::InvalidArgument(
            "payload must not be empty".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn configure_writable_connection(connection: &Connection, busy_timeout_ms: u64) -> Result<()> {
    connection.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "wal_autocheckpoint", WAL_AUTOCHECKPOINT_PAGES)?;
    validate_configuration(connection, busy_timeout_ms)
}

fn configure_read_only_connection(connection: &Connection) -> Result<()> {
    connection.busy_timeout(Duration::from_millis(DEFAULT_BUSY_TIMEOUT_MS))?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    validate_configuration(connection, DEFAULT_BUSY_TIMEOUT_MS)
}

fn validate_configuration(connection: &Connection, expected_busy_timeout_ms: u64) -> Result<()> {
    let report = configuration_report(connection)?;
    if !report.journal_mode.eq_ignore_ascii_case("wal") {
        return Err(PersistenceError::InvalidConfiguration(format!(
            "journal_mode must be WAL, found {:?}",
            report.journal_mode
        )));
    }
    if report.synchronous != SYNCHRONOUS_FULL {
        return Err(PersistenceError::InvalidConfiguration(format!(
            "synchronous must be FULL (2), found {}",
            report.synchronous
        )));
    }
    if report.foreign_keys != FOREIGN_KEYS_ON {
        return Err(PersistenceError::InvalidConfiguration(format!(
            "foreign_keys must be ON (1), found {}",
            report.foreign_keys
        )));
    }
    if report.wal_autocheckpoint <= 0 {
        return Err(PersistenceError::InvalidConfiguration(
            "wal_autocheckpoint must be positive".to_owned(),
        ));
    }
    if report.busy_timeout_ms != expected_busy_timeout_ms {
        return Err(PersistenceError::InvalidConfiguration(format!(
            "busy_timeout must be {expected_busy_timeout_ms} ms, found {}",
            report.busy_timeout_ms
        )));
    }
    Ok(())
}

fn configuration_report(connection: &Connection) -> Result<ConfigurationReport> {
    let journal_mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    let synchronous: i64 = connection.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
    let foreign_keys: i64 = connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    let busy_timeout_ms: i64 = connection.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
    let wal_autocheckpoint: i64 =
        connection.query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))?;
    Ok(ConfigurationReport {
        journal_mode,
        synchronous,
        foreign_keys,
        busy_timeout_ms: to_u64(busy_timeout_ms)?,
        wal_autocheckpoint,
        user_version: schema_version(connection)?,
    })
}

fn preflight_user_version(path: &Path) -> Result<Option<u32>> {
    match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(connection) => Ok(Some(schema_version(&connection)?)),
        Err(_) => Ok(None),
    }
}

fn validate_schema_version(connection: &Connection) -> Result<()> {
    let version = schema_version(connection)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(PersistenceError::UnsupportedSchemaVersion {
            found: version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if version < CURRENT_SCHEMA_VERSION {
        return Err(PersistenceError::UnsupportedSchemaVersion {
            found: version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    Ok(())
}

struct ColumnSpec {
    name: &'static str,
    declaration: &'static str,
    not_null: bool,
    default_value: Option<&'static str>,
    primary_key_position: i64,
}

struct IndexSpec {
    name: &'static str,
    unique: bool,
    columns: &'static [&'static str],
}

struct TableSpec {
    name: &'static str,
    columns: &'static [ColumnSpec],
    unique_columns: Option<&'static [&'static str]>,
    required_index: Option<&'static IndexSpec>,
}

const SYSTEM_META_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "id",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "system_id",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "core_version",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "protocol_version",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "revision",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("0"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "created_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "updated_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
];

const AGGREGATE_REVISION_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "aggregate_type",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "aggregate_id",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 2,
    },
    ColumnSpec {
        name: "revision",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("0"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "updated_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
];

const GLOBAL_SEQUENCE_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "id",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "next_global_sequence",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("1"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "updated_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
];

const AGGREGATE_SEQUENCE_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "aggregate_type",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "aggregate_id",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 2,
    },
    ColumnSpec {
        name: "next_sequence",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("1"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "updated_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
];

const COMMAND_IDEMPOTENCY_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "scope",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "idempotency_key",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 2,
    },
    ColumnSpec {
        name: "command_identity",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "request_fingerprint",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "response_json",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "committed_revision",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "status",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "created_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "fingerprint_version",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("1"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "canonicalization_version",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("1"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "response_schema_version",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("1"),
        primary_key_position: 0,
    },
];

const SCHEMA_MIGRATION_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "version",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "name",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "checksum",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "checksum_version",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "applied_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
];

const CORE_EPOCH_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "id",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "epoch",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "system_id",
        declaration: "TEXT",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "updated_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
];

const TASK_STATE_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "task_id",
        declaration: "TEXT",
        not_null: false,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "run_id",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "agent_id",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "title",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "status",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "provenance_json",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "created_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "updated_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    // P1-3A-12: appended by migration v9, so it is declared LAST to match the
    // physical column order PRAGMA reports.
    ColumnSpec {
        name: "description",
        declaration: "TEXT",
        not_null: true,
        default_value: Some("''"),
        primary_key_position: 0,
    },
];

const EVENT_JOURNAL_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "event_id",
        declaration: "TEXT",
        not_null: false,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "aggregate_type",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "aggregate_id",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "aggregate_sequence",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "global_sequence",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "event_type",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "schema_version",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "payload_json",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "provenance_json",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "correlation_id",
        declaration: "TEXT",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "causation_id",
        declaration: "TEXT",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "created_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
];

const EVENT_OUTBOX_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "outbox_id",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 1,
    },
    ColumnSpec {
        name: "event_id",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "destination",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "delivery_status",
        declaration: "TEXT",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "attempt_count",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("0"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "next_attempt_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("0"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "lease_owner",
        declaration: "TEXT",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "lease_generation",
        declaration: "INTEGER",
        not_null: true,
        default_value: Some("0"),
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "lease_expires_at_ms",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "delivery_started_at_ms",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "last_error_code",
        declaration: "TEXT",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "created_at_ms",
        declaration: "INTEGER",
        not_null: true,
        default_value: None,
        primary_key_position: 0,
    },
    ColumnSpec {
        name: "delivered_at_ms",
        declaration: "INTEGER",
        not_null: false,
        default_value: None,
        primary_key_position: 0,
    },
];

const SYSTEM_META_UNIQUE: &[&str] = &["system_id"];
const COMMAND_IDEMPOTENCY_INDEX: IndexSpec = IndexSpec {
    name: "command_idempotency_created_at_idx",
    unique: false,
    columns: &["created_at_ms"],
};

const SCHEMA_TABLES: &[TableSpec] = &[
    TableSpec {
        name: "system_meta",
        columns: SYSTEM_META_COLUMNS,
        unique_columns: Some(SYSTEM_META_UNIQUE),
        required_index: None,
    },
    TableSpec {
        name: "aggregate_revisions",
        columns: AGGREGATE_REVISION_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
    TableSpec {
        name: "global_sequence",
        columns: GLOBAL_SEQUENCE_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
    TableSpec {
        name: "aggregate_sequences",
        columns: AGGREGATE_SEQUENCE_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
    TableSpec {
        name: "command_idempotency",
        columns: COMMAND_IDEMPOTENCY_COLUMNS,
        unique_columns: None,
        required_index: Some(&COMMAND_IDEMPOTENCY_INDEX),
    },
    TableSpec {
        name: "schema_migrations",
        columns: SCHEMA_MIGRATION_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
    TableSpec {
        name: "core_epoch",
        columns: CORE_EPOCH_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
    TableSpec {
        name: "task_state",
        columns: TASK_STATE_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
    TableSpec {
        name: "event_journal",
        columns: EVENT_JOURNAL_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
    TableSpec {
        name: "event_outbox",
        columns: EVENT_OUTBOX_COLUMNS,
        unique_columns: None,
        required_index: None,
    },
];

fn validate_schema_objects(connection: &Connection) -> Result<()> {
    for table in SCHEMA_TABLES {
        validate_table_schema(connection, table)?;
    }
    validate_event_schema(connection)?;
    Ok(())
}

fn validate_event_schema(connection: &Connection) -> Result<()> {
    if !has_unique_index(connection, "event_journal", &["global_sequence"])? {
        return Err(schema_mismatch(
            "event_journal",
            "missing global_sequence unique index".to_owned(),
        ));
    }
    if !has_unique_index(
        connection,
        "event_journal",
        &["aggregate_type", "aggregate_id", "aggregate_sequence"],
    )? {
        return Err(schema_mismatch(
            "event_journal",
            "missing aggregate sequence unique index".to_owned(),
        ));
    }
    if !has_unique_index(connection, "event_outbox", &["event_id"])? {
        return Err(schema_mismatch(
            "event_outbox",
            "missing event_id unique index".to_owned(),
        ));
    }
    for (table, spec) in [
        (
            "event_journal",
            &IndexSpec {
                name: "event_journal_created_at_idx",
                unique: false,
                columns: &["created_at_ms"],
            },
        ),
        (
            "event_journal",
            &IndexSpec {
                name: "event_journal_type_created_idx",
                unique: false,
                columns: &["event_type", "created_at_ms"],
            },
        ),
        (
            "event_outbox",
            &IndexSpec {
                name: "event_outbox_claim_idx",
                unique: false,
                columns: &["delivery_status", "next_attempt_at_ms", "outbox_id"],
            },
        ),
        (
            "event_outbox",
            &IndexSpec {
                name: "event_outbox_lease_idx",
                unique: false,
                columns: &["lease_expires_at_ms"],
            },
        ),
        (
            "event_outbox",
            &IndexSpec {
                name: "event_outbox_status_idx",
                unique: false,
                columns: &["delivery_status"],
            },
        ),
    ] {
        if !has_index(connection, table, spec)? {
            return Err(schema_mismatch(
                table,
                format!("missing required index {:?}", spec.name),
            ));
        }
    }
    for trigger in ["event_journal_no_update", "event_journal_no_delete"] {
        let exists: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'trigger' AND name = ?1",
            params![trigger],
            |row| row.get(0),
        )?;
        if exists != 1 {
            return Err(schema_mismatch(
                "event_journal",
                format!("missing append-only trigger {trigger:?}"),
            ));
        }
    }
    let mut statement = connection.prepare("PRAGMA foreign_key_list(event_outbox)")?;
    let mut rows = statement.query([])?;
    let mut found = false;
    while let Some(row) = rows.next()? {
        let table: String = row.get(2)?;
        let from: String = row.get(3)?;
        let to: String = row.get(4)?;
        if table == "event_journal" && from == "event_id" && to == "event_id" {
            found = true;
        } else {
            return Err(schema_mismatch(
                "event_outbox",
                "unexpected foreign key definition".to_owned(),
            ));
        }
    }
    if !found {
        return Err(schema_mismatch(
            "event_outbox",
            "missing event_journal(event_id) foreign key".to_owned(),
        ));
    }
    validate_v3_sql_definition(connection)?;
    Ok(())
}

/// Fail-closed exact normalized-DDL check for the two v3 tables and their
/// append-only triggers.
///
/// This is intentionally stricter than semantic SQL equivalence: an equivalent
/// schema written in different SQL text is rejected. The migration is owned by
/// this repository and must remain byte-stable in structure; this check detects
/// missing, added or weakened CHECK/UNIQUE/trigger clauses after normalization
/// of comments and whitespace.
fn validate_v3_sql_definition(connection: &Connection) -> Result<()> {
    let expected = normalize_schema_sql(super::migrations::VERSION_THREE_SQL);
    for (kind, name) in [
        ("table", "event_journal"),
        ("table", "event_outbox"),
        ("trigger", "event_journal_no_update"),
        ("trigger", "event_journal_no_delete"),
    ] {
        let actual: String = connection.query_row(
            "SELECT sql FROM sqlite_master WHERE type = ?1 AND name = ?2",
            params![kind, name],
            |row| row.get(0),
        )?;
        let normalized = normalize_schema_sql(&actual);
        if !expected.contains(&normalized) {
            return Err(schema_mismatch(
                name,
                "SQL definition does not match the required v3 contract".to_owned(),
            ));
        }
    }
    Ok(())
}

fn normalize_schema_sql(sql: &str) -> String {
    let mut without_comments = String::new();
    for line in sql.lines() {
        let content = line.split("--").next().unwrap_or("");
        without_comments.push_str(content);
        without_comments.push(' ');
    }
    without_comments
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn validate_table_schema(connection: &Connection, table: &TableSpec) -> Result<()> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({})", table.name))?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    let actual = rows.collect::<std::result::Result<Vec<_>, _>>()?;
    if actual.len() != table.columns.len() {
        return Err(schema_mismatch(
            table.name,
            format!(
                "expected {} columns, found {}",
                table.columns.len(),
                actual.len()
            ),
        ));
    }
    for (actual_column, expected) in actual.iter().zip(table.columns) {
        let (name, declaration, not_null, default_value, primary_key_position) = actual_column;
        if name != expected.name {
            return Err(schema_mismatch(
                table.name,
                format!("expected column {:?}, found {:?}", expected.name, name),
            ));
        }
        if !declaration.eq_ignore_ascii_case(expected.declaration) {
            return Err(schema_mismatch(
                table.name,
                format!(
                    "column {:?} has declaration {:?}, expected {:?}",
                    expected.name, declaration, expected.declaration
                ),
            ));
        }
        if (*not_null == 1) != expected.not_null {
            return Err(schema_mismatch(
                table.name,
                format!("column {:?} has wrong NOT NULL flag", expected.name),
            ));
        }
        if default_value.as_deref() != expected.default_value {
            return Err(schema_mismatch(
                table.name,
                format!(
                    "column {:?} has default {:?}, expected {:?}",
                    expected.name, default_value, expected.default_value
                ),
            ));
        }
        if *primary_key_position != expected.primary_key_position {
            return Err(schema_mismatch(
                table.name,
                format!("column {:?} has wrong PRIMARY KEY position", expected.name),
            ));
        }
    }

    if let Some(unique_columns) = table.unique_columns {
        if !has_unique_index(connection, table.name, unique_columns)? {
            return Err(schema_mismatch(
                table.name,
                format!("missing UNIQUE constraint on {unique_columns:?}"),
            ));
        }
    }
    if let Some(index) = table.required_index {
        if !has_index(connection, table.name, index)? {
            return Err(schema_mismatch(
                table.name,
                format!("missing required index {:?}", index.name),
            ));
        }
    }
    if table.name != "event_outbox" && has_foreign_keys(connection, table.name)? {
        return Err(schema_mismatch(
            table.name,
            "unexpected foreign key definition".to_owned(),
        ));
    }
    Ok(())
}

fn schema_mismatch(table: &str, detail: String) -> PersistenceError {
    PersistenceError::SchemaMismatch(format!("table {table:?}: {detail}"))
}

fn has_unique_index(connection: &Connection, table: &str, columns: &[&str]) -> Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA index_list({table})"))?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
    })?;
    for row in rows {
        let (name, unique) = row?;
        if unique == 1 && columns_match(&index_columns(connection, &name)?, columns) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_index(connection: &Connection, table: &str, spec: &IndexSpec) -> Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA index_list({table})"))?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
    })?;
    for row in rows {
        let (name, unique) = row?;
        if name == spec.name {
            let actual_unique = unique == 1;
            return Ok(actual_unique == spec.unique
                && columns_match(&index_columns(connection, &name)?, spec.columns));
        }
    }
    Ok(false)
}

fn index_columns(connection: &Connection, index_name: &str) -> Result<Vec<String>> {
    let quoted = index_name.replace('"', "\"\"");
    let mut statement = connection.prepare(&format!("PRAGMA index_info(\"{quoted}\")"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(2))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(PersistenceError::from)
}

fn columns_match(actual: &[String], expected: &[&str]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(actual_column, expected_column)| actual_column == expected_column)
}

fn has_foreign_keys(connection: &Connection, table: &str) -> Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA foreign_key_list({table})"))?;
    let mut rows = statement.query([])?;
    Ok(rows.next()?.is_some())
}

fn read_outbox_by_id(connection: &Connection, outbox_id: i64) -> Result<OutboxRecord> {
    let raw = connection.query_row(
        "SELECT outbox_id, event_id, destination, delivery_status,
                attempt_count, next_attempt_at_ms, lease_owner,
                lease_generation, lease_expires_at_ms, delivery_started_at_ms,
                last_error_code, created_at_ms, delivered_at_ms
         FROM event_outbox WHERE outbox_id = ?1",
        params![outbox_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, Option<i64>>(12)?,
            ))
        },
    )?;
    let (
        outbox_id,
        event_id,
        destination,
        delivery_status,
        attempt_count,
        next_attempt_at_ms,
        lease_owner,
        lease_generation,
        lease_expires_at_ms,
        delivery_started_at_ms,
        last_error_code,
        created_at_ms,
        delivered_at_ms,
    ) = raw;
    Ok(OutboxRecord {
        outbox_id,
        event_id,
        destination,
        delivery_status,
        attempt_count: to_u32(attempt_count)?,
        next_attempt_at_ms: to_u64(next_attempt_at_ms)?,
        lease_owner,
        lease_generation: to_u64(lease_generation)?,
        lease_expires_at_ms: lease_expires_at_ms.map(to_u64).transpose()?,
        delivery_started_at_ms: delivery_started_at_ms.map(to_u64).transpose()?,
        last_error_code,
        created_at_ms: to_u64(created_at_ms)?,
        delivered_at_ms: delivered_at_ms.map(to_u64).transpose()?,
    })
}

/// Pure classification of a COMMIT observation. B2 tests exercise all four
/// combinations without fabricating SQLite errors.
pub(crate) fn classify_commit_observation(
    commit_ok: bool,
    autocommit: bool,
) -> (TransactionState, CommitOutcome, bool) {
    match (commit_ok, autocommit) {
        (true, true) => (TransactionState::Finalized, CommitOutcome::Committed, false),
        (true, false) => (
            TransactionState::TerminationUnknown,
            CommitOutcome::OutcomeUnknown,
            true,
        ),
        (false, true) => (
            TransactionState::Finalized,
            CommitOutcome::OutcomeUnknown,
            true,
        ),
        (false, false) => (
            TransactionState::TerminationUnknown,
            CommitOutcome::OutcomeUnknown,
            true,
        ),
    }
}

fn check_epoch_fence(connection: &Connection, expected: Option<CoreEpoch>) -> Result<()> {
    let Some(expected) = expected else {
        #[cfg(test)]
        {
            return Ok(());
        }
        #[cfg(not(test))]
        {
            return Err(PersistenceError::CoreEpochMissing);
        }
    };
    let raw: Option<i64> = connection
        .query_row(
            "SELECT epoch FROM core_epoch WHERE id = ?1",
            params![SINGLETON_ID],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_epoch_row_error)?;
    let raw = raw.ok_or(PersistenceError::CoreEpochMissing)?;
    let persisted = u64::try_from(raw).map_err(|_| {
        PersistenceError::CoreEpochMalformed("epoch is not a non-negative u64".to_owned())
    })?;
    if persisted != expected.value() {
        return Err(PersistenceError::StaleWriter {
            store_epoch: expected.value(),
            persisted_epoch: persisted,
        });
    }
    Ok(())
}

fn map_epoch_row_error(error: rusqlite::Error) -> PersistenceError {
    match error {
        rusqlite::Error::InvalidColumnType(..) => {
            PersistenceError::CoreEpochMalformed("epoch column is not an integer".to_owned())
        }
        other => PersistenceError::from(other),
    }
}

fn bind_core_epoch_system(connection: &Connection, system_id: &str) -> Result<()> {
    let changed = connection.execute(
        "UPDATE core_epoch
         SET system_id = ?1
         WHERE id = ?2 AND (system_id IS NULL OR system_id = ?1)",
        params![system_id, SINGLETON_ID],
    )?;
    if changed != 1 {
        return Err(PersistenceError::CoreEpochSystemMismatch);
    }
    Ok(())
}

/// Tables that only hold rows because a *business* operation ran.
///
/// P0-4C-B2-A6-P1-R2: when `system_meta` has no identity row we must prove the
/// database was never used before binding a caller-supplied identity. Every
/// table below is written exclusively as a consequence of business activity, so
/// a non-zero row count means data exists that this identity cannot be proven to
/// own.
///
/// Deliberately excluded, with reasons:
/// - `system_meta`      the table being decided (empty by premise).
/// - `core_epoch`       holds only a provisioning row (`epoch = 0`) plus an
///                      optional `system_id`; inspected separately below.
/// - `schema_migrations` migration metadata, not business data.
/// - `global_sequence`  seeded to exactly one row by migration 0001.
const BUSINESS_TABLES: &[&str] = &[
    "event_journal",
    "event_outbox",
    "task_state",
    "aggregate_revisions",
    "aggregate_sequences",
    "command_idempotency",
];

/// Fail closed unless an unbound database is provably safe to initialize.
///
/// Returns `Ok(())` only when every business table is empty and `core_epoch`
/// carries no system binding. Otherwise returns
/// [`PersistenceError::IdentityUnbound`] naming the offending table.
fn assert_unbound_identity_is_safe_to_bind(connection: &Connection) -> Result<()> {
    for table in BUSINESS_TABLES {
        // `table` comes from the const list above, never from user input.
        let count: i64 =
            connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))?;
        if count != 0 {
            return Err(PersistenceError::IdentityUnbound(format!(
                "{table} already holds {count} row(s) but system_meta has no identity"
            )));
        }
    }
    // `core_epoch` may already be bound to an identity even when system_meta is
    // empty (the two are written in different statements). A non-null binding is
    // an existing claim we must not overwrite.
    let bound: Option<Option<String>> = connection
        .query_row(
            "SELECT system_id FROM core_epoch WHERE id = ?1",
            params![SINGLETON_ID],
            |row| row.get(0),
        )
        .optional()?;
    match bound {
        Some(Some(existing)) => Err(PersistenceError::IdentityUnbound(format!(
            "core_epoch is bound to {existing:?} but system_meta has no identity"
        ))),
        _ => Ok(()),
    }
}

fn now_unix_ms() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn is_test_database_marker(connection: &Connection) -> Result<bool> {
    let application_id: i64 =
        connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    Ok(application_id == i64::from(TEST_DATABASE_APPLICATION_ID))
}

fn reject_test_database(connection: &Connection) -> Result<()> {
    if is_test_database_marker(connection)? {
        return Err(PersistenceError::TestDatabaseRejected);
    }
    Ok(())
}

fn ensure_global_sequence(connection: &Connection) -> Result<()> {
    let next: Option<i64> = connection
        .query_row(
            "SELECT next_global_sequence FROM global_sequence WHERE id = ?1",
            params![SINGLETON_ID],
            |row| row.get(0),
        )
        .optional()?;
    match next {
        Some(value) if value > 0 => Ok(()),
        Some(_) => Err(PersistenceError::IntegrityCheckFailed(
            "global_sequence has a non-positive counter".to_owned(),
        )),
        None => Err(PersistenceError::IntegrityCheckFailed(
            "global_sequence singleton is missing".to_owned(),
        )),
    }
}

fn quick_check_connection(connection: &Connection) -> Result<()> {
    check_pragma(connection, "quick_check")
}

pub(super) fn check_pragma(connection: &Connection, pragma: &str) -> Result<()> {
    let mut statement = connection.prepare(&format!("PRAGMA {pragma}"))?;
    let mut rows = statement.query([])?;
    let mut saw_row = false;
    while let Some(row) = rows.next()? {
        saw_row = true;
        let value: String = row.get(0)?;
        if !value.eq_ignore_ascii_case("ok") {
            return Err(PersistenceError::IntegrityCheckFailed(value));
        }
    }
    if !saw_row {
        return Err(PersistenceError::IntegrityCheckFailed(
            "PRAGMA returned no rows".to_owned(),
        ));
    }
    Ok(())
}

fn path_for_sqlite(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(super) fn to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| PersistenceError::NumericOverflow)
}

pub(super) fn to_u64(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| PersistenceError::NumericOverflow)
}

fn to_u32(value: i64) -> Result<u32> {
    u32::try_from(value).map_err(|_| PersistenceError::NumericOverflow)
}

/* ------------------------------------------------------------------------- */
/*  P1-8-1: artifact cleanup queue                                            */
/* ------------------------------------------------------------------------- */
//
// Inlined here rather than living in its own module: the queue is a persistence
// concern of this Store and nothing else, and keeping it beside the transaction
// helper it uses makes the "same transaction as the delete" property visible at
// the point where it is relied on.




/// Default lease window for a claim, in milliseconds.
///
/// Long enough that a slow filesystem delete is not stolen mid-work, short enough
/// that a crashed worker's file is retried within a minute.
pub const DEFAULT_LEASE_MS: i64 = 60_000;

/// How many times a file may be attempted before the row is left failed.
///
/// A permanently locked file must not be retried forever: the row stays visible
/// as failed, and an operator can decide what to do. Five attempts spans roughly
/// the transient causes (antivirus scan, a handle held by an editor) without
/// becoming an unbounded loop.
pub const MAX_CLEANUP_ATTEMPTS: usize = 5;

/// Longest `last_error` this module stores, matching the column CHECK.
const MAX_ERROR_BYTES: usize = 4096;

/// The state a queue row is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupState {
    /// Registered, not yet attempted (or retry due).
    Pending,
    /// One worker holds the lease and is deleting the file.
    Claimed,
    /// An attempt failed; `next_attempt_at_ms` says when to try again.
    Failed,
    /// The file is gone, or was already gone. Kept as history.
    Done,
}

impl CleanupState {
    /// The string stored in the `state` column.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }

    /// Parse the stored form.
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "pending" => Ok(Self::Pending),
            "claimed" => Ok(Self::Claimed),
            "failed" => Ok(Self::Failed),
            "done" => Ok(Self::Done),
            other => Err(PersistenceError::InvalidArgument(format!(
                "unknown cleanup state {other:?}"
            ))),
        }
    }
}

/// What a cleanup registration is for, kept for audit and support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupSubject<'a> {
    /// `task`, `conversation` or `artifact`.
    pub kind: &'a str,
    /// The id of the thing whose file this is.
    pub id: &'a str,
}

/// One queue row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupQueueItem {
    pub cleanup_id: i64,
    pub storage_key: String,
    pub subject_kind: String,
    pub subject_id: String,
    pub state: CleanupState,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub claimed_at_ms: Option<i64>,
    pub claim_token: Option<String>,
    pub created_at_ms: i64,
    pub next_attempt_at_ms: i64,
}

impl CleanupQueueItem {
    /// Whether this row has used up its attempts.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        !is_retryable(usize::try_from(self.attempts).unwrap_or(usize::MAX))
    }
}

/// Whether an attempt count still leaves room to retry.
#[must_use]
pub fn is_retryable(attempts: usize) -> bool {
    attempts < MAX_CLEANUP_ATTEMPTS
}

/// Current wall-clock milliseconds, never zero (the column CHECK forbids it).
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX).max(1)
        })
}

/// Validate a storage key against the same rules the schema enforces.
///
/// Checked here as well so a caller gets a typed error instead of a raw SQLite
/// CHECK violation, and so a future caller cannot bypass the column constraint by
/// going through a helper that forgets one of the rules.
fn validate_key(storage_key: &str) -> Result<()> {
    if storage_key.is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "storage key is empty".to_owned(),
        ));
    }
    if storage_key.len() > 128 {
        return Err(PersistenceError::InvalidArgument(
            "storage key is longer than 128 bytes".to_owned(),
        ));
    }
    for forbidden in ['/', '\\'] {
        if storage_key.contains(forbidden) {
            return Err(PersistenceError::InvalidArgument(format!(
                "storage key must not contain {forbidden:?}"
            )));
        }
    }
    if storage_key.contains("..") {
        return Err(PersistenceError::InvalidArgument(
            "storage key must not contain \"..\"".to_owned(),
        ));
    }
    Ok(())
}

fn validate_subject(subject: CleanupSubject<'_>) -> Result<()> {
    if !matches!(subject.kind, "task" | "conversation" | "artifact") {
        return Err(PersistenceError::InvalidArgument(format!(
            "unknown cleanup subject kind {:?}",
            subject.kind
        )));
    }
    if subject.id.is_empty() || subject.id.len() > 256 {
        return Err(PersistenceError::InvalidArgument(
            "cleanup subject id must be 1..=256 bytes".to_owned(),
        ));
    }
    Ok(())
}

/// Truncate an error message to what the column accepts, on a char boundary.
fn clamp_error(message: &str) -> String {
    if message.len() <= MAX_ERROR_BYTES {
        return message.to_owned();
    }
    let mut end = MAX_ERROR_BYTES;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

const COLUMNS: &str = "cleanup_id, storage_key, subject_kind, subject_id, state, attempts,
                       last_error, claimed_at_ms, claim_token, created_at_ms, next_attempt_at_ms";

/// Read one row from a rowset built over `COLUMNS`.
fn read_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<std::result::Result<CleanupQueueItem, PersistenceError>> {
    let raw_state: String = row.get(4)?;
    let parsed = CleanupState::parse(&raw_state);
    Ok(parsed.map(|state| CleanupQueueItem {
        cleanup_id: row.get::<_, i64>(0).unwrap_or_default(),
        storage_key: row.get::<_, String>(1).unwrap_or_default(),
        subject_kind: row.get::<_, String>(2).unwrap_or_default(),
        subject_id: row.get::<_, String>(3).unwrap_or_default(),
        state,
        attempts: row.get::<_, i64>(5).unwrap_or_default(),
        last_error: row.get::<_, Option<String>>(6).unwrap_or_default(),
        claimed_at_ms: row.get::<_, Option<i64>>(7).unwrap_or_default(),
        claim_token: row.get::<_, Option<String>>(8).unwrap_or_default(),
        created_at_ms: row.get::<_, i64>(9).unwrap_or_default(),
        next_attempt_at_ms: row.get::<_, i64>(10).unwrap_or_default(),
    }))
}

/// Register a file for cleanup inside a caller's transaction.
///
/// This is the function a delete path calls: it runs in the same transaction that
/// removes the artifact row, so a rolled-back delete leaves no queue row and a
/// committed one always does.
///
/// Idempotent per key: if an outstanding row already names this file, that row is
/// returned and nothing is inserted. The partial unique index is what makes the
/// guarantee hold even under concurrent committers; a conflict is resolved by
/// re-reading rather than by failing the caller's delete.
pub fn enqueue_in_transaction(
    transaction: &Transaction<'_>,
    storage_key: &str,
    subject: CleanupSubject<'_>,
    created_at_ms: i64,
) -> Result<CleanupQueueItem> {
    validate_key(storage_key)?;
    validate_subject(subject)?;
    let created = if created_at_ms > 0 {
        created_at_ms
    } else {
        now_ms()
    };

    // Insert-if-absent. `DO NOTHING` covers the partial unique index, so a second
    // registration of an outstanding key is a no-op rather than an error.
    transaction
        .execute(
            "INSERT INTO artifact_cleanup_queue
                 (storage_key, subject_kind, subject_id, state, attempts,
                  created_at_ms, next_attempt_at_ms)
             VALUES (?1, ?2, ?3, 'pending', 0, ?4, ?4)
             ON CONFLICT DO NOTHING",
            params![storage_key, subject.kind, subject.id, created],
        )
        .map_err(PersistenceError::from)?;

    let mut statement = transaction
        .prepare(&format!(
            "SELECT {COLUMNS} FROM artifact_cleanup_queue
             WHERE storage_key = ?1
               AND state IN ('pending', 'claimed', 'failed')
             ORDER BY cleanup_id
             LIMIT 1"
        ))
        .map_err(PersistenceError::from)?;
    let found = statement
        .query_row(params![storage_key], read_item)
        .optional()
        .map_err(PersistenceError::from)?;
    match found {
        Some(Ok(item)) => Ok(item),
        Some(Err(error)) => Err(error),
        None => Err(PersistenceError::InvalidArgument(
            "cleanup registration vanished after insert".to_owned(),
        )),
    }
}

/// Register a file for cleanup in its own transaction.
///
/// Convenience for a caller that is not already inside one. A delete path should
/// prefer [`enqueue_in_transaction`] so the registration and the row removal
/// commit together.
pub fn enqueue(
    store: &mut Store,
    storage_key: &str,
    subject: CleanupSubject<'_>,
    created_at_ms: i64,
) -> Result<CleanupQueueItem> {
    store.with_immediate_transaction(|transaction| {
        enqueue_in_transaction(transaction, storage_key, subject, created_at_ms)
    })
}

/// Choose the oldest due row and claim it, atomically.
///
/// Returns `None` when nothing is due. The claim is one UPDATE whose WHERE clause
/// re-selects the row, so two workers racing cannot both take it: the second sees
/// `state = 'claimed'` and the sub-select returns nothing.
///
/// `claim_token` must be unique per attempt. A token reused across attempts would
/// let one attempt's completion satisfy another's lease.
pub fn claim_due(
    store: &mut Store,
    now_ms_at: i64,
    lease_ms: i64,
    claim_token: &str,
) -> Result<Option<CleanupQueueItem>> {
    if claim_token.is_empty() || claim_token.len() > 128 {
        return Err(PersistenceError::InvalidArgument(
            "claim token must be 1..=128 bytes".to_owned(),
        ));
    }
    if lease_ms <= 0 {
        return Err(PersistenceError::InvalidArgument(
            "lease must be positive".to_owned(),
        ));
    }
    let now = if now_ms_at > 0 { now_ms_at } else { now_ms() };

    store.with_immediate_transaction(|transaction| {
        // One statement: pick the row and claim it. `state IN (...)` and the
        // attempt bound are repeated in the UPDATE so the invariant is enforced by
        // SQLite rather than by the ordering of two statements.
        //
        // `attempts < ?4` is what makes `MAX_CLEANUP_ATTEMPTS` real. Without it a
        // row that has already exhausted its attempts stayed claimable forever, so
        // a file that can never be deleted (a locked one, a permission-denied one)
        // would be retried on every tick for the life of the process -- and the
        // constant that documents the limit would have described nothing.
        //
        // `lease_ms` is validated but not written: the lease's start is
        // `claimed_at_ms`, and its *expiry* is decided by
        // `requeue_expired_claim(now, lease_ms)`. What this function enforces is
        // that a caller who passes a lease also passes one that could be honoured.
        let max_attempts = i64::try_from(MAX_CLEANUP_ATTEMPTS).unwrap_or(i64::MAX);
        let changed = transaction
            .execute(
                "UPDATE artifact_cleanup_queue
                    SET state = 'claimed',
                        claim_token = ?3,
                        claimed_at_ms = ?1,
                        attempts = attempts + 1
                  WHERE cleanup_id = (
                        SELECT cleanup_id FROM artifact_cleanup_queue
                         WHERE state IN ('pending', 'failed')
                           AND next_attempt_at_ms <= ?1
                           AND attempts < ?4
                         ORDER BY next_attempt_at_ms, cleanup_id
                         LIMIT 1)
                    AND state IN ('pending', 'failed')
                    AND attempts < ?4",
                params![now, lease_ms, claim_token, max_attempts],
            )
            .map_err(PersistenceError::from)?;
        if changed == 0 {
            return Ok(None);
        }
        // The token is unique per attempt by contract, so this selects exactly the
        // row just claimed.
        let mut statement = transaction
            .prepare(&format!(
                "SELECT {COLUMNS} FROM artifact_cleanup_queue
                 WHERE state = 'claimed' AND claim_token = ?1 AND claimed_at_ms = ?2
                 ORDER BY cleanup_id DESC
                 LIMIT 1"
            ))
            .map_err(PersistenceError::from)?;
        let found = statement
            .query_row(params![claim_token, now], read_item)
            .optional()
            .map_err(PersistenceError::from)?;
        match found {
            Some(Ok(item)) => Ok(Some(item)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    })
}

/// Claim a specific row, for a caller that already chose it.
///
/// Same fencing as [`claim_due`]: only a `pending` or `failed` row can be claimed.
pub fn mark_claimed(
    store: &mut Store,
    cleanup_id: i64,
    now_ms_at: i64,
    claim_token: &str,
) -> Result<CleanupQueueItem> {
    if claim_token.is_empty() || claim_token.len() > 128 {
        return Err(PersistenceError::InvalidArgument(
            "claim token must be 1..=128 bytes".to_owned(),
        ));
    }
    let now = if now_ms_at > 0 { now_ms_at } else { now_ms() };

    store.with_immediate_transaction(|transaction| {
        let changed = transaction
            .execute(
                "UPDATE artifact_cleanup_queue
                    SET state = 'claimed',
                        claim_token = ?2,
                        claimed_at_ms = ?3,
                        attempts = attempts + 1
                  WHERE cleanup_id = ?1
                    AND state IN ('pending', 'failed')",
                params![cleanup_id, claim_token, now],
            )
            .map_err(PersistenceError::from)?;
        if changed == 0 {
            return Err(PersistenceError::InvalidArgument(format!(
                "cleanup {cleanup_id} is not claimable"
            )));
        }
        read_by_id(transaction, cleanup_id)?.ok_or_else(|| {
            PersistenceError::InvalidArgument(format!("cleanup {cleanup_id} vanished"))
        })
    })
}

/// Mark a claimed row done.
///
/// The UPDATE matches on `claim_token`, so a worker whose lease was taken over
/// cannot mark the row done: the token no longer matches and the call fails with
/// an argument error, which the caller should treat as "someone else owns this".
pub fn finish_done(
    store: &mut Store,
    cleanup_id: i64,
    claim_token: &str,
    finished_at_ms: i64,
) -> Result<()> {
    let finished = if finished_at_ms > 0 {
        finished_at_ms
    } else {
        now_ms()
    };
    store.with_immediate_transaction(|transaction| {
        let changed = transaction
            .execute(
                "UPDATE artifact_cleanup_queue
                    SET state = 'done',
                        claim_token = NULL,
                        claimed_at_ms = NULL,
                        last_error = NULL
                  WHERE cleanup_id = ?1
                    AND state = 'claimed'
                    AND claim_token = ?2",
                params![cleanup_id, claim_token],
            )
            .map_err(PersistenceError::from)?;
        if changed == 0 {
            return Err(PersistenceError::InvalidArgument(format!(
                "cleanup {cleanup_id} is not claimed by this token"
            )));
        }
        // `finished_at_ms` is accepted for symmetry with the other transitions and
        // to keep call sites explicit about when the work completed; the schema has
        // no finished column, so nothing is written for it.
        let _ = finished;
        Ok(())
    })
}

/// Record a failed attempt and schedule the next one.
///
/// Releases the lease, so a `failed` row is not mistaken for work in progress.
pub fn finish_failed(
    store: &mut Store,
    cleanup_id: i64,
    claim_token: &str,
    error: &str,
    next_attempt_at_ms: i64,
    failed_at_ms: i64,
) -> Result<()> {
    let next = if next_attempt_at_ms > 0 {
        next_attempt_at_ms
    } else {
        now_ms()
    };
    let message = clamp_error(error);
    let _ = failed_at_ms;
    store.with_immediate_transaction(|transaction| {
        let changed = transaction
            .execute(
                "UPDATE artifact_cleanup_queue
                    SET state = 'failed',
                        claim_token = NULL,
                        claimed_at_ms = NULL,
                        last_error = ?3,
                        next_attempt_at_ms = ?4
                  WHERE cleanup_id = ?1
                    AND state = 'claimed'
                    AND claim_token = ?2",
                params![cleanup_id, claim_token, message, next],
            )
            .map_err(PersistenceError::from)?;
        if changed == 0 {
            return Err(PersistenceError::InvalidArgument(format!(
                "cleanup {cleanup_id} is not claimed by this token"
            )));
        }
        Ok(())
    })
}

/// Return every expired claim to the queue.
///
/// This is how a process that died mid-delete recovers: its claim is still marked
/// `claimed`, and once the lease window has passed any process may take it back.
/// Returns how many rows were returned.
pub fn requeue_expired_claim(
    store: &mut Store,
    now_ms_at: i64,
    lease_ms: i64,
) -> Result<usize> {
    if lease_ms <= 0 {
        return Err(PersistenceError::InvalidArgument(
            "lease must be positive".to_owned(),
        ));
    }
    let now = if now_ms_at > 0 { now_ms_at } else { now_ms() };
    let expired_before = now.saturating_sub(lease_ms);

    store.with_immediate_transaction(|transaction| {
        let changed = transaction
            .execute(
                "UPDATE artifact_cleanup_queue
                    SET state = 'pending',
                        claim_token = NULL,
                        claimed_at_ms = NULL,
                        next_attempt_at_ms = ?1
                  WHERE state = 'claimed'
                    AND claimed_at_ms IS NOT NULL
                    AND claimed_at_ms <= ?2",
                params![now, expired_before],
            )
            .map_err(PersistenceError::from)?;
        Ok(changed)
    })
}

/// Every row registered for one subject, oldest first.
pub fn list_for_subject(
    store: &Store,
    subject_kind: &str,
    subject_id: &str,
) -> Result<Vec<CleanupQueueItem>> {
    read_all(
        &store.connection,
        &format!(
            "SELECT {COLUMNS} FROM artifact_cleanup_queue
             WHERE subject_kind = ?1 AND subject_id = ?2
             ORDER BY cleanup_id"
        ),
        params![subject_kind, subject_id],
    )
}

/// Every row currently due for an attempt.
pub fn list_due(store: &Store, now_ms_at: i64) -> Result<Vec<CleanupQueueItem>> {
    let now = if now_ms_at > 0 { now_ms_at } else { now_ms() };
    read_all(
        &store.connection,
        &format!(
            "SELECT {COLUMNS} FROM artifact_cleanup_queue
             WHERE state IN ('pending', 'failed') AND next_attempt_at_ms <= ?1
             ORDER BY next_attempt_at_ms, cleanup_id"
        ),
        params![now],
    )
}

/// Read one row by id.
fn read_by_id(transaction: &Transaction<'_>, cleanup_id: i64) -> Result<Option<CleanupQueueItem>> {
    let mut statement = transaction
        .prepare(&format!(
            "SELECT {COLUMNS} FROM artifact_cleanup_queue WHERE cleanup_id = ?1"
        ))
        .map_err(PersistenceError::from)?;
    let found = statement
        .query_row(params![cleanup_id], read_item)
        .optional()
        .map_err(PersistenceError::from)?;
    match found {
        Some(Ok(item)) => Ok(Some(item)),
        Some(Err(error)) => Err(error),
        None => Ok(None),
    }
}

fn read_all(
    connection: &rusqlite::Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<CleanupQueueItem>> {
    let mut statement = connection.prepare(sql).map_err(PersistenceError::from)?;
    let rows = statement
        .query_map(params, read_item)
        .map_err(PersistenceError::from)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(PersistenceError::from)??);
    }
    Ok(out)
}

/* ------------------------------------------------------------------------- */
/*  P1-8-2: task hard delete                                                  */
/* ------------------------------------------------------------------------- */
//
// Deleting a Task removes rows from seven tables and queues its artifact files
// for cleaning, all in one transaction. What the code below refuses to do is as
// important as what it does:
//
//   * it refuses a Task that is not terminal, because its AgentRun may still be
//     executing;
//   * it refuses a revision mismatch, so two callers cannot both believe they
//     deleted the same row;
//   * and it touches nothing outside the Task: messages and artifacts go only
//     when they can be tied to this Task's own runs.
//
// The agent-slot check itself is not here. It lives in `CoreTaskApi::delete_task`,
// because only that layer can ask the runtime loop whether an attempt still holds
// the run. This module assumes the slot was already proven free -- and the barriers
// below still re-check everything visible in the database, so a caller that
// skipped that step still cannot delete a live Task.

/// What one Task delete removed, and what it queued for later file cleanup.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskDeleteReport {
    pub task_id: String,
    pub deleted_runs: usize,
    pub deleted_results: usize,
    pub deleted_recoveries: usize,
    pub deleted_messages: usize,
    pub deleted_artifacts: usize,
    pub queued_cleanups: usize,
    /// The Task's revision immediately before the delete.
    pub deleted_revision: u64,
}

/// Execute one DeleteTask through the existing idempotency protocol.
///
/// # Why this does not go through `execute_idempotent` / `MutationPlan`
///
/// `MutationPlan` can allocate sequences, bump revisions, upsert rows and append
/// events. It has no delete operation, by design: persistence exposes a
/// constrained, data-only plan so that a command cannot express arbitrary SQL, and
/// a cascade delete is exactly that.
///
/// So this reuses the *protocol* while skipping the plan: the same
/// `command_idempotency` table, the same `payload_fingerprint`, the same three
/// version constants, the same conflict rules, and the same
/// `WriteTransaction::insert_idempotency` helper every other command uses. What it
/// does not reuse is the plan step, which cannot express a delete. A rolled-back
/// cascade therefore leaves no idempotency row; a committed one leaves exactly the
/// response a replay should return.
pub fn execute_delete_task(
    store: &mut Store,
    request: &CommandRequest,
    task_id: &str,
    snapshot: &TaskState,
    request_id: &str,
    expected_revision: u64,
    now_ms: u64,
) -> Result<CommandOutcome> {
    store.ensure_writable()?;
    validate_command_request(request)?;
    let fingerprint = payload_fingerprint(&request.payload);
    let task = task_id.to_owned();

    store.with_write_transaction(|writable| {
        // --- Replay, by the same rules `execute_idempotent` applies ----------
        let existing: Option<DeleteIdempotencyRow> = writable
            .connection()
            .query_row(
                "SELECT command_identity, request_fingerprint, response_json,
                        committed_revision, status, fingerprint_version,
                        canonicalization_version, response_schema_version
                 FROM command_idempotency
                 WHERE scope = ?1 AND idempotency_key = ?2",
                params![request.scope, request.idempotency_key],
                |row| {
                    Ok(DeleteIdempotencyRow {
                        command_identity: row.get(0)?,
                        request_fingerprint: row.get(1)?,
                        response_json: row.get(2)?,
                        committed_revision: row.get(3)?,
                        status: row.get(4)?,
                        fingerprint_version: row.get(5)?,
                        canonicalization_version: row.get(6)?,
                        response_schema_version: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(PersistenceError::from)?;

        if let Some(existing) = existing {
            if existing.fingerprint_version != i64::from(FINGERPRINT_VERSION)
                || existing.canonicalization_version != i64::from(CANONICALIZATION_VERSION)
                || existing.response_schema_version != i64::from(RESPONSE_SCHEMA_VERSION)
            {
                return Err(PersistenceError::IdempotencyVersionMismatch(format!(
                    "stored versions ({}, {}, {}) do not match current versions ({FINGERPRINT_VERSION}, {CANONICALIZATION_VERSION}, {RESPONSE_SCHEMA_VERSION})",
                    existing.fingerprint_version,
                    existing.canonicalization_version,
                    existing.response_schema_version
                )));
            }
            if existing.command_identity != request.command_identity
                || existing.request_fingerprint != fingerprint
                || existing.status != "committed"
            {
                return Err(PersistenceError::IdempotencyConflict {
                    scope: request.scope.clone(),
                    key: request.idempotency_key.clone(),
                });
            }
            return Ok(CommandOutcome {
                response_json: existing.response_json,
                committed_revision: to_u64(existing.committed_revision)?,
                replayed: true,
            });
        }

        // --- First execution: cascade, audit event, cleanup queue ------------
        let cascade_at = i64::try_from(now_ms).map_err(|_| PersistenceError::NumericOverflow)?;
        let deleted = delete_task_cascade(writable, &task, expected_revision, cascade_at)?;

        let response_json = build_delete_response(request, snapshot, deleted.as_ref(), request_id)?;

        let reported_revision = deleted
            .as_ref()
            .map_or_else(|| writable.system_revision(), |report| Ok(report.deleted_revision))?;

        writable.insert_idempotency(&IdempotencyValues {
            scope: &request.scope,
            idempotency_key: &request.idempotency_key,
            command_identity: &request.command_identity,
            request_fingerprint: &fingerprint,
            response_json: &response_json,
            committed_revision: reported_revision,
            created_at_ms: now_ms,
            fingerprint_version: FINGERPRINT_VERSION,
            canonicalization_version: CANONICALIZATION_VERSION,
            response_schema_version: RESPONSE_SCHEMA_VERSION,
        })?;

        Ok(CommandOutcome {
            response_json,
            committed_revision: reported_revision,
            replayed: false,
        })
    })
}

/// Build the JSON persisted for a DeleteTask command.
///
/// The shape must match `DeleteResponseV1` in `task_command`, which is what decodes
/// it on replay and on recovery: the two are one protocol seen from two crates, and
/// the field names here are the contract between them.
fn build_delete_response(
    request: &CommandRequest,
    snapshot: &TaskState,
    report: Option<&TaskDeleteReport>,
    request_id: &str,
) -> Result<String> {
    let report_json = match report {
        Some(report) => serde_json::json!({
            "deleted_runs": report.deleted_runs,
            "deleted_results": report.deleted_results,
            "deleted_recoveries": report.deleted_recoveries,
            "deleted_messages": report.deleted_messages,
            "deleted_artifacts": report.deleted_artifacts,
            "queued_cleanups": report.queued_cleanups,
        }),
        // The Task was already gone, so nothing was removed and nothing queued.
        None => serde_json::json!({
            "deleted_runs": 0,
            "deleted_results": 0,
            "deleted_recoveries": 0,
            "deleted_messages": 0,
            "deleted_artifacts": 0,
            "queued_cleanups": 0,
        }),
    };
    let value = serde_json::json!({
        "schema_version": 1,
        "command": request.command_identity,
        "task_id": snapshot.task_id,
        "status": snapshot.status,
        "revision": report.map_or(snapshot.revision, |r| r.deleted_revision),
        "request_id": request_id,
        "replayed": false,
        "snapshot": {
            "task_id": snapshot.task_id,
            "run_id": snapshot.run_id,
            "agent_id": snapshot.agent_id,
            "title": snapshot.title,
            "description": snapshot.description,
            "status": snapshot.status,
            "provenance_json": snapshot.provenance_json,
            "created_at_ms": snapshot.created_at_ms,
            "updated_at_ms": snapshot.updated_at_ms,
            "revision": snapshot.revision,
        },
        "report": report_json,
    });
    serde_json::to_string(&value)
        .map_err(|error| PersistenceError::InvalidArgument(format!("delete response: {error}")))
}

/// A stored idempotency row, read the same way `execute_idempotent` reads it.
struct DeleteIdempotencyRow {
    command_identity: String,
    request_fingerprint: String,
    response_json: String,
    committed_revision: i64,
    status: String,
    fingerprint_version: i64,
    canonicalization_version: i64,
    response_schema_version: i64,
}

/// Test-only: run the cascade inside a transaction that is then rolled back.
///
/// Exists so a test can observe what a failed delete leaves behind -- nothing --
/// without needing to induce a real SQLite failure.
#[cfg(test)]
pub(super) fn delete_task_cascade_for_test(
    store: &mut Store,
    task_id: &str,
    expected_revision: u64,
    at_ms: i64,
    fail_after: bool,
) -> Result<()> {
    let task = task_id.to_owned();
    store.with_write_transaction(|writable| {
        delete_task_cascade(writable, &task, expected_revision, at_ms)?;
        if fail_after {
            // Returning an error rolls the transaction back.
            return Err(PersistenceError::InvalidArgument(
                "deliberate rollback".to_owned(),
            ));
        }
        Ok(())
    })
}

/// The Task's stored provenance, for the delete event.
///
/// `event_journal.provenance_json` is NOT NULL and non-empty. The honest value for
/// a delete is the provenance the Task itself carried: nothing invented, and it
/// matches what every other event for this aggregate records.
fn provenance_json_for_delete(
    writable: &WriteTransaction<'_>,
    task_id: &str,
) -> Result<String> {
    let stored: Option<String> = writable
        .connection()
        .query_row(
            "SELECT provenance_json FROM task_state WHERE task_id = ?1",
            params![task_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(PersistenceError::from)?;
    Ok(stored.unwrap_or_else(|| "{\"source\":\"host\"}".to_owned()))
}

/// The cascade itself, run inside a caller's write transaction.
///
/// Returns `None` when the Task does not exist, which is what makes a repeated
/// delete land on its own end state instead of failing.
fn delete_task_cascade(
    writable: &mut WriteTransaction<'_>,
    task_id: &str,
    expected_revision: u64,
    at_ms: i64,
) -> Result<Option<TaskDeleteReport>> {
    // --- 1. The Task must exist, be terminal, and be at the stated revision ---
    //
    // The status lives on `task_state`; the revision is authoritative in
    // `aggregate_revisions` (the Task row deliberately carries no revision column,
    // so there is exactly one fence value rather than two that could disagree).
    let existing: Option<String> = writable
        .connection()
        .query_row(
            "SELECT status FROM task_state WHERE task_id = ?1",
            params![task_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(PersistenceError::from)?;

    let Some(status) = existing else {
        return Ok(None);
    };
    let stored_revision: i64 = writable
        .connection()
        .query_row(
            "SELECT revision FROM aggregate_revisions
              WHERE aggregate_type = 'task' AND aggregate_id = ?1",
            params![task_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(PersistenceError::from)?
        .ok_or(PersistenceError::NotInitialized)?;
    // BATCH-3 (R1): a `queued` Task is deletable when it owns no AgentRun that is
    // actually executing. That is the "asked for it, never submitted it" shape:
    // the run row exists but is still `created`, so nothing is in flight and
    // nothing will run unless somebody submits. `running`/`verifying`/`paused`
    // runs keep the Task undeletable -- letting those through would be a delete
    // used to skip cancellation.
    let deletable = match status.as_str() {
        "completed" | "cancelled" | "failed" => true,
        "queued" => {
            // BATCH-3 (R1): `created` is not "executing" -- that run is waiting for
            // a client to submit it, holds no worker slot, and will never start on
            // its own. Everything past `created` is owned by the scheduler or the
            // worker, so the Task stays undeletable.
            let executing: Option<String> = writable
                .connection()
                .query_row(
                    "SELECT agent_run_id FROM agent_runs
                      WHERE task_id = ?1
                        AND status NOT IN ('completed', 'failed', 'cancelled', 'created')
                      LIMIT 1",
                    params![task_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(PersistenceError::from)?;
            executing.is_none()
        }
        _ => false,
    };
    if !deletable {
        return Err(PersistenceError::InvalidArgument(format!(
            "task {task_id} is not terminal (status={status})"
        )));
    }
    let actual_revision =
        u64::try_from(stored_revision).map_err(|_| PersistenceError::NumericOverflow)?;
    if actual_revision != expected_revision {
        return Err(PersistenceError::InvalidArgument(format!(
            "task {task_id} revision mismatch: expected {expected_revision}, actual {actual_revision}"
        )));
    }

    // --- 2. This Task's runs ------------------------------------------------
    let run_ids: Vec<String> = {
        let mut statement = writable
            .connection()
            .prepare("SELECT agent_run_id FROM agent_runs WHERE task_id = ?1")
            .map_err(PersistenceError::from)?;
        let rows = statement
            .query_map(params![task_id], |row| row.get::<_, String>(0))
            .map_err(PersistenceError::from)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(PersistenceError::from)?);
        }
        out
    };

    let mut report = TaskDeleteReport {
        task_id: task_id.to_owned(),
        deleted_runs: 0,
        deleted_results: 0,
        deleted_recoveries: 0,
        deleted_messages: 0,
        deleted_artifacts: 0,
        queued_cleanups: 0,
        deleted_revision: actual_revision,
    };

    // --- 3. Queue this Task's artifact files, in this same transaction ------
    //
    // Registered before the rows go, so a rollback takes the registrations with it
    // and a commit guarantees the files are cleaned even if this process dies
    // before the worker runs.
    let storage_keys: Vec<String> = {
        let mut statement = writable
            .connection()
            .prepare(
                "SELECT storage_key FROM artifacts
                  WHERE agent_run_id IN (SELECT agent_run_id FROM agent_runs WHERE task_id = ?1)",
            )
            .map_err(PersistenceError::from)?;
        let rows = statement
            .query_map(params![task_id], |row| row.get::<_, String>(0))
            .map_err(PersistenceError::from)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(PersistenceError::from)?);
        }
        out
    };
    for storage_key in &storage_keys {
        enqueue_in_transaction(
            writable.transaction_ref(),
            storage_key,
            CleanupSubject {
                kind: "task",
                id: task_id,
            },
            at_ms,
        )?;
        report.queued_cleanups += 1;
    }

    // --- 4. Delete in dependency order --------------------------------------
    //
    // `agent_run_recovery.agent_run_id` and `agent_runs.task_id` are both
    // ON DELETE RESTRICT, so children go before parents. The other tables have no
    // foreign keys but name the run, so they are scoped by the run ids collected
    // above -- never by a broader predicate.
    for run_id in &run_ids {
        report.deleted_recoveries += writable.execute_raw(
            "DELETE FROM agent_run_recovery WHERE agent_run_id = ?1",
            params![run_id],
        )?;
        report.deleted_results += writable.execute_raw(
            "DELETE FROM agent_results WHERE agent_run_id = ?1",
            params![run_id],
        )?;
        // Only the answer message a run produced. A user message in the same
        // conversation is not exclusively this Task's and is left alone.
        report.deleted_messages += writable.execute_raw(
            "DELETE FROM messages WHERE agent_run_id = ?1",
            params![run_id],
        )?;
        report.deleted_artifacts += writable.execute_raw(
            "DELETE FROM artifacts WHERE agent_run_id = ?1",
            params![run_id],
        )?;
    }
    report.deleted_runs = writable.execute_raw(
        "DELETE FROM agent_runs WHERE task_id = ?1",
        params![task_id],
    )?;

    for run_id in &run_ids {
        writable.execute_raw(
            "DELETE FROM aggregate_revisions WHERE aggregate_type = 'agent_run' AND aggregate_id = ?1",
            params![run_id],
        )?;
        writable.execute_raw(
            "DELETE FROM aggregate_sequences WHERE aggregate_type = 'agent_run' AND aggregate_id = ?1",
            params![run_id],
        )?;
    }

    // --- 5. Audit event, then the row ---------------------------------------
    //
    // The Task's revision advances by one and the deletion is journalled, so the
    // journal ends on a revision that was actually written. `event_journal` has no
    // foreign key to `task_state`, so the event outlives the row and stays the
    // audit trail for the delete.
    let deleted_event_revision = actual_revision + 1;
    writable.execute_raw(
        "UPDATE aggregate_revisions
            SET revision = ?2
          WHERE aggregate_type = 'task' AND aggregate_id = ?1",
        params![task_id, to_i64(deleted_event_revision)?],
    )?;

    let payload = serde_json::json!({
        "task_id": task_id,
        "deleted_revision": actual_revision,
        "deleted_runs": report.deleted_runs,
        "deleted_results": report.deleted_results,
        "deleted_messages": report.deleted_messages,
        "deleted_artifacts": report.deleted_artifacts,
        "queued_cleanups": report.queued_cleanups,
    })
    .to_string();

    // The event goes through `MutationPlan::append_event`, which is the only place
    // that knows how sequences are allocated: it reads
    // `global_sequence.next_global_sequence` and the aggregate's `next_sequence`,
    // advances both, and derives `event_id` from the global value.
    //
    // Computing them locally from `MAX(...)` -- which this used to do -- is not
    // equivalent. A `MutationPlan` reserves a global sequence *before* its event is
    // inserted, so `MAX` lags behind the counter; a delete running after such a
    // command would mint a number that was already taken, and the *next* insert
    // would fail with a uniqueness violation. That is the P1-8-3-2 defect, and this
    // is the same defect in the Task path.
    //
    // Because `append_event` already advances `aggregate_sequences`, the local
    // `next_sequence + 1` that used to follow this insert is gone: keeping both
    // would advance the aggregate twice for one event.
    let now_u64 =
        u64::try_from(at_ms).map_err(|_| PersistenceError::NumericOverflow)?;
    let plan = MutationPlan::new().append_event(EventDraft::new(
        "task",
        task_id,
        "task.deleted",
        crate::core_loop::task_command::TASK_EVENT_SCHEMA_VERSION,
        payload,
        provenance_json_for_delete(writable, task_id)?,
        now_u64,
    ));
    writable.execute_plan_internal(&plan)?;

    writable.execute_raw("DELETE FROM task_state WHERE task_id = ?1", params![task_id])?;

    Ok(Some(report))
}
