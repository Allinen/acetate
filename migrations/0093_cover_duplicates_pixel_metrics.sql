-- Persist 128×128 pixel comparison metrics from acetate-imageprint on cover_duplicates
-- so practically identical covers can be identified and bulk-merged independently of
-- quality_score recommendations. Existing open rows have NULL metrics and are backfilled
-- on the next duplicate-covers health check.

ALTER TABLE cover_duplicates
    ADD COLUMN ssim real,
    ADD COLUMN p02_ssim real,
    ADD COLUMN mae real,
    ADD COLUMN mean_chroma real,
    ADD COLUMN p98_chroma real;
