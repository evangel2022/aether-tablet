//! CP2-B1 application runtime owner, and the Execution public facade.
//!
//! This module is one of the only two sanctioned windows onto the private
//! `core_loop` module tree (the other is `host_api`). It re-exports the opaque
//! owner type so external crates can name the value returned by
//! [`crate::persistent_core::start_application_runtime`] without reaching any
//! internal Core Loop module.
//!
//! # P1-1C-FIX-R1: the Execution public facade
//!
//! The execution *contract* — the [`Executor`] trait a caller implements plus
//! the request/outcome/step types it exchanges with the Core — is re-exported
//! here rather than from `core_loop` directly. `lib.rs` then re-exports these
//! seven names from this facade, so the crate root never has to name
//! `core_loop` at all and `core_loop` stays a private module.
//!
//! Exactly seven items cross this boundary. Nothing here carries database
//! capability: an executor is only *invoked*, and its result is committed by the
//! Runtime through `Store::commit_execution_result_with_steps`. Deliberately
//! **not** re-exported: `RuntimeLoop`, `Store`, the SQLite connection, the
//! Outbox mutation API, `RecoveryCoordinator`, `RecoveryEvidenceCollector`, and
//! the read/write transaction types.

pub use crate::core_loop::execution::{
    ExecutionError, ExecutionOutcome, ExecutionRecord, ExecutionRequest, ExecutionStepRecord,
    ExecutionStepStatus, Executor,
};
pub use crate::core_loop::runtime_owner::CoreRuntime;
pub use crate::core_loop::runtime_owner::{RuntimeReportView, ShutdownRejected};

impl CoreRuntime {
    /// Internal bridge from the private runtime loop to the public owner.
    pub(crate) fn from_loop(loop_: crate::core_loop::RuntimeLoop) -> Self {
        <CoreRuntime>::new_owned(loop_)
    }
}
