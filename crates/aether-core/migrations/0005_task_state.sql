-- P2.3 schema v5: materialized Task current state.
-- This migration is additive; v1..v4 SQL is never edited.
--
-- The authoritative Task Revision lives in `aggregate_revisions`
-- (aggregate_type = 'task', aggregate_id = task_id). This table stores only the
-- current business state, never an independent revision counter.

CREATE TABLE task_state (
    task_id TEXT PRIMARY KEY CHECK (length(trim(task_id)) > 0),
    run_id TEXT NOT NULL CHECK (length(trim(run_id)) > 0),
    agent_id TEXT NOT NULL CHECK (length(trim(agent_id)) > 0),
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    status TEXT NOT NULL CHECK (status IN (
        'queued', 'running', 'review', 'completed', 'cancelled', 'failed'
    )),
    provenance_json TEXT NOT NULL CHECK (length(trim(provenance_json)) > 0),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= 0),
    CHECK (updated_at_ms >= created_at_ms)
);

CREATE INDEX task_state_status_idx ON task_state (status, updated_at_ms);

CREATE INDEX task_state_run_idx ON task_state (run_id);
