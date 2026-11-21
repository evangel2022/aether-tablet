//! Minimal B4c startup admission state machine.
//!
//! This is an enforcement point, not a recovery algorithm. It ensures that
//! business readiness cannot be reached before lock/cache/epoch/identity/
//! recovery-barrier admission in order. The full recovery implementation is
//! outside B4c.

use std::fmt;
use std::sync::Mutex;

/// Ordered startup stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StartupStage {
    WriterLock,
    PrivateCache,
    CoreEpoch,
    IdentitySchemaIntegrity,
    RecoveryBarrier,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupFenceError {
    OutOfOrder {
        expected: StartupStage,
        actual: StartupStage,
    },
    Failed,
}

impl fmt::Display for StartupFenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfOrder { expected, actual } => {
                write!(
                    formatter,
                    "startup stage {actual:?} cannot follow {expected:?}"
                )
            }
            Self::Failed => formatter.write_str("startup admission has failed"),
        }
    }
}

impl std::error::Error for StartupFenceError {}

#[derive(Debug)]
enum State {
    InProgress(StartupStage),
    Failed(String),
}

/// Ordered startup admission fence.
#[derive(Debug)]
pub struct StartupFence {
    state: Mutex<State>,
}

impl StartupFence {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::InProgress(StartupStage::WriterLock)),
        }
    }

    #[must_use]
    pub fn stage(&self) -> Option<StartupStage> {
        match &*self.state.lock().expect("startup fence poisoned") {
            State::InProgress(stage) => Some(*stage),
            State::Failed(_) => None,
        }
    }

    #[must_use]
    pub fn failure(&self) -> Option<String> {
        match &*self.state.lock().expect("startup fence poisoned") {
            State::Failed(reason) => Some(reason.clone()),
            State::InProgress(_) => None,
        }
    }

    #[must_use]
    pub fn is_business_ready(&self) -> bool {
        matches!(
            &*self.state.lock().expect("startup fence poisoned"),
            State::InProgress(StartupStage::Running)
        )
    }

    /// Advance to the exact next stage. Skipping or repeating is rejected.
    pub fn advance_to(&self, next: StartupStage) -> Result<(), StartupFenceError> {
        let mut state = self.state.lock().expect("startup fence poisoned");
        match &*state {
            State::Failed(_) => Err(StartupFenceError::Failed),
            State::InProgress(current) => {
                let expected = match current {
                    StartupStage::WriterLock => StartupStage::PrivateCache,
                    StartupStage::PrivateCache => StartupStage::CoreEpoch,
                    StartupStage::CoreEpoch => StartupStage::IdentitySchemaIntegrity,
                    StartupStage::IdentitySchemaIntegrity => StartupStage::RecoveryBarrier,
                    StartupStage::RecoveryBarrier => StartupStage::Running,
                    StartupStage::Running => {
                        return Err(StartupFenceError::OutOfOrder {
                            expected: StartupStage::Running,
                            actual: next,
                        });
                    }
                };
                if next != expected {
                    return Err(StartupFenceError::OutOfOrder {
                        expected,
                        actual: next,
                    });
                }
                *state = State::InProgress(next);
                Ok(())
            }
        }
    }

    /// Any startup prerequisite failure is terminal for this admission.
    pub fn fail(&self, reason: impl Into<String>) {
        *self.state.lock().expect("startup fence poisoned") = State::Failed(reason.into());
    }
}

impl Default for StartupFence {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b4c_t08_recovery_barrier_required_before_running() {
        let fence = StartupFence::new();
        fence.advance_to(StartupStage::PrivateCache).expect("cache");
        fence.advance_to(StartupStage::CoreEpoch).expect("epoch");
        fence
            .advance_to(StartupStage::IdentitySchemaIntegrity)
            .expect("identity");
        assert!(!fence.is_business_ready());
        assert!(fence.advance_to(StartupStage::Running).is_err());
        fence
            .advance_to(StartupStage::RecoveryBarrier)
            .expect("barrier");
        assert!(!fence.is_business_ready());
        fence.advance_to(StartupStage::Running).expect("running");
        assert!(fence.is_business_ready());
    }

    #[test]
    fn b4c_t09_startup_failure_is_fail_closed() {
        let fence = StartupFence::new();
        fence.advance_to(StartupStage::PrivateCache).expect("cache");
        fence.fail("identity mismatch");
        assert!(!fence.is_business_ready());
        assert_eq!(fence.stage(), None);
        assert_eq!(fence.failure().as_deref(), Some("identity mismatch"));
        assert!(fence.advance_to(StartupStage::CoreEpoch).is_err());
    }

    #[test]
    fn b4c_t09_startup_skips_are_rejected() {
        let fence = StartupFence::new();
        assert!(fence.advance_to(StartupStage::CoreEpoch).is_err());
        assert!(!fence.is_business_ready());
    }
}
