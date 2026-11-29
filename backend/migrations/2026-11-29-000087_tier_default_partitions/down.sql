ALTER TABLE tiering_health
    DROP COLUMN IF EXISTS default_caught_up_at,
    DROP COLUMN IF EXISTS default_last_sweep_at,
    DROP COLUMN IF EXISTS default_rows_moved;
DROP TABLE IF EXISTS tier_default_batches;
