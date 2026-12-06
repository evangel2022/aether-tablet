-- AETHER-LOCAL-IDENTITY-1: schema v12, the local user profile and its
-- password credential.
--
-- This migration is additive; v1..v11 SQL is never edited. Nothing here touches
-- an existing table, so every task, agent run, result, artifact and event that
-- exists at v11 keeps its id and its bytes.
--
-- # Why two tables and not one
--
-- The profile is what the user edits; the credential is what authenticates.
-- Keeping them apart is what makes these possible:
--
--   * A profile edit (renaming the user) can never accidentally rewrite the
--     password hash or its salt.
--   * A password change can never rewrite the display name or avatar.
--   * Reading the profile never needs the hash to be loaded.
--
-- There is exactly one row in each table. The singleton is enforced in SQL, not
-- only in the application: `id = 1` is fixed, so a second `INSERT` fails with a
-- primary-key conflict rather than silently creating a second "local user".
--
-- # What is NOT in this schema
--
-- No password, no password length, no password hint, no token, no session
-- secret. `password_hash` is the Argon2id PHC string, which carries its own salt
-- and parameters; the verifier re-derives from it. Sessions are deliberately
-- absent: they live only in Host memory, so a stolen or copied database row can
-- never be replayed as a live session.

-- The local user's editable identity.
--
-- `id` is a constant CHECK, not an autoincrement: this application supports one
-- local user and the schema says so.
CREATE TABLE local_user_profile (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    display_name TEXT NOT NULL CHECK (length(trim(display_name)) > 0),
    avatar_tone TEXT NOT NULL CHECK (avatar_tone IN (
        'blue', 'mint', 'violet', 'amber', 'rose', 'slate'
    )),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= 0),
    CHECK (updated_at_ms >= created_at_ms)
);

-- The local user's password credential.
--
-- `password_hash` stores the complete Argon2id PHC string
-- (`$argon2id$v=19$m=...,t=...,p=...$<salt>$<hash>`), so the salt and the cost
-- parameters travel with the hash and a future parameter bump is a per-row
-- migration rather than a schema change.
--
-- `password_changed_at_ms` is what makes "changing the password revokes existing
-- sessions" expressible: a session records the generation it was issued under,
-- and a change bumps the generation. `credential_generation` is that counter.
CREATE TABLE local_user_credential (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    password_hash TEXT NOT NULL CHECK (length(password_hash) > 0),
    credential_generation INTEGER NOT NULL DEFAULT 1
        CHECK (credential_generation >= 1),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    password_changed_at_ms INTEGER NOT NULL CHECK (password_changed_at_ms >= 0),
    -- Consecutive failed verification count, for throttling. Reset on success.
    failed_attempts INTEGER NOT NULL DEFAULT 0 CHECK (failed_attempts >= 0),
    -- Wall-clock time of the most recent failed attempt, or 0 when none.
    last_failed_at_ms INTEGER NOT NULL DEFAULT 0 CHECK (last_failed_at_ms >= 0),
    CHECK (password_changed_at_ms >= created_at_ms)
);

-- A single row recording that first-time setup finished, and when.
--
-- Separate from `local_user_credential` on purpose: the "initialized" bit must be
-- readable without loading the hash, and a partially written setup must be
-- detectable. The setup transaction inserts the profile, the credential and this
-- row together, so there is no state in which the credential exists while
-- initialization still claims to be pending.
CREATE TABLE local_identity_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    initialized INTEGER NOT NULL CHECK (initialized IN (0, 1)),
    initialized_at_ms INTEGER NOT NULL CHECK (initialized_at_ms >= 0)
);
