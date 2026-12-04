//! P1-5: conversations, messages and delivered artifacts (schema v10).
//!
//! This module owns the *domain* shapes for the chat surface and the delivery
//! pipeline. It deliberately holds no SQL: the `Store` methods in `sqlite` do
//! the writing, so every rule that depends on a transaction (idempotency,
//! cross-conversation isolation) lives next to the transaction it needs.
//!
//! # The association is a column, never a guess
//!
//! A run records `conversation_id` and `originating_message_id` as columns at
//! creation time. Nothing in this module -- or anywhere downstream -- infers a
//! conversation from a timestamp, a title or the text of a prompt. That is the
//! difference between "the answer belongs to this chat" and "the answer looked
//! like it belonged to this chat".
//!
//! Both columns are `NULL` for runs created before v10 and for runs created from
//! the Task screen. A run without a conversation is complete and valid; it has
//! nowhere to deliver into, which is a different thing from being broken.

use std::fmt;

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    /// The person using the app.
    User,
    /// The runtime, delivering a result.
    Assistant,
    /// The runtime, reporting something that is not a result.
    System,
}

impl MessageRole {
    /// The stored spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
        }
    }

    /// Parse a stored value. An unknown value is refused rather than defaulted:
    /// silently calling an unrecognised role "user" would mislabel a row.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

impl fmt::Display for MessageRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub conversation_id: String,
    /// `''` when the conversation has no title yet. Never invented.
    pub title: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// One message in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub message_id: String,
    pub conversation_id: String,
    pub role: MessageRole,
    pub content: String,
    /// The run that produced an assistant delivery; `None` for user messages.
    pub agent_run_id: Option<String>,
    pub created_at_ms: u64,
}

/// One delivered file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub artifact_id: String,
    pub agent_run_id: String,
    /// The assistant message that carries this file, when there is one.
    pub originating_message_id: Option<String>,
    pub filename: String,
    pub media_type: String,
    pub size_bytes: u64,
    /// `sha256:<hex>` over the stored bytes.
    pub digest: String,
    /// Opaque Core-generated key naming the payload under the artifact root.
    pub storage_key: String,
    pub created_at_ms: u64,
}

/// The bytes and metadata of one file to deliver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactPayload {
    pub filename: String,
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// Everything one delivery attempt produced, ready to be committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryDraft {
    pub message_id: String,
    pub conversation_id: String,
    /// The run whose completion produced this delivery.
    pub agent_run_id: String,
    /// The assistant message text. May be empty when the run only produced files.
    pub content: String,
    pub artifacts: Vec<ArtifactPayload>,
}

impl DeliveryDraft {
    /// Whether this delivery carries anything a user could consume.
    ///
    /// A run that produced neither text nor files has nothing to deliver, and
    /// saying so is better than inserting an empty assistant message that looks
    /// like an answer.
    #[must_use]
    pub fn has_payload(&self) -> bool {
        !self.content.trim().is_empty() || !self.artifacts.is_empty()
    }
}

/// The outcome of committing a delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// The delivery was written: its message and every artifact row.
    Delivered {
        message: Message,
        artifacts: Vec<Artifact>,
    },
    /// This run already delivered. The existing rows are returned unchanged.
    ///
    /// This is the branch a repeated completion notification takes, and it is
    /// what stops one run from producing two answer messages.
    AlreadyDelivered {
        message: Message,
        artifacts: Vec<Artifact>,
    },
}

impl DeliveryOutcome {
    /// The assistant message, whichever branch produced it.
    #[must_use]
    pub fn message(&self) -> &Message {
        match self {
            Self::Delivered { message, .. } | Self::AlreadyDelivered { message, .. } => message,
        }
    }

    /// The artifacts, whichever branch produced them.
    #[must_use]
    pub fn artifacts(&self) -> &[Artifact] {
        match self {
            Self::Delivered { artifacts, .. } | Self::AlreadyDelivered { artifacts, .. } => {
                artifacts
            }
        }
    }

    /// Whether this call actually wrote anything.
    #[must_use]
    pub fn was_inserted(&self) -> bool {
        matches!(self, Self::Delivered { .. })
    }
}

/// Why a conversation operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationError {
    /// No conversation with this id.
    ConversationNotFound,
    /// The message named for association does not belong to the conversation.
    MessageNotInConversation { message_id: String },
    /// The run named for association does not exist.
    RunNotFound { agent_run_id: String },
    /// The run already has a conversation and it is a different one.
    ///
    /// A run may not be re-homed: moving it would deliver its answer into a chat
    /// that never asked the question.
    RunAlreadyAttached {
        agent_run_id: String,
        conversation_id: String,
    },
    /// Nothing to deliver: no text and no artifacts.
    EmptyDelivery,
    /// The payload exceeded the artifact size bound.
    ArtifactTooLarge { size: usize, limit: usize },
    /// The artifact store refused an operation.
    ArtifactStore(String),
    /// A stored value could not be decoded.
    Corrupt(String),
    /// The persistence layer refused the write.
    Persistence(String),
}

impl fmt::Display for ConversationError {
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
            Self::Corrupt(detail) => write!(formatter, "stored row is unusable: {detail}"),
            Self::Persistence(detail) => write!(formatter, "persistence: {detail}"),
        }
    }
}

impl std::error::Error for ConversationError {}

/// Rough media type for a delivered file, from its name.
///
/// A caller that knows better supplies its own `media_type`; this only exists so
/// a delivery does not have to guess at `application/octet-stream` for the
/// common document formats. The value is checked against the stored string on
/// every download, so an unexpected name simply serves as octets.
#[must_use]
pub fn media_type_for(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    let extension = lower.rsplit('.').next().unwrap_or("");
    match extension {
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// Reject a filename that must never reach a `Content-Disposition` header or a
/// filesystem entry.
///
/// The payload is stored under a generated key, so a filename is never used as a
/// path. It still has to be safe as a header value and as something a user reads,
/// which is what this checks.
#[must_use]
pub fn is_safe_filename(filename: &str) -> bool {
    !filename.trim().is_empty()
        && filename.len() <= 255
        && !filename.contains('/')
        && !filename.contains('\\')
        && !filename.contains("..")
        && !filename.chars().any(char::is_control)
        && filename != "."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_round_trip_and_refuse_unknown_values() {
        for role in [MessageRole::User, MessageRole::Assistant, MessageRole::System] {
            assert_eq!(MessageRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(MessageRole::parse("robot"), None);
        assert_eq!(MessageRole::parse(""), None);
    }

    #[test]
    fn unsafe_filenames_are_refused() {
        for name in [
            "",
            "   ",
            "../escape.md",
            "a/b.md",
            "a\\b.md",
            "..",
            ".",
            "with\u{0}control.md",
        ] {
            assert!(!is_safe_filename(name), "{name:?} must be refused");
        }
        for name in ["paper.md", "研究论文.md", "results-2026.json"] {
            assert!(is_safe_filename(name), "{name:?} must be accepted");
        }
    }

    #[test]
    fn media_types_follow_the_extension() {
        assert!(media_type_for("paper.md").starts_with("text/markdown"));
        assert_eq!(media_type_for("data.json"), "application/json");
        assert_eq!(media_type_for("paper.pdf"), "application/pdf");
        assert_eq!(media_type_for("no-extension"), "application/octet-stream");
        assert_eq!(media_type_for("weird.xyz"), "application/octet-stream");
    }

    #[test]
    fn an_empty_draft_has_no_payload() {
        let draft = DeliveryDraft {
            message_id: "m".to_owned(),
            conversation_id: "c".to_owned(),
            agent_run_id: "r".to_owned(),
            content: "   ".to_owned(),
            artifacts: Vec::new(),
        };
        assert!(!draft.has_payload());

        let with_text = DeliveryDraft {
            content: "answer".to_owned(),
            ..draft.clone()
        };
        assert!(with_text.has_payload());

        let with_file = DeliveryDraft {
            artifacts: vec![ArtifactPayload {
                filename: "a.md".to_owned(),
                media_type: "text/markdown".to_owned(),
                bytes: b"x".to_vec(),
            }],
            ..draft
        };
        assert!(with_file.has_payload());
    }
}
