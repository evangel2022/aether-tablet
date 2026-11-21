-- Aether OS P1.3 initial persistence schema.
-- PRAGMA user_version is the authoritative migration version. There is no
-- schema_migrations table in P1.3, so there is no second authority to drift.

CREATE TABLE system_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    system_id TEXT NOT NULL UNIQUE,
    core_version TEXT NOT NULL,
    protocol_version INTEGER NOT NULL CHECK (protocol_version >= 0),
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE aggregate_revisions (
    aggregate_type TEXT NOT NULL,
    aggregate_id TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (aggregate_type, aggregate_id)
);

CREATE TABLE global_sequence (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    next_global_sequence INTEGER NOT NULL DEFAULT 1
        CHECK (next_global_sequence > 0),
    updated_at_ms INTEGER NOT NULL
);

INSERT INTO global_sequence (id, next_global_sequence, updated_at_ms)
VALUES (1, 1, 0);

CREATE TABLE aggregate_sequences (
    aggregate_type TEXT NOT NULL,
    aggregate_id TEXT NOT NULL,
    next_sequence INTEGER NOT NULL DEFAULT 1 CHECK (next_sequence > 0),
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (aggregate_type, aggregate_id)
);

CREATE TABLE command_idempotency (
    scope TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    command_identity TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    response_json TEXT NOT NULL,
    committed_revision INTEGER NOT NULL CHECK (committed_revision >= 0),
    status TEXT NOT NULL CHECK (status IN ('committed')),
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (scope, idempotency_key)
);

CREATE INDEX command_idempotency_created_at_idx
    ON command_idempotency (created_at_ms);
