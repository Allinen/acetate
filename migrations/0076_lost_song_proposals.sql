-- Lost song proposals: a tool's suggestion of what a lost song (an extra of kind
-- `lost_song`, 0072) lacks: more places it was (sources), and the release date and length
-- one of them shows, for a person to adopt or reject on the Review page. A table of its own,
-- as account proposals (0074) are: review flags are a track's.
--
-- `proposal` is what the tool sent, less what the lost song had already (see
-- `db::lost_song_proposals::Proposal`). `facts_was` is the lost song's date and length as they
-- were when proposed, for those the proposal changes: adopting is refused as stale when
-- someone has changed them since. Rows are settled, never deleted: a rejection's reason
-- stays, for the tool to read before it proposes again.
CREATE TABLE lost_song_proposals (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    extra_id    uuid NOT NULL REFERENCES extras (id),
    proposal    jsonb NOT NULL,
    facts_was   jsonb NOT NULL DEFAULT '{}',
    created_at  timestamptz NOT NULL DEFAULT now(),
    created_by  uuid REFERENCES users (id) ON DELETE SET NULL DEFAULT current_app_user(),
    resolved_at timestamptz,
    resolved_by uuid REFERENCES users (id) ON DELETE SET NULL,
    resolution  text NOT NULL DEFAULT ''
);

-- Proposing the same thing again is a no-op while the first is open.
CREATE UNIQUE INDEX lost_song_proposals_open_key ON lost_song_proposals (extra_id, (proposal ->> 'key'))
    WHERE resolved_at IS NULL;
CREATE INDEX lost_song_proposals_open_idx ON lost_song_proposals (id DESC) WHERE resolved_at IS NULL;
CREATE INDEX lost_song_proposals_extra_idx ON lost_song_proposals (extra_id);

-- Seen with the lost song it's about.
ALTER TABLE lost_song_proposals ENABLE ROW LEVEL SECURITY;
CREATE POLICY visible ON lost_song_proposals TO acetate_app
    USING (EXISTS (SELECT 1 FROM extras e WHERE e.id = extra_id));
REVOKE DELETE ON lost_song_proposals FROM acetate_app;
