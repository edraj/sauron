//! The Postgres half of `sauron-tier`'s DEFAULT-partition sweep (migration
//! 000087): the batch ledger, how a batch is chosen and deleted, and the read
//! the cross-tier day counts make while one is in flight.
//!
//! # What the sweep is for
//!
//! A row whose `occurred_at` falls in a day whose dated partition has already
//! been exported and dropped lands in `<table>_default`, and the tier's drop
//! step never touches that partition. Such rows stayed in Postgres for good —
//! ~21 GB on one production host — so the sweep moves them to cold storage
//! the way a partition drop would: copy to Parquet first, delete second, and
//! delete only what the copy provably holds.
//!
//! # Which rows a batch takes
//!
//! One app's rows of `<table>_default` in `[range_start, range_end)` with
//! `restored_pin_id IS NULL` and `received_at <= received_cutoff`, where:
//!
//! * the range lies below [`sweep_bound`], the table's `dropped_thru`: the
//!   days whose partitions are gone, which no rollup rebuild reads again
//!   (`rollups::fold::tier_dropped_floor` and `issue_stats`' floor are the
//!   same column);
//! * the range overlaps no `tier_pins` row, expired or not. A pinned range is
//!   served from Postgres, so moving its rows to Parquet would hide them, and
//!   the restore that owns it may be about to insert the same keys;
//! * restored rows are never taken: they are already in Parquet;
//! * `received_cutoff` is the rollup fold's watermark, the same interlock the
//!   partition export obeys: a row leaves Postgres only once the fold has had
//!   the chance to count it;
//! * at most one UTC month, because the cold layout is `app_id=/year=/month=`
//!   and a batch writes exactly one file.
//!
//! # Crash safety
//!
//! A batch is exported, then deleted, in two systems. The ledger row and the
//! file name (`late-<id>.parquet`) tie the two together, and every step is
//! re-entrant from the state the ledger records — see the migration for the
//! states and `sauron-tier`'s `default_sweep` for the order. The delete is by
//! the primary keys READ BACK FROM THE BATCH'S OWN FILE, so a row the file
//! does not hold cannot be deleted, whatever else changed meanwhile.

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Bool, Text, Timestamptz, Uuid as SqlUuid};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::repo::{is_restorable_table, DayCountRow};
use crate::schema::{tier_default_batches, tiering_state};

/// The batch's Parquet file is being written. Once the file is in cold
/// storage the batch is FINISHED, never exported again.
pub const STATE_EXPORTING: &str = "exporting";
/// The file is in cold storage; its rows are being deleted from Postgres.
pub const STATE_EXPORTED: &str = "exported";
/// Finished.
pub const STATE_DONE: &str = "done";
/// No file reached cold storage; nothing left Postgres.
pub const STATE_ABANDONED: &str = "abandoned";

/// Keys per `DELETE`. Each statement is its own transaction, so a batch of
/// any size is a series of short, bounded deletes.
const DELETE_CHUNK: usize = 5_000;

/// One row of `tier_default_batches`.
#[derive(Debug, Clone, PartialEq, Queryable, Selectable)]
#[diesel(table_name = tier_default_batches)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct LateBatch {
    pub id: Uuid,
    pub table_name: String,
    pub app_id: Uuid,
    pub range_start: DateTime<Utc>,
    pub range_end: DateTime<Utc>,
    pub received_cutoff: DateTime<Utc>,
    pub state: String,
    pub rows_exported: Option<i64>,
    pub rows_deleted: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// `table` if it is one of the tiered tables, else an error. Every statement
/// here interpolates the table name (a relation cannot be a bind parameter).
fn checked(table: &str) -> QueryResult<&str> {
    if is_restorable_table(table) {
        Ok(table)
    } else {
        Err(diesel::result::Error::QueryBuilderError(
            format!("{table} is not a tiered table").into(),
        ))
    }
}

/// The exclusive upper bound of what the sweep may take from `table`'s
/// DEFAULT partition: `dropped_thru`, capped at the watermark. `None` while
/// nothing has been dropped, which means nothing is below it.
///
/// `dropped_thru`, not the watermark: between the two lie days whose
/// partitions are exported but still in their drop grace, and those days can
/// still be rebuilt from raw rows by the rollup consistency repair, which
/// would then miss any row the sweep had moved.
pub async fn sweep_bound(
    conn: &mut AsyncPgConnection,
    table: &str,
) -> QueryResult<Option<DateTime<Utc>>> {
    let row: Option<(DateTime<Utc>, Option<DateTime<Utc>>)> = tiering_state::table
        .find(table)
        .select((tiering_state::watermark, tiering_state::dropped_thru))
        .first(conn)
        .await
        .optional()?;
    Ok(row.and_then(|(wm, dropped)| dropped.map(|d| d.min(wm))))
}

/// Every app id, in a stable order. Late rows are found per app because every
/// index on the tiered tables leads with `app_id`.
pub async fn app_ids(conn: &mut AsyncPgConnection) -> QueryResult<Vec<Uuid>> {
    crate::schema::apps::table
        .select(crate::schema::apps::id)
        .order(crate::schema::apps::id)
        .load(conn)
        .await
}

/// `table`'s batches that are not finished, oldest first.
pub async fn open_batches(
    conn: &mut AsyncPgConnection,
    table: &str,
) -> QueryResult<Vec<LateBatch>> {
    tier_default_batches::table
        .filter(tier_default_batches::table_name.eq(table))
        .filter(tier_default_batches::state.eq_any([STATE_EXPORTING, STATE_EXPORTED]))
        .order(tier_default_batches::created_at.asc())
        .select(LateBatch::as_select())
        .load(conn)
        .await
}

/// Record a new batch, in `exporting`, BEFORE anything is written for it. A
/// crash at any later point leaves this row behind to say what to finish.
pub async fn begin_batch(
    conn: &mut AsyncPgConnection,
    table: &str,
    app_id: Uuid,
    range: (DateTime<Utc>, DateTime<Utc>),
    received_cutoff: DateTime<Utc>,
) -> QueryResult<LateBatch> {
    diesel::insert_into(tier_default_batches::table)
        .values((
            tier_default_batches::id.eq(Uuid::new_v4()),
            tier_default_batches::table_name.eq(checked(table)?),
            tier_default_batches::app_id.eq(app_id),
            tier_default_batches::range_start.eq(range.0),
            tier_default_batches::range_end.eq(range.1),
            tier_default_batches::received_cutoff.eq(received_cutoff),
            tier_default_batches::state.eq(STATE_EXPORTING),
        ))
        .returning(LateBatch::as_returning())
        .get_result(conn)
        .await
}

/// `exporting` → `exported`, once the batch's file is in cold storage.
/// `false` when the batch was not in `exporting`: the caller must not delete.
pub async fn mark_exported(
    conn: &mut AsyncPgConnection,
    id: Uuid,
    rows_exported: i64,
) -> QueryResult<bool> {
    let n = diesel::update(
        tier_default_batches::table
            .find(id)
            .filter(tier_default_batches::state.eq(STATE_EXPORTING)),
    )
    .set((
        tier_default_batches::state.eq(STATE_EXPORTED),
        tier_default_batches::rows_exported.eq(Some(rows_exported)),
    ))
    .execute(conn)
    .await?;
    Ok(n == 1)
}

/// `exported` → `done`.
pub async fn mark_done(
    conn: &mut AsyncPgConnection,
    id: Uuid,
    rows_deleted: i64,
) -> QueryResult<bool> {
    let n = diesel::update(
        tier_default_batches::table
            .find(id)
            .filter(tier_default_batches::state.eq(STATE_EXPORTED)),
    )
    .set((
        tier_default_batches::state.eq(STATE_DONE),
        tier_default_batches::rows_deleted.eq(Some(rows_deleted)),
        tier_default_batches::finished_at.eq(Some(Utc::now())),
    ))
    .execute(conn)
    .await?;
    Ok(n == 1)
}

/// `exporting` → `abandoned`: no file of this batch is in cold storage, and
/// none of its rows left Postgres.
pub async fn mark_abandoned(conn: &mut AsyncPgConnection, id: Uuid) -> QueryResult<bool> {
    let n = diesel::update(
        tier_default_batches::table
            .find(id)
            .filter(tier_default_batches::state.eq(STATE_EXPORTING)),
    )
    .set((
        tier_default_batches::state.eq(STATE_ABANDONED),
        tier_default_batches::rows_deleted.eq(Some(0)),
        tier_default_batches::finished_at.eq(Some(Utc::now())),
    ))
    .execute(conn)
    .await?;
    Ok(n == 1)
}

/// Forget finished batches older than `before`. Their files stay: a file is
/// cold data like any other once its batch is done.
pub async fn prune_finished(
    conn: &mut AsyncPgConnection,
    before: DateTime<Utc>,
) -> QueryResult<usize> {
    diesel::delete(
        tier_default_batches::table
            .filter(tier_default_batches::finished_at.lt(before))
            .filter(tier_default_batches::state.eq_any([STATE_DONE, STATE_ABANDONED])),
    )
    .execute(conn)
    .await
}

#[derive(QueryableByName)]
struct At {
    #[diesel(sql_type = Timestamptz)]
    at: DateTime<Utc>,
}

/// The first instant of the UTC month after the one holding `t`.
fn next_month_start(t: DateTime<Utc>) -> DateTime<Utc> {
    let (y, m) = if t.month() == 12 {
        (t.year() + 1, 1)
    } else {
        (t.year(), t.month() + 1)
    };
    Utc.with_ymd_and_hms(y, m, 1, 0, 0, 0)
        .single()
        .expect("the first of a month is unambiguous in UTC")
}

/// The next batch's range for one app: `[start, end)` from the oldest row the
/// sweep may take at or after `from`, or `None` when there is none.
///
/// `pins` are the table's pinned ranges (every `tier_pins` row, expired or
/// not — see the module docs). The range never overlaps one: a row inside a
/// pin is skipped by moving past the pin, and the range ends where the next
/// pin starts. It also ends at the month boundary, at `bound`, and early
/// enough to hold at most `max_rows` rows.
///
/// Ties: rows sharing the cut instant are left to the next batch, so a batch
/// can hold FEWER than `max_rows`. Only when more than `max_rows` rows share
/// the batch's first instant does it take that instant whole (a range one
/// microsecond wide), the one case a batch can exceed the cap.
#[allow(clippy::too_many_arguments)]
pub async fn next_range(
    conn: &mut AsyncPgConnection,
    table: &str,
    app_id: Uuid,
    from: DateTime<Utc>,
    bound: DateTime<Utc>,
    received_cutoff: DateTime<Utc>,
    pins: &[(DateTime<Utc>, DateTime<Utc>)],
    max_rows: i64,
) -> QueryResult<Option<(DateTime<Utc>, DateTime<Utc>)>> {
    let table = checked(table)?;
    // Ordered on `occurred_at` within one app, which every tiered table's
    // `(app_id, occurred_at DESC)` index serves.
    let first_sql = format!(
        "SELECT occurred_at AS at FROM {table}_default \
          WHERE app_id = $1 AND occurred_at >= $2 AND occurred_at < $3 \
            AND restored_pin_id IS NULL AND received_at <= $4 \
          ORDER BY occurred_at LIMIT 1"
    );
    let mut lo = from;
    let start = loop {
        if lo >= bound {
            return Ok(None);
        }
        let first: Option<At> = diesel::sql_query(&first_sql)
            .bind::<SqlUuid, _>(app_id)
            .bind::<Timestamptz, _>(lo)
            .bind::<Timestamptz, _>(bound)
            .bind::<Timestamptz, _>(received_cutoff)
            .get_result(conn)
            .await
            .optional()?;
        let Some(At { at }) = first else {
            return Ok(None);
        };
        // Inside a pin: resume after the furthest-reaching pin covering it.
        match pins
            .iter()
            .filter(|(s, e)| *s <= at && at < *e)
            .map(|(_, e)| *e)
            .max()
        {
            Some(pin_end) => lo = pin_end,
            None => break at,
        }
    };
    let next_pin = pins.iter().map(|(s, _)| *s).filter(|s| *s > start).min();
    let mut end = next_month_start(start).min(bound);
    if let Some(p) = next_pin {
        end = end.min(p);
    }
    let cap: Option<At> = diesel::sql_query(format!(
        "SELECT occurred_at AS at FROM {table}_default \
          WHERE app_id = $1 AND occurred_at >= $2 AND occurred_at < $3 \
            AND restored_pin_id IS NULL AND received_at <= $4 \
          ORDER BY occurred_at OFFSET $5 LIMIT 1"
    ))
    .bind::<SqlUuid, _>(app_id)
    .bind::<Timestamptz, _>(start)
    .bind::<Timestamptz, _>(end)
    .bind::<Timestamptz, _>(received_cutoff)
    .bind::<BigInt, _>(max_rows.max(1))
    .get_result(conn)
    .await
    .optional()?;
    if let Some(At { at }) = cap {
        end = if at > start {
            at
        } else {
            start + Duration::microseconds(1)
        };
    }
    Ok(Some((start, end)))
}

/// Delete the rows of `batch` whose primary keys are in `keys` — keys read
/// back from the batch's own Parquet file — and return how many went.
///
/// Scoped by the batch's own predicate as well as the key, so even a key that
/// matched some other row could only ever delete a row the batch was allowed
/// to take. Restored rows are excluded for the same reason they were never
/// exported: their Parquet copy is the original, and their pin owns them.
/// Chunked, one transaction per chunk: re-running after a crash part-way
/// deletes the rest and nothing twice.
pub async fn delete_exported_rows(
    conn: &mut AsyncPgConnection,
    batch: &LateBatch,
    keys: &[(Uuid, DateTime<Utc>)],
) -> QueryResult<i64> {
    let table = checked(&batch.table_name)?;
    let sql = format!(
        "DELETE FROM {table}_default \
          WHERE (id, occurred_at) IN (SELECT * FROM unnest($1::uuid[], $2::timestamptz[])) \
            AND app_id = $3 AND occurred_at >= $4 AND occurred_at < $5 \
            AND restored_pin_id IS NULL AND received_at <= $6"
    );
    let mut deleted = 0i64;
    for chunk in keys.chunks(DELETE_CHUNK) {
        let ids: Vec<Uuid> = chunk.iter().map(|(id, _)| *id).collect();
        let ats: Vec<DateTime<Utc>> = chunk.iter().map(|(_, at)| *at).collect();
        deleted += diesel::sql_query(&sql)
            .bind::<Array<SqlUuid>, _>(ids)
            .bind::<Array<Timestamptz>, _>(ats)
            .bind::<SqlUuid, _>(batch.app_id)
            .bind::<Timestamptz, _>(batch.range_start)
            .bind::<Timestamptz, _>(batch.range_end)
            .bind::<Timestamptz, _>(batch.received_cutoff)
            .execute(conn)
            .await? as i64;
    }
    Ok(deleted)
}

#[derive(QueryableByName)]
struct SweepTimes {
    #[diesel(sql_type = diesel::sql_types::Nullable<Timestamptz>)]
    last_sweep_at: Option<DateTime<Utc>>,
    #[diesel(sql_type = diesel::sql_types::Nullable<Timestamptz>)]
    caught_up_at: Option<DateTime<Utc>>,
}

/// When the sweep last ran for `table`, and when it last caught up.
pub async fn sweep_times(
    conn: &mut AsyncPgConnection,
    table: &str,
) -> QueryResult<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
    let row: Option<SweepTimes> = diesel::sql_query(
        "SELECT default_last_sweep_at AS last_sweep_at, default_caught_up_at AS caught_up_at \
           FROM tiering_health WHERE table_name = $1",
    )
    .bind::<Text, _>(table)
    .get_result(conn)
    .await
    .optional()?;
    Ok(row.map_or((None, None), |r| (r.last_sweep_at, r.caught_up_at)))
}

/// Record one sweep of `table` in `tiering_health` (migration 000087's
/// columns): `moved` more rows moved, and whether it caught up.
pub async fn record_sweep(
    conn: &mut AsyncPgConnection,
    table: &str,
    at: DateTime<Utc>,
    moved: i64,
    caught_up: bool,
) -> QueryResult<()> {
    // `last_cycle_at` is NOT NULL, so a first-ever row needs one; an existing
    // row keeps its own, which belongs to the cycle's outcome.
    diesel::sql_query(
        "INSERT INTO tiering_health \
             (table_name, last_cycle_at, default_rows_moved, default_last_sweep_at, \
              default_caught_up_at) \
         VALUES ($1, $2, $3, $2, CASE WHEN $4 THEN $2 END) \
         ON CONFLICT (table_name) DO UPDATE SET \
             default_rows_moved = tiering_health.default_rows_moved + EXCLUDED.default_rows_moved, \
             default_last_sweep_at = EXCLUDED.default_last_sweep_at, \
             default_caught_up_at = COALESCE(EXCLUDED.default_caught_up_at, \
                                             tiering_health.default_caught_up_at)",
    )
    .bind::<Text, _>(table)
    .bind::<Timestamptz, _>(at)
    .bind::<BigInt, _>(moved)
    .bind::<Bool, _>(caught_up)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(QueryableByName)]
struct Locked {
    #[diesel(sql_type = Bool)]
    locked: bool,
}

/// Advisory-lock key for the sweep. Held on one session for a table's whole
/// sweep, so two `sauron-tier` processes (a botched upgrade, a second host
/// pointed at the same database) can never run the same batch twice.
const SWEEP_LOCK: &str = "sauron_tier_default_sweep";

/// Try to take the sweep lock on this session. `false` when another session
/// holds it.
pub async fn try_lock_sweep(conn: &mut AsyncPgConnection) -> QueryResult<bool> {
    let r: Locked = diesel::sql_query("SELECT pg_try_advisory_lock(hashtext($1)) AS locked")
        .bind::<Text, _>(SWEEP_LOCK)
        .get_result(conn)
        .await?;
    Ok(r.locked)
}

/// Release the lock [`try_lock_sweep`] took on this session.
pub async fn unlock_sweep(conn: &mut AsyncPgConnection) -> QueryResult<()> {
    let _: Locked = diesel::sql_query("SELECT pg_advisory_unlock(hashtext($1)) AS locked")
        .bind::<Text, _>(SWEEP_LOCK)
        .get_result(conn)
        .await?;
    Ok(())
}

// ===========================================================================
// The read side: day counts of the DEFAULT partition, exact during a sweep
// ===========================================================================

/// Per-day rows of `table`'s DEFAULT partition for `app_id` over `ranges`,
/// minus the rows of the still-open batches in `in_parquet`.
///
/// This is the second half of a cross-tier day count's cold side, and it must
/// run AFTER the Parquet half: `in_parquet` is the set of late batches whose
/// files that read actually counted (the `late-<id>.parquet` names it saw).
/// Leaving those batches' rows out here is what makes the sum exact while the
/// sweep moves rows, whatever the timing: a batch's rows are counted from its
/// file if the Parquet read saw the file, and from this partition otherwise —
/// never both. The one gap is a batch whose file appears AND whose rows are
/// all deleted between the two reads; that request alone misses them.
///
/// Only batches still `exporting` or `exported` (as of this query) are left
/// out. A `done` batch's rows have already been deleted — `done` is written
/// after the last delete commits — so leaving it out could only hide a row
/// that matches its predicate without being in its file (one that committed
/// later than the rollup fold's own commit lag allows), which belongs here.
/// It also keeps the anti-join's inner side to the one batch the sweep may
/// have in flight.
pub async fn cold_default_counts(
    conn: &mut AsyncPgConnection,
    table: &str,
    app_id: Uuid,
    ranges: &[(DateTime<Utc>, DateTime<Utc>)],
    in_parquet: &[Uuid],
) -> QueryResult<Vec<DayCountRow>> {
    let table = checked(table)?;
    // No batch in the read (the usual case): exactly the query this replaced.
    let exclude = if in_parquet.is_empty() {
        ""
    } else {
        " AND NOT EXISTS ( \
             SELECT 1 FROM tier_default_batches b \
              WHERE b.id = ANY($4) AND b.state IN ('exporting', 'exported') \
                AND b.app_id = d.app_id \
                AND d.occurred_at >= b.range_start AND d.occurred_at < b.range_end \
                AND d.received_at <= b.received_cutoff \
                AND d.restored_pin_id IS NULL)"
    };
    let sql = format!(
        "SELECT (d.occurred_at AT TIME ZONE 'UTC')::date AS day, count(*)::bigint AS count \
           FROM {table}_default d \
          WHERE d.app_id = $1 AND d.occurred_at >= $2 AND d.occurred_at < $3{exclude} \
          GROUP BY 1 ORDER BY 1"
    );
    let mut rows = Vec::new();
    for (from, to) in ranges {
        let q = diesel::sql_query(&sql)
            .bind::<SqlUuid, _>(app_id)
            .bind::<Timestamptz, _>(*from)
            .bind::<Timestamptz, _>(*to);
        rows.extend(if in_parquet.is_empty() {
            q.load::<DayCountRow>(conn).await?
        } else {
            q.bind::<Array<SqlUuid>, _>(in_parquet.to_vec())
                .load::<DayCountRow>(conn)
                .await?
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_boundaries_roll_over_the_year() {
        let t = |y, m, d| Utc.with_ymd_and_hms(y, m, d, 13, 5, 0).unwrap();
        assert_eq!(
            next_month_start(t(2026, 8, 8)),
            Utc.with_ymd_and_hms(2026, 9, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            next_month_start(t(2026, 12, 31)),
            Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn only_tiered_tables_are_accepted() {
        assert!(checked("transactions").is_ok());
        assert!(checked("sessions").is_err());
        assert!(checked("transactions; DROP TABLE apps").is_err());
    }
}
