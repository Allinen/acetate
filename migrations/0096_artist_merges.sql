-- Every artist merge, with a record of what it moved (`moved`, see `ArtistMergeRecord` in
-- src/db/revisions.rs), who merged it and why — matching `track_merges` (0010/0011) and
-- `album_merges` (0022).
CREATE TABLE artist_merges (
    id             uuid PRIMARY KEY DEFAULT uuidv7(),
    into_artist_id uuid NOT NULL REFERENCES artists (id),
    from_artist_id uuid NOT NULL REFERENCES artists (id),
    keep_name      boolean NOT NULL,
    merged_at      timestamptz NOT NULL DEFAULT now(),
    merged_by      uuid DEFAULT current_app_user() REFERENCES users (id) ON DELETE SET NULL,
    reason         text NOT NULL DEFAULT '',
    moved          jsonb NOT NULL,
    undone_at      timestamptz,
    undone_by      uuid REFERENCES users (id) ON DELETE SET NULL
);

CREATE INDEX artist_merges_into_idx ON artist_merges (into_artist_id);

-- Visible with the artist merged into. Written by the merge, as the system.
ALTER TABLE artist_merges ENABLE ROW LEVEL SECURITY;
CREATE POLICY visible ON artist_merges TO acetate_app
    USING (EXISTS (SELECT 1 FROM artists a WHERE a.id = into_artist_id));
REVOKE UPDATE, DELETE ON artist_merges FROM acetate_app;
