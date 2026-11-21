//! Core-level process state: quarantine and irreversible shutdown (B4c).
//!
//! This is intentionally independent from SQLite close evidence. A quarantined
//! Core rejects business access and Store creation for the rest of the process
//! lifetime. This module is state-only; it does not open persistence.

use std::fmt;
use std::sync::Mutex;

/// Irreversible Core lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreLifecycle {
    Running,
    Quarantined,
    ShuttingDown,
}

/// Why a Core-level operation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreGateError {
    Quarantined,
    ShuttingDown,
}

impl fmt::Display for CoreGateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quarantined => formatter.write_str("core is quarantined"),
            Self::ShuttingDown => formatter.write_str("core is shutting down"),
        }
    }
}

impl std::error::Error for CoreGateError {}

#[derive(Debug)]
struct GateState {
    lifecycle: CoreLifecycle,
    quarantine_reason: Option<String>,
}

/// Process-local, irreversible Core gate.
#[derive(Debug)]
pub struct CoreQuarantineGate {
    state: Mutex<GateState>,
}

impl CoreQuarantineGate {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                lifecycle: CoreLifecycle::Running,
                quarantine_reason: None,
            }),
        }
    }

    #[must_use]
    pub fn lifecycle(&self) -> CoreLifecycle {
        self.state.lock().expect("core gate poisoned").lifecycle
    }

    #[must_use]
    pub fn quarantine_reason(&self) -> Option<String> {
        self.state
            .lock()
            .expect("core gate poisoned")
            .quarantine_reason
            .clone()
    }

    /// Enter quarantine. Idempotent while already quarantined; never downgrades
    /// `SHUTTING_DOWN`.
    pub fn quarantine(&self, reason: impl Into<String>) -> CoreLifecycle {
        let mut state = self.state.lock().expect("core gate poisoned");
        if state.lifecycle == CoreLifecycle::Running {
            state.lifecycle = CoreLifecycle::Quarantined;
            state.quarantine_reason = Some(reason.into());
        }
        state.lifecycle
    }

    /// Enter irreversible shutdown. Quarantine reason is retained for
    /// diagnostics; state becomes `SHUTTING_DOWN`.
    pub fn begin_shutdown(&self) -> CoreLifecycle {
        let mut state = self.state.lock().expect("core gate poisoned");
        state.lifecycle = CoreLifecycle::ShuttingDown;
        state.lifecycle
    }

    /// Business reads/writes, Store creation and Dispatch require this.
    pub fn check_business(&self) -> Result<(), CoreGateError> {
        match self.lifecycle() {
            CoreLifecycle::Running => Ok(()),
            CoreLifecycle::Quarantined => Err(CoreGateError::Quarantined),
            CoreLifecycle::ShuttingDown => Err(CoreGateError::ShuttingDown),
        }
    }

    /// Store creation is forbidden after quarantine or shutdown.
    pub fn check_store_open(&self) -> Result<(), CoreGateError> {
        self.check_business()
    }

    /// Dispatch admission is forbidden after quarantine or shutdown.
    pub fn check_dispatch(&self) -> Result<(), CoreGateError> {
        self.check_business()
    }
}

impl Default for CoreQuarantineGate {
    fn default() -> Self {
        Self::new()
    }
}
