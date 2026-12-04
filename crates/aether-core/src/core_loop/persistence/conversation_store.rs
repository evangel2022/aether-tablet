//! P1-5: conversation, message and artifact storage (schema v10).
//!
//! A second `impl Store` block, in its own file for the same reason `query.rs`
//! exists: the delivery transaction and the conversation reads have one obvious
//! home, and `sqlite.rs` keeps owning connections, migrations and lifecycle.
//!
//! # The four invariants this file exists to hold
//!
//! 1. **A run is attached once.** `attach_run_to_conversation` refuses to move a
//!    run that already names a different conversation. Re-homing would deliver an
//!    answer into a chat that never asked the question.
//!
//! 2. **A run delivers once.** `deliver_run_result` inserts the assistant message
//!    through the `messages_one_delivery_per_run` unique index. A repeated
//!    completion notification hits that index and is answered with the rows that
//!    already exist, so a double completion cannot write two answers.
//!
//! 3. **Bytes before rows, removed on rollback.** The payloads are written to the
//!    artifact root first, because a row pointing at a missing file is worse than
//!    a file with no row. If the transaction fails, those bytes are removed again.
//!
//! 4. **Nothing crosses a conversation.** The schema triggers enforce the
//!    association, and this code re-checks ownership before reading anything back
//!    so a caller sees a typed error rather than a constraint message.

use rusqlite::{OptionalExtension, Row};

use crate::core_loop::artifact_store::{ArtifactStore, ArtifactStoreError, StoredArtifact};
use super::error::{PersistenceError, Result};
use super::sqlite::{to_i64, to_u64, Store};
use crate::core_loop::conversation::{
    is_safe_filename, Artifact, ArtifactPayload, Conversation, ConversationError, DeliveryDraft,
    DeliveryOutcome, Message, MessageRole,
};

/// Longest conversation, message or run id this layer accepts.
const MAX_ID_LEN: usize = 256;

/// Longest message body, matching the v10 schema's 1 MiB bound.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

/// Longest conversation title, matching the v10 schema bound.
const MAX_TITLE_BYTES: usize = 2048;

fn check_id(field: &str, value: &str) -> std::result::Result<(), ConversationError> {
    if value.trim().is_empty() || value.len() > MAX_ID_LEN {
        return Err(ConversationError::Persistence(format!(
            "{field} must be 1..={MAX_ID_LEN} bytes"
        )));
    }
    Ok(())
}

fn current_time_ms() -> Result<u64> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| {
            PersistenceError::InvalidArgument("system clock is before the Unix epoch".to_owned())
        })?;
    Ok(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

impl From<ArtifactStoreError> for ConversationError {
    fn from(error: ArtifactStoreError) -> Self {
        match error {
            ArtifactStoreError::TooLarge { size, limit } => Self::ArtifactTooLarge { size, limit },
            other => Self::ArtifactStore(other.to_string()),
        }
    }
}

impl From<PersistenceError> for ConversationError {
    fn from(error: PersistenceError) -> Self {
        Self::Persistence(error.to_string())
    }
}

impl From<rusqlite::Error> for ConversationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Persistence(error.to_string())
    }
}

fn decode_message(row: &Row<'_>) -> rusqlite::Result<Message> {
    let role_raw: String = row.get(2)?;
    let role = MessageRole::parse(&role_raw).ok_or_else(|| {
        rusqlite::Error::InvalidColumnType(
            2,
            format!("unknown message role {role_raw:?}"),
            rusqlite::types::Type::Text,
        )
    })?;
    let created: i64 = row.get(5)?;
    Ok(Message {
        message_id: row.get(0)?,
        conversation_id: row.get(1)?,
        role,
        content: row.get(3)?,
        agent_run_id: row.get(4)?,
        created_at_ms: u64::try_from(created).unwrap_or(0),
    })
}

fn decode_artifact(row: &Row<'_>) -> rusqlite::Result<Artifact> {
    let size: i64 = row.get(5)?;
    let created: i64 = row.get(8)?;
    Ok(Artifact {
        artifact_id: row.get(0)?,
        agent_run_id: row.get(1)?,
        originating_message_id: row.get(2)?,
        filename: row.get(3)?,
        media_type: row.get(4)?,
        size_bytes: u64::try_from(size).unwrap_or(0),
        digest: row.get(6)?,
        storage_key: row.get(7)?,
        created_at_ms: u64::try_from(created).unwrap_or(0),
    })
}

const MESSAGE_COLUMNS: &str =
    "message_id, conversation_id, role, content, agent_run_id, created_at_ms";

const ARTIFACT_COLUMNS: &str = "artifact_id, agent_run_id, originating_message_id, filename, \
                                media_type, size_bytes, digest, storage_key, created_at_ms";

impl Store {
    /* ------------------------------------------------------------------ */
    /*  Conversations                                                      */
    /* ------------------------------------------------------------------ */

    /// Create a conversation and return it as stored.
    pub fn create_conversation(
        &mut self,
        conversation_id: &str,
        title: &str,
        now_ms: u64,
    ) -> std::result::Result<Conversation, ConversationError> {
        check_id("conversation_id", conversation_id)?;
        if title.len() > MAX_TITLE_BYTES {
            return Err(ConversationError::Persistence(
                "conversation title exceeds 2048 bytes".to_owned(),
            ));
        }
        let stamp = to_i64(now_ms)?;
        self.with_write_transaction(|writable| {
            writable.execute_raw(
                "INSERT INTO conversations
                    (conversation_id, title, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?3)",
                rusqlite::params![conversation_id, title, stamp],
            )?;
            Ok(())
        })?;
        Ok(Conversation {
            conversation_id: conversation_id.to_owned(),
            title: title.to_owned(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        })
    }

    /// One conversation, or `None`.
    pub fn conversation(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<Option<Conversation>, ConversationError> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT conversation_id, title, created_at_ms, updated_at_ms
               FROM conversations WHERE conversation_id = ?1",
        )?;
        let mut rows = statement.query([conversation_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(Conversation {
            conversation_id: row.get(0)?,
            title: row.get(1)?,
            created_at_ms: to_u64(row.get::<_, i64>(2)?)?,
            updated_at_ms: to_u64(row.get::<_, i64>(3)?)?,
        }))
    }

    /// Conversations, most recently touched first.
    pub fn conversations(
        &self,
        limit: u32,
    ) -> std::result::Result<Vec<Conversation>, ConversationError> {
        self.ensure_readable()?;
        let bounded = i64::from(limit.clamp(1, 200));
        let mut statement = self.connection.prepare(
            "SELECT conversation_id, title, created_at_ms, updated_at_ms
               FROM conversations
              ORDER BY updated_at_ms DESC, conversation_id DESC
              LIMIT ?1",
        )?;
        let rows = statement.query_map([bounded], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (conversation_id, title, created, updated) = row?;
            out.push(Conversation {
                conversation_id,
                title,
                created_at_ms: u64::try_from(created).unwrap_or(0),
                updated_at_ms: u64::try_from(updated).unwrap_or(0),
            });
        }
        Ok(out)
    }

    /// Rename a conversation, returning the stored row (`None` when absent).
    pub fn rename_conversation(
        &mut self,
        conversation_id: &str,
        title: &str,
        now_ms: u64,
    ) -> std::result::Result<Option<Conversation>, ConversationError> {
        if title.len() > MAX_TITLE_BYTES {
            return Err(ConversationError::Persistence(
                "conversation title exceeds 2048 bytes".to_owned(),
            ));
        }
        let stamp = to_i64(now_ms)?;
        let changed = self.with_write_transaction(|writable| {
            writable.execute_raw(
                "UPDATE conversations SET title = ?2, updated_at_ms = ?3
                  WHERE conversation_id = ?1",
                rusqlite::params![conversation_id, title, stamp],
            )
        })?;
        if changed == 0 {
            return Ok(None);
        }
        self.conversation(conversation_id)
    }

    /* ------------------------------------------------------------------ */
    /*  Messages                                                           */
    /* ------------------------------------------------------------------ */

    /// Append a user message and bump the conversation's `updated_at`.
    pub fn append_user_message(
        &mut self,
        message_id: &str,
        conversation_id: &str,
        content: &str,
        now_ms: u64,
    ) -> std::result::Result<Message, ConversationError> {
        check_id("message_id", message_id)?;
        check_id("conversation_id", conversation_id)?;
        if content.len() > MAX_MESSAGE_BYTES {
            return Err(ConversationError::Persistence(
                "message content exceeds 1 MiB".to_owned(),
            ));
        }
        if self.conversation(conversation_id)?.is_none() {
            return Err(ConversationError::ConversationNotFound);
        }
        let stamp = to_i64(now_ms)?;
        self.with_write_transaction(|writable| {
            writable.execute_raw(
                "INSERT INTO messages
                    (message_id, conversation_id, role, content, agent_run_id, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
                rusqlite::params![
                    message_id,
                    conversation_id,
                    MessageRole::User.as_str(),
                    content,
                    stamp,
                ],
            )?;
            writable.execute_raw(
                "UPDATE conversations SET updated_at_ms = ?2 WHERE conversation_id = ?1",
                rusqlite::params![conversation_id, stamp],
            )?;
            Ok(())
        })?;
        Ok(Message {
            message_id: message_id.to_owned(),
            conversation_id: conversation_id.to_owned(),
            role: MessageRole::User,
            content: content.to_owned(),
            agent_run_id: None,
            created_at_ms: now_ms,
        })
    }

    /// Messages of one conversation, oldest first.
    pub fn messages(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<Vec<Message>, ConversationError> {
        self.ensure_readable()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages
              WHERE conversation_id = ?1
              ORDER BY created_at_ms ASC, message_id ASC"
        );
        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map([conversation_id], decode_message)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// One message by id.
    pub fn message(
        &self,
        message_id: &str,
    ) -> std::result::Result<Option<Message>, ConversationError> {
        self.ensure_readable()?;
        let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE message_id = ?1");
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query([message_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(decode_message(row)?))
    }

    /// The assistant message this run already delivered, if any.
    pub fn delivered_message(
        &self,
        agent_run_id: &str,
    ) -> std::result::Result<Option<Message>, ConversationError> {
        self.ensure_readable()?;
        let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE agent_run_id = ?1 LIMIT 1");
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query([agent_run_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(decode_message(row)?))
    }

    /* ------------------------------------------------------------------ */
    /*  Run <-> conversation association                                   */
    /* ------------------------------------------------------------------ */

    /// Attach an existing run to a conversation and the message it answers.
    ///
    /// Refuses to move a run that already belongs to another conversation, and
    /// refuses a message from a different one. The schema enforces both as well;
    /// checking here turns a constraint violation into a usable error.
    pub fn attach_run_to_conversation(
        &mut self,
        agent_run_id: &str,
        conversation_id: &str,
        originating_message_id: Option<&str>,
    ) -> std::result::Result<(), ConversationError> {
        if self.conversation(conversation_id)?.is_none() {
            return Err(ConversationError::ConversationNotFound);
        }
        let Some((existing_conversation, _)) = self.agent_run_conversation(agent_run_id)? else {
            return Err(ConversationError::RunNotFound {
                agent_run_id: agent_run_id.to_owned(),
            });
        };
        if let Some(current) = existing_conversation {
            if current != conversation_id {
                return Err(ConversationError::RunAlreadyAttached {
                    agent_run_id: agent_run_id.to_owned(),
                    conversation_id: current,
                });
            }
        }
        if let Some(message_id) = originating_message_id {
            let message = self.message(message_id)?.ok_or_else(|| {
                ConversationError::MessageNotInConversation {
                    message_id: message_id.to_owned(),
                }
            })?;
            if message.conversation_id != conversation_id {
                return Err(ConversationError::MessageNotInConversation {
                    message_id: message_id.to_owned(),
                });
            }
        }
        let now = to_i64(current_time_ms()?)?;
        self.with_write_transaction(|writable| {
            writable.execute_raw(
                "UPDATE agent_runs
                    SET conversation_id = ?2, originating_message_id = ?3
                  WHERE agent_run_id = ?1",
                rusqlite::params![agent_run_id, conversation_id, originating_message_id],
            )?;
            // Touch the conversation: an attached run is activity.
            writable.execute_raw(
                "UPDATE conversations SET updated_at_ms = ?2 WHERE conversation_id = ?1",
                rusqlite::params![conversation_id, now],
            )?;
            Ok(())
        })?;
        Ok(())
    }

    /// `(conversation_id, originating_message_id)` for one run.
    ///
    /// `None` means the run does not exist; `Some((None, None))` means it exists
    /// but was never attached to a conversation.
    pub fn agent_run_conversation(
        &self,
        agent_run_id: &str,
    ) -> std::result::Result<Option<(Option<String>, Option<String>)>, ConversationError> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT conversation_id, originating_message_id
               FROM agent_runs WHERE agent_run_id = ?1",
        )?;
        let mut rows = statement.query([agent_run_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some((row.get(0)?, row.get(1)?)))
    }

    /// Runs attached to a conversation, newest first.
    pub fn agent_runs_for_conversation(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<Vec<String>, ConversationError> {
        self.ensure_readable()?;
        let mut statement = self.connection.prepare(
            "SELECT agent_run_id FROM agent_runs
              WHERE conversation_id = ?1
              ORDER BY created_at_ms DESC, agent_run_id DESC",
        )?;
        let rows = statement.query_map([conversation_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /* ------------------------------------------------------------------ */
    /*  Delivery                                                           */
    /* ------------------------------------------------------------------ */

    /// Commit one delivery for a run.
    ///
    /// Idempotent: when this run already delivered, the existing rows come back
    /// unchanged and nothing is written. That is the expected shape of a repeated
    /// completion notification, not an error.
    ///
    /// Payload bytes are written before the transaction and removed again if it
    /// fails, so a rollback never leaves unowned files behind.
    pub fn deliver_run_result(
        &mut self,
        store: &dyn ArtifactStore,
        draft: &DeliveryDraft,
    ) -> std::result::Result<DeliveryOutcome, ConversationError> {
        if !draft.has_payload() {
            return Err(ConversationError::EmptyDelivery);
        }
        if let Some(existing) = self.delivered_message(&draft.agent_run_id)? {
            // By run, not by message: an artifact records the request it answers,
            // which is a *different* message from the answer that carries it, so
            // looking it up by the answer's id would find nothing.
            let artifacts = self.artifacts_for_run(&draft.agent_run_id)?;
            return Ok(DeliveryOutcome::AlreadyDelivered {
                message: existing,
                artifacts,
            });
        }

        let mut written: Vec<(StoredArtifact, &ArtifactPayload)> = Vec::new();
        for payload in &draft.artifacts {
            if !is_safe_filename(&payload.filename) {
                // Clean up anything already written for this draft.
                for (stored, _) in &written {
                    let _ = store.remove(&stored.storage_key);
                }
                return Err(ConversationError::ArtifactStore(format!(
                    "refusing unsafe filename {:?}",
                    payload.filename
                )));
            }
            let stored = match store.store(&payload.bytes) {
                Ok(stored) => stored,
                Err(error) => {
                    for (previous, _) in &written {
                        let _ = store.remove(&previous.storage_key);
                    }
                    return Err(error.into());
                }
            };
            written.push((stored, payload));
        }

        match self.commit_delivery(draft, &written) {
            Ok((message, artifacts)) => Ok(DeliveryOutcome::Delivered {
                message,
                artifacts,
            }),
            Err(error) => {
                for (stored, _) in &written {
                    let _ = store.remove(&stored.storage_key);
                }
                Err(error)
            }
        }
    }

    fn commit_delivery(
        &mut self,
        draft: &DeliveryDraft,
        written: &[(StoredArtifact, &ArtifactPayload)],
    ) -> std::result::Result<(Message, Vec<Artifact>), ConversationError> {
        check_id("message_id", &draft.message_id)?;
        check_id("conversation_id", &draft.conversation_id)?;
        check_id("agent_run_id", &draft.agent_run_id)?;
        if draft.content.len() > MAX_MESSAGE_BYTES {
            return Err(ConversationError::Persistence(
                "message content exceeds 1 MiB".to_owned(),
            ));
        }

        let Some((run_conversation, run_origin)) =
            self.agent_run_conversation(&draft.agent_run_id)?
        else {
            return Err(ConversationError::RunNotFound {
                agent_run_id: draft.agent_run_id.clone(),
            });
        };
        match run_conversation {
            Some(current) if current == draft.conversation_id => {}
            Some(current) => {
                return Err(ConversationError::Persistence(format!(
                    "run belongs to conversation {current}, not {}",
                    draft.conversation_id
                )))
            }
            None => {
                return Err(ConversationError::Persistence(
                    "run is not attached to a conversation".to_owned(),
                ))
            }
        }

        let created_at_ms = current_time_ms()?;
        let stamp = to_i64(created_at_ms)?;

        // `INSERT OR IGNORE` against the unique index: a second writer racing us
        // becomes a no-op instead of an error, and the re-read below returns the
        // rows that actually exist.
        let inserted = self.with_write_transaction(|writable| {
            writable.execute_raw(
                "INSERT OR IGNORE INTO messages
                    (message_id, conversation_id, role, content, agent_run_id, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    draft.message_id,
                    draft.conversation_id,
                    MessageRole::Assistant.as_str(),
                    draft.content,
                    draft.agent_run_id,
                    stamp,
                ],
            )
        })?;

        if inserted == 0 {
            let existing = self.delivered_message(&draft.agent_run_id)?.ok_or_else(|| {
                ConversationError::Persistence(
                    "delivery lost a race but no row is readable".to_owned(),
                )
            })?;
            // Same reason as the early-return above: the run is what groups a
            // delivery's files, because they name the request, not the answer.
            let artifacts = self.artifacts_for_run(&draft.agent_run_id)?;
            return Ok((existing, artifacts));
        }

        let message = Message {
            message_id: draft.message_id.clone(),
            conversation_id: draft.conversation_id.clone(),
            role: MessageRole::Assistant,
            content: draft.content.clone(),
            agent_run_id: Some(draft.agent_run_id.clone()),
            created_at_ms,
        };

        self.with_write_transaction(|writable| {
            for (index, (stored, payload)) in written.iter().enumerate() {
                writable.execute_raw(
                    "INSERT INTO artifacts
                        (artifact_id, agent_run_id, originating_message_id, filename,
                         media_type, size_bytes, digest, storage_key, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        format!("{}-{}", draft.message_id, index),
                        draft.agent_run_id,
                        // P1-6B-5: the artifact belongs to the message that ASKED
                        // for it, not to the answer that carries it. The run
                        // recorded that message when it was attached, and reading
                        // it back is what makes "this file answers that request"
                        // a persisted fact rather than a UI convention. A run
                        // attached without an originating message falls back to
                        // the answer itself, which is the only honest option --
                        // inventing a request id would point at nothing.
                        run_origin
                            .clone()
                            .unwrap_or_else(|| message.message_id.clone()),
                        payload.filename,
                        payload.media_type,
                        i64::try_from(stored.size_bytes).map_err(|_| {
                            PersistenceError::InvalidArgument(
                                "artifact size does not fit in i64".to_owned()
                            )
                        })?,
                        stored.digest,
                        stored.storage_key,
                        stamp,
                    ],
                )?;
            }
            writable.execute_raw(
                "UPDATE conversations SET updated_at_ms = ?2 WHERE conversation_id = ?1",
                rusqlite::params![draft.conversation_id, stamp],
            )?;
            Ok(())
        })?;

        let mut artifacts = Vec::new();
        for (index, (stored, payload)) in written.iter().enumerate() {
            artifacts.push(Artifact {
                artifact_id: format!("{}-{}", draft.message_id, index),
                agent_run_id: draft.agent_run_id.clone(),
                // Same value that was inserted above: the request the run
                // answers. The response and the row must not disagree.
                originating_message_id: Some(
                    run_origin
                        .clone()
                        .unwrap_or_else(|| message.message_id.clone()),
                ),
                filename: payload.filename.clone(),
                media_type: payload.media_type.clone(),
                size_bytes: stored.size_bytes,
                digest: stored.digest.clone(),
                storage_key: stored.storage_key.clone(),
                created_at_ms,
            });
        }
        Ok((message, artifacts))
    }

    /* ------------------------------------------------------------------ */
    /*  Artifacts                                                          */
    /* ------------------------------------------------------------------ */

    /// One artifact by id.
    pub fn artifact(
        &self,
        artifact_id: &str,
    ) -> std::result::Result<Option<Artifact>, ConversationError> {
        self.ensure_readable()?;
        let sql = format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE artifact_id = ?1");
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query([artifact_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(decode_artifact(row)?))
    }

    /// Artifacts carried by one message, in creation order.
    pub fn artifacts_for_message(
        &self,
        message_id: &str,
    ) -> std::result::Result<Vec<Artifact>, ConversationError> {
        self.artifacts_where("originating_message_id = ?1", message_id)
    }

    /// Artifacts produced by one run, in creation order.
    pub fn artifacts_for_run(
        &self,
        agent_run_id: &str,
    ) -> std::result::Result<Vec<Artifact>, ConversationError> {
        self.artifacts_where("agent_run_id = ?1", agent_run_id)
    }

    /// Artifacts delivered into one conversation, in creation order.
    ///
    /// The join is on the *message*, not on a denormalised conversation column:
    /// an artifact names the message it was delivered with, and that message
    /// names the conversation. Deriving the answer from those two persisted
    /// facts means this read can never disagree with what was committed, and it
    /// cannot reach another conversation's rows -- the `WHERE` restricts the join
    /// to messages of exactly one conversation, and an artifact whose message
    /// belongs elsewhere simply does not match.
    ///
    /// An unknown conversation yields an empty list, matching `messages()`: the
    /// caller distinguishes "no such conversation" by asking for the
    /// conversation itself, which is what the Host route does.
    pub fn artifacts_for_conversation(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<Vec<Artifact>, ConversationError> {
        self.ensure_readable()?;
        let sql = format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts
              WHERE originating_message_id IN
                    (SELECT message_id FROM messages WHERE conversation_id = ?1)
              ORDER BY created_at_ms ASC, artifact_id ASC",
            ARTIFACT_COLUMNS = ARTIFACT_COLUMNS
        );
        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map([conversation_id], decode_artifact)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn artifacts_where(
        &self,
        predicate: &str,
        value: &str,
    ) -> std::result::Result<Vec<Artifact>, ConversationError> {
        self.ensure_readable()?;
        let sql = format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE {predicate}
              ORDER BY created_at_ms ASC, artifact_id ASC"
        );
        let mut statement = self.connection.prepare(&sql)?;
        let rows = statement.query_map([value], decode_artifact)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

/// Why a conversation delete was refused.
///
/// Deliberately separate from [`ConversationError`]: that enum describes the
/// conversation *write* surface (attaching, delivering, renaming), and these
/// failures are about whether a delete is safe at all. Keeping them apart means a
/// caller cannot accidentally treat "a Task is still running" as one more
/// delivery problem.
#[derive(Debug)]
pub enum ConversationDeleteError {
    /// A Task of this conversation is not terminal, so it may still be scheduled.
    TaskNotTerminal { task_id: String, status: String },
    /// A Task is also owned by another conversation (or by none of them), so
    /// deleting it would remove someone else's work.
    TaskNotExclusivelyOwned { task_id: String },
    /// The database refused an operation inside the transaction.
    Persistence(PersistenceError),
}

impl std::fmt::Display for ConversationDeleteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TaskNotTerminal { task_id, status } => write!(
                formatter,
                "task {task_id} is not terminal (status={status})"
            ),
            Self::TaskNotExclusivelyOwned { task_id } => write!(
                formatter,
                "task {task_id} is not exclusively owned by this conversation"
            ),
            Self::Persistence(detail) => write!(formatter, "persistence: {detail}"),
        }
    }
}

impl From<PersistenceError> for ConversationDeleteError {
    fn from(error: PersistenceError) -> Self {
        Self::Persistence(error)
    }
}

impl From<rusqlite::Error> for ConversationDeleteError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Persistence(PersistenceError::from(error))
    }
}

impl From<ConversationError> for ConversationDeleteError {
    fn from(error: ConversationError) -> Self {
        // `ConversationError` is not `Clone`, and its `Persistence` variant is the
        // only one that can arise from an operation this transaction performs.
        Self::Persistence(PersistenceError::InvalidArgument(error.to_string()))
    }
}

/* -------------------------------------------------------------------------- */
/*  P1-8-3: conversation hard delete                                          */
/* -------------------------------------------------------------------------- */
//
// Removing a conversation is the widest delete in the schema: six tables name a
// run, a run names a Task, and nothing names a conversation except the runs and
// their messages. The rules below exist because "delete the chat" can quietly mean
// "delete someone else's work":
//
//   * a Task is removed only when **every** run of it belongs to this
//     conversation -- the schema has no `task_state.conversation_id`, so a Task's
//     ownership is exactly the set of conversations its runs point at, and a Task
//     with no runs here cannot be shown to be ours at all;
//   * a Task must be terminal, because a queued/running/review Task can still be
//     scheduled and deleting underneath it would strand a live worker;
//   * artifact files are queued for cleanup, never unlinked here -- the Core has no
//     filesystem access, and the queue is what makes the deletion recoverable;
//   * `event_journal` is never touched: it is append-only by trigger, and the
//     `conversation.deleted` row added here is the audit trail that outlives the
//     data.
//
// The whole thing runs in one transaction, so a failure part-way leaves the
// conversation exactly as it was.

/// What one conversation delete removed, and what it queued for later cleanup.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationDeleteOutcome {
    pub conversation_id: String,
    /// The Task ids this conversation owned exclusively and removed.
    pub deleted_task_ids: Vec<String>,
    pub deleted_runs: usize,
    pub deleted_results: usize,
    pub deleted_recoveries: usize,
    pub deleted_messages: usize,
    pub deleted_artifacts: usize,
    pub queued_cleanups: usize,
    /// The conversation's title at the moment it was removed, kept for the audit
    /// event so a reader can tell which chat it was without re-reading a row that
    /// no longer exists.
    pub title: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl Store {
    /// Run the conversation delete inside the caller's transaction.
    ///
    /// The caller is the runtime loop, which has already proven that every related
    /// worker slot is idle *in the same loop iteration* it calls this from. This
    /// function re-checks everything still visible in the database -- Task
    /// ownership, Task terminals -- because a caller that skipped the worker check
    /// should still not be able to delete a live chat.
    ///
    /// Returns `Ok(None)` when the conversation does not exist, which is what makes
    /// a repeated delete land on its own end state.
    pub(crate) fn delete_conversation_cascade(
        writable: &mut super::sqlite::WriteTransaction<'_>,
        conversation_id: &str,
        now_ms: i64,
    ) -> std::result::Result<Option<ConversationDeleteOutcome>, ConversationDeleteError> {
        let connection = writable.transaction_ref();

        // --- 1. The conversation must exist ---------------------------------
        //
        // `optional()` distinguishes "no such row" from "the query failed". Using
        // `.ok()` here would collapse both into `None`, and the caller treats
        // `None` as "already gone, nothing to do" -- so a real SQL failure would
        // be reported as a successful delete of a conversation that is still
        // sitting in the database. Only an absent row may take that path.
        let conversation: Option<(String, i64, i64)> = connection
            .query_row(
                "SELECT title, created_at_ms, updated_at_ms
                   FROM conversations WHERE conversation_id = ?1",
                [conversation_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| {
                ConversationDeleteError::Persistence(PersistenceError::from(error))
            })?;
        let Some((title, created_at_ms, updated_at_ms)) = conversation else {
            return Ok(None);
        };

        // --- 2. This conversation's runs, and the Tasks they name ------------
        let run_ids: Vec<String> = {
            let mut statement = connection
                .prepare(
                    "SELECT agent_run_id FROM agent_runs
                      WHERE conversation_id = ?1
                      ORDER BY created_at_ms ASC, agent_run_id ASC",
                )?;
            let rows = statement.query_map([conversation_id], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut task_ids: Vec<String> = Vec::new();
        for run_id in &run_ids {
            let task_id: String = connection.query_row(
                "SELECT task_id FROM agent_runs WHERE agent_run_id = ?1",
                [run_id],
                |row| row.get(0),
            )?;
            if !task_ids.iter().any(|existing| existing == &task_id) {
                task_ids.push(task_id);
            }
        }

        // --- 3. Every removed Task must be ours alone, and terminal ----------
        //
        // Ownership is not a stored column; it is the set of conversations this
        // Task's runs point at. A Task counts as ours only when that set is exactly
        // `{this conversation}`, which also covers "a run of it names no
        // conversation" -- such a Task belongs to the Task screen and must not be
        // swept away here.
        for task_id in &task_ids {
            let foreign_runs: i64 = connection.query_row(
                "SELECT COUNT(*) FROM agent_runs
                  WHERE task_id = ?1
                    AND (conversation_id IS NULL OR conversation_id IS NOT ?2)",
                rusqlite::params![task_id, conversation_id],
                |row| row.get(0),
            )?;
            if foreign_runs > 0 {
                return Err(ConversationDeleteError::TaskNotExclusivelyOwned {
                    task_id: task_id.clone(),
                });
            }

            let status: String = connection.query_row(
                "SELECT status FROM task_state WHERE task_id = ?1",
                [task_id],
                |row| row.get(0),
            )?;
            if !matches!(status.as_str(), "completed" | "cancelled" | "failed") {
                return Err(ConversationDeleteError::TaskNotTerminal {
                    task_id: task_id.clone(),
                    status,
                });
            }
        }

        let mut outcome = ConversationDeleteOutcome {
            conversation_id: conversation_id.to_owned(),
            deleted_task_ids: task_ids.clone(),
            deleted_runs: 0,
            deleted_results: 0,
            deleted_recoveries: 0,
            deleted_messages: 0,
            deleted_artifacts: 0,
            queued_cleanups: 0,
            title: title.clone(),
            created_at_ms,
            updated_at_ms,
        };

        // --- 4. Queue artifact files, in this same transaction --------------
        //
        // Collected before the rows go so a rollback takes the registrations with
        // it, and a commit guarantees the files are cleaned even if this process
        // dies before the worker runs.
        let storage_keys: Vec<String> = {
            let mut statement = connection.prepare(
                "SELECT storage_key FROM artifacts
                  WHERE agent_run_id IN
                        (SELECT agent_run_id FROM agent_runs WHERE conversation_id = ?1)",
            )?;
            let rows = statement.query_map([conversation_id], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        for storage_key in &storage_keys {
            super::sqlite::enqueue_in_transaction(
                connection,
                storage_key,
                super::sqlite::CleanupSubject {
                    kind: "conversation",
                    id: conversation_id,
                },
                now_ms,
            )?;
            outcome.queued_cleanups += 1;
        }

        // --- 5. Children of the runs, deepest first -------------------------
        //
        // `agent_run_recovery.agent_run_id` is ON DELETE RESTRICT, so it must go
        // before the runs. `agent_results` and `artifacts` have no foreign key but
        // name the run, so they are scoped by the run ids collected above rather
        // than by a broader predicate.
        for run_id in &run_ids {
            outcome.deleted_recoveries += writable.execute_raw(
                "DELETE FROM agent_run_recovery WHERE agent_run_id = ?1",
                rusqlite::params![run_id],
            )?;
            outcome.deleted_results += writable.execute_raw(
                "DELETE FROM agent_results WHERE agent_run_id = ?1",
                rusqlite::params![run_id],
            )?;
            outcome.deleted_artifacts += writable.execute_raw(
                "DELETE FROM artifacts WHERE agent_run_id = ?1",
                rusqlite::params![run_id],
            )?;
        }

        // --- 6. The assistant messages those runs produced ------------------
        //
        // Only messages that name a removed run. A user message in this chat is not
        // a run's output and is removed later, together with the conversation.
        for run_id in &run_ids {
            outcome.deleted_messages += writable.execute_raw(
                "DELETE FROM messages WHERE agent_run_id = ?1",
                [run_id],
            )?;
        }

        // --- 7. The runs, which releases three foreign keys -----------------
        //
        // `agent_runs.conversation_id` and `agent_runs.originating_message_id` are
        // NO ACTION, and `agent_runs.task_id` is RESTRICT: all three block their
        // parents until this row is gone.
        outcome.deleted_runs = writable.execute_raw(
            "DELETE FROM agent_runs WHERE conversation_id = ?1",
            [conversation_id],
        )?;

        // --- 8. The Tasks this conversation owned exclusively ---------------
        for task_id in &task_ids {
            writable.execute_raw(
                "DELETE FROM aggregate_revisions
                  WHERE aggregate_type = 'task' AND aggregate_id = ?1",
                [task_id.as_str()],
            )?;
            writable.execute_raw(
                "DELETE FROM aggregate_sequences
                  WHERE aggregate_type = 'task' AND aggregate_id = ?1",
                [task_id.as_str()],
            )?;
            writable.execute_raw("DELETE FROM task_state WHERE task_id = ?1", [task_id.as_str()])?;
        }

        // --- 9. The runs' aggregate bookkeeping -----------------------------
        for run_id in &run_ids {
            writable.execute_raw(
                "DELETE FROM aggregate_revisions
                  WHERE aggregate_type = 'agent_run' AND aggregate_id = ?1",
                [run_id.as_str()],
            )?;
            writable.execute_raw(
                "DELETE FROM aggregate_sequences
                  WHERE aggregate_type = 'agent_run' AND aggregate_id = ?1",
                [run_id.as_str()],
            )?;
        }

        // --- 10. The audit event --------------------------------------------
        //
        // `event_journal` has no foreign key to any of these tables and is
        // append-only by trigger, so this row outlives everything it describes. It
        // is written before the conversation row goes, and it records ids and
        // counts only -- never message bodies, which are the user's content.
        let payload = serde_json::json!({
            "conversation_id": conversation_id,
            "title": title,
            "deleted_task_ids": task_ids,
            "deleted_runs": outcome.deleted_runs,
            "deleted_results": outcome.deleted_results,
            "deleted_recoveries": outcome.deleted_recoveries,
            "deleted_messages": outcome.deleted_messages,
            "deleted_artifacts": outcome.deleted_artifacts,
            "queued_cleanups": outcome.queued_cleanups,
            "created_at_ms": created_at_ms,
            "updated_at_ms": updated_at_ms,
        })
        .to_string();

        // The event goes through `MutationPlan::append_event`, which is the only
        // place that knows how sequences are allocated: it reads
        // `global_sequence.next_global_sequence` and the aggregate's
        // `next_sequence`, advances both, and derives `event_id` from the global
        // value. Computing them locally from `MAX(...)` — which this used to do —
        // is not equivalent: a `MutationPlan` reserves a global sequence *before*
        // its event is inserted, so `MAX` lags behind the counter and a delete
        // running after it would mint a number that was already taken.
        let now_u64 = u64::try_from(now_ms)
            .map_err(|_| ConversationDeleteError::Persistence(PersistenceError::NumericOverflow))?;
        let plan = super::schema::MutationPlan::new().append_event(super::schema::EventDraft::new(
            "conversation",
            conversation_id,
            "conversation.deleted",
            1,
            payload,
            "{\"source\":\"host\"}",
            now_u64,
        ));
        writable
            .execute_plan_internal(&plan)
            .map_err(ConversationDeleteError::Persistence)?;

        // --- 11. The remaining messages, then the conversation --------------
        //
        // `messages.conversation_id` is ON DELETE CASCADE, so the conversation
        // delete would take them anyway. Deleting first keeps the count honest and
        // does not rely on cascade for something this code reports on.
        outcome.deleted_messages +=
            writable.execute_raw("DELETE FROM messages WHERE conversation_id = ?1", [conversation_id])?;

        writable.execute_raw(
            "DELETE FROM conversations WHERE conversation_id = ?1",
            [conversation_id],
        )?;

        Ok(Some(outcome))
    }
}
