-- Late rows in each tiered table's DEFAULT partition now go to cold storage.
--
-- A row whose `occurred_at` falls in a day whose partition `sauron-tier` has
-- already exported and dropped lands in `<table>_default`, and nothing ever
-- moved it on: the drop step only drops dated partitions. Measured on a
-- production host (events.oodi.iq, 28-29 Nov 2026), the three DEFAULT
-- partitions held ~21 GB of rows from 8 Aug to 23 Nov, all older than the hot
-- window: transactions_default 9.6 GB (7.76M rows), analytics_events_default
-- 7.6 GB (4.06M), error_events_default 3.7 GB (1.0M).
--
-- `sauron-tier` now sweeps them: it copies a bounded batch of such rows to one
-- new Parquet file under the same `app_id=/year=/month=` directory every
-- cold reader already globs, then deletes exactly the rows that file holds.
--
-- ## Why a ledger
--
-- The copy and the delete are in two systems, so a crash can land between
-- them. One row per batch here says how far each batch got, and the batch id
-- is in its file name (`late-<id>.parquet`), so the next run finishes the
-- batch it finds instead of exporting the same rows a second time:
--
--   exporting  the file is being written. If it is found in cold storage
--              after a crash the batch is finished from it, never exported
--              again; if not, the batch is abandoned
--   exported   the file is in cold storage; the rows it holds are being
--              deleted from Postgres, by the keys read back from the file
--   done       finished; `rows_deleted` says how many rows left Postgres
--   abandoned  no file reached cold storage; nothing left Postgres
--
-- The cross-tier day counts read the DEFAULT partition AND Parquet for the
-- same days. They read Parquet first and then leave out of the DEFAULT count
-- the rows of the still-open batches whose files that read saw, which needs
-- each batch's state and predicate below (see
-- `sauron_db::tier_default::cold_default_counts`).
--
-- A batch is one app's rows in `[range_start, range_end)` (inside one UTC
-- month) with `restored_pin_id IS NULL` and `received_at <= received_cutoff`.
CREATE TABLE tier_default_batches (
    id              UUID PRIMARY KEY,
    table_name      TEXT NOT NULL
        CHECK (table_name IN ('error_events', 'analytics_events', 'transactions')),
    app_id          UUID NOT NULL,
    range_start     TIMESTAMPTZ NOT NULL,
    range_end       TIMESTAMPTZ NOT NULL,
    received_cutoff TIMESTAMPTZ NOT NULL,
    state           TEXT NOT NULL DEFAULT 'exporting'
        CHECK (state IN ('exporting', 'exported', 'done', 'abandoned')),
    -- Rows in the batch's Parquet file, once it is in cold storage.
    rows_exported   BIGINT,
    -- Rows the batch removed from the DEFAULT partition.
    rows_deleted    BIGINT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at     TIMESTAMPTZ,
    CHECK (range_start < range_end)
);

-- The open batches, which the sweep finishes before starting a new one.
-- Almost always empty.
CREATE INDEX tier_default_batches_open_idx
    ON tier_default_batches (table_name, app_id)
    WHERE state IN ('exporting', 'exported');

-- Pruning finished batches.
CREATE INDEX tier_default_batches_finished_idx
    ON tier_default_batches (finished_at)
    WHERE finished_at IS NOT NULL;

-- What the sweep has done, beside the rest of each table's tiering health.
ALTER TABLE tiering_health
    -- Rows moved from the DEFAULT partition to cold storage, all time.
    ADD COLUMN default_rows_moved    BIGINT NOT NULL DEFAULT 0,
    -- When the sweep last ran for this table.
    ADD COLUMN default_last_sweep_at TIMESTAMPTZ,
    -- When a sweep last found nothing more it was allowed to move.
    ADD COLUMN default_caught_up_at  TIMESTAMPTZ;
