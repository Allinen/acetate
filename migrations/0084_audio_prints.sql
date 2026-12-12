-- Audio prints (`acetate-audioprint`) and coarse constellation hashes (`K = 16`) for
-- whole-library audio duplicate detection. Print binaries live on disk under
-- `<volume>/prints/ab/cd/<sha256>` (alongside `<sha256>.pdh` unthinned hashes).

CREATE TABLE audio_prints (
    id         bigserial PRIMARY KEY,
    sha256     text NOT NULL UNIQUE CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    format     integer NOT NULL,
    pd_profile integer NOT NULL,
    volume     text NOT NULL CHECK (volume ~ '^[a-z0-9_-]+$'),
    size_bytes bigint NOT NULL,
    hash_count integer NOT NULL,
    info       jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE audio_print_hashes (
    hash         integer NOT NULL,
    print_id     bigint NOT NULL REFERENCES audio_prints (id) ON DELETE CASCADE,
    offset_frame integer NOT NULL
);

CREATE INDEX audio_print_hashes_hash_idx ON audio_print_hashes (hash);
CREATE INDEX audio_print_hashes_print_idx ON audio_print_hashes (print_id);

-- Internal tables: accessed via `db::as_system`, never directly by `acetate_app`.
ALTER TABLE audio_prints ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON audio_prints FROM acetate_app;
ALTER TABLE audio_print_hashes ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON audio_print_hashes FROM acetate_app;
