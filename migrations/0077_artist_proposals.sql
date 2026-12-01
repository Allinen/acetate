-- Artist proposals: a tool's suggestion for an edit to an artist (a new name, extra aliases,
-- another artist to merge into it), for a person to adopt or reject on the Review page.
-- Nothing changes until it's adopted. The same idea as track proposals (0070) and account
-- proposals (0074), in a table of its own because what they're about is the artist, not a
-- track's flags.
--
-- `proposal` is what the tool sent (see `db::artist_proposals::Proposal`); `artist_id` is
-- copied out of it to find them. Like the others, rows are settled, never deleted: a
-- rejection's reason stays, for the tool to read before it proposes again.
CREATE TABLE artist_proposals (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    artist_id   uuid NOT NULL REFERENCES artists (id),
    proposal    jsonb NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    created_by  uuid REFERENCES users (id) ON DELETE SET NULL DEFAULT current_app_user(),
    resolved_at timestamptz,
    resolved_by uuid REFERENCES users (id) ON DELETE SET NULL,
    resolution  text NOT NULL DEFAULT ''
);

-- Proposing the same thing again is a no-op while the first is open.
CREATE UNIQUE INDEX artist_proposals_open_key ON artist_proposals (artist_id, (proposal ->> 'key'))
    WHERE resolved_at IS NULL;
CREATE INDEX artist_proposals_open_idx ON artist_proposals (id DESC) WHERE resolved_at IS NULL;

-- Seen with the artist it's about.
ALTER TABLE artist_proposals ENABLE ROW LEVEL SECURITY;
CREATE POLICY visible ON artist_proposals TO acetate_app
    USING (EXISTS (SELECT 1 FROM artists a WHERE a.id = artist_id));
REVOKE DELETE ON artist_proposals FROM acetate_app;
