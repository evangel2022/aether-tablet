-- P1-2A schema v6: AgentRun execution records.
--
-- This migration is additive; v1..v5 SQL is never edited.
--
-- Design notes (P1-2A Phase 1 gate):
--
-- * `task_state` stays the top-level business status authority. An AgentRun is a
--   subordinate execution record: it can never move a Task's status, and nothing
--   here duplicates the Task state machine.
-- * The authoritative AgentRun revision lives in `aggregate_revisions`
--   (aggregate_type = 'agent_run', aggregate_id = agent_run_id), exactly as the
--   Task does. `agent_runs.revision` is a denormalized mirror kept in the same
--   transaction purely so a reader gets the fence value without a second lookup;
--   the fence itself is enforced against `aggregate_revisions`.
-- * Lifecycle events go to `event_journal` with aggregate_type = 'agent_run'.
--   They carry no outbox destination, so nothing is dispatched and the existing
--   Outbox / Recovery machinery is untouched.

CREATE TABLE agent_runs (
    agent_run_id TEXT PRIMARY KEY CHECK (length(trim(agent_run_id)) > 0),
    -- Every AgentRun references a real Task. ON DELETE RESTRICT matches the
    -- journal's rule and makes an orphan impossible even if a future migration
    -- ever tried to delete Task rows.
    task_id TEXT NOT NULL
        REFERENCES task_state(task_id) ON UPDATE RESTRICT ON DELETE RESTRICT,
    status TEXT NOT NULL CHECK (status IN (
        'created', 'planning', 'awaiting_confirmation', 'ready', 'running',
        'verifying', 'paused', 'completed', 'failed', 'cancelled'
    )),
    -- Mirror of aggregate_revisions.revision, written in the same transaction.
    revision INTEGER NOT NULL CHECK (revision >= 1),
    -- Cooperative cancellation intent. It never implies a terminal status by
    -- itself: the runtime must still observe it and choose `cancelled`.
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    started_at_ms INTEGER CHECK (started_at_ms IS NULL OR started_at_ms >= 0),
    finished_at_ms INTEGER CHECK (finished_at_ms IS NULL OR finished_at_ms >= 0),
    failure_code TEXT CHECK (failure_code IS NULL OR length(trim(failure_code)) > 0),
    metadata_json TEXT NOT NULL DEFAULT '{}'
        CHECK (length(CAST(metadata_json AS BLOB)) <= 65536),
    provenance_json TEXT NOT NULL CHECK (length(trim(provenance_json)) > 0),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= 0),
    CHECK (updated_at_ms >= created_at_ms),
    -- A finish timestamp only exists once the run is terminal, and every terminal
    -- run has one. `paused` is deliberately NOT terminal: it can be resumed.
    CHECK ((status IN ('completed', 'failed', 'cancelled')) = (finished_at_ms IS NOT NULL)),
    -- Only a failed run carries a failure code, and a failed run must explain
    -- itself.
    CHECK ((status = 'failed') = (failure_code IS NOT NULL)),
    -- A run that has left `created` has started.
    CHECK (status = 'created' OR started_at_ms IS NOT NULL)
);

CREATE INDEX agent_runs_task_idx ON agent_runs (task_id, created_at_ms);

CREATE INDEX agent_runs_status_idx ON agent_runs (status, updated_at_ms);

-- Single active run per Task.
--
-- `completed`, `failed` and `cancelled` are terminal and may accumulate freely.
-- Every other status is "active" and at most one such row may exist per Task.
-- SQLite cannot express a partial unique index over an enumerated list directly,
-- so the predicate is materialized as a generated column and indexed uniquely.
CREATE UNIQUE INDEX agent_runs_one_active_per_task_uq
    ON agent_runs (task_id)
    WHERE status NOT IN ('completed', 'failed', 'cancelled');
