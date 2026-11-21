-- P2.1-B3b schema v4: persistent Core Epoch.
-- This migration is additive; v1/v2/v3 SQL is never edited.

CREATE TABLE core_epoch (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    system_id TEXT,
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= 0)
);

INSERT INTO core_epoch (id, epoch, system_id, updated_at_ms)
VALUES (
    1,
    0,
    (SELECT system_id FROM system_meta WHERE id = 1),
    0
);
