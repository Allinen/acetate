-- Perceptual image prints, quality telemetry, and duplicate cover detection & merge audit.

CREATE TABLE cover_prints (
    blob_sha256        text PRIMARY KEY CHECK (blob_sha256 ~ '^[0-9a-f]{64}$'),
    width              integer NOT NULL,
    height             integer NOT NULL,
    size_bytes         bigint NOT NULL,
    mime               text NOT NULL,
    phash              bigint NOT NULL,
    dhash              bigint NOT NULL,
    crop_phash         bigint,
    color_sig          bytea NOT NULL,
    bpp                real NOT NULL,
    jpeg_quality       smallint,
    chroma_subsampling text,
    hf_ratio           real NOT NULL,
    blockiness         real NOT NULL,
    likely_upscaled    boolean NOT NULL,
    has_jpeg_artifacts boolean NOT NULL,
    computed_at        timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE cover_duplicates (
    id            uuid PRIMARY KEY DEFAULT uuidv7(),
    blob_a        text NOT NULL CHECK (blob_a ~ '^[0-9a-f]{64}$'),
    blob_b        text NOT NULL CHECK (blob_b ~ '^[0-9a-f]{64}$'),
    match_kind    text NOT NULL CHECK (match_kind IN ('visual_duplicate', 'variant')),
    phash_dist    smallint NOT NULL,
    dhash_dist    smallint NOT NULL,
    color_dist    real NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    resolved_at   timestamptz,
    resolved_by   uuid REFERENCES users (id),
    resolution    text,
    winner_sha256 text,
    CHECK (blob_a < blob_b),
    UNIQUE (blob_a, blob_b)
);

CREATE INDEX cover_duplicates_open_idx ON cover_duplicates (created_at DESC)
    WHERE resolved_at IS NULL;

CREATE TABLE cover_merges (
    id            uuid PRIMARY KEY DEFAULT uuidv7(),
    winner_sha256 text NOT NULL CHECK (winner_sha256 ~ '^[0-9a-f]{64}$'),
    loser_sha256  text NOT NULL CHECK (loser_sha256 ~ '^[0-9a-f]{64}$'),
    details       jsonb NOT NULL,
    merged_by     uuid REFERENCES users (id),
    merged_at     timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE cover_prints ENABLE ROW LEVEL SECURITY;
CREATE POLICY visible ON cover_prints FOR SELECT TO acetate_app
    USING (
        EXISTS (SELECT 1 FROM covers c WHERE c.blob_sha256 = cover_prints.blob_sha256 AND c.trashed_at IS NULL)
    );

ALTER TABLE cover_duplicates ENABLE ROW LEVEL SECURITY;
CREATE POLICY visible ON cover_duplicates TO acetate_app
    USING (
        EXISTS (SELECT 1 FROM covers c WHERE c.blob_sha256 = blob_a AND c.trashed_at IS NULL)
        AND EXISTS (SELECT 1 FROM covers c WHERE c.blob_sha256 = blob_b AND c.trashed_at IS NULL)
    );

ALTER TABLE cover_merges ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON cover_merges FROM acetate_app;
