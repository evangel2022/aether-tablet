-- P1-2E-B: AgentRun crash recovery foundation.
--
-- This migration is additive; v1..v6 SQL is never edited.
--
-- Design notes (P1-2E-B1-R2 frozen design):
--
-- * The AgentRun state machine keeps its ten states. Recovery information is
--   carried in separate columns so nothing here changes the transition matrix.
--
-- * `attempt_id` is the only evidence that an execution attempt was handed to
--   the worker. `attempt_reserved_at_ms` says WHEN the attempt was reserved; it
--   is diagnostic only and must never be read as proof that the worker started.
--
-- * `result_json` is the committed execution result. It is written in the same
--   transaction as `running -> verifying`, so a `verifying` row built after this
--   migration always carries reconstructable verification evidence.
--
-- * `recovery_state` marks a run that needs a human decision. It is orthogonal
--   to `status`: `NULL` means no recovery is pending.
--
-- * `agent_run_recovery` records every recovery decision, automatic and human.
--   It is the authoritative audit trail and deliberately does NOT depend on
--   `event_journal` retention.

ALTER TABLE agent_runs ADD COLUMN attempt_id TEXT;

ALTER TABLE agent_runs ADD COLUMN attempt_reserved_at_ms INTEGER
    CHECK (attempt_reserved_at_ms IS NULL OR attempt_reserved_at_ms >= 0);

ALTER TABLE agent_runs ADD COLUMN result_json TEXT
    CHECK (result_json IS NULL OR length(CAST(result_json AS BLOB)) <= 1048576);

ALTER TABLE agent_runs ADD COLUMN recovery_state TEXT
    CHECK (recovery_state IS NULL OR recovery_state IN (
        'outcome_unknown', 'retry_authorized'
    ));

-- Startup recovery scans exactly these statuses.
CREATE INDEX agent_runs_recovery_idx
    ON agent_runs (status, attempt_id)
    WHERE status IN ('running', 'verifying', 'paused');

-- Structured audit trail for automatic and human recovery decisions.
CREATE TABLE agent_run_recovery (
    recovery_id TEXT PRIMARY KEY CHECK (length(trim(recovery_id)) > 0),
    agent_run_id TEXT NOT NULL
        REFERENCES agent_runs(agent_run_id) ON UPDATE RESTRICT ON DELETE RESTRICT,
    attempt_id TEXT,
    from_status TEXT NOT NULL CHECK (from_status IN (
        'created', 'planning', 'awaiting_confirmation', 'ready', 'running',
        'verifying', 'paused', 'completed', 'failed', 'cancelled'
    )),
    to_status TEXT NOT NULL CHECK (to_status IN (
        'created', 'planning', 'awaiting_confirmation', 'ready', 'running',
        'verifying', 'paused', 'completed', 'failed', 'cancelled'
    )),
    -- 'automatic' for startup recovery, 'human' for an operator decision.
    actor TEXT NOT NULL CHECK (actor IN ('automatic', 'human')),
    decision TEXT NOT NULL CHECK (decision IN (
        'auto_marked_unknown',
        'auto_reverified_completed',
        'auto_reverify_failed',
        'auto_legacy_marked',
        'confirmed_completed',
        'confirmed_failed',
        'retry_authorized',
        'kept_unresolved'
    )),
    reason TEXT NOT NULL CHECK (length(trim(reason)) > 0),
    evidence_json TEXT CHECK (evidence_json IS NULL
        OR length(CAST(evidence_json AS BLOB)) <= 1048576),
    operator TEXT NOT NULL CHECK (length(trim(operator)) > 0),
    from_revision INTEGER NOT NULL CHECK (from_revision >= 1),
    decided_at_ms INTEGER NOT NULL CHECK (decided_at_ms >= 0)
);

CREATE INDEX agent_run_recovery_run_idx
    ON agent_run_recovery (agent_run_id, decided_at_ms);
