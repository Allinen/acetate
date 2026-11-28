-- Account proposals: a tool's suggestion about whose a platform account is (a SoundCloud
-- user, say), for a person to adopt or reject on the Review page. Either the account is the
-- artist's own and belongs on it (`add`), or the artist holds an account that isn't its own
-- (a reposter's, a label's, a collective's, or another artist's) and it moves (`move`): off
-- the artist, onto the right artist or onto a grouping, which then holds the tracks that came
-- from it.
--
-- A table of its own rather than review flags (0070's track proposals): those are a track's,
-- and everything that lists them (the Review page, the catalog's issues) is built on that.
--
-- `proposal` is what the tool sent (see `db::account_proposals::Proposal`); `artist_id`,
-- `platform` and `account` are copied out of it to find them. Like review flags, rows are
-- settled, never deleted: a rejection's reason stays, for the tool to read before it
-- proposes again.
CREATE TABLE account_proposals (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    artist_id   uuid NOT NULL REFERENCES artists (id),
    platform    text NOT NULL,
    account     text NOT NULL,
    proposal    jsonb NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    created_by  uuid REFERENCES users (id) ON DELETE SET NULL DEFAULT current_app_user(),
    resolved_at timestamptz,
    resolved_by uuid REFERENCES users (id) ON DELETE SET NULL,
    resolution  text NOT NULL DEFAULT ''
);

-- Proposing the same thing again is a no-op while the first is open.
CREATE UNIQUE INDEX account_proposals_open_key ON account_proposals (artist_id, (proposal ->> 'key'))
    WHERE resolved_at IS NULL;
CREATE INDEX account_proposals_open_idx ON account_proposals (id DESC) WHERE resolved_at IS NULL;
CREATE INDEX account_proposals_account_idx ON account_proposals (platform, account);

-- Seen with the artist it's about.
ALTER TABLE account_proposals ENABLE ROW LEVEL SECURITY;
CREATE POLICY visible ON account_proposals TO acetate_app
    USING (EXISTS (SELECT 1 FROM artists a WHERE a.id = artist_id));
REVOKE DELETE ON account_proposals FROM acetate_app;

-- A track ingest put in a reposter's or a label's grouping (its file came from their account):
-- nobody is credited as them, so who made the song is for a person (or a tool's proposal) to
-- say. Settled when the track's credits are edited.
INSERT INTO vocabulary (list, word, label, description, locked, position, data)
SELECT 'review_kind', 'reposted', 'Reposted', 'Came from a reposter''s or a label''s account: who made it?', true,
       COALESCE(max(position), 0) + 1, jsonb_build_object('automatic', false, 'checked', true)
FROM vocabulary WHERE list = 'review_kind';
