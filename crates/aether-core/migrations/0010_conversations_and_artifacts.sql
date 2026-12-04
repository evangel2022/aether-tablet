-- P1-5 schema v10: conversations, messages and delivered artifacts.
--
-- This migration is additive; v1..v9 SQL is never edited.
--
-- Until now an AgentRun could only be reached through its Task, and a Task had
-- no relationship to the request that produced it. The chat surface therefore
-- had no way to show "the answer to the question you asked" -- it had to send
-- the user to a separate Task screen. The tables below give that relationship a
-- name, so a delivery can be addressed rather than guessed at.
--
-- The link is deliberately relational, never inferred. Nothing here matches a
-- conversation to a run by timestamp, title or prompt text: a run records the
-- conversation and the exact message it answers, as columns, at creation time.
--
--  * `conversations` / `messages` are new; no existing row is rewritten.
--  * `agent_runs` gains two NULLABLE columns. Every v1..v9 row keeps NULL, which
--    is the honest value: those runs genuinely came from the Task screen and
--    were never attached to a conversation. Back-filling them would invent a
--    relationship the user never had.
--  * `artifacts` is new. A run may deliver zero or more files; each one names
--    the run that produced it and the message that carries it.
--
-- The files themselves live outside SQLite, under a Core-owned directory. Only
-- the metadata and an opaque storage key live here, so a database row can never
-- be used to address an arbitrary path on disk.

-- ---------------------------------------------------------------------------
-- Conversations
-- ---------------------------------------------------------------------------
--
-- `title` is optional by design: a conversation exists from the moment a user
-- types something, which is before anything could summarise it. '' means "not
-- titled", and the UI shows a derived label rather than pretending a title was
-- produced.

CREATE TABLE conversations (
    conversation_id TEXT PRIMARY KEY
        CHECK (length(conversation_id) > 0 AND length(conversation_id) <= 256),
    title TEXT NOT NULL DEFAULT ''
        CHECK (length(CAST(title AS BLOB)) <= 2048),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms > 0)
);

CREATE INDEX conversations_updated_idx
    ON conversations (updated_at_ms DESC, conversation_id DESC);

-- ---------------------------------------------------------------------------
-- Messages
-- ---------------------------------------------------------------------------
--
-- `role` is the wire vocabulary the API already uses. Anything else is refused
-- here rather than stored and rendered as something it is not.
--
-- `agent_run_id` is the link from an *assistant* message back to the run that
-- produced it. The UNIQUE index is what makes delivery idempotent: a completion
-- observed twice cannot write two answer messages, because the second insert
-- violates the index and the writer treats that as "already delivered".
--
-- The content bound matches `agent_results.content` (1 MiB) so a delivered
-- text can always be carried as a message without a second, incompatible limit.

CREATE TABLE messages (
    message_id TEXT PRIMARY KEY
        CHECK (length(message_id) > 0 AND length(message_id) <= 256),
    conversation_id TEXT NOT NULL
        REFERENCES conversations (conversation_id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system')),
    content TEXT NOT NULL
        CHECK (length(CAST(content AS BLOB)) <= 1048576),
    -- NULL for user messages; the producing run for assistant deliveries.
    agent_run_id TEXT
        CHECK (agent_run_id IS NULL OR (length(agent_run_id) > 0 AND length(agent_run_id) <= 256)),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0)
);

CREATE INDEX messages_conversation_idx
    ON messages (conversation_id, created_at_ms, message_id);

-- One assistant message per run. A user message may be answered once.
CREATE UNIQUE INDEX messages_one_delivery_per_run
    ON messages (agent_run_id)
    WHERE agent_run_id IS NOT NULL;

-- ---------------------------------------------------------------------------
-- AgentRun -> conversation association
-- ---------------------------------------------------------------------------
--
-- Both columns stay NULL for every pre-v10 run, and for any run created from
-- the Task screen rather than the chat surface. A run without them is a
-- complete, valid run; it simply has no conversation to deliver into.

ALTER TABLE agent_runs ADD COLUMN conversation_id TEXT
    REFERENCES conversations (conversation_id);

ALTER TABLE agent_runs ADD COLUMN originating_message_id TEXT
    REFERENCES messages (message_id);

CREATE INDEX agent_runs_conversation_idx
    ON agent_runs (conversation_id)
    WHERE conversation_id IS NOT NULL;

-- A run may only name a message that belongs to its own conversation. This is
-- the constraint that makes the association trustworthy: without it a run could
-- claim a message from a different chat and deliver into the wrong timeline.
CREATE TRIGGER agent_runs_originating_message_belongs_to_conversation
BEFORE UPDATE OF originating_message_id, conversation_id ON agent_runs
WHEN NEW.originating_message_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'agent_runs.originating_message_id must belong to conversation_id')
    WHERE NOT EXISTS (
        SELECT 1 FROM messages
         WHERE messages.message_id = NEW.originating_message_id
           AND messages.conversation_id IS NEW.conversation_id
    );
END;

CREATE TRIGGER agent_runs_originating_message_belongs_to_conversation_insert
BEFORE INSERT ON agent_runs
WHEN NEW.originating_message_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'agent_runs.originating_message_id must belong to conversation_id')
    WHERE NOT EXISTS (
        SELECT 1 FROM messages
         WHERE messages.message_id = NEW.originating_message_id
           AND messages.conversation_id IS NEW.conversation_id
    );
END;

-- ---------------------------------------------------------------------------
-- Artifacts
-- ---------------------------------------------------------------------------
--
-- One row per delivered file. The bytes live under
-- `<artifact root>/<storage_key>`, where the root is a Core-owned directory and
-- `storage_key` is generated by the Core -- never taken from a client, a
-- filename or a model. A caller addresses an artifact by `artifact_id` only.
--
-- `digest` is `sha256:<hex>` over the exact bytes. It is re-checked on every
-- read, so a file that was truncated or replaced after the fact is reported as
-- damaged instead of being served.
--
-- `(agent_run_id, storage_key)` is unique so a repeated delivery cannot store
-- the same file twice.

CREATE TABLE artifacts (
    artifact_id TEXT PRIMARY KEY
        CHECK (length(artifact_id) > 0 AND length(artifact_id) <= 256),
    agent_run_id TEXT NOT NULL
        CHECK (length(agent_run_id) > 0 AND length(agent_run_id) <= 256),
    originating_message_id TEXT
        CHECK (originating_message_id IS NULL
               OR (length(originating_message_id) > 0
                   AND length(originating_message_id) <= 256)),
    filename TEXT NOT NULL
        CHECK (length(filename) > 0 AND length(CAST(filename AS BLOB)) <= 255),
    media_type TEXT NOT NULL
        CHECK (length(media_type) > 0 AND length(media_type) <= 255),
    size_bytes INTEGER NOT NULL
        CHECK (size_bytes >= 0 AND size_bytes <= 67108864),
    digest TEXT NOT NULL
        CHECK (length(digest) = 71 AND substr(digest, 1, 7) = 'sha256:'),
    -- Opaque Core-generated key. Rejects separators and traversal outright, so a
    -- corrupted row cannot escape the artifact root even if a reader trusted it.
    storage_key TEXT NOT NULL
        CHECK (length(storage_key) > 0 AND length(storage_key) <= 128
               AND instr(storage_key, '/') = 0
               AND instr(storage_key, '\') = 0
               AND instr(storage_key, '..') = 0),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0)
);

CREATE INDEX artifacts_run_idx
    ON artifacts (agent_run_id, created_at_ms, artifact_id);

CREATE UNIQUE INDEX artifacts_run_storage_uq
    ON artifacts (agent_run_id, storage_key);

-- ---------------------------------------------------------------------------
-- Agent result message and artifact rows travel together
-- ---------------------------------------------------------------------------
--
-- Delivery writes an assistant message and its artifacts in one transaction. An
-- artifact that names a message must have that message in the same conversation
-- as the run -- otherwise a file could surface under a chat it never belonged to.

CREATE TRIGGER artifacts_message_conversation_matches
BEFORE INSERT ON artifacts
WHEN NEW.originating_message_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'artifact message must belong to the run conversation')
    WHERE NOT EXISTS (
        SELECT 1
          FROM messages m
          JOIN agent_runs r ON r.agent_run_id = NEW.agent_run_id
         WHERE m.message_id = NEW.originating_message_id
           AND m.conversation_id IS r.conversation_id
    );
END;
