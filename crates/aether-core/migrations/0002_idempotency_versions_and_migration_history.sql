-- P1.3.5 schema v2.
--
-- This migration does not edit or replace 0001_initial.sql. It upgrades a
-- version-1 database in place and adds durable migration history plus versioned
-- idempotency metadata.

CREATE TABLE schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    checksum TEXT NOT NULL,
    checksum_version INTEGER NOT NULL,
    applied_at_ms INTEGER NOT NULL
);

ALTER TABLE command_idempotency
    ADD COLUMN fingerprint_version INTEGER NOT NULL DEFAULT 1;

ALTER TABLE command_idempotency
    ADD COLUMN canonicalization_version INTEGER NOT NULL DEFAULT 1;

ALTER TABLE command_idempotency
    ADD COLUMN response_schema_version INTEGER NOT NULL DEFAULT 1;
