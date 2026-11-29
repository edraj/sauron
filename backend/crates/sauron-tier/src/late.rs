//! Late rows: the DuckDB half of the DEFAULT-partition sweep.
//!
//! A row whose day has already been exported and dropped lands in
//! `<table>_default`, where nothing used to move it on (~21 GB on one
//! production host). `sauron-tier` now exports such rows in bounded batches,
//! ONE Parquet file per batch, and deletes exactly the rows that file holds.
//! The batch ledger and the delete live in `sauron_db::tier_default`; the
//! order of the steps is `sauron-tier`'s `default_sweep`.
//!
//! # The file
//!
//! `<cold>/<table>/app_id=<app>/year=<y>/month=<m>/late-<batch>.parquet` — the
//! hive layout every reader already globs, so a file is visible to every cold
//! reader the moment it is renamed into place, with no reader knowing late
//! rows exist. A batch never spans more than one app and one UTC month, which
//! is what lets it be one file. The columns are exactly an export's: written
//! from the same shaping (materialized stack traces, no pool hash) with the
//! hive columns left out of the file, as `PARTITION_BY` leaves them out.
//!
//! The name carries the batch id. It cannot collide with an export's own
//! files (DuckDB names those with a bare UUID) or with another batch's, and it
//! is how a crashed batch is found again: the ledger row says which file to
//! look for, and the file's presence says how far the batch got.
//!
//! # Reading Postgres
//!
//! Through `postgres_query`, not a scan of the attached table. A scan of a
//! large relation is split into `ctid` ranges and reads every page whatever
//! the filter; `transactions_default` alone was 9.6 GB, read once per batch.
//! `postgres_query` hands Postgres the whole predicate, which its
//! `(app_id, occurred_at)` index serves.

use std::path::{Path, PathBuf};

use anyhow::Context;
use chrono::{DateTime, Datelike, Utc};
use uuid::Uuid;

use crate::duck::{commit_staged, staging_dir_for, DuckEngine};
use crate::merge::DayCount;

/// A tiered row's primary key, `(id, occurred_at)`.
pub type RowPk = (Uuid, DateTime<Utc>);

/// One batch of late rows: one app's rows of `<table>_default` in
/// `[start, end)`, not restored, received at or before `received_cutoff`.
/// `sauron_db::tier_default::LateBatch` is the ledger row it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateSpec {
    pub batch_id: Uuid,
    pub table: String,
    pub app_id: Uuid,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub received_cutoff: DateTime<Utc>,
}

impl LateSpec {
    /// The batch's file, relative to `<cold>/<table>`.
    pub fn file_rel(&self) -> String {
        late_file_rel(self.app_id, self.start, self.batch_id)
    }
}

/// `app_id=<app>/year=<y>/month=<m>/late-<batch>.parquet` for a batch whose
/// range starts at `start` (and so lies in that UTC month).
pub fn late_file_rel(app_id: Uuid, start: DateTime<Utc>, batch_id: Uuid) -> String {
    format!(
        "app_id={app_id}/year={}/month={}/{}",
        start.year(),
        start.month(),
        late_file_name(batch_id)
    )
}

/// `late-<batch id, 32 hex digits>.parquet`.
pub fn late_file_name(batch_id: Uuid) -> String {
    format!("late-{}.parquet", batch_id.simple())
}

/// The batch id in a late file's name, or `None` for any other file.
pub fn late_batch_id(file_name: &str) -> Option<Uuid> {
    let hex = file_name.strip_prefix("late-")?.strip_suffix(".parquet")?;
    (hex.len() == 32)
        .then(|| Uuid::try_parse(hex).ok())
        .flatten()
}

/// SQL string literal. Values here come from configuration, UUIDs and RFC
/// 3339 timestamps, but they are quoted anyway.
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The DuckDB query yielding `spec`'s rows shaped exactly as an export shapes
/// them (see `DuckEngine::cold_rows_query`), minus `app_id`, which the path
/// carries. The Postgres side is one `postgres_query`, so the predicate is
/// planned by Postgres against the DEFAULT partition's own indexes.
fn late_rows_query(spec: &LateSpec) -> anyhow::Result<String> {
    let table = spec.table.as_str();
    if !crate::TIERED_TABLES.iter().any(|t| t.name == table) {
        anyhow::bail!("{table} is not a tiered table");
    }
    let pred = format!(
        "e.app_id = '{app}' AND e.occurred_at >= '{s}' AND e.occurred_at < '{e}' \
         AND e.restored_pin_id IS NULL AND e.received_at <= '{c}'",
        app = spec.app_id,
        s = spec.start.to_rfc3339(),
        e = spec.end.to_rfc3339(),
        c = spec.received_cutoff.to_rfc3339(),
    );
    Ok(if table == "error_events" {
        // Tier 1 stack pool: materialize the trace and drop the hash, as the
        // export does, so a late row's cold copy is indistinguishable from an
        // on-time one's.
        let pg = format!(
            "SELECT e.*, b.content AS late_stack_blob FROM error_events_default e \
             LEFT JOIN error_stack_blobs b ON b.sha256 = e.stacktrace_sha256 WHERE {pred}"
        );
        format!(
            "SELECT q.* EXCLUDE (app_id, stacktrace_sha256, late_stack_blob) \
                    REPLACE (COALESCE(q.late_stack_blob, q.stacktrace) AS stacktrace) \
             FROM postgres_query('pg', {}) q",
            lit(&pg)
        )
    } else {
        let pg = format!("SELECT e.* FROM {table}_default e WHERE {pred}");
        format!(
            "SELECT q.* EXCLUDE (app_id) FROM postgres_query('pg', {}) q",
            lit(&pg)
        )
    })
}

/// A batch written to a private staging directory, not yet in cold storage.
#[derive(Debug)]
pub struct StagedLate {
    stage: PathBuf,
    /// Rows in the staged file.
    pub rows: i64,
}

impl StagedLate {
    /// Throw the staged file away. Nothing was ever visible to a reader.
    pub fn discard(self) {
        let _ = std::fs::remove_dir_all(&self.stage);
    }

    /// Move the staged file into `cold_dir` (`<cold>/<table>`), making it
    /// visible to every cold reader, and make the move durable.
    ///
    /// The rename is atomic, and the file's data was flushed before it, so a
    /// reader — or the next run after a crash — sees the whole file or no
    /// file. The directories are flushed after it because the sweep deletes
    /// the Postgres rows seconds later: without that, a power cut could keep
    /// the delete and lose the rename.
    ///
    /// Refuses to replace an existing file. The staging directory is removed
    /// whatever happens.
    pub fn commit(self, cold_dir: &str, rel: &str) -> anyhow::Result<()> {
        let cold = Path::new(cold_dir);
        let result = commit_staged(&self.stage, cold).and_then(|()| {
            let dest = cold.join(rel);
            // The month directory and every directory between it and
            // `cold_dir`, any of which the commit may have just created.
            let mut dir = dest.parent();
            while let Some(d) = dir {
                sync_dir(d)?;
                if d == cold {
                    break;
                }
                dir = d.parent();
            }
            Ok(())
        });
        let _ = std::fs::remove_dir_all(&self.stage);
        result
    }
}

fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("flushing directory {}", dir.display()))
}

/// Whether `spec`'s file is in cold storage under `cold_dir`.
pub fn late_file_exists(cold_dir: &str, rel: &str) -> bool {
    Path::new(cold_dir).join(rel).is_file()
}

impl DuckEngine {
    /// Export `spec`'s rows into ONE staged Parquet file and flush it.
    /// Nothing is visible to a reader until [`StagedLate::commit`].
    ///
    /// `cold_dir` is `<cold>/<table>`; the stage is created beside it, under
    /// the cold root's `.staging`, exactly as an export's.
    pub fn stage_late_batch(
        &self,
        pg_url: &str,
        spec: &LateSpec,
        cold_dir: &str,
    ) -> anyhow::Result<StagedLate> {
        let rows_sql = late_rows_query(spec)?;
        self.attach_pg_readonly(pg_url)?;
        let stage = staging_dir_for(Path::new(cold_dir))?;
        let staged = StagedLate { stage, rows: 0 };
        let file = staged.stage.join(spec.file_rel());
        let written = (|| -> anyhow::Result<i64> {
            let parent = file.parent().context("staged file has no parent")?;
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating staging directory {}", parent.display()))?;
            let path = file.to_str().context("staging path is not UTF-8")?;
            self.conn
                .execute_batch(&format!(
                    "COPY ({rows_sql}) TO {} (FORMAT PARQUET);",
                    lit(path)
                ))
                .context("exporting late rows; nothing was committed to cold storage")?;
            // Read back from the file itself: this is the count the ledger
            // records and the delete is checked against.
            let rows: i64 = self.conn.query_row(
                &format!("SELECT count(*) FROM read_parquet({})", lit(path)),
                [],
                |r| r.get(0),
            )?;
            std::fs::File::open(&file)
                .and_then(|f| f.sync_all())
                .with_context(|| format!("flushing {}", file.display()))?;
            Ok(rows)
        })();
        match written {
            Ok(rows) => Ok(StagedLate { rows, ..staged }),
            Err(e) => {
                staged.discard();
                Err(e)
            }
        }
    }

    /// The primary keys `(id, occurred_at)` in a committed late file, or
    /// `None` when the file is not in cold storage. These — and only these —
    /// are what the sweep deletes from Postgres.
    ///
    /// `occurred_at` is read as microseconds since the epoch, the precision
    /// both Postgres and Parquet store, so the key compares exactly.
    pub fn late_batch_keys(&self, cold_dir: &str, rel: &str) -> anyhow::Result<Option<Vec<RowPk>>> {
        let file = Path::new(cold_dir).join(rel);
        if !file.is_file() {
            return Ok(None);
        }
        let path = file.to_str().context("cold path is not UTF-8")?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT CAST(id AS VARCHAR), epoch_us(occurred_at) FROM read_parquet({})",
            lit(path)
        ))?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, us) = row?;
            let id = Uuid::parse_str(&id).with_context(|| format!("bad id {id} in {path}"))?;
            let at = DateTime::<Utc>::from_timestamp_micros(us)
                .with_context(|| format!("bad occurred_at {us} in {path}"))?;
            out.push((id, at));
        }
        Ok(Some(out))
    }

    /// [`DuckEngine::counts_by_day`], plus the late batches whose files the
    /// count included.
    ///
    /// For the one reader that ALSO counts `<table>_default` for the same
    /// days (`sauron-api`'s cross-tier day counts): it leaves exactly these
    /// batches' rows out of its Postgres count, which it must take after this
    /// read. See `sauron_db::tier_default::cold_default_counts`.
    pub fn counts_by_day_with_late(
        &self,
        glob: &str,
        app_id: Uuid,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> anyhow::Result<(Vec<DayCount>, Vec<Uuid>)> {
        if !self.any_files_match(glob)? {
            return Ok((Vec::new(), Vec::new()));
        }
        let sql = "\
            SELECT CAST(occurred_at AS DATE) AS day, \
                   regexp_extract(filename, 'late-([0-9a-f]{32})\\.parquet$', 1) AS late, \
                   count(*) AS cnt \
            FROM read_parquet(?, hive_partitioning=true, union_by_name=true, filename=true) \
            WHERE app_id = ? AND occurred_at >= ? AND occurred_at < ? \
            GROUP BY 1, 2 ORDER BY 1";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(
            duckdb::params![glob, app_id.to_string(), from.to_rfc3339(), to.to_rfc3339()],
            |r| {
                Ok((
                    r.get::<_, chrono::NaiveDate>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )?;
        let mut days: std::collections::BTreeMap<chrono::NaiveDate, i64> = Default::default();
        let mut late: Vec<Uuid> = Vec::new();
        for row in rows {
            let (day, batch, n) = row?;
            *days.entry(day).or_insert(0) += n;
            if let Ok(id) = Uuid::try_parse(&batch) {
                late.push(id);
            }
        }
        late.sort();
        late.dedup();
        Ok((
            days.into_iter()
                .map(|(day, count)| DayCount { day, count })
                .collect(),
            late,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_late_file_sits_in_its_app_and_month_and_names_its_batch() {
        let app = Uuid::new_v4();
        let batch = Uuid::new_v4();
        let start = Utc.with_ymd_and_hms(2026, 8, 8, 13, 0, 0).unwrap();
        let rel = late_file_rel(app, start, batch);
        assert_eq!(
            rel,
            format!(
                "app_id={app}/year=2026/month=8/late-{}.parquet",
                batch.simple()
            )
        );
        // Every reader's key off the path still works.
        let key = crate::parse_cold_path(&format!("transactions/{rel}")).unwrap();
        assert_eq!(key.app_id, app);
        assert_eq!(key.table, "transactions");
        // And the name round-trips to the batch, while an export's does not.
        let name = rel.rsplit('/').next().unwrap();
        assert_eq!(late_batch_id(name), Some(batch));
        assert_eq!(late_batch_id(&format!("{}.parquet", Uuid::new_v4())), None);
        assert_eq!(late_batch_id("late-xyz.parquet"), None);
    }

    #[test]
    fn only_tiered_tables_can_be_exported() {
        let spec = LateSpec {
            batch_id: Uuid::new_v4(),
            table: "sessions".into(),
            app_id: Uuid::new_v4(),
            start: Utc::now(),
            end: Utc::now(),
            received_cutoff: Utc::now(),
        };
        assert!(late_rows_query(&spec).is_err());
    }

    #[test]
    fn the_postgres_predicate_is_quoted_as_one_literal() {
        let spec = LateSpec {
            batch_id: Uuid::new_v4(),
            table: "transactions".into(),
            app_id: Uuid::nil(),
            start: Utc.with_ymd_and_hms(2026, 8, 8, 0, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 8, 9, 0, 0, 0).unwrap(),
            received_cutoff: Utc.with_ymd_and_hms(2026, 11, 28, 0, 0, 0).unwrap(),
        };
        let q = late_rows_query(&spec).unwrap();
        assert!(q.contains("FROM transactions_default e"), "{q}");
        assert!(q.contains("e.restored_pin_id IS NULL"), "{q}");
        // Every inner quote doubled: the inner SQL is one DuckDB string.
        assert!(
            q.contains("e.app_id = ''00000000-0000-0000-0000-000000000000''"),
            "{q}"
        );
    }
}
