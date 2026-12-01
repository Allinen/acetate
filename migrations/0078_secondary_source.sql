-- Whether a source is a secondary one for what it belongs to: a copy that someone other than
-- the maker posted (a re-upload, a repost, a fan archive), not where the maker released it.
-- It matters to whoever reads the source's dates or deletions: a re-upload's date is not a
-- release date, and it going away is not the maker taking the song down.
--
-- It's said by whoever adds the source (ingest's description, a proposal): an account can
-- post its own songs and other people's side by side, so it can't be told from the account.
-- NULL: nobody has said. That is not the same as false, which says it's the maker's own.
ALTER TABLE sources ADD COLUMN secondary_source boolean;
