-- P1-3A-3-B1: the AgentResult delivery table.
--
-- WHY A SEPARATE TABLE
--
-- `agent_runs.result_json` already exists, but it is NOT a place to put a
-- deliverable. It holds the execution record: seven stage evidences and a
-- digest, capped at 1 MiB, written when a run enters `verifying` and cleared
-- when it reaches `completed`. That record answers "what did the runtime do",
-- not "what did the user get". Overloading it would conflate two different
-- lifetimes and two different trust levels.
--
-- So a delivery lives here, one row per produced result, keyed by attempt. An
-- AgentRun may accumulate several (a retry, a re-run after recovery); readers
-- pick the newest verified one deterministically.
--
-- THREE STATUS AXES, DELIBERATELY SEPARATE
--
--   run_status          agent_runs.status        -- did the run finish?
--   verification        this table              -- did the evidence validate?
--   result_status       this table              -- is there something to read?
--
-- A run can be `completed` with `result_status = 'empty'`. That combination is
-- legal and must stay expressible: it is exactly the "finished but produced
-- nothing" case that the UI has to show honestly instead of inventing an
-- article.
--
-- PROVENANCE
--
-- `executor_kind` records which strategy produced the content. Deterministic
-- test content is marked as such and `model_id` stays NULL for it; no row here
-- ever claims a model generated something it did not.

CREATE TABLE agent_results (
    result_id TEXT PRIMARY KEY
        CHECK (length(result_id) > 0 AND length(result_id) <= 256),

    -- The attempt that produced this result. Stable across restarts, and the
    -- natural de-duplication key: an attempt can never produce two results.
    agent_run_id TEXT NOT NULL
        CHECK (length(agent_run_id) > 0 AND length(agent_run_id) <= 256),
    task_id TEXT NOT NULL
        CHECK (length(task_id) > 0 AND length(task_id) <= 256),
    attempt_id TEXT NOT NULL
        CHECK (length(attempt_id) > 0 AND length(attempt_id) <= 256),

    -- Is there something to read, and how complete is it?
    result_status TEXT NOT NULL
        CHECK (result_status IN ('complete', 'partial', 'failed', 'empty')),

    -- How to interpret `content`.
    content_kind TEXT NOT NULL
        CHECK (content_kind IN ('text', 'markdown', 'json')),

    -- The deliverable itself. Bounded on write so one row cannot become a
    -- database of its own; the same 1 MiB ceiling the execution record uses.
    content TEXT NOT NULL
        CHECK (length(CAST(content AS BLOB)) <= 1048576),

    -- sha256 over the exact UTF-8 bytes of `content`, as `sha256:<hex>`.
    -- Recomputed on read: a digest that does not match means the row was
    -- tampered with or truncated, and the reader must refuse it rather than
    -- present unverified text as a deliverable.
    content_digest TEXT NOT NULL
        CHECK (length(content_digest) = 71 AND substr(content_digest, 1, 7) = 'sha256:'),

    -- Did the verifier accept the evidence behind this content?
    verification TEXT NOT NULL
        CHECK (verification IN ('verified', 'unverified', 'rejected')),

    -- Which strategy produced it. Never a lie: deterministic content says so.
    executor_kind TEXT NOT NULL
        CHECK (executor_kind IN ('deterministic', 'llm')),

    -- Only meaningful for `executor_kind = 'llm'`; NULL for deterministic
    -- content so a test provider can never masquerade as a model.
    model_id TEXT
        CHECK (model_id IS NULL OR (executor_kind = 'llm' AND length(model_id) > 0)),

    -- Bounded, secret-free description of where the content came from.
    provenance_json TEXT NOT NULL
        CHECK (length(CAST(provenance_json AS BLOB)) <= 65536),

    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1)
);

-- One attempt, one result. This is the constraint that makes retries
-- idempotent: a second write for the same attempt fails loudly instead of
-- silently producing two competing deliverables.
CREATE UNIQUE INDEX agent_results_attempt_unique
    ON agent_results (agent_run_id, attempt_id);

-- The read path: newest first within one run.
CREATE INDEX agent_results_run_created
    ON agent_results (agent_run_id, created_at_ms DESC, result_id DESC);
