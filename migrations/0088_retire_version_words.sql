-- The `version_word` vocabulary list was used by the old title-based duplicate detection,
-- which has been replaced by audio-print duplicate detection.
DELETE FROM vocabulary WHERE list = 'version_word';

-- Deferred checks on vocabulary run now: a table with pending trigger events can't be altered.
SET CONSTRAINTS ALL IMMEDIATE;

ALTER TABLE vocabulary DROP CONSTRAINT IF EXISTS vocabulary_list_check;
ALTER TABLE vocabulary ADD CONSTRAINT vocabulary_list_check
    CHECK (list IN ('status', 'credit_role', 'album_kind', 'relation_kind', 'review_kind', 'extra_kind'));
