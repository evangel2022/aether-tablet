-- P2.1-A0 schema v3.
-- Append-only event journal and one-event/one-outbox delivery intent.
-- This migration is additive; v1/v2 SQL is never edited.

CREATE TABLE event_journal (
    event_id TEXT PRIMARY KEY,
    aggregate_type TEXT NOT NULL CHECK (length(trim(aggregate_type)) > 0),
    aggregate_id TEXT NOT NULL CHECK (length(trim(aggregate_id)) > 0),
    aggregate_sequence INTEGER NOT NULL CHECK (aggregate_sequence > 0),
    global_sequence INTEGER NOT NULL CHECK (global_sequence > 0),
    event_type TEXT NOT NULL CHECK (length(trim(event_type)) > 0),
    schema_version INTEGER NOT NULL CHECK (schema_version > 0),
    payload_json TEXT NOT NULL CHECK (length(CAST(payload_json AS BLOB)) <= 1048576),
    provenance_json TEXT NOT NULL CHECK (length(trim(provenance_json)) > 0),
    correlation_id TEXT,
    causation_id TEXT,
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    UNIQUE (aggregate_type, aggregate_id, aggregate_sequence)
);

CREATE UNIQUE INDEX event_journal_global_sequence_uq
    ON event_journal (global_sequence);

CREATE UNIQUE INDEX event_journal_aggregate_sequence_uq
    ON event_journal (aggregate_type, aggregate_id, aggregate_sequence);

CREATE INDEX event_journal_created_at_idx
    ON event_journal (created_at_ms);

CREATE INDEX event_journal_type_created_idx
    ON event_journal (event_type, created_at_ms);

CREATE TRIGGER event_journal_no_update
BEFORE UPDATE ON event_journal
BEGIN
    SELECT RAISE(ABORT, 'event_journal is append-only');
END;

CREATE TRIGGER event_journal_no_delete
BEFORE DELETE ON event_journal
BEGIN
    SELECT RAISE(ABORT, 'event_journal is append-only');
END;

CREATE TABLE event_outbox (
    outbox_id INTEGER PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE
        REFERENCES event_journal(event_id) ON UPDATE RESTRICT ON DELETE RESTRICT,
    destination TEXT NOT NULL CHECK (length(trim(destination)) > 0),
    delivery_status TEXT NOT NULL CHECK (delivery_status IN (
        'pending', 'leased', 'delivery_started', 'delivered',
        'retry_scheduled', 'dead_letter', 'outcome_unknown'
    )),
    attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    next_attempt_at_ms INTEGER NOT NULL DEFAULT 0 CHECK (next_attempt_at_ms >= 0),
    lease_owner TEXT,
    lease_generation INTEGER NOT NULL DEFAULT 0 CHECK (lease_generation >= 0),
    lease_expires_at_ms INTEGER,
    delivery_started_at_ms INTEGER,
    last_error_code TEXT,
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    delivered_at_ms INTEGER,
    CHECK ((lease_owner IS NULL) = (lease_expires_at_ms IS NULL)),
    CHECK (delivery_status NOT IN ('leased', 'delivery_started')
        OR (lease_owner IS NOT NULL AND lease_expires_at_ms IS NOT NULL)),
    CHECK (delivery_status NOT IN ('pending', 'delivered', 'retry_scheduled',
        'dead_letter', 'outcome_unknown')
        OR (lease_owner IS NULL AND lease_expires_at_ms IS NULL)),
    CHECK (delivery_status <> 'delivered' OR delivered_at_ms IS NOT NULL)
);

CREATE INDEX event_outbox_claim_idx
    ON event_outbox (delivery_status, next_attempt_at_ms, outbox_id);

CREATE INDEX event_outbox_lease_idx
    ON event_outbox (lease_expires_at_ms);

CREATE INDEX event_outbox_status_idx
    ON event_outbox (delivery_status);
