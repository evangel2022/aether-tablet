//! Persistence error types.

use std::fmt;

/// Errors that can occur while opening, configuring, migrating or using the
/// persistence layer.
#[derive(Debug)]
pub enum PersistenceError {
    /// A SQLite-level failure.
    Sqlite(rusqlite::Error),
    /// Configuration or validation failure.
    InvalidConfiguration(String),
    /// The on-disk schema is newer than this build supports.
    UnsupportedSchemaVersion { found: u32, supported: u32 },
    /// A migration failed and its transaction was rolled back.
    MigrationFailed { version: u32, message: String },
    /// SQLite integrity or quick check did not return `ok`.
    IntegrityCheckFailed(String),
    /// The database schema does not match the declared schema version.
    SchemaMismatch(String),
    /// The same idempotency key was reused with a different command/payload.
    IdempotencyConflict { scope: String, key: String },
    /// A stored idempotency record uses an incompatible format version.
    IdempotencyVersionMismatch(String),
    /// Optimistic concurrency check for the global system revision failed.
    StaleRevision { expected: u64, actual: u64 },
    /// Optimistic concurrency check for an aggregate revision failed.
    StaleAggregateRevision {
        aggregate_type: String,
        aggregate_id: String,
        expected: u64,
        actual: u64,
    },
    /// The system has not been initialized yet.
    NotInitialized,
    /// The system was already initialized with different immutable values.
    AlreadyInitialized,
    /// The database carries business data but no durable identity record, so a
    /// caller-supplied `system_id` cannot be proven to be the historical one.
    ///
    /// P0-4C-B2-A6-P1-R2: this state is never auto-repaired. Binding the caller's
    /// identity here would silently attribute existing data to a system that may
    /// not own it, so initialization fails closed instead.
    IdentityUnbound(String),
    /// A backup failed or could not be verified.
    BackupFailed(String),
    /// The SQLite COMMIT result could not be established. The Store is
    /// quarantined and must not be used for further business writes.
    CommitOutcomeUnknown(String),
    /// The Store has been quarantined after an uncertain commit/connection
    /// outcome.
    Quarantined,
    /// Core-level quarantine blocks this Store operation.
    CoreQuarantined,
    /// Core shutdown is irreversible; new Stores/business operations are denied.
    CoreShuttingDown,
    /// Another live process holds the exclusive writer lock.
    WriterLockHeld,
    /// The writer lock could not be acquired for a non-ownership reason.
    WriterLockUnavailable(String),
    /// The persistent Core Epoch row is missing.
    CoreEpochMissing,
    /// The persistent Core Epoch cannot be decoded or is structurally invalid.
    CoreEpochMalformed(String),
    /// Incrementing the persistent Core Epoch would overflow.
    CoreEpochOverflow,
    /// The persisted epoch is not bound to the initialized system identity.
    CoreEpochSystemMismatch,
    /// A write transaction observed a persisted epoch different from its Store.
    StaleWriter {
        store_epoch: u64,
        persisted_epoch: u64,
    },
    /// A database marked as test-only was presented to a production Store API.
    TestDatabaseRejected,
    /// The outbox lease owner/generation did not match the current lease.
    OutboxLeaseFenced,
    /// The outbox row does not exist or is not in the expected state.
    OutboxNotClaimable,
    /// The requested operation had invalid arguments.
    InvalidArgument(String),
    /// A sequence or revision exceeded the representable range.
    NumericOverflow,
}

impl fmt::Display for PersistenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(formatter, "SQLite error: {error}"),
            Self::InvalidConfiguration(message) => {
                write!(formatter, "invalid SQLite configuration: {message}")
            }
            Self::UnsupportedSchemaVersion { found, supported } => write!(
                formatter,
                "unsupported schema version {found}; this build supports up to {supported}"
            ),
            Self::MigrationFailed { version, message } => {
                write!(formatter, "migration {version} failed: {message}")
            }
            Self::IntegrityCheckFailed(message) => {
                write!(formatter, "SQLite integrity check failed: {message}")
            }
            Self::SchemaMismatch(message) => {
                write!(formatter, "SQLite schema mismatch: {message}")
            }
            Self::IdempotencyConflict { scope, key } => write!(
                formatter,
                "idempotency conflict for scope {scope:?}, key {key:?}"
            ),
            Self::IdempotencyVersionMismatch(message) => {
                write!(formatter, "idempotency format version mismatch: {message}")
            }
            Self::StaleRevision { expected, actual } => write!(
                formatter,
                "stale system revision: expected {expected}, actual {actual}"
            ),
            Self::StaleAggregateRevision {
                aggregate_type,
                aggregate_id,
                expected,
                actual,
            } => write!(
                formatter,
                "stale aggregate revision for {aggregate_type:?}/{aggregate_id:?}: expected {expected}, actual {actual}"
            ),
            Self::NotInitialized => write!(formatter, "persistence system is not initialized"),
            Self::AlreadyInitialized => {
                write!(formatter, "persistence system is already initialized")
            }
            Self::IdentityUnbound(reason) => write!(
                formatter,
                "persistence system identity cannot be established: {reason}"
            ),
            Self::BackupFailed(message) => write!(formatter, "backup failed: {message}"),
            Self::CommitOutcomeUnknown(message) => {
                write!(formatter, "commit outcome is unknown: {message}")
            }
            Self::Quarantined => write!(formatter, "persistence store is quarantined"),
            Self::CoreQuarantined => write!(formatter, "Core is quarantined"),
            Self::CoreShuttingDown => write!(formatter, "Core is shutting down"),
            Self::WriterLockHeld => {
                write!(formatter, "exclusive writer lock is held by another process")
            }
            Self::WriterLockUnavailable(message) => {
                write!(formatter, "exclusive writer lock unavailable: {message}")
            }
            Self::CoreEpochMissing => write!(formatter, "persistent Core Epoch is missing"),
            Self::CoreEpochMalformed(message) => {
                write!(formatter, "persistent Core Epoch is malformed: {message}")
            }
            Self::CoreEpochOverflow => write!(formatter, "Core Epoch overflow"),
            Self::CoreEpochSystemMismatch => {
                write!(formatter, "Core Epoch is not bound to the initialized system")
            }
            Self::StaleWriter {
                store_epoch,
                persisted_epoch,
            } => write!(
                formatter,
                "stale writer epoch: store={store_epoch}, persisted={persisted_epoch}"
            ),
            Self::TestDatabaseRejected => {
                write!(formatter, "test-only database marker rejected by production Store")
            }
            Self::OutboxLeaseFenced => {
                write!(formatter, "outbox lease was fenced by a newer generation")
            }
            Self::OutboxNotClaimable => write!(formatter, "outbox row is not claimable"),
            Self::InvalidArgument(message) => write!(formatter, "invalid argument: {message}"),
            Self::NumericOverflow => write!(formatter, "persistence numeric value overflowed"),
        }
    }
}

impl std::error::Error for PersistenceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for PersistenceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// Persistence result alias.
pub type Result<T> = std::result::Result<T, PersistenceError>;
