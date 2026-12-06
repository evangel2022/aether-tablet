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
pub(crate) mod conversation;
pub(crate) mod conversation_command;
/// P1-2E-B2-2: explicit codec for persisted execution results.
pub(crate) mod agent_result_codec;
/// P1-2E-B2-3: startup recovery for unsettled AgentRuns.
pub(crate) mod agent_run_recovery;

#[cfg(test)]
mod agent_run_recovery_tests;
/// P1-2B: the deterministic agent execution loop (not a language model).
pub mod agent_executor;
/// P1-5: the artifact storage contract (trait only; no I/O).
pub mod artifact_store;
/// P1-8-5-1-B1: the artifact cleanup worker.
///
/// Moved off the runtime loop thread because `ArtifactStore::remove` is a
/// blocking system call. Declared here (rather than with `#[path]` from
/// `runtime_loop`, as its older `execution_worker` sibling is) so the module is a
/// normal member of this tree; nothing outside the crate can name it.
pub(crate) mod cleanup_worker;

pub mod execution;
// P1-3A-3-B1: the deterministic delivery provider used by isolated verification.
pub mod deterministic_delivery;
pub(crate) mod persistence;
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
pub(crate) use runtime_loop::provenance_from_stored_result;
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
#[cfg(test)]
mod p13a3b6_injection_tests;

/// P1-5: submit one conversation command through the runtime's own channel.
///
/// Exposed as a function rather than by re-exporting `RuntimeCommand`, so the
/// loop's command enum stays private to this module tree while the application
/// API keeps a single, narrow way in.
pub(crate) fn submit_conversation(
    handle: &RuntimeHandle,
    command: conversation_command::ConversationCommand,
    timeout: std::time::Duration,
) -> Result<
    conversation_command::ConversationCommandSuccess,
    conversation_command::ConversationCommandError,
> {
    let (sender, receiver) = std::sync::mpsc::channel();
    handle
        .submit(runtime_loop::RuntimeCommand::Conversation {
            command: Box::new(command),
            response: sender,
        })
        .map_err(|rejection| {
            conversation_command::ConversationCommandError::Persistence(format!(
                "runtime refused the command: {rejection:?}"
            ))
        })?;
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(_) => Err(conversation_command::ConversationCommandError::Persistence(
            "conversation command timed out".to_owned(),
        )),
    }
}
