//! SQLite persistence foundation, private to the Core Loop module tree.
//!
//! This module owns connection configuration, embedded migrations, transaction
//! primitives, sequence/revision allocation, idempotency records and consistent
//! backup/restore. It intentionally does not expose arbitrary SQL execution or
//! implement the Core Loop, Event Journal or Outbox.
//!
//! Persistence is not a public `aether_core` API. The module path is private to
//! `core_loop`; only the Core Loop module tree can reach these items.
//!
//! P1.3.4 intentionally has no production consumer yet. The primitives are
//! exercised by private unit tests and will be consumed by the future Core Loop
//! implementation; dead-code allowances keep the private foundation buildable
//! without exposing a fake production entry point.

#![allow(dead_code)]

pub(crate) mod conversation_store;
pub(super) mod core_epoch;
pub(super) mod error;
pub(super) mod hashing;
pub(super) mod execution_result;
pub(super) mod lifecycle;
mod local_identity;
mod migrations;
pub(super) mod process_owner;
mod query;
pub(super) mod schema;
pub(super) mod sqlite;
mod task_events;

#[allow(unused_imports)]
pub(crate) use core_epoch::CoreEpoch;
#[allow(unused_imports)]
pub(crate) use error::{PersistenceError, Result};
#[allow(unused_imports)]
pub(crate) use execution_result::{
    commit_execution_result, ExecutionCommit, ExecutionResultIdentity, ExecutionResultOutcome,
    ExecutionResultRejection, TASK_EXECUTION_COMPLETED_EVENT, TASK_EXECUTION_STEP_EVENT,
};
#[allow(unused_imports)]
pub(crate) use lifecycle::{
    CloseFailure, CloseReceipt, CommitOutcome, ConnectionGeneration, ObservedTxnState,
    StoreLifecycle, TransactionState,
};
#[allow(unused_imports)]
pub(super) use migrations::{migrate, schema_version};
#[allow(unused_imports)]
pub(crate) use query::{decode_cursor, effective_page_size, encode_cursor, MAX_TASK_PAGE_SIZE};
#[allow(unused_imports)]
pub(crate) use schema::{
    payload_fingerprint, AgentResultDraft, AgentResultRecord, AppendedEvent, BackupReport,
    CommandOutcome, CommandRequest, ConfigurationReport, EventDraft, EventRecord,
    IdempotencyRecord, IdempotentCommand,
    MigrationReport, Mutation, MutationOutcome, MutationPlan, OutboxRecord, SequenceAllocation,
    TaskEventPage, TaskPage, TaskPageQuery, TaskQueryItem, TaskState, TaskStateDraft,
    TaskStatusFilter, CANONICALIZATION_VERSION, CURRENT_SCHEMA_VERSION, DEFAULT_BUSY_TIMEOUT_MS,
    FINGERPRINT_VERSION, MAX_EVENT_PAYLOAD_BYTES, RESPONSE_SCHEMA_VERSION,
    TEST_DATABASE_APPLICATION_ID,
};
#[allow(unused_imports)]
// AETHER-LOCAL-IDENTITY: these are the one part of persistence the Host is
// meant to reach (it authenticates the local user over HTTP). Everything else
// in this module stays crate-internal; `lib.rs` re-exports only this list.
pub use local_identity::{
    LocalIdentityError, LocalIdentityState, LocalUserCredential, LocalUserProfile,
    AVATAR_TONES,
};
pub(crate) use sqlite::{PersistedSystemIdentity, Store, WriteTransaction};
#[allow(unused_imports)]
pub(crate) use task_events::MAX_TASK_EVENT_PAGE_SIZE;

#[cfg(test)]
mod b2_lifecycle_tests;
#[cfg(test)]
mod b31_cancel_recovery_tests;

#[cfg(test)]
mod backup_verification_tests;

#[cfg(test)]
mod pre_migration_backup_tests;
#[cfg(test)]
mod b41_delivery_recovery_tests;
#[cfg(test)]
mod b3a_writer_lock_tests;
#[cfg(test)]
mod b3b_core_epoch_tests;
#[cfg(test)]
mod b4c_process_ownership_tests;
#[cfg(test)]
mod failure_tests;
#[cfg(test)]
mod fault_helper;
#[cfg(test)]
mod schema_acceptance_tests;
#[cfg(test)]
mod p12eb1_recovery_tests;
#[cfg(test)]
mod p12eb2_attempt_tests;
#[cfg(test)]
mod p12eb2r1_migration_tests;
#[cfg(test)]
mod store_marker_tests;
#[cfg(test)]
pub(crate) mod test_platform;
#[cfg(test)]
mod r2_identity_tests;

#[cfg(test)]
mod r2close_identity_tests;

#[cfg(test)]
mod p13a3b1_agent_result_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod p15_conversation_tests;

#[cfg(test)]
mod p181_cleanup_queue_tests;

#[cfg(test)]
mod p182_task_delete_tests;

#[cfg(test)]
mod p183_conversation_delete_tests;

#[cfg(test)]
mod p185_cleanup_worker_tests;

#[allow(unused_imports)]
pub(crate) use conversation_store::{ConversationDeleteError, ConversationDeleteOutcome};
