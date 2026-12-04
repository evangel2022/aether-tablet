//! P1-5: the conversation/message/artifact command surface.
//!
//! Writes to `conversations`, `messages` and `artifacts` go through the runtime
//! loop for the same reason Task and AgentRun writes do: the loop owns the Store,
//! so it is the only place a command can commit. A handler that wrote these
//! tables itself would be a second writer.
//!
//! # What this module deliberately does NOT do
//!
//! It never settles an AgentRun. A delivery records what the runtime already
//! decided; writing `status` here would be a second, unreconciled opinion about
//! whether a run finished.
//!
//! # Idempotency
//!
//! `Deliver` is idempotent at the storage layer: the assistant message carries
//! `agent_run_id`, and the schema's `messages_one_delivery_per_run` unique index
//! makes a second delivery for the same run a no-op that returns the first. A
//! repeated completion notification is therefore harmless by construction rather
//! than by a check here.

use std::fmt;

use crate::core_loop::conversation::{
    Artifact, ArtifactPayload, Conversation, ConversationError, DeliveryOutcome, Message,
};

/// One write against the conversation tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationCommand {
    /// Create a conversation.
    CreateConversation {
        conversation_id: String,
        title: String,
    },
    /// Rename a conversation.
    RenameConversation {
        conversation_id: String,
        title: String,
    },
    /// Append a user message.
    AppendUserMessage {
        message_id: String,
        conversation_id: String,
        content: String,
    },
    /// Attach an existing AgentRun to a conversation and the message it answers.
    AttachRun {
        agent_run_id: String,
        conversation_id: String,
        originating_message_id: Option<String>,
    },
    /// Deliver a run's result: one assistant message plus its files.
    Deliver {
        draft: Box<DeliveryDraftOwned>,
    },
    /// P1-8-3: remove a conversation and everything that belongs exclusively to it.
    ///
    /// Routed through the runtime loop like every other write here, but unlike the
    /// rest this one must be decided *inside* a single loop iteration: the set of
    /// related runs, their worker slots and their Tasks' states all have to be read
    /// and acted on without a scheduling tick in between. The runtime handles that
    /// command itself rather than dispatching it here; the variant exists so the
    /// request shape (and its idempotency identity) has one definition.
    Delete {
        conversation_id: String,
        idempotency_key: String,
        request_id: String,
    },
}

/// An owned [`crate::core_loop::conversation::DeliveryDraft`].
///
/// The draft itself is `Clone + PartialEq`, so this is only a boxed alias: it
/// exists so the command enum stays cheap to clone and so the payload bytes do
/// not have to be re-derived.
pub type DeliveryDraftOwned = crate::core_loop::conversation::DeliveryDraft;

/// What a conversation command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationCommandSuccess {
    Conversation(Conversation),
    Message(Message),
    /// A delivery result. `AlreadyDelivered` is the branch a repeated completion
    /// notification takes, and it carries the rows that already exist.
    Delivered(Box<DeliveryOutcome>),
    /// The command completed and produced nothing to return.
    Empty,
    /// P1-8-3: a conversation delete, with what it removed and queued.
    Deleted(Box<ConversationDeleteReport>),
}

/// P1-8-3: the result of one conversation delete.
///
/// Sent back in place of [`ConversationCommandSuccess::Empty`] so the caller learns
/// what was removed and what was queued for cleanup. A replay returns the same
/// payload, because it is read from the stored idempotency row rather than rebuilt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationDeleteReport {
    pub conversation_id: String,
    /// The deleted Tasks, each of which this conversation owned exclusively.
    pub deleted_task_ids: Vec<String>,
    pub deleted_runs: usize,
    pub deleted_results: usize,
    pub deleted_recoveries: usize,
    pub deleted_messages: usize,
    pub deleted_artifacts: usize,
    pub queued_cleanups: usize,
    /// The request that caused the delete; echoed so a replay can be tied to it.
    pub request_id: String,
}

impl ConversationCommandSuccess {
    /// The artifact list of a delivery, when this success is one.
    #[must_use]
    pub fn artifacts(&self) -> &[Artifact] {
        match self {
            Self::Delivered(outcome) => outcome.artifacts(),
            _ => &[],
        }
    }
}

/// Why a conversation command was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationCommandError {
    /// The conversation does not exist.
    ConversationNotFound,
    /// The message does not belong to the named conversation.
    MessageNotInConversation { message_id: String },
    /// The AgentRun does not exist.
    RunNotFound { agent_run_id: String },
    /// The run already belongs to a different conversation.
    RunAlreadyAttached {
        agent_run_id: String,
        conversation_id: String,
    },
    /// Nothing to deliver: no text and no files.
    EmptyDelivery,
    /// A payload exceeded the artifact size bound.
    ArtifactTooLarge { size: usize, limit: usize },
    /// The artifact store refused the operation.
    ArtifactStore(String),
    /// The write was malformed (an empty id, an over-long field).
    InvalidRequest(String),
    /// The Store refused the write.
    Persistence(String),
    /// P1-8-3: the conversation still has a Task that is not terminal.
    ///
    /// A queued, running or review Task may be scheduled, so removing the tables
    /// under it would pull the ground out from under a live worker. The Task is
    /// named so the caller can cancel it first.
    TaskNotTerminal {
        task_id: String,
        status: String,
    },
    /// P1-8-3: the conversation still has a Task another conversation also owns.
    ///
    /// Deleting it would remove another chat's work, so the delete is refused
    /// rather than narrowing itself to "only what this chat owns".
    TaskNotExclusivelyOwned { task_id: String },
    /// P1-8-3: a related AgentRun is held by the execution worker right now.
    WorkerActive { agent_run_id: String },
    /// P1-8-3: the runtime could not confirm the worker slots were idle.
    RuntimeUnavailable(String),
    /// P1-8-3: the same idempotency key was used for a different request.
    IdempotencyConflict { key: String },
}

impl ConversationCommandError {
    /// Stable, machine-readable code for this failure.
    ///
    /// These are part of the HTTP contract: a client branches on them, so they
    /// are fixed strings rather than derived from a `Debug` or `Display` form.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::ConversationNotFound => "CONVERSATION_NOT_FOUND",
            Self::MessageNotInConversation { .. } => "MESSAGE_NOT_IN_CONVERSATION",
            Self::RunNotFound { .. } => "AGENT_RUN_NOT_FOUND",
            Self::RunAlreadyAttached { .. } => "AGENT_RUN_ALREADY_ATTACHED",
            Self::EmptyDelivery => "EMPTY_DELIVERY",
            Self::ArtifactTooLarge { .. } => "ARTIFACT_TOO_LARGE",
            Self::ArtifactStore(_) => "ARTIFACT_STORE_FAILED",
            Self::InvalidRequest(_) => "INVALID_REQUEST",
            Self::Persistence(_) => "PERSISTENCE_FAILED",
            Self::TaskNotTerminal { .. } => "TASK_NOT_TERMINAL",
            Self::TaskNotExclusivelyOwned { .. } => "TASK_NOT_EXCLUSIVELY_OWNED",
            Self::WorkerActive { .. } => "AGENT_RUN_WORKER_ACTIVE",
            Self::RuntimeUnavailable(_) => "RUNTIME_UNAVAILABLE",
            Self::IdempotencyConflict { .. } => "IDEMPOTENCY_CONFLICT",
        }
    }
}

impl fmt::Display for ConversationCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConversationNotFound => formatter.write_str("conversation not found"),
            Self::MessageNotInConversation { message_id } => write!(
                formatter,
                "message {message_id} does not belong to this conversation"
            ),
            Self::RunNotFound { agent_run_id } => {
                write!(formatter, "agent run {agent_run_id} does not exist")
            }
            Self::RunAlreadyAttached {
                agent_run_id,
                conversation_id,
            } => write!(
                formatter,
                "agent run {agent_run_id} already belongs to conversation {conversation_id}"
            ),
            Self::EmptyDelivery => formatter.write_str("delivery carries no text and no artifact"),
            Self::ArtifactTooLarge { size, limit } => {
                write!(formatter, "artifact is {size} bytes, limit is {limit}")
            }
            Self::ArtifactStore(detail) => write!(formatter, "artifact store: {detail}"),
            Self::InvalidRequest(detail) => write!(formatter, "invalid request: {detail}"),
            Self::Persistence(detail) => write!(formatter, "persistence: {detail}"),
            Self::TaskNotTerminal { task_id, status } => write!(
                formatter,
                "task {task_id} is not terminal (status={status}); cancel it before deleting the conversation"
            ),
            Self::TaskNotExclusivelyOwned { task_id } => write!(
                formatter,
                "task {task_id} is also owned by another conversation; refusing to delete it"
            ),
            Self::WorkerActive { agent_run_id } => {
                write!(formatter, "agent run {agent_run_id} is still executing")
            }
            Self::RuntimeUnavailable(detail) => {
                write!(formatter, "runtime could not confirm worker slots: {detail}")
            }
            Self::IdempotencyConflict { key } => {
                write!(formatter, "idempotency key {key} was used for a different request")
            }
        }
    }
}

impl std::error::Error for ConversationCommandError {}

impl From<ConversationError> for ConversationCommandError {
    fn from(error: ConversationError) -> Self {
        match error {
            ConversationError::ConversationNotFound => Self::ConversationNotFound,
            ConversationError::MessageNotInConversation { message_id } => {
                Self::MessageNotInConversation { message_id }
            }
            ConversationError::RunNotFound { agent_run_id } => Self::RunNotFound { agent_run_id },
            ConversationError::RunAlreadyAttached {
                agent_run_id,
                conversation_id,
            } => Self::RunAlreadyAttached {
                agent_run_id,
                conversation_id,
            },
            ConversationError::EmptyDelivery => Self::EmptyDelivery,
            ConversationError::ArtifactTooLarge { size, limit } => {
                Self::ArtifactTooLarge { size, limit }
            }
            ConversationError::ArtifactStore(detail) => Self::ArtifactStore(detail),
            ConversationError::Corrupt(detail) => Self::Persistence(detail),
            ConversationError::Persistence(detail) => Self::Persistence(detail),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_has_a_stable_code() {
        let errors = [
            ConversationCommandError::ConversationNotFound,
            ConversationCommandError::MessageNotInConversation {
                message_id: "m".to_owned(),
            },
            ConversationCommandError::RunNotFound {
                agent_run_id: "r".to_owned(),
            },
            ConversationCommandError::RunAlreadyAttached {
                agent_run_id: "r".to_owned(),
                conversation_id: "c".to_owned(),
            },
            ConversationCommandError::EmptyDelivery,
            ConversationCommandError::ArtifactTooLarge { size: 1, limit: 2 },
            ConversationCommandError::ArtifactStore("x".to_owned()),
            ConversationCommandError::InvalidRequest("x".to_owned()),
            ConversationCommandError::Persistence("x".to_owned()),
        ];
        let mut seen = std::collections::HashSet::new();
        for error in errors {
            let code = error.code();
            assert!(!code.is_empty());
            assert!(seen.insert(code), "duplicate code {code}");
        }
    }

    #[test]
    fn a_domain_error_maps_to_its_command_error() {
        let mapped: ConversationCommandError =
            ConversationError::ConversationNotFound.into();
        assert_eq!(mapped, ConversationCommandError::ConversationNotFound);
        assert_eq!(mapped.code(), "CONVERSATION_NOT_FOUND");
    }
}
