-- Proposals: a tool's (a script's, a language model's) suggested change, stored for a person
-- to adopt or reject on the Review page. Nothing changes until it's adopted. Three kinds
-- were three tables (account proposals 0074, lost song proposals 0076, artist proposals
-- 0077) with the same columns, indexes and policies; they are one table now, so that what
-- they have in common (proposing once per key, listing, adopting, settling) is written once.
-- Track proposals are review flags (0070) and stay so: they are a track's.
--
-- `kind` says what the proposal is about and how it's adopted:
--   artist     an edit to the artist `artist_id` (a name, aliases, an artist to merge into it);
--   account    whose a platform account (`platform`, `account`) is: the artist `artist_id`'s
--              own, or one it holds that isn't, or (`artist_id` null) one nobody holds;
--   lost_song  more places the lost song `extra_id` was, and its date and length.
--
-- `proposal` is what the tool sent (see `db::proposals`), less what was there already for a
-- lost song's; `artist_id`, `extra_id`, `platform` and `account` are copied out of it to find
-- them. `was` is what the subject was when it was proposed, to refuse adopting it as stale
-- once someone has changed it: a lost song's date and length, an artist's name and
-- disambiguation (for those the proposal changes).
--
-- Like review flags, rows are settled, never deleted: a rejection's reason stays, for the
-- tool to read before it proposes again.
CREATE TABLE proposals (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    kind        text NOT NULL,
    artist_id   uuid REFERENCES artists (id),
    extra_id    uuid REFERENCES extras (id),
    platform    text,
    account     text,
    proposal    jsonb NOT NULL,
    was         jsonb NOT NULL DEFAULT '{}',
    created_at  timestamptz NOT NULL DEFAULT now(),
    created_by  uuid REFERENCES users (id) ON DELETE SET NULL DEFAULT current_app_user(),
    resolved_at timestamptz,
    resolved_by uuid REFERENCES users (id) ON DELETE SET NULL,
    resolution  text NOT NULL DEFAULT '',
    CONSTRAINT proposals_kind_columns CHECK (
        CASE kind
            WHEN 'artist'    THEN artist_id IS NOT NULL AND extra_id IS NULL AND platform IS NULL AND account IS NULL
            WHEN 'account'   THEN extra_id IS NULL AND platform IS NOT NULL AND account IS NOT NULL
            WHEN 'lost_song' THEN extra_id IS NOT NULL AND artist_id IS NULL AND platform IS NULL AND account IS NULL
            ELSE false
        END
    )
);

INSERT INTO proposals (id, kind, artist_id, platform, account, proposal, created_at, created_by, resolved_at, resolved_by, resolution)
SELECT id, 'account', artist_id, platform, account, proposal, created_at, created_by, resolved_at, resolved_by, resolution
FROM account_proposals;

INSERT INTO proposals (id, kind, artist_id, proposal, created_at, created_by, resolved_at, resolved_by, resolution)
SELECT id, 'artist', artist_id, proposal, created_at, created_by, resolved_at, resolved_by, resolution
FROM artist_proposals;

INSERT INTO proposals (id, kind, extra_id, proposal, was, created_at, created_by, resolved_at, resolved_by, resolution)
SELECT id, 'lost_song', extra_id, proposal, facts_was, created_at, created_by, resolved_at, resolved_by, resolution
FROM lost_song_proposals;

DROP TABLE account_proposals;
DROP TABLE artist_proposals;
DROP TABLE lost_song_proposals;

-- Proposing the same thing again is a no-op while the first is open: one open proposal per
-- key on an artist or a lost song, and one per key among the account ones with no artist.
CREATE UNIQUE INDEX proposals_open_key
    ON proposals (kind, (COALESCE(artist_id, extra_id, '00000000-0000-0000-0000-000000000000'::uuid)), (proposal ->> 'key'))
    WHERE resolved_at IS NULL;
CREATE INDEX proposals_open_idx ON proposals (id DESC) WHERE resolved_at IS NULL;
CREATE INDEX proposals_account_idx ON proposals (platform, account);
CREATE INDEX proposals_artist_idx ON proposals (artist_id);
CREATE INDEX proposals_extra_idx ON proposals (extra_id);

-- Seen with the artist and the lost song it's about, or by anyone when it's about neither
-- (an account nobody holds).
ALTER TABLE proposals ENABLE ROW LEVEL SECURITY;
CREATE POLICY visible ON proposals TO acetate_app
    USING ((artist_id IS NULL OR EXISTS (SELECT 1 FROM artists a WHERE a.id = artist_id))
       AND (extra_id IS NULL OR EXISTS (SELECT 1 FROM extras e WHERE e.id = extra_id)));
REVOKE DELETE ON proposals FROM acetate_app;
