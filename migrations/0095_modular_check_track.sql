-- Split `check_track()` into small, single-purpose helpers so future migrations can
-- change one rule (e.g. what counts as a weak source, or how the main album is chosen)
-- without copy-pasting the whole function and risking drift across rules.

-- The main album of a track, as the catalog chooses it: a real album before a single,
-- then the oldest unmerged one.
CREATE OR REPLACE FUNCTION track_main_album(p_track uuid) RETURNS uuid
LANGUAGE sql STABLE SET search_path = public, pg_temp
AS $$
    SELECT at.album_id
    FROM album_tracks at
    JOIN albums a ON a.id = at.album_id AND a.merged_into IS NULL
    WHERE at.track_id = p_track
    ORDER BY a.kind = 'single', a.id
    LIMIT 1
$$;
REVOKE EXECUTE ON FUNCTION track_main_album(uuid) FROM PUBLIC;

-- Whether a title looks like it still has artist or producer credits in it
-- ("Song (feat. Ann)", "Song w/ Ann", "Song [prod. Bo]", but not "w/o").
-- Kept in sync with `clients/core/src/title_credits`.
CREATE OR REPLACE FUNCTION track_has_credits_in_title(p_title text) RETURNS boolean
LANGUAGE sql IMMUTABLE SET search_path = public, pg_temp
AS $$
    SELECT p_title ~* '(^|[[:space:](\[{-])(feat\.?|ft\.?|featuring|w/(?!o)|prod\.?|produced by)([[:space:]]|$)'
$$;
REVOKE EXECUTE ON FUNCTION track_has_credits_in_title(text) FROM PUBLIC;

-- Whether a track has at least one source specific enough to trace where it came from:
-- any non-trashed source other than `unknown` or a bare `custom` source (whose newest
-- snapshot has neither a description nor a url).
CREATE OR REPLACE FUNCTION track_has_strong_source(p_track uuid) RETURNS boolean
LANGUAGE sql STABLE SET search_path = public, pg_temp
AS $$
    SELECT EXISTS (
        SELECT 1 FROM sources s
        WHERE s.track_id = p_track AND s.trashed_at IS NULL
          AND s.platform <> 'unknown'
          AND NOT (s.platform = 'custom' AND COALESCE((
              SELECT COALESCE(btrim(ss.data ->> 'description'), '') = ''
                 AND COALESCE(btrim(ss.data ->> 'url'), '') = ''
              FROM source_snapshots ss WHERE ss.source_id = s.id
              ORDER BY ss.captured_at DESC, ss.id DESC LIMIT 1
          ), true))
    )
$$;
REVOKE EXECUTE ON FUNCTION track_has_strong_source(uuid) FROM PUBLIC;

-- All automatic review conditions currently met by `p_track` (empty for missing or
-- merged tracks). Filtering by `vocabulary` (`automatic` and `checked`) and flag
-- reconciliation stay in `check_track()`.
CREATE OR REPLACE FUNCTION track_lacks(p_track uuid) RETURNS text[]
LANGUAGE plpgsql STABLE SET search_path = public, pg_temp
AS $$
DECLARE
    t record;
    main_album uuid;
    lacks text[] := '{}';
BEGIN
    SELECT id, title, release_date, merged_into INTO t FROM tracks WHERE id = p_track;
    IF NOT FOUND OR t.merged_into IS NOT NULL THEN
        RETURN lacks;
    END IF;

    main_album := track_main_album(p_track);

    IF btrim(t.title) = '' THEN
        lacks := lacks || 'missing_title'::text;
    END IF;
    IF track_has_credits_in_title(t.title) THEN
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
    IF NOT track_has_strong_source(p_track) THEN
        lacks := lacks || 'weak_source'::text;
    END IF;

    RETURN lacks;
END
$$;
REVOKE EXECUTE ON FUNCTION track_lacks(uuid) FROM PUBLIC;

CREATE OR REPLACE FUNCTION check_track(p_track uuid) RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = public, pg_temp
AS $$
DECLARE
    lacks text[];
    missing text[];
    before text[];
BEGIN
    IF NOT EXISTS (SELECT 1 FROM tracks WHERE id = p_track) THEN
        RETURN;
    END IF;

    lacks := track_lacks(p_track);

    -- Only what's checked for.
    missing := ARRAY(SELECT k.word FROM vocabulary k
                     WHERE k.list = 'review_kind'
                       AND (k.data ->> 'automatic')::boolean
                       AND (k.data ->> 'checked')::boolean
                       AND k.word = ANY (lacks));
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
