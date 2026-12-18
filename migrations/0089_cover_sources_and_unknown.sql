-- Covers can have structured external sources (like tracks, albums, artists, groupings and
-- lost songs), and "unknown" becomes its own source platform instead of custom{label:"unknown"}.

-- ---- Sources: a cover can have them ----
ALTER TABLE sources ADD COLUMN cover_id uuid REFERENCES covers (id) ON DELETE CASCADE;
ALTER TABLE sources DROP CONSTRAINT sources_check;
ALTER TABLE sources ADD CONSTRAINT sources_check
    CHECK (num_nonnulls(track_id, album_id, artist_id, grouping_id, extra_id, cover_id) = 1);
DROP INDEX sources_external_id_key;
CREATE UNIQUE INDEX sources_external_id_key
    ON sources ((COALESCE(track_id, album_id, artist_id, grouping_id, extra_id, cover_id)), platform, external_id)
    WHERE external_id IS NOT NULL;
CREATE INDEX sources_cover_idx ON sources (cover_id) WHERE cover_id IS NOT NULL;

DROP POLICY visible ON sources;
CREATE POLICY visible ON sources TO acetate_app USING (
    (track_id IS NOT NULL AND EXISTS (SELECT 1 FROM tracks t WHERE t.id = track_id))
    OR (album_id IS NOT NULL AND EXISTS (SELECT 1 FROM albums al WHERE al.id = album_id))
    OR (artist_id IS NOT NULL AND EXISTS (SELECT 1 FROM artists a WHERE a.id = artist_id))
    OR (grouping_id IS NOT NULL AND EXISTS (SELECT 1 FROM groupings g WHERE g.id = grouping_id))
    OR (extra_id IS NOT NULL AND EXISTS (SELECT 1 FROM extras e WHERE e.id = extra_id))
    OR (cover_id IS NOT NULL AND EXISTS (SELECT 1 FROM covers c WHERE c.id = cover_id))
);

-- ---- "unknown" platform: treated as a weak source ----
CREATE OR REPLACE FUNCTION check_track(p_track uuid) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = public, pg_temp
AS $$
DECLARE
    t record;
    main_album uuid;
    lacks text[] := '{}';
    missing text[];
    before text[];
BEGIN
    SELECT id, title, release_date, merged_into INTO t FROM tracks WHERE id = p_track;
    IF NOT FOUND THEN
        RETURN;
    END IF;
    IF t.merged_into IS NULL THEN
        -- The main album, as the catalog chooses it: a real album before a single, then
        -- the oldest.
        SELECT at.album_id INTO main_album
        FROM album_tracks at
        JOIN albums a ON a.id = at.album_id AND a.merged_into IS NULL
        WHERE at.track_id = p_track
        ORDER BY a.kind = 'single', a.id
        LIMIT 1;
        IF btrim(t.title) = '' THEN
            lacks := lacks || 'missing_title'::text;
        END IF;
        IF t.title ~* '(^|[[:space:](\[{-])(feat\.?|ft\.?|featuring|w/(?!o)|prod\.?|produced by)([[:space:]]|$)' THEN
            lacks := lacks || 'credits_in_title'::text;
        END IF;
        IF NOT EXISTS (SELECT 1 FROM track_credits WHERE track_id = p_track) THEN
            lacks := lacks || 'missing_artists'::text;
        END IF;
        IF main_album IS NULL THEN
            lacks := lacks || 'missing_album'::text;
        END IF;
        IF NOT EXISTS (
            SELECT 1 FROM covers
            WHERE trashed_at IS NULL AND (track_id = p_track OR (main_album IS NOT NULL AND album_id = main_album))
        ) THEN
            lacks := lacks || 'missing_cover'::text;
        END IF;
        IF COALESCE(btrim(t.release_date), '') = '' THEN
            lacks := lacks || 'missing_date'::text;
        END IF;
        IF NOT EXISTS (
            SELECT 1 FROM sources s
            WHERE s.track_id = p_track AND s.trashed_at IS NULL
              AND s.platform <> 'unknown'
              AND NOT (s.platform = 'custom' AND (
                  SELECT COALESCE(btrim(ss.data ->> 'description'), '') = '' AND COALESCE(btrim(ss.data ->> 'url'), '') = ''
                  FROM source_snapshots ss WHERE ss.source_id = s.id
                  ORDER BY ss.captured_at DESC, ss.id DESC LIMIT 1
              ))
        ) THEN
            lacks := lacks || 'weak_source'::text;
        END IF;
    END IF;
    -- Only what's checked for.
    missing := ARRAY(SELECT k.word FROM vocabulary k
                     WHERE k.list = 'review_kind' AND (k.data ->> 'automatic')::boolean AND (k.data ->> 'checked')::boolean AND k.word = ANY (lacks));
    before := COALESCE((SELECT m.missing FROM track_missing m WHERE m.track_id = p_track), '{}');

    -- Newly found: flagged.
    INSERT INTO review_flags (kind, track_id)
    SELECT k, p_track FROM unnest(missing) k
    WHERE k <> ALL (before)
    ON CONFLICT (track_id, kind) WHERE resolved_at IS NULL AND kind IN (
        'missing_title', 'missing_artists', 'missing_album', 'missing_cover', 'missing_date', 'credits_in_title',
        'weak_source'
    ) DO NOTHING;
    -- Gone (or not checked anymore): its open flag is settled.
    UPDATE review_flags f
    SET resolved_at = now(), resolved_by = current_app_user(), resolution = 'fixed'
    FROM vocabulary k
    WHERE f.track_id = p_track AND f.resolved_at IS NULL
      AND k.list = 'review_kind' AND k.word = f.kind AND (k.data ->> 'automatic')::boolean AND f.kind <> ALL (missing);

    INSERT INTO track_missing (track_id, missing) VALUES (p_track, missing)
    ON CONFLICT (track_id) DO UPDATE SET missing = EXCLUDED.missing
    WHERE track_missing.missing IS DISTINCT FROM EXCLUDED.missing;
END
$$;

-- ---- Migrate existing custom { label: "unknown" } (without url) to platform = 'unknown' ----
WITH unknown_sources AS (
    SELECT s.id
    FROM sources s
    WHERE s.platform = 'custom'
      AND (
          SELECT lower(btrim(COALESCE(ss.data ->> 'label', ''))) = 'unknown'
             AND COALESCE(btrim(ss.data ->> 'url'), '') = ''
          FROM source_snapshots ss
          WHERE ss.source_id = s.id
          ORDER BY ss.captured_at DESC, ss.id DESC
          LIMIT 1
      )
),
updated_snaps AS (
    UPDATE source_snapshots ss
    SET data = ss.data - 'label'
    FROM unknown_sources u
    WHERE ss.source_id = u.id
)
UPDATE sources s
SET platform = 'unknown'
FROM unknown_sources u
WHERE s.id = u.id;
