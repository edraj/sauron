//! The DEFAULT-partition sweep, end to end, against a real migrated database
//! and a real DuckDB: late rows below the dropped boundary end up in cold
//! storage exactly once, leave Postgres, and every cold reader sees them —
//! including after a crash at each point between the copy and the delete.
//!
//! Skips (does not fail) when `TEST_DATABASE_URL` is unset, like every
//! database test in this workspace. A run that took 0.00s skipped.

#[path = "../src/default_sweep.rs"]
mod default_sweep;

use std::path::PathBuf;

use chrono::{DateTime, Duration, TimeZone, Utc};
use diesel::sql_types::BigInt;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};
use uuid::Uuid;

use default_sweep::{finish_batch, sweep_table, SweepConfig, SweepReport};
use sauron_db::tier_default as ledger;
use sauron_tier::duck::DuckEngine;
use sauron_tier::late::LateSpec;
use sauron_tier::{
    cold_copy_dir, cold_partition_glob, RowEnv, RowKey, RowOrder, RowQuery, TimeRange,
};

fn at(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
}

/// Exclusive upper bound the sweep may take from: `tiering_state.dropped_thru`.
fn dropped_thru() -> DateTime<Utc> {
    at(2026, 11, 1, 0)
}

/// The tier watermark, a day past `dropped_thru` (a partition in its grace).
fn watermark() -> DateTime<Utc> {
    at(2026, 11, 2, 0)
}

/// One throwaway migrated database, a cold directory, and two apps.
struct Fx {
    admin_url: String,
    db_name: String,
    url: String,
    cold: PathBuf,
    app: Uuid,
    app2: Uuid,
}

fn swap_database(url: &str, db: &str) -> String {
    let (scheme, rest) = url.split_once("://").expect("scheme://");
    let auth_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let after = &rest[auth_end..];
    let query = after.find('?').map(|i| &after[i..]).unwrap_or("");
    format!("{scheme}://{}/{db}{query}", &rest[..auth_end])
}

impl Fx {
    async fn setup() -> Option<Fx> {
        let admin_url = std::env::var("TEST_DATABASE_URL").ok()?;
        // The harness's naming, so its stale-database reaper can clean up
        // after a run that panicked.
        let db_name = format!(
            "sauron_test_{}_{}",
            Utc::now().timestamp(),
            Uuid::new_v4().simple()
        );
        sauron_db::create_test_database(&admin_url, &db_name)
            .await
            .expect("create migrated test database");
        let url = swap_database(&admin_url, &db_name);
        let cold = std::env::temp_dir().join(format!("sauron-default-sweep-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cold).unwrap();
        let mut c = AsyncPgConnection::establish(&url).await.unwrap();
        let s = Uuid::new_v4().simple().to_string();
        let org = sauron_db::repo::create_org(&mut c, "sweep org", &format!("o-{s}"))
            .await
            .unwrap();
        let project = sauron_db::repo::create_project(&mut c, org.id, "p", &format!("p-{s}"))
            .await
            .unwrap();
        let app = sauron_db::repo::create_app(&mut c, project.id, "a", &format!("a-{s}"), "web")
            .await
            .unwrap()
            .id;
        let app2 = sauron_db::repo::create_app(&mut c, project.id, "b", &format!("b-{s}"), "web")
            .await
            .unwrap()
            .id;
        // Tiered through `dropped_thru`, with a day in its drop grace above it.
        for t in ["transactions", "analytics_events", "error_events"] {
            sauron_db::repo::advance_watermark(&mut c, t, watermark())
                .await
                .unwrap();
            sauron_db::repo::set_dropped_thru(&mut c, t, dropped_thru())
                .await
                .unwrap();
        }
        // The fold has passed everything inserted so far.
        c.batch_execute("UPDATE rollup_watermarks SET watermark = now() + interval '1 hour'")
            .await
            .unwrap();
        Some(Fx {
            admin_url,
            db_name,
            url,
            cold,
            app,
            app2,
        })
    }

    async fn conn(&self) -> AsyncPgConnection {
        AsyncPgConnection::establish(&self.url).await.unwrap()
    }

    fn cfg(&self, batch_rows: i64, max_rows: i64) -> SweepConfig {
        SweepConfig {
            pg_url: self.url.clone(),
            cold_path: self.cold.display().to_string(),
            batch_rows,
            max_rows,
            interval: Duration::zero(),
        }
    }

    fn cold_dir(&self, table: &str) -> String {
        cold_copy_dir(&self.cold.display().to_string(), table)
    }

    fn glob(&self, table: &str) -> String {
        format!("{}/**/*.parquet", self.cold_dir(table))
    }

    async fn sweep(&self, table: &str, cfg: &SweepConfig) -> SweepReport {
        let mut c = self.conn().await;
        let lock = tokio::sync::Mutex::new(());
        let (_tx, stop) = tokio::sync::watch::channel(false);
        sweep_table(&mut c, cfg, table, &lock, &stop)
            .await
            .expect("sweep")
    }

    /// Sweep until a run catches up. Returns the runs and the rows moved.
    async fn sweep_until_caught_up(&self, table: &str, cfg: &SweepConfig) -> (usize, i64) {
        let mut moved = 0;
        for run in 1..=20 {
            let r = self.sweep(table, cfg).await;
            assert_eq!(r.skipped, None, "{r:?}");
            moved += r.moved;
            if r.caught_up {
                return (run, moved);
            }
        }
        panic!("the sweep never caught up");
    }

    async fn cleanup(self) {
        sauron_db::drop_database(&self.admin_url, &self.db_name)
            .await
            .expect("drop test database");
        std::fs::remove_dir_all(&self.cold).ok();
    }
}

#[derive(diesel::QueryableByName)]
struct N {
    #[diesel(sql_type = BigInt)]
    n: i64,
}

async fn scalar(c: &mut AsyncPgConnection, sql: &str) -> i64 {
    diesel::sql_query(sql)
        .get_result::<N>(c)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .n
}

fn duck_scalar(sql: &str) -> i64 {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch("SET TimeZone='UTC';").unwrap();
    conn.query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// Rows in every Parquet file under `glob`, and distinct primary keys among
/// them. Equal means no row is archived twice.
fn cold_rows_and_keys(glob: &str) -> (i64, i64) {
    if std::fs::metadata(glob.split("/**").next().unwrap()).is_err() {
        return (0, 0);
    }
    let src = format!("read_parquet('{glob}', hive_partitioning=true, union_by_name=true)");
    (
        duck_scalar(&format!("SELECT count(*) FROM {src}")),
        duck_scalar(&format!(
            "SELECT count(*) FROM (SELECT DISTINCT id, occurred_at FROM {src})"
        )),
    )
}

/// The late files under a table's cold directory.
fn late_files(dir: &str) -> Vec<PathBuf> {
    fn walk(p: &std::path::Path, out: &mut Vec<PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("late-"))
                {
                    out.push(path);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(std::path::Path::new(dir), &mut out);
    out.sort();
    out
}

/// `n` transactions for `app`, `step_min` minutes apart from `start`, each
/// tagged `tag` so tests can count them back.
async fn seed_transactions(
    c: &mut AsyncPgConnection,
    app: Uuid,
    start: DateTime<Utc>,
    n: i64,
    step_min: i64,
    tag: &str,
) {
    c.batch_execute(&format!(
        "INSERT INTO transactions (app_id, name, op, duration_ms, distinct_id, occurred_at) \
         SELECT '{app}', '{tag}', 'http', g, 'user-' || (g % 7), \
                TIMESTAMPTZ '{s}' + make_interval(mins => g * {step_min}) \
           FROM generate_series(0, {n} - 1) g",
        s = start.to_rfc3339()
    ))
    .await
    .unwrap();
}

async fn tagged_in_default(c: &mut AsyncPgConnection, table: &str, col: &str, tag: &str) -> i64 {
    scalar(
        c,
        &format!("SELECT count(*)::bigint AS n FROM {table}_default WHERE {col} = '{tag}'"),
    )
    .await
}

/// The cross-tier day-count reader's cold side for `[from, to)`: Parquet
/// first, then the DEFAULT partition minus the late batches that read saw —
/// exactly as `sauron-api`'s `tier_read::counts_by_day` assembles it.
async fn cold_day_total(
    fx: &Fx,
    table: &str,
    app: Uuid,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> i64 {
    let glob = cold_partition_glob(&fx.cold.display().to_string(), table, app);
    let (days, late) = DuckEngine::open()
        .unwrap()
        .counts_by_day_with_late(&glob, app, from, to)
        .unwrap();
    let mut c = fx.conn().await;
    let default = ledger::cold_default_counts(&mut c, table, app, &[(from, to)], &late)
        .await
        .unwrap();
    days.iter().map(|d| d.count).sum::<i64>() + default.iter().map(|d| d.count).sum::<i64>()
}

#[tokio::test]
async fn late_rows_reach_cold_storage_exactly_once_and_leave_postgres() {
    let Some(fx) = Fx::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping default-partition sweep");
        return;
    };
    let mut c = fx.conn().await;

    // Eligible: 2600 rows across Aug, Sep and Oct for one app, 300 for another.
    seed_transactions(&mut c, fx.app, at(2026, 8, 20, 0), 2600, 37, "late").await;
    seed_transactions(&mut c, fx.app2, at(2026, 9, 3, 0), 300, 11, "late").await;
    // Not eligible, each for its own reason:
    // - in the drop grace (between dropped_thru and the watermark);
    seed_transactions(&mut c, fx.app, at(2026, 11, 1, 1), 5, 30, "grace").await;
    // - hot;
    seed_transactions(&mut c, fx.app, at(2026, 11, 20, 1), 5, 30, "hot").await;
    // - received after the rollup fold's watermark;
    seed_transactions(&mut c, fx.app, at(2026, 9, 1, 1), 3, 30, "unfolded").await;
    c.batch_execute(
        "UPDATE transactions SET received_at = now() + interval '2 hours' WHERE name = 'unfolded'",
    )
    .await
    .unwrap();
    // - inside a pinned range (the pin has even lapsed: until expiry removes
    //   it, the reader still serves the range from Postgres);
    let pin = sauron_db::repo::create_tier_pin(
        &mut c,
        "transactions",
        at(2026, 9, 10, 0),
        at(2026, 9, 12, 0),
        Utc::now() - Duration::hours(1),
        None,
        Some("test"),
    )
    .await
    .unwrap();
    // (the eligible seed above already put rows in Sep 10-12; count them)
    let pinned = scalar(
        &mut c,
        &format!(
            "SELECT count(*)::bigint AS n FROM transactions_default \
              WHERE name = 'late' AND app_id = '{}' \
                AND occurred_at >= '2026-09-10T00:00:00Z' AND occurred_at < '2026-09-12T00:00:00Z'",
            fx.app
        ),
    )
    .await;
    assert!(pinned > 0);
    // - restored (already in Parquet), inside the pin and outside any pin.
    seed_transactions(&mut c, fx.app, at(2026, 9, 10, 5), 4, 60, "restored").await;
    seed_transactions(&mut c, fx.app, at(2026, 8, 25, 5), 4, 60, "restored").await;
    c.batch_execute(&format!(
        "UPDATE transactions SET restored_pin_id = '{}' WHERE name = 'restored'",
        pin.id
    ))
    .await
    .unwrap();

    let eligible = 2600 + 300 - pinned;
    let total_default = scalar(
        &mut c,
        "SELECT count(*)::bigint AS n FROM transactions_default",
    )
    .await;
    assert_eq!(total_default, 2600 + 300 + 5 + 5 + 3 + 8);

    // Before: the day counts read the DEFAULT partition, and are right.
    let (from, to) = (at(2026, 8, 1, 0), at(2026, 11, 1, 0));
    let before = cold_day_total(&fx, "transactions", fx.app, from, to).await;

    // Small batches and a per-cycle budget, so the backlog takes several
    // batches AND several runs, the way 21 GB will.
    let cfg = fx.cfg(1_000, 1_500);
    let first = fx.sweep("transactions", &cfg).await;
    assert!(
        !first.caught_up,
        "the budget stops the first run: {first:?}"
    );
    assert!(first.moved <= 1_500 && first.moved > 0, "{first:?}");
    let (runs, rest) = fx.sweep_until_caught_up("transactions", &cfg).await;
    assert!(runs >= 1);
    assert_eq!(first.moved + rest, eligible, "every eligible row moved");

    // Gone from Postgres; everything else untouched.
    assert_eq!(
        scalar(
            &mut c,
            "SELECT count(*)::bigint AS n FROM transactions_default"
        )
        .await,
        total_default - eligible
    );
    for (tag, n) in [("grace", 5), ("hot", 5), ("unfolded", 3), ("restored", 8)] {
        assert_eq!(
            tagged_in_default(&mut c, "transactions", "name", tag).await,
            n,
            "{tag}"
        );
    }
    assert_eq!(
        tagged_in_default(&mut c, "transactions", "name", "late").await,
        pinned
    );

    // In cold storage exactly once.
    let (rows, keys) = cold_rows_and_keys(&fx.glob("transactions"));
    assert_eq!(rows, eligible, "every moved row is in Parquet");
    assert_eq!(keys, rows, "no row is in Parquet twice");
    // No moved row's key is still in Postgres, and no cold row is restored.
    let src = format!(
        "read_parquet('{}', hive_partitioning=true, union_by_name=true)",
        fx.glob("transactions")
    );
    assert_eq!(
        duck_scalar(&format!(
            "SELECT count(*) FROM {src} WHERE name <> 'late' OR restored_pin_id IS NOT NULL"
        )),
        0
    );
    // One file per batch, each inside one app and one month, named for it.
    let files = late_files(&fx.cold_dir("transactions"));
    assert!(files.len() >= 4, "{files:?}");
    let months: std::collections::BTreeSet<String> = files
        .iter()
        .map(|f| {
            let s = f.display().to_string();
            s[s.find("app_id=").unwrap()..s.rfind('/').unwrap()].to_string()
        })
        .collect();
    assert_eq!(
        months,
        [
            format!("app_id={}/year=2026/month=10", fx.app),
            format!("app_id={}/year=2026/month=8", fx.app),
            format!("app_id={}/year=2026/month=9", fx.app),
            format!("app_id={}/year=2026/month=9", fx.app2),
        ]
        .into_iter()
        .collect()
    );
    // Every batch is done and its counts add up.
    let done = scalar(
        &mut c,
        "SELECT coalesce(sum(rows_deleted), 0)::bigint AS n FROM tier_default_batches \
          WHERE state = 'done' AND rows_deleted = rows_exported",
    )
    .await;
    assert_eq!(done, eligible);
    assert_eq!(
        scalar(
            &mut c,
            "SELECT count(*)::bigint AS n FROM tier_default_batches WHERE state <> 'done'"
        )
        .await,
        0
    );

    // The cross-tier day counts are the same as before the move.
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        before
    );

    // Visible to the cold readers. The purge's survivor count and recompute:
    let eng = DuckEngine::open().unwrap();
    let glob = cold_partition_glob(&fx.cold.display().to_string(), "transactions", fx.app);
    assert_eq!(
        eng.count_in_purge_scope(&glob, fx.app, &[], from, to)
            .unwrap(),
        2600 - pinned
    );
    let by_user = eng
        .counts_by_key(&glob, fx.app, "distinct_id", &["user-3".to_string()])
        .unwrap();
    let hot_user3 = scalar(
        &mut c,
        &format!(
            "SELECT count(*)::bigint AS n FROM transactions \
              WHERE app_id = '{}' AND distinct_id = 'user-3' AND name = 'late'",
            fx.app
        ),
    )
    .await;
    assert_eq!(by_user.len(), 1);
    // 2600 rows, g % 7 = 3: every seeded row of user-3 is now either cold or
    // still pinned in Postgres.
    assert_eq!(
        by_user[0].count + hot_user3,
        (0..2600).filter(|g| g % 7 == 3).count() as i64
    );
    // The restore path (and so a restore of a swept day) reads them too.
    let (rs, re) = (at(2026, 8, 20, 0), at(2026, 8, 22, 0));
    assert_eq!(
        eng.count_restorable(&glob, Some(fx.app), rs, re).unwrap(),
        (0..2600)
            .filter(|g| at(2026, 8, 20, 0) + Duration::minutes(g * 37) < re)
            .count() as i64
    );

    // Idempotent: another run moves nothing and writes no file.
    let again = fx.sweep("transactions", &cfg).await;
    assert_eq!((again.moved, again.caught_up), (0, true), "{again:?}");
    assert_eq!(late_files(&fx.cold_dir("transactions")).len(), files.len());

    // Paced: once caught up, the next sweep waits for the interval, even
    // though a new late row has arrived meanwhile.
    seed_transactions(&mut c, fx.app, at(2026, 8, 21, 3), 1, 1, "later").await;
    let paced = SweepConfig {
        interval: Duration::hours(24),
        ..cfg.clone()
    };
    let waited = fx.sweep("transactions", &paced).await;
    assert_eq!(waited.skipped, Some("caught up recently"));
    assert_eq!(
        tagged_in_default(&mut c, "transactions", "name", "later").await,
        1
    );
    // ...and the day counts show that row anyway, from the DEFAULT partition.
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        before + 1
    );
    let r = fx.sweep("transactions", &cfg).await;
    assert_eq!(r.moved, 1);
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        before + 1
    );

    // The health row says what happened.
    assert_eq!(
        scalar(
            &mut c,
            "SELECT default_rows_moved AS n FROM tiering_health WHERE table_name = 'transactions'"
        )
        .await,
        eligible + 1
    );

    drop(c);
    fx.cleanup().await;
}

/// The person page and active users read archived ROWS and distinct people:
/// a late analytics event, once moved, must still be on the person's page and
/// in the day's distinct count.
#[tokio::test]
async fn moved_events_are_on_the_person_page_and_in_active_users() {
    let Some(fx) = Fx::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping default-partition sweep");
        return;
    };
    let mut c = fx.conn().await;
    c.batch_execute(&format!(
        "INSERT INTO analytics_events (app_id, name, distinct_id, session_id, occurred_at, properties) \
         SELECT '{app}', 'screen_view', 'person-' || (g % 3), 's-' || (g % 2), \
                TIMESTAMPTZ '2026-10-05T10:00:00Z' + make_interval(mins => g), \
                jsonb_build_object('g', g) \
           FROM generate_series(0, 59) g",
        app = fx.app
    ))
    .await
    .unwrap();
    let r = fx
        .sweep("analytics_events", &fx.cfg(1_000, 1_000_000))
        .await;
    assert_eq!((r.moved, r.caught_up), (60, true), "{r:?}");
    assert_eq!(
        scalar(
            &mut c,
            "SELECT count(*)::bigint AS n FROM analytics_events_default"
        )
        .await,
        0
    );

    let eng = DuckEngine::open().unwrap();
    let base = fx.cold.display().to_string();
    let rows = eng
        .archived_rows(
            &base,
            "analytics_events",
            fx.app,
            &RowQuery {
                key: RowKey::DistinctIds(vec!["person-1".into()]),
                env: RowEnv::All,
                ranges: vec![TimeRange {
                    start: at(2026, 10, 1, 0),
                    end: at(2026, 11, 1, 0),
                }],
                order: RowOrder::OldestFirst,
                limit: 100,
                json_columns: vec!["properties".into()],
            },
        )
        .unwrap();
    assert_eq!(
        rows.len(),
        20,
        "person-1's twenty events, from the late file"
    );
    let first: serde_json::Value = serde_json::from_str(&rows[0]).unwrap();
    assert!(first["properties"]["g"].is_number(), "{first}");
    let glob = cold_partition_glob(&base, "analytics_events", fx.app);
    let users = eng
        .distinct_users_by_day(&glob, fx.app, at(2026, 10, 5, 0), at(2026, 10, 6, 0), &[])
        .unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].count, 3);

    drop(c);
    fx.cleanup().await;
}

/// A late error whose trace lives in the stack pool is moved with the trace
/// materialized, exactly as a partition export writes it.
#[tokio::test]
async fn a_pooled_stack_trace_is_materialized_in_the_late_file() {
    let Some(fx) = Fx::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping default-partition sweep");
        return;
    };
    let mut c = fx.conn().await;
    c.batch_execute(&format!(
        "INSERT INTO error_stack_blobs (sha256, content) \
         VALUES ('\\x0102', '[{{\"function\": \"pooled_frame\"}}]'::jsonb); \
         WITH i AS (INSERT INTO issues (app_id, fingerprint) VALUES ('{app}', 'fp') RETURNING id) \
         INSERT INTO error_events (app_id, issue_id, fingerprint, message, stacktrace, stacktrace_sha256, occurred_at) \
         SELECT '{app}'::uuid, i.id, 'fp', 'pooled', '[]'::jsonb, '\\x0102'::bytea, TIMESTAMPTZ '2026-10-07T08:00:00Z' FROM i \
         UNION ALL \
         SELECT '{app}'::uuid, i.id, 'fp', 'inline', '[{{\"function\": \"inline_frame\"}}]'::jsonb, NULL, TIMESTAMPTZ '2026-10-07T09:00:00Z' FROM i",
        app = fx.app
    ))
    .await
    .unwrap();
    let r = fx.sweep("error_events", &fx.cfg(1_000, 1_000_000)).await;
    assert_eq!(r.moved, 2, "{r:?}");
    let src = format!(
        "read_parquet('{}', hive_partitioning=true, union_by_name=true)",
        fx.glob("error_events")
    );
    assert_eq!(
        duck_scalar(&format!(
            "SELECT count(*) FROM {src} WHERE CAST(stacktrace AS VARCHAR) LIKE '%pooled_frame%'"
        )),
        1
    );
    assert_eq!(
        duck_scalar(&format!(
            "SELECT count(*) FROM {src} WHERE CAST(stacktrace AS VARCHAR) LIKE '%inline_frame%'"
        )),
        1
    );
    // The pool hash is not in the file, as in every export.
    let duck = duckdb::Connection::open_in_memory().unwrap();
    let mut stmt = duck
        .prepare(&format!("DESCRIBE SELECT * FROM {src}"))
        .unwrap();
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!cols.iter().any(|c| c == "stacktrace_sha256"), "{cols:?}");

    drop(c);
    fx.cleanup().await;
}

/// The crash points between the copy and the delete. Each leaves the ledger
/// and the file system in a state the next run must finish without writing
/// any row a second time — and the day counts must be exact in each state.
#[tokio::test]
async fn a_crash_between_the_copy_and_the_delete_never_duplicates_or_loses_a_row() {
    let Some(fx) = Fx::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping default-partition sweep");
        return;
    };
    let mut c = fx.conn().await;
    let cold_dir = fx.cold_dir("transactions");
    let (from, to) = (at(2026, 8, 1, 0), at(2026, 11, 1, 0));

    // Three batches' worth of late rows, one per crash point.
    seed_transactions(&mut c, fx.app, at(2026, 8, 3, 0), 50, 10, "a").await;
    seed_transactions(&mut c, fx.app, at(2026, 9, 3, 0), 50, 10, "b").await;
    seed_transactions(&mut c, fx.app, at(2026, 10, 3, 0), 50, 10, "c").await;
    // What the sweep would use: the fold has passed every row above.
    let cutoff = Utc::now();
    let expected = 150;
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        expected
    );

    // Write a batch's file the way the sweep does, without finishing it.
    let stage = |b: &ledger::LateBatch| {
        let spec = LateSpec {
            batch_id: b.id,
            table: "transactions".into(),
            app_id: b.app_id,
            start: b.range_start,
            end: b.range_end,
            received_cutoff: b.received_cutoff,
        };
        let staged = DuckEngine::open()
            .unwrap()
            .stage_late_batch(&fx.url, &spec, &cold_dir)
            .unwrap();
        (spec, staged)
    };

    // (a) Killed after the rename, before anything else: `exporting`, with
    //     its file in cold storage.
    let a = ledger::begin_batch(
        &mut c,
        "transactions",
        fx.app,
        (at(2026, 8, 1, 0), at(2026, 9, 1, 0)),
        cutoff,
    )
    .await
    .unwrap();
    let (spec_a, staged) = stage(&a);
    assert_eq!(staged.rows, 50);
    staged.commit(&cold_dir, &spec_a.file_rel()).unwrap();

    // (b) Killed part-way through the deletes: `exported`, half deleted.
    let b = ledger::begin_batch(
        &mut c,
        "transactions",
        fx.app,
        (at(2026, 9, 1, 0), at(2026, 10, 1, 0)),
        cutoff,
    )
    .await
    .unwrap();
    let (spec_b, staged) = stage(&b);
    staged.commit(&cold_dir, &spec_b.file_rel()).unwrap();
    let keys = DuckEngine::open()
        .unwrap()
        .late_batch_keys(&cold_dir, &spec_b.file_rel())
        .unwrap()
        .unwrap();
    assert!(ledger::mark_exported(&mut c, b.id, keys.len() as i64)
        .await
        .unwrap());
    let b_row = ledger::open_batches(&mut c, "transactions")
        .await
        .unwrap()
        .into_iter()
        .find(|x| x.id == b.id)
        .unwrap();
    assert_eq!(
        ledger::delete_exported_rows(&mut c, &b_row, &keys[..20])
            .await
            .unwrap(),
        20
    );

    // (c) Killed while writing: `exporting`, staged but never renamed (the
    //     restart's `clear_staging` removes the stage).
    let cb = ledger::begin_batch(
        &mut c,
        "transactions",
        fx.app,
        (at(2026, 10, 1, 0), at(2026, 11, 1, 0)),
        cutoff,
    )
    .await
    .unwrap();
    let (_spec_c, staged) = stage(&cb);
    staged.discard();

    // In this state every row is in exactly one place a reader counts: the
    // day counts are exact, not doubled by the files of (a) and (b).
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        expected
    );
    assert_eq!(cold_rows_and_keys(&fx.glob("transactions")), (100, 100));

    // A restart finishes (a) and (b) from their files and abandons (c),
    // before the restore executor starts...
    let (finished, moved) = default_sweep::finish_all_open(&mut c, &fx.cold.display().to_string())
        .await
        .unwrap();
    assert_eq!((finished, moved), (3, 50 + 30));
    assert!(ledger::open_batches(&mut c, "transactions")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        expected
    );
    // ...and the next sweep moves (c)'s rows in a batch of its own.
    let r = fx.sweep("transactions", &fx.cfg(1_000, 1_000_000)).await;
    assert!(r.caught_up, "{r:?}");
    assert_eq!(r.moved, 50, "{r:?}");
    assert_eq!(
        scalar(
            &mut c,
            "SELECT count(*)::bigint AS n FROM transactions_default"
        )
        .await,
        0
    );
    let (rows, keys) = cold_rows_and_keys(&fx.glob("transactions"));
    assert_eq!(
        (rows, keys),
        (expected, expected),
        "each row archived exactly once"
    );
    assert_eq!(
        late_files(&cold_dir).len(),
        3,
        "(a) and (b) were not written again"
    );
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        expected
    );
    let states: Vec<(String, i64)> = {
        #[derive(diesel::QueryableByName)]
        struct S {
            #[diesel(sql_type = diesel::sql_types::Text)]
            state: String,
            #[diesel(sql_type = BigInt)]
            n: i64,
        }
        diesel::sql_query(
            "SELECT state, count(*)::bigint AS n FROM tier_default_batches GROUP BY 1 ORDER BY 1",
        )
        .load::<S>(&mut c)
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.state, s.n))
        .collect()
    };
    assert_eq!(states, vec![("abandoned".into(), 1), ("done".into(), 3)]);

    // Finishing a finished batch is refused rather than repeated.
    let done_a = ledger::LateBatch {
        state: ledger::STATE_DONE.to_string(),
        ..a.clone()
    };
    assert!(finish_batch(&mut c, &cold_dir, done_a).await.is_err());
    assert_eq!(late_files(&cold_dir).len(), 3);

    // A straggler that matches a finished batch's predicate (it committed
    // with a `received_at` older than that batch's cutoff) but is not in its
    // file is counted, from Postgres — a done batch hides nothing...
    c.batch_execute(&format!(
        "INSERT INTO transactions (app_id, name, op, duration_ms, occurred_at, received_at) \
         VALUES ('{}', 'straggler', 'http', 1, TIMESTAMPTZ '2026-08-04T00:00:00Z', \
                 TIMESTAMPTZ '{}')",
        fx.app,
        (a.received_cutoff - Duration::minutes(1)).to_rfc3339()
    ))
    .await
    .unwrap();
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        expected + 1
    );
    // ...and is moved by the next sweep, still counted once.
    let r = fx.sweep("transactions", &fx.cfg(1_000, 1_000_000)).await;
    assert_eq!(r.moved, 1, "{r:?}");
    assert_eq!(
        cold_day_total(&fx, "transactions", fx.app, from, to).await,
        expected + 1
    );
    assert_eq!(
        cold_rows_and_keys(&fx.glob("transactions")),
        (expected + 1, expected + 1)
    );

    drop(c);
    fx.cleanup().await;
}

/// A stop request between batches leaves the rest for the next run.
#[tokio::test]
async fn a_stop_request_ends_the_sweep_between_batches() {
    let Some(fx) = Fx::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping default-partition sweep");
        return;
    };
    let mut c = fx.conn().await;
    seed_transactions(&mut c, fx.app, at(2026, 8, 3, 0), 10, 10, "late").await;
    let lock = tokio::sync::Mutex::new(());
    let (_tx, stop) = tokio::sync::watch::channel(true);
    let r = sweep_table(
        &mut c,
        &fx.cfg(1_000, 1_000_000),
        "transactions",
        &lock,
        &stop,
    )
    .await
    .unwrap();
    assert_eq!((r.moved, r.caught_up), (0, false), "{r:?}");
    assert_eq!(
        tagged_in_default(&mut c, "transactions", "name", "late").await,
        10
    );
    // A sweep that did not catch up is due again at once.
    let r = fx
        .sweep(
            "transactions",
            &SweepConfig {
                interval: Duration::hours(24),
                ..fx.cfg(1_000, 1_000_000)
            },
        )
        .await;
    assert_eq!((r.moved, r.caught_up), (10, true), "{r:?}");

    drop(c);
    fx.cleanup().await;
}

/// The sweep itself finishes a batch an earlier run left open before it
/// starts a new one, and yields to a restore instead of waiting for it.
#[tokio::test]
async fn the_sweep_finishes_open_batches_first_and_yields_to_a_restore() {
    let Some(fx) = Fx::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping default-partition sweep");
        return;
    };
    let mut c = fx.conn().await;
    let cold_dir = fx.cold_dir("transactions");
    seed_transactions(&mut c, fx.app, at(2026, 8, 3, 0), 40, 10, "late").await;
    seed_transactions(&mut c, fx.app, at(2026, 9, 3, 0), 40, 10, "late").await;

    // Left `exporting` with its file in place: August.
    let b = ledger::begin_batch(
        &mut c,
        "transactions",
        fx.app,
        (at(2026, 8, 1, 0), at(2026, 9, 1, 0)),
        Utc::now(),
    )
    .await
    .unwrap();
    let spec = LateSpec {
        batch_id: b.id,
        table: "transactions".into(),
        app_id: b.app_id,
        start: b.range_start,
        end: b.range_end,
        received_cutoff: b.received_cutoff,
    };
    DuckEngine::open()
        .unwrap()
        .stage_late_batch(&fx.url, &spec, &cold_dir)
        .unwrap()
        .commit(&cold_dir, &spec.file_rel())
        .unwrap();

    // A restore holds the cold-write lock: the sweep does nothing, not even
    // the open batch, and does not wait.
    let lock = tokio::sync::Mutex::new(());
    let held = lock.lock().await;
    let (_tx, stop) = tokio::sync::watch::channel(false);
    let r = sweep_table(
        &mut c,
        &fx.cfg(1_000, 1_000_000),
        "transactions",
        &lock,
        &stop,
    )
    .await
    .unwrap();
    assert_eq!(r.skipped, Some("a restore is running"), "{r:?}");
    assert_eq!(r.moved, 0);
    drop(held);

    // Free again: the open batch first, from its file, then September.
    let r = sweep_table(
        &mut c,
        &fx.cfg(1_000, 1_000_000),
        "transactions",
        &lock,
        &stop,
    )
    .await
    .unwrap();
    assert_eq!((r.batches, r.moved, r.caught_up), (2, 80, true), "{r:?}");
    assert_eq!(cold_rows_and_keys(&fx.glob("transactions")), (80, 80));
    assert_eq!(late_files(&cold_dir).len(), 2);
    assert_eq!(
        scalar(
            &mut c,
            "SELECT count(*)::bigint AS n FROM transactions_default"
        )
        .await,
        0
    );

    drop(c);
    fx.cleanup().await;
}
