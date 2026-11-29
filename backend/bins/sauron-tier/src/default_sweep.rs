//! The DEFAULT-partition sweep: late rows below the dropped boundary go to
//! cold storage, in bounded batches, and leave Postgres.
//!
//! The drop step only ever drops DATED partitions. A row whose day had
//! already been exported and dropped lands in `<table>_default` and stayed
//! there for good: on one production host 21 GB of them, from 8 Aug to
//! 23 Nov, all older than the hot window. This moves them the same way a drop
//! does — the cold copy first, the Postgres copy second, and only the rows the
//! cold copy provably holds.
//!
//! # One batch
//!
//! Under the cold-write lock (shared with the restore executor, so no pin can
//! appear under a batch in flight; the sweep never waits for it — a restore
//! in progress just ends the sweep for this cycle):
//!
//! 1. pick the range (`tier_default::next_range`: one app, one UTC month at
//!    most, no pinned range, at most `batch_rows` rows);
//! 2. record it in the ledger as `exporting`;
//! 3. write ONE Parquet file to a private staging directory and flush it;
//! 4. rename it into `<cold>/<table>/app_id=/year=/month=/late-<id>.parquet`
//!    and flush the directories — from here every cold reader counts it;
//! 5. read the file's primary keys back, mark the batch `exported`;
//! 6. delete exactly those keys from `<table>_default`, in chunks; `done`.
//!
//! # Crash safety and duplicates
//!
//! Each step is re-entrant from what the ledger and the file system say, and
//! the sweep finishes every open batch ([`finish_batch`]) before it starts a
//! new one — so rows are never exported twice:
//!
//! * `exporting` and no file in cold storage: nothing became visible and
//!   nothing left Postgres. Abandoned; the rows are picked up again later.
//! * `exporting` with the file in place: the rename happened. The batch is
//!   finished from that file, never written again.
//! * `exported`: the deletes are by key and idempotent, so they are re-run.
//!
//! A row leaves Postgres only after its key was read back from a flushed file
//! in cold storage. Rows the file does not hold — one that committed late, a
//! restored row — are never deleted.
//!
//! # Pacing
//!
//! At most `max_rows` rows per table per cycle, so a large backlog takes
//! several cycles instead of stalling every other table's tiering. Once a
//! sweep finds nothing left, the next waits `interval`: late rows trickle in
//! all the time, and sweeping hourly would write a small file per app per
//! month every hour.

use std::time::Instant;

use anyhow::Context;
use chrono::{DateTime, Duration, Utc};
use sauron_db::tier_default::{self as ledger, LateBatch};
use sauron_db::AsyncPgConnection;
use sauron_tier::duck::DuckEngine;
use sauron_tier::late::{late_file_exists, late_file_rel, LateSpec};
use tracing::{info, warn};

/// How the sweep is paced. See `Config::tier_default_*`.
#[derive(Debug, Clone)]
pub struct SweepConfig {
    /// Postgres URL DuckDB attaches (read-only) to read the rows.
    pub pg_url: String,
    /// The cold root (`TIER_COLD_PATH`).
    pub cold_path: String,
    /// Most rows in one batch, and so in one file.
    pub batch_rows: i64,
    /// Most rows moved per table per cycle; 0 turns the sweep off.
    pub max_rows: i64,
    /// Wait after a sweep that found nothing left to move.
    pub interval: Duration,
}

/// What one table's sweep did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Batches finished, including any left open by an earlier run.
    pub batches: usize,
    /// Rows deleted from the DEFAULT partition (all of them now in Parquet).
    pub moved: i64,
    /// Nothing more was eligible when the sweep stopped.
    pub caught_up: bool,
    /// Why the sweep did not run at all, when it did not.
    pub skipped: Option<&'static str>,
}

/// Smallest batch the sweep shrinks to when writing a batch fails.
const MIN_BATCH_ROWS: i64 = 1_000;

/// Finished ledger rows are kept this long, for the record.
const LEDGER_KEEP_DAYS: i64 = 30;

/// Sweep `table`'s DEFAULT partition, on `c`, which holds the sweep's advisory
/// lock for the duration.
pub async fn sweep_table(
    c: &mut AsyncPgConnection,
    cfg: &SweepConfig,
    table: &str,
    cold_lock: &tokio::sync::Mutex<()>,
    stop: &tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<SweepReport> {
    if cfg.max_rows <= 0 {
        return Ok(SweepReport {
            skipped: Some("disabled (TIER_DEFAULT_MAX_ROWS=0)"),
            ..Default::default()
        });
    }
    if !ledger::try_lock_sweep(c).await? {
        return Ok(SweepReport {
            skipped: Some("another process is sweeping"),
            ..Default::default()
        });
    }
    let result = sweep_locked(c, cfg, table, cold_lock, stop).await;
    // Errors are returned, never thrown past here, so the lock is always
    // given back; a broken connection takes it with it.
    if let Err(e) = ledger::unlock_sweep(c).await {
        warn!(table, error = %e, "could not release the default-sweep lock");
    }
    result
}

async fn sweep_locked(
    c: &mut AsyncPgConnection,
    cfg: &SweepConfig,
    table: &str,
    cold_lock: &tokio::sync::Mutex<()>,
    stop: &tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<SweepReport> {
    let started = Instant::now();
    let now = Utc::now();
    let cold_dir = sauron_tier::cold_copy_dir(&cfg.cold_path, table);
    let mut report = SweepReport::default();

    // Whatever an earlier run left open is finished first, every cycle and
    // whether or not a sweep is due: its file may already be in cold
    // storage, and no new batch may start while one could hold the same rows.
    //
    // `try_lock`, here and below: a restore holds the lock for its whole run,
    // which can be long, and waiting would stall every other table's tiering
    // behind it. The sweep picks up where it left off next cycle.
    let Ok(guard) = cold_lock.try_lock() else {
        report.skipped = Some("a restore is running");
        return Ok(report);
    };
    let (batches, moved) = finish_open(c, &cold_dir, table).await?;
    drop(guard);
    report.batches += batches;
    report.moved += moved;

    let (last, caught_up_at) = ledger::sweep_times(c, table).await?;
    let due = match (last, caught_up_at) {
        (Some(l), Some(cu)) if cu >= l => now - cu >= cfg.interval,
        _ => true,
    };
    if !due {
        report.skipped = Some("caught up recently");
        return Ok(report);
    }
    let Some(bound) = ledger::sweep_bound(c, table).await? else {
        report.skipped = Some("nothing dropped yet");
        return Ok(report);
    };
    // The rollup interlock the partition export obeys: a row leaves Postgres
    // only once the fold has passed its `received_at`.
    let mut cutoff = sauron_db::rollups::as_of(c, &sauron_db::rollups::EVENT_SOURCES).await?;
    if table == "error_events" {
        let issue_stats =
            sauron_db::rollups::as_of(c, &[sauron_db::rollups::SRC_ISSUE_STATS]).await?;
        cutoff = cutoff.zip(issue_stats).map(|(a, b)| a.min(b));
    }
    let Some(cutoff) = cutoff.map(|t| t.min(now)) else {
        report.skipped = Some("no rollup watermark yet");
        return Ok(report);
    };

    let mut batch_rows = cfg.batch_rows.max(MIN_BATCH_ROWS);
    let mut budget_left = true;
    'apps: for app_id in ledger::app_ids(c).await? {
        let mut from = DateTime::<Utc>::UNIX_EPOCH;
        loop {
            if *stop.borrow() {
                info!(
                    table,
                    "shutdown requested; leaving the rest of the default partition to the next run"
                );
                budget_left = false;
                break 'apps;
            }
            if report.moved >= cfg.max_rows {
                budget_left = false;
                break 'apps;
            }
            let Ok(_g) = cold_lock.try_lock() else {
                info!(
                    table,
                    "a restore started; leaving the rest of the default partition to the next run"
                );
                budget_left = false;
                break 'apps;
            };
            // Pins are read under the lock: none can be created while it is
            // held, so the range below cannot come to overlap one.
            let pins: Vec<(DateTime<Utc>, DateTime<Utc>)> =
                sauron_db::repo::restored_ranges(c, table).await?;
            let rows_cap = batch_rows.min(cfg.max_rows - report.moved).max(1);
            let Some(range) =
                ledger::next_range(c, table, app_id, from, bound, cutoff, &pins, rows_cap).await?
            else {
                break;
            };
            match run_batch(c, cfg, &cold_dir, table, app_id, range, cutoff).await {
                Ok(moved) => {
                    report.batches += 1;
                    report.moved += moved;
                    from = range.1;
                }
                // Writing the file failed and the batch is closed: nothing
                // became visible, so the same rows may be tried again, in a
                // smaller batch. A wide table can exhaust DuckDB's memory
                // ceiling the way a whole-day export can.
                Err(BatchError::NotWritten(e)) if batch_rows > MIN_BATCH_ROWS => {
                    let error =
                        sauron_tier::duck::redact_pg_secrets(&format!("{e:#}"), &cfg.pg_url);
                    batch_rows = (batch_rows / 4).max(MIN_BATCH_ROWS);
                    warn!(table, %app_id, %error, batch_rows, "a default-partition batch failed; retrying smaller");
                }
                // Anything else may leave the batch open with its file in
                // cold storage. No new batch may start until the next run has
                // finished it, or the same rows could be written twice.
                Err(BatchError::NotWritten(e)) | Err(BatchError::Open(e)) => return Err(e),
            }
        }
    }
    report.caught_up = budget_left;
    ledger::record_sweep(c, table, now, report.moved, report.caught_up).await?;
    ledger::prune_finished(c, now - Duration::days(LEDGER_KEEP_DAYS)).await?;
    info!(
        table,
        batches = report.batches,
        moved = report.moved,
        caught_up = report.caught_up,
        bound = %bound,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "default-partition sweep finished"
    );
    Ok(report)
}

/// Finish every open batch of `table` (see [`finish_batch`]). Returns how many
/// there were and the rows they moved.
async fn finish_open(
    c: &mut AsyncPgConnection,
    cold_dir: &str,
    table: &str,
) -> anyhow::Result<(usize, i64)> {
    let mut out = (0, 0);
    for b in ledger::open_batches(c, table).await? {
        let moved = finish_batch(c, cold_dir, b.clone())
            .await
            .with_context(|| format!("finishing default-partition batch {}", b.id))?;
        info!(table, batch = %b.id, state = %b.state, moved, "finished a default-partition batch left open by an earlier run");
        out.0 += 1;
        out.1 += moved;
    }
    Ok(out)
}

/// Finish every batch an earlier process left open, for every tiered table.
///
/// Run once at startup, BEFORE the restore executor starts: a batch left
/// `exporting` or `exported` has its rows in Parquet and still in Postgres,
/// and a restore over that range would insert the Parquet copy on top of the
/// Postgres one (and fail on the primary key). Each cycle finishes open
/// batches again anyway; this only closes the window at startup.
pub async fn finish_all_open(
    c: &mut AsyncPgConnection,
    cold_path: &str,
) -> anyhow::Result<(usize, i64)> {
    if !ledger::try_lock_sweep(c).await? {
        return Ok((0, 0));
    }
    let mut result = Ok((0, 0));
    for t in sauron_tier::TIERED_TABLES {
        let cold_dir = sauron_tier::cold_copy_dir(cold_path, t.name);
        match finish_open(c, &cold_dir, t.name).await {
            Ok((n, moved)) => {
                if let Ok(acc) = result.as_mut() {
                    *acc = (acc.0 + n, acc.1 + moved);
                }
            }
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    if let Err(e) = ledger::unlock_sweep(c).await {
        warn!(error = %e, "could not release the default-sweep lock");
    }
    result
}

/// How [`run_batch`] failed.
enum BatchError {
    /// No file reached cold storage and the batch is closed (`abandoned`).
    NotWritten(anyhow::Error),
    /// The batch may still be open, possibly with its file in cold storage.
    Open(anyhow::Error),
}

/// Close a batch whose file never reached cold storage.
async fn abandon(c: &mut AsyncPgConnection, id: uuid::Uuid, e: anyhow::Error) -> BatchError {
    match ledger::mark_abandoned(c, id).await {
        Ok(_) => BatchError::NotWritten(e),
        Err(db) => BatchError::Open(e.context(format!("and abandoning batch {id} failed: {db}"))),
    }
}

/// Steps 2-6 for one range. Returns the rows that left Postgres.
async fn run_batch(
    c: &mut AsyncPgConnection,
    cfg: &SweepConfig,
    cold_dir: &str,
    table: &str,
    app_id: uuid::Uuid,
    range: (DateTime<Utc>, DateTime<Utc>),
    cutoff: DateTime<Utc>,
) -> Result<i64, BatchError> {
    let b = ledger::begin_batch(c, table, app_id, range, cutoff)
        .await
        .map_err(|e| BatchError::NotWritten(e.into()))?;
    // From here on, every exit either closes the batch or reports it open.
    let spec = LateSpec {
        batch_id: b.id,
        table: table.to_string(),
        app_id,
        start: b.range_start,
        end: b.range_end,
        received_cutoff: b.received_cutoff,
    };
    let rel = spec.file_rel();

    let staged = {
        let (pg_url, cold_dir, spec) = (cfg.pg_url.clone(), cold_dir.to_string(), spec.clone());
        tokio::task::spawn_blocking(move || {
            DuckEngine::open()?.stage_late_batch(&pg_url, &spec, &cold_dir)
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r)
    };
    let staged = match staged {
        Ok(s) => s,
        // Never committed: nothing is visible, nothing left Postgres.
        Err(e) => {
            let e = e.context(format!("writing late rows of {table} for app {app_id}"));
            return Err(abandon(c, b.id, e).await);
        }
    };
    if staged.rows == 0 {
        // The rows went between choosing the range and reading it.
        staged.discard();
        return match ledger::mark_abandoned(c, b.id).await {
            Ok(_) => Ok(0),
            Err(e) => Err(BatchError::Open(e.into())),
        };
    }

    let committed = {
        let (cold_dir, rel) = (cold_dir.to_string(), rel.clone());
        tokio::task::spawn_blocking(move || staged.commit(&cold_dir, &rel))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
    };
    // Decided by the file, not by the result: a failure to flush a directory
    // AFTER the rename still leaves the file in place, and a batch whose file
    // is in cold storage must be finished, never abandoned and redone.
    if !late_file_exists(cold_dir, &rel) {
        let e = committed
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("the file is not in cold storage after its commit"))
            .context(format!("committing late rows of {table} for app {app_id}"));
        return Err(abandon(c, b.id, e).await);
    }
    if let Err(e) = committed {
        let error = format!("{e:#}");
        warn!(table, batch = %b.id, %error, "late-row file committed, but the commit reported an error");
    }
    let moved = finish_batch(c, cold_dir, b.clone())
        .await
        .map_err(BatchError::Open)?;
    info!(
        table,
        %app_id,
        batch = %b.id,
        from = %range.0,
        to = %range.1,
        rows = moved,
        "moved late rows from the default partition to cold storage"
    );
    Ok(moved)
}

/// Finish a batch whose file may be in cold storage: delete from Postgres
/// exactly the keys its file holds, and mark it done. Abandons an
/// `exporting` batch whose file never arrived. Returns the rows deleted.
///
/// Safe to run any number of times on the same batch.
pub async fn finish_batch(
    c: &mut AsyncPgConnection,
    cold_dir: &str,
    b: LateBatch,
) -> anyhow::Result<i64> {
    let rel = late_file_rel(b.app_id, b.range_start, b.id);
    let keys = {
        let (cold_dir, rel) = (cold_dir.to_string(), rel.clone());
        tokio::task::spawn_blocking(move || DuckEngine::open()?.late_batch_keys(&cold_dir, &rel))
            .await??
    };
    let keys = match (b.state.as_str(), keys) {
        (ledger::STATE_EXPORTING, None) => {
            ledger::mark_abandoned(c, b.id).await?;
            return Ok(0);
        }
        (ledger::STATE_EXPORTING, Some(keys)) => {
            if !ledger::mark_exported(c, b.id, keys.len() as i64).await? {
                anyhow::bail!("batch {} changed state under the sweep", b.id);
            }
            keys
        }
        (ledger::STATE_EXPORTED, Some(keys)) => keys,
        (ledger::STATE_EXPORTED, None) => {
            // The file left cold storage (set aside as unreadable, say).
            // Nothing is deleted: the rows stay in Postgres, and a later
            // batch moves them again.
            warn!(batch = %b.id, file = %rel, "an exported batch's file is gone; its rows stay in Postgres");
            Vec::new()
        }
        (state, _) => anyhow::bail!("batch {} is already {state}", b.id),
    };
    let deleted = ledger::delete_exported_rows(c, &b, &keys).await?;
    if !ledger::mark_done(c, b.id, deleted).await? {
        anyhow::bail!("batch {} changed state under the sweep", b.id);
    }
    if deleted != keys.len() as i64 {
        // Expected when resuming a batch whose deletes were cut off part-way.
        info!(batch = %b.id, keys = keys.len(), deleted, "some of the batch's rows had already left Postgres");
    }
    Ok(deleted)
}
