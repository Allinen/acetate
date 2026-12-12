-- Album proposals: suggested source additions and removals on an album (`kind = 'album'`).
ALTER TABLE proposals ADD COLUMN album_id uuid REFERENCES albums (id);

ALTER TABLE proposals DROP CONSTRAINT proposals_kind_columns;
ALTER TABLE proposals ADD CONSTRAINT proposals_kind_columns CHECK (
    CASE kind
        WHEN 'artist'    THEN artist_id IS NOT NULL AND album_id IS NULL AND extra_id IS NULL AND platform IS NULL AND account IS NULL
        WHEN 'album'     THEN album_id IS NOT NULL AND artist_id IS NULL AND extra_id IS NULL AND platform IS NULL AND account IS NULL
        WHEN 'account'   THEN album_id IS NULL AND extra_id IS NULL AND platform IS NOT NULL AND account IS NOT NULL
        WHEN 'lost_song' THEN extra_id IS NOT NULL AND artist_id IS NULL AND album_id IS NULL AND platform IS NULL AND account IS NULL
        ELSE false
    END
);

DROP INDEX proposals_open_key;
CREATE UNIQUE INDEX proposals_open_key
    ON proposals (kind, (COALESCE(artist_id, album_id, extra_id, '00000000-0000-0000-0000-000000000000'::uuid)), (proposal ->> 'key'))
    WHERE resolved_at IS NULL;

CREATE INDEX proposals_album_idx ON proposals (album_id);

DROP POLICY visible ON proposals;
CREATE POLICY visible ON proposals TO acetate_app
    USING ((artist_id IS NULL OR EXISTS (SELECT 1 FROM artists a WHERE a.id = artist_id))
       AND (album_id IS NULL OR EXISTS (SELECT 1 FROM albums al WHERE al.id = album_id))
       AND (extra_id IS NULL OR EXISTS (SELECT 1 FROM extras e WHERE e.id = extra_id)));
