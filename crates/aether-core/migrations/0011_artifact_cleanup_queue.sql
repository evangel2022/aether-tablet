-- P1-8 schema v11: the artifact cleanup queue.
--
-- This migration is additive; v1..v10 SQL is never edited.
--
-- # Why a queue and not a cascade
--
-- Deleting a task or a conversation has to remove rows from `artifacts` and files
-- from the artifact store. Those two cannot share a transaction: SQLite can roll
-- back a row, and cannot un-delete a file. Whichever order a deleter picks, a
-- failure between the two leaves something behind --
--
--   * rows removed, file kept    -> an orphan file nobody references;
--   * file removed, rows kept    -> a row whose bytes are gone, which every
--                                   later read reports as `Corrupted`.
--
-- The queue resolves this by making the *intent* durable inside the same
-- transaction that deletes the rows. A committer that never gets to the file
-- system still has a row saying "this file must go", and a process that dies
-- before retrying leaves that row behind for the next start. The file system is
-- eventually consistent with the database, and every step of the way is
-- observable rather than silently lost.
--
-- # States
--
--   pending  - registered, not yet attempted (or retry due)
--   claimed  - one worker holds the lease and is deleting the file
--   failed   - an attempt failed; `next_attempt_at_ms` says when to try again
--   done     - the file is gone (or was already gone); kept as history
--
-- `done` rows are deliberately not removed automatically. They are the evidence
-- that a deletion completed, and without them "the file is missing" and "the
-- queue forgot to clean it up" would be indistinguishable afterwards. A separate
-- retention policy can prune them; that is not this migration's job.
--
-- # The lease
--
-- A worker claims a row by writing `state = 'claimed'`, a fresh `claim_token` and
-- `claimed_at_ms`, all in one UPDATE. Every later write that completes the work
-- must name the same `claim_token`; a worker whose lease expired can therefore
-- never overwrite the result of the worker that took over from it. `claimed_at_ms`
-- is what makes expiry observable: a claim older than the lease window is
-- reclaimable, which is how a process that died mid-delete recovers.

CREATE TABLE artifact_cleanup_queue (
    -- Monotonic registration order. AUTOINCREMENT (not plain INTEGER PRIMARY KEY)
    -- so an id is never reused after the highest row is deleted: a stale worker
    -- holding an old id cannot then collide with a newer registration.
    cleanup_id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- The store key exactly as `artifacts.storage_key` holds it. The same
    -- traversal guards the artifact schema applies are repeated here, because a
    -- corrupted queue row must not be able to name a path outside the store even
    -- if a future reader trusted it.
    storage_key TEXT NOT NULL
        CHECK (length(storage_key) > 0 AND length(storage_key) <= 128
               AND instr(storage_key, '/') = 0
               AND instr(storage_key, '\') = 0
               AND instr(storage_key, '..') = 0),
    -- What the cleanup is for, kept for audit and for support: being able to say
    -- "these eleven files belonged to the task you deleted" is the difference
    -- between an explained queue and an opaque one.
    subject_kind TEXT NOT NULL
        CHECK (subject_kind IN ('task', 'conversation', 'artifact')),
    subject_id TEXT NOT NULL
        CHECK (length(subject_id) > 0 AND length(subject_id) <= 256),
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'claimed', 'failed', 'done')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    -- The last failure, for the same reason `agent_runs.failure_code` exists: a
    -- retry loop that reports only "failed" is untraceable.
    last_error TEXT
        CHECK (last_error IS NULL OR length(CAST(last_error AS BLOB)) <= 4096),
    -- Lease fields. Only meaningful while claimed; the CHECK below makes the two
    -- halves consistent so a reader never has to guess.
    claimed_at_ms INTEGER
        CHECK (claimed_at_ms IS NULL OR claimed_at_ms > 0),
    claim_token TEXT
        CHECK (claim_token IS NULL OR (length(claim_token) > 0 AND length(claim_token) <= 128)),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0),
    -- When the next attempt is allowed. While pending this equals the registration
    -- time; a failure pushes it forward by the caller's backoff.
    next_attempt_at_ms INTEGER NOT NULL CHECK (next_attempt_at_ms > 0),
    -- A claim without a token (or a token without a claim) is a bug, not a state:
    -- it would let one worker's completion write land on another's lease.
    CHECK ((state = 'claimed') = (claim_token IS NOT NULL))
    ,
    CHECK ((state = 'claimed') = (claimed_at_ms IS NOT NULL))
);

-- Registration is idempotent per file.
--
-- A partial index is what makes that true *and* lets history accumulate: at most
-- one non-done row may name a given `storage_key`, so registering the same file
-- twice while a cleanup is outstanding is a conflict the writer resolves to "it is
-- already registered". Once the row reaches `done`, the key is free again -- if
-- the same path is ever stored again, its cleanup can be queued independently.
CREATE UNIQUE INDEX artifact_cleanup_queue_open_uq
    ON artifact_cleanup_queue (storage_key)
    WHERE state IN ('pending', 'claimed', 'failed');

-- What a worker scans: rows that are claimable and due.
CREATE INDEX artifact_cleanup_queue_due_idx
    ON artifact_cleanup_queue (next_attempt_at_ms, cleanup_id)
    WHERE state IN ('pending', 'failed');

-- What lease recovery scans: rows claimed long enough ago to consider abandoned.
CREATE INDEX artifact_cleanup_queue_lease_idx
    ON artifact_cleanup_queue (claimed_at_ms)
    WHERE state = 'claimed';

-- Audit: "what happened to this task's files?"
CREATE INDEX artifact_cleanup_queue_subject_idx
    ON artifact_cleanup_queue (subject_kind, subject_id, cleanup_id);
