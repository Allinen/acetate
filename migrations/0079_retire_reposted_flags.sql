-- The `reposted` review flag is retired: a song posted under a label's, a collective's or
-- another artist's account is still put in the grouping that holds the account, but nothing
-- raises a flag for who made it any more.
--
-- Open flags are settled. The review kind goes too, unless settled flags still use it (the
-- flags keep a foreign key to it); then it stays as a plain word, no longer one the app is
-- built around.
UPDATE review_flags
SET resolved_at = now(), resolution = 'no longer raised'
WHERE kind = 'reposted' AND resolved_at IS NULL;

-- Locked words can be neither removed nor unlocked, so the guard is off for the two statements.
ALTER TABLE vocabulary DISABLE TRIGGER vocabulary_locked;

DELETE FROM vocabulary
WHERE list = 'review_kind' AND word = 'reposted'
  AND NOT EXISTS (SELECT 1 FROM review_flags WHERE kind_list = 'review_kind' AND kind = 'reposted');

UPDATE vocabulary SET locked = false WHERE list = 'review_kind' AND word = 'reposted';

-- Deferred checks on vocabulary run now: a table with pending trigger events can't be altered.
SET CONSTRAINTS ALL IMMEDIATE;
ALTER TABLE vocabulary ENABLE TRIGGER vocabulary_locked;
