-- What became a track, album or artist: itself and everything merged into it, following merges of
-- merges. The other way round from `final_track`/`final_album`/`final_artist`: x is in
-- `merged_tracks(t)` exactly when `final_track(x) = t`. It lets a page find what's linked to it
-- (extras, lost songs) through the links' indexes, where `final_*()` would have to be run on every
-- link there is. Nothing for an id that was merged into something else, as `final_*` never gives one.
-- SECURITY DEFINER for the same reason as `final_*`: merged rows are hidden from the app.
-- ROWS 2: most things were never merged, and the planner should reach for the links' indexes.
CREATE FUNCTION merged_tracks(p_track uuid) RETURNS SETOF uuid
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp ROWS 2
AS $$
    WITH RECURSIVE tree (id, depth) AS (
        SELECT id, 0 FROM tracks WHERE id = p_track AND merged_into IS NULL
        UNION ALL
        SELECT t.id, tree.depth + 1 FROM tree JOIN tracks t ON t.merged_into = tree.id WHERE tree.depth < 50
    )
    SELECT id FROM tree
$$;
GRANT EXECUTE ON FUNCTION merged_tracks(uuid) TO acetate_app;

CREATE FUNCTION merged_albums(p_album uuid) RETURNS SETOF uuid
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp ROWS 2
AS $$
    WITH RECURSIVE tree (id, depth) AS (
        SELECT id, 0 FROM albums WHERE id = p_album AND merged_into IS NULL
        UNION ALL
        SELECT a.id, tree.depth + 1 FROM tree JOIN albums a ON a.merged_into = tree.id WHERE tree.depth < 50
    )
    SELECT id FROM tree
$$;
GRANT EXECUTE ON FUNCTION merged_albums(uuid) TO acetate_app;

CREATE FUNCTION merged_artists(p_artist uuid) RETURNS SETOF uuid
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp ROWS 2
AS $$
    WITH RECURSIVE tree (id, depth) AS (
        SELECT id, 0 FROM artists WHERE id = p_artist AND merged_into IS NULL
        UNION ALL
        SELECT a.id, tree.depth + 1 FROM tree JOIN artists a ON a.merged_into = tree.id WHERE tree.depth < 50
    )
    SELECT id FROM tree
$$;
GRANT EXECUTE ON FUNCTION merged_artists(uuid) TO acetate_app;
