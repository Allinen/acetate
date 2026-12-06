-- A cover staged by a tool in an open track proposal is readable by anyone who can adopt
-- that proposal (the track's visibility is already enforced by `review_flags`'s RLS).
CREATE POLICY proposed ON staged_covers FOR SELECT TO acetate_app
    USING (EXISTS (
        SELECT 1 FROM review_flags f
        WHERE f.kind = 'proposal'
          AND f.resolved_at IS NULL
          AND f.related -> 'covers' @> jsonb_build_array(jsonb_build_object('staged', staged_covers.blob_sha256))
    ));
