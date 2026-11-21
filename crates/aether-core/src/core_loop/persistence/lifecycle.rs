//! B2 Store lifecycle and transaction-observation types.
//!
//! These types are in-memory only. They classify process-local observations and
//! do not constitute durable recovery evidence, a commit proof for a dead
//! process, or an execution authorization.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic process-local generation for a `Store` connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ConnectionGeneration(u64);

static NEXT_CONNECTION_GENERATION: AtomicU64 = AtomicU64::new(1);

impl ConnectionGeneration {
    pub(crate) fn next() -> Self {
        Self(NEXT_CONNECTION_GENERATION.fetch_add(1, Ordering::Relaxed))
    }

    #[must_use]
    pub(crate) fn value(self) -> u64 {
        self.0
    }
}

/// Memory-only Store lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreLifecycle {
    Opening,
    Open,
    Quarantined,
    Closing,
    Closed,
    CloseFailed,
}

impl StoreLifecycle {
    #[must_use]
    pub(crate) fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Opening, Self::Open | Self::Closed)
                | (Self::Open, Self::Quarantined | Self::Closing)
                | (Self::Quarantined, Self::Closing)
                | (Self::Closing, Self::Closed | Self::CloseFailed)
                | (Self::CloseFailed, Self::Closing)
        )
    }

    #[must_use]
    pub(crate) fn permits_business_io(self) -> bool {
        matches!(self, Self::Open)
    }

    #[must_use]
    pub(crate) fn is_quarantined(self) -> bool {
        matches!(self, Self::Quarantined)
    }
}

/// Memory-only transaction phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransactionState {
    Idle,
    Active,
    CommitRequested,
    Finalized,
    TerminationUnknown,
}

impl TransactionState {
    #[must_use]
    pub(crate) fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Idle, Self::Active | Self::Idle)
                | (Self::Active, Self::CommitRequested | Self::Finalized)
                | (
                    Self::CommitRequested,
                    Self::Finalized | Self::TerminationUnknown
                )
        )
    }
}

/// Transaction-scoped Commit observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
    NotStarted,
    DefinitelyNotCommitted,
    Committed,
    OutcomeUnknown,
}

/// Snapshot of the transaction phase at close time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservedTxnState {
    Idle,
    Active,
    CommitRequested,
    Finalized,
    Unknown,
}

impl From<TransactionState> for ObservedTxnState {
    fn from(state: TransactionState) -> Self {
        match state {
            TransactionState::Idle => Self::Idle,
            TransactionState::Active => Self::Active,
            TransactionState::CommitRequested => Self::CommitRequested,
            TransactionState::Finalized => Self::Finalized,
            TransactionState::TerminationUnknown => Self::Unknown,
        }
    }
}

/// Successful explicit-close receipt. This is in-process normal-close evidence
/// only; it is not cross-process termination proof and grants no recovery or
/// execution authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloseReceipt {
    pub(crate) generation: ConnectionGeneration,
    pub(crate) transaction_state: ObservedTxnState,
    pub(crate) commit_outcome: CommitOutcome,
    pub(crate) closed_at_ms: u64,
}

/// Failure returned by explicit close. The Store is returned alongside this
/// value so the caller can inspect, quarantine, or retry without losing the
/// connection or an established CommitOutcome.
#[derive(Debug)]
pub(crate) enum CloseFailure {
    ActiveTransaction,
    TransactionTerminationUnknown,
    Sqlite(rusqlite::Error),
    #[cfg(test)]
    Simulated,
}

impl fmt::Display for CloseFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActiveTransaction => formatter.write_str("store has an active transaction"),
            Self::TransactionTerminationUnknown => {
                formatter.write_str("store transaction termination is unknown")
            }
            Self::Sqlite(error) => write!(formatter, "sqlite close failed: {error}"),
            #[cfg(test)]
            Self::Simulated => formatter.write_str("simulated close failure"),
        }
    }
}
