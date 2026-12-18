-- Store multi-scale estimated effective shorter-side resolution on cover_prints.
-- Existing rows have NULL and are automatically backfilled on the next duplicate-covers health check.

ALTER TABLE cover_prints
    ADD COLUMN effective_side integer;
