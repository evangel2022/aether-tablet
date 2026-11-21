//! Persistent Core Epoch value and its process-bound observation.

/// Monotonic persistent Core Epoch bound to a writable Store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CoreEpoch(u64);

impl CoreEpoch {
    pub(crate) fn from_persisted(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub(crate) fn value(self) -> u64 {
        self.0
    }

    pub(crate) fn checked_next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}
