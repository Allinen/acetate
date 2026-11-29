-- Account proposals about an account nobody in the library holds (`change: "group"`): a
-- tool judged it a reposter's or a label's from its uploads, before any of them were
-- ingested, and adopting it makes the grouping that will hold it. Those have no artist.
ALTER TABLE account_proposals ALTER COLUMN artist_id DROP NOT NULL;

-- Still one open proposal per key on an artist, and one per key among those with none.
DROP INDEX account_proposals_open_key;
CREATE UNIQUE INDEX account_proposals_open_key
    ON account_proposals ((COALESCE(artist_id, '00000000-0000-0000-0000-000000000000'::uuid)), (proposal ->> 'key'))
    WHERE resolved_at IS NULL;

-- Seen with the artist it's about, or by anyone when it's about no artist.
DROP POLICY visible ON account_proposals;
CREATE POLICY visible ON account_proposals TO acetate_app
    USING (artist_id IS NULL OR EXISTS (SELECT 1 FROM artists a WHERE a.id = artist_id));
