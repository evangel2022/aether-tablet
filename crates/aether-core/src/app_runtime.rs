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
// P1-3A-4: the agent-execution seam, exported so an implementation can live in
// its own crate.
//
// The LLM gateway has to be a network client, and the architecture policy keeps
// this crate free of network dependencies. So the executor that talks to a model
// lives in `aether-llm`, which implements this trait; the Core never depends on
// that crate, it only consumes the boxed trait object the host installs.
//
// What this deliberately does NOT export: the RuntimeLoop, the Store, the
// connection, the mutation API, or the `core_loop` module itself. An external
// executor gets a bounded request and returns a record -- exactly the same
// surface the in-crate deterministic executor has, and no more.
pub use crate::core_loop::execution::{
    AgentArtifact, AgentDelivery, AgentExecutionOutcome, AgentExecutionRecord, AgentExecutionRequest,
    AgentExecutor, AgentStage, AgentStageEvidence, DeliveryProvenance, EXECUTOR_KIND_DETERMINISTIC,
    EXECUTOR_KIND_LLM,
};
// P1-5: the artifact storage contract. The Core names and verifies delivered
// payloads but never opens one: TD-02 keeps this crate a `core` role with no
// filesystem capability, so the implementation lives in the composition root
// (`aether_host::artifact_fs`). Exported through this facade so the module tree
// itself stays private.
/// P1-5: the artifact storage contract.
///
/// The Core names and verifies delivered payloads but never opens one: TD-02
/// keeps this crate a `core` role with no filesystem capability, so the
/// implementation lives in the composition root (`aether_host::artifact_fs`).
pub use crate::core_loop::artifact_store::{
    is_valid_storage_key, ArtifactStore, ArtifactStoreError, StoredArtifact, MAX_ARTIFACT_BYTES,
};
pub use crate::core_loop::runtime_owner::CoreRuntime;
pub use crate::core_loop::runtime_owner::{RuntimeReportView, ShutdownRejected};

impl CoreRuntime {
    /// Internal bridge from the private runtime loop to the public owner.
    pub(crate) fn from_loop(loop_: crate::core_loop::RuntimeLoop) -> Self {
        <CoreRuntime>::new_owned(loop_)
    }
}

/// P1-5: the conversation command surface, exported through this facade so the
/// module tree stays private.
///
/// P1-8-4: `ConversationDeleteReport` is exported for the same reason its
/// siblings are -- it is what a `Delete` command returns, and the Host cannot
/// name the type otherwise. It is a data record only: no capability, no Store.
pub use crate::core_loop::conversation_command::{
    ConversationCommand, ConversationCommandError, ConversationCommandSuccess,
    ConversationDeleteReport,
};

/// P1-5: the shapes a delivery is built from.
///
/// Exported so the composition root can construct a `Deliver` command from an
/// HTTP body without the Core having to know about JSON or base64. None of them
/// carries filesystem capability: `ArtifactPayload` is bytes plus two labels.
pub use crate::core_loop::conversation::{ArtifactPayload, DeliveryDraft, DeliveryOutcome};

/// P1-5: whether a delivered filename is safe to hand back as a header value.
///
/// The Host re-checks every name before writing `Content-Disposition`; this is
/// the same predicate the delivery path used, exported so the two cannot drift.
pub fn api_is_safe_filename(filename: &str) -> bool {
    crate::core_loop::conversation::is_safe_filename(filename)
}
