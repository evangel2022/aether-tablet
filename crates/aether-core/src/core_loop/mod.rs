//! Core Loop-owned module tree.
//!
//! Persistence is intentionally private to this module tree. The crate exposes
//! no `Store`, `WriteTransaction` or persistence write API. Future Core Loop
//! implementation code lives here and is the only code allowed to call the
//! private persistence commit primitives.

pub mod execution;
mod persistence;
pub mod recovery_evidence;
mod runtime_loop;
pub(crate) mod runtime_owner;
mod task_command;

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
