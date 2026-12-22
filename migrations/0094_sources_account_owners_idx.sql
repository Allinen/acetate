-- Partial index for artist/grouping account lookups (db::sources::accounts,
-- db::sources::accounts_without_id) so Postgres skips track/album/extra/cover rows
-- and their RLS visible checks.
CREATE INDEX sources_account_owners_idx
    ON sources (platform, external_id)
    WHERE (artist_id IS NOT NULL OR grouping_id IS NOT NULL) AND trashed_at IS NULL;
