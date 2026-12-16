-- Automatic/hybrid playlist rules (JSON array of {query, exclude, pins}) and saved sort order.
ALTER TABLE playlists
    ADD COLUMN rules JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN sort TEXT;
