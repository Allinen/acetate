-- Invalidate cached effective_side values computed before scale-invariant edge-sharpness
-- analysis so the next duplicate-covers health check automatically re-analyzes them.

UPDATE cover_prints
SET effective_side = NULL;
