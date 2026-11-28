//! Core Loop-owned module tree.
//!
//! Persistence is intentionally private to this module tree. The crate exposes
//! no `Store`, `WriteTransaction` or persistence write API. Future Core Loop
//! implementation code lives here and is the only code allowed to call the
//! private persistence commit primitives.

/// P1-2A: AgentRun lifecycle commands, revision fencing and the deterministic
/// runtime slice.
///
/// Declared here because Rust's module tree requires the parent to name a child
/// module; `persistence/mod.rs` is outside this task's authorized file set, so
/// the AgentRun storage primitives live in `persistence::sqlite` and this module
/// is their only caller.
pub(crate) mod agent_run;
/// P1-2E-B2-2: explicit codec for persisted execution results.
pub(crate) mod agent_result_codec;
/// P1-2E-B2-3: startup recovery for unsettled AgentRuns.
pub(crate) mod agent_run_recovery;

#[cfg(test)]
mod agent_run_recovery_tests;
/// P1-2B: the deterministic agent execution loop (not a language model).
pub mod agent_executor;
pub mod execution;
// P1-3A-3-B1: the deterministic delivery provider used by isolated verification.
pub mod deterministic_delivery;
mod persistence;
pub(crate) mod recovery_coordinator;
pub mod recovery_diagnostics;
pub mod recovery_evidence;
mod runtime_loop;
pub(crate) mod runtime_owner;
mod task_command;

/// P1-1B-R: test-only Outbox fixture helpers.
///
/// Declared here rather than inside `persistence` because `persistence/mod.rs`
/// is outside this task's authorized file set. Compiled only under `cfg(test)`.
#[cfg(test)]
pub(crate) mod outbox_test_helpers;

pub(crate) use persistence::process_owner::ProcessWriterOwner;
pub(crate) use persistence::{
    CoreEpoch, EventRecord, PersistedSystemIdentity, PersistenceError, Store, TaskEventPage,
    TaskPage, TaskPageQuery, TaskQueryItem, TaskState, TaskStatusFilter, TransactionState,
};

pub(crate) use runtime_loop::{
    CommandId, QuerySubmitOutcome, RuntimeRejection, RuntimeState, TaskSubmitOutcome,
};
pub(crate) use runtime_loop::{RuntimeHandle, RuntimeLoop};
pub(crate) use task_command::{
    CommandOrigin, TaskCommand, TaskCommandError, TaskCommandProcessor, TaskCommandSuccess,
};

#[cfg(test)]
mod b0_barrier_gap_tests;

#[cfg(test)]
mod recovery_diagnostics_tests;

#[cfg(test)]
mod recovery_evidence_tests;

#[cfg(test)]
mod recovery_admission_tests;

#[cfg(test)]
mod runtime_loop_tests;

#[cfg(test)]
mod p223_shutdown_tests;

#[cfg(test)]
mod task_command_tests;

#[cfg(test)]
mod task_completion_tests;

#[cfg(test)]
mod task_commit_unknown_tests;

#[cfg(test)]
mod p23r11_tests;

#[cfg(test)]
mod p23r12_tests;

#[cfg(test)]
mod p24_query_tests;

#[cfg(test)]
mod p24r1_snapshot_tests;

#[cfg(test)]
mod p251_intent_tests;

#[cfg(test)]
mod cp2b1_event_tests;

#[cfg(test)]
mod p252_execution_tests;

#[cfg(test)]
mod p06_execution_runtime_tests;

#[cfg(test)]
mod p065_admission_tests;

#[cfg(test)]
mod p072_scheduler_tests;

#[cfg(test)]
mod p11b_recovery_tests;

// P2.1-A0 is test-only. No production command entry is compiled.
#[cfg(test)]
mod a0;

#[cfg(test)]
mod boundary_tests {
    #[test]
    fn core_loop_module_can_see_private_persistence_types() {
        let _ = std::mem::size_of::<super::persistence::Store>();
    }
}

#[cfg(test)]
mod p13a3b1_runtime_tests;
