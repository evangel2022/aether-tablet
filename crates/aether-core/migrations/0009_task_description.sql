-- P1-3A-12 schema v9: the user's Task description.
--
-- This migration is additive; v1..v8 SQL is never edited.
--
-- Before this column existed the only text a Task carried was `title`. The free
-- text a user typed as the task's description lived in browser memory, was never
-- sent to the Host, and therefore could never reach an executor or a model. The
-- result was a prompt built from an opaque id, which a model can only answer by
-- saying it was given no details.
--
-- Why NOT NULL with a default of '':
--
--   * Existing rows predate this column, and their description genuinely was not
--     stored. '' is the honest value for them: we do not know what the user typed,
--     so inventing a placeholder would be fabricating user content.
--   * '' is also a legitimate value for a new Task, so the column needs no
--     separate "unknown" sentinel that every reader would have to understand.
--
-- Why no CHECK on emptiness:
--
--   `title` is non-empty because a Task without one cannot be identified. A
--   description is optional by design, so an empty one must be storable. The
--   bound below is a size limit only.
--
-- The byte bound matches `ContextPackage::MAX_EXCERPT_BYTES` (2048) so a stored
-- description is always eligible to travel as one excerpt without a second,
-- incompatible limit appearing further down the pipeline.

ALTER TABLE task_state ADD COLUMN description TEXT NOT NULL DEFAULT '';

-- Enforced at write time so an over-long description is refused rather than
-- silently truncated: a truncated description presented to a model as the whole
-- task would be worse than a refused write.
CREATE TRIGGER task_state_description_length
BEFORE INSERT ON task_state
WHEN length(CAST(NEW.description AS BLOB)) > 2048
BEGIN
    SELECT RAISE(ABORT, 'task_state.description exceeds 2048 bytes');
END;

CREATE TRIGGER task_state_description_length_update
BEFORE UPDATE OF description ON task_state
WHEN length(CAST(NEW.description AS BLOB)) > 2048
BEGIN
    SELECT RAISE(ABORT, 'task_state.description exceeds 2048 bytes');
END;
