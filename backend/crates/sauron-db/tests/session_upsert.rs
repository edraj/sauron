//! The session write looks a session up by `(app_id, session_id)`, which does
//! not name the day it started. Planned from scratch, that lookup costs more
//! with every day of sessions kept: at 120 days the planning alone was most of
//! an ingest batch's Postgres time. `batch::bump_sessions` therefore looks in
//! the recent days first and keeps one plan per connection for the rest.
//!
//! The first half pins the cost, the second half that the split loses nothing:
//! a session is one row whichever half finds it.

mod common;

use chrono::{DateTime, Duration, Utc};
use common::TestDb;
use diesel::sql_types::{BigInt, Text};
use diesel_async::{RunQueryDsl, SimpleAsyncConnection};
use sauron_db::batch::{bump_sessions, SessionBump};
use sauron_db::repo::{self, CreateOutcome};
use sauron_db::PgConn;
use uuid::Uuid;

#[derive(diesel::QueryableByName)]
struct N {
    #[diesel(sql_type = BigInt)]
    n: i64,
}

#[derive(diesel::QueryableByName)]
struct T {
    #[diesel(sql_type = Text)]
    t: String,
}

async fn scalar(conn: &mut PgConn, sql: &str) -> i64 {
    diesel::sql_query(sql)
        .get_result::<N>(conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .n
}

async fn text(conn: &mut PgConn, sql: &str) -> String {
    diesel::sql_query(sql)
        .get_result::<T>(conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .t
}

/// Noon UTC, `days` from today, so a test never straddles midnight by a second.
fn noon(days: i64) -> DateTime<Utc> {
    (Utc::now().date_naive() + Duration::days(days))
        .and_hms_opt(12, 0, 0)
        .expect("valid")
        .and_utc()
}

fn partition(at: DateTime<Utc>) -> String {
    format!("sessions_{}", at.format("%Y_%m_%d"))
}

/// Give `at`'s day a partition of its own. A migrated database starts at the day
/// it was migrated, which for a reused template can be before today.
async fn create_day(conn: &mut PgConn, at: DateTime<Utc>) {
    let start = at
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("valid")
        .and_utc();
    let made = repo::create_range_partition(
        conn,
        "sessions",
        &start.format("%Y_%m_%d").to_string(),
        start,
        start + Duration::days(1),
    )
    .await
    .expect("create partition");
    assert_ne!(made, CreateOutcome::LockBusy, "{at}");
}

fn bump(app_id: Uuid, session_id: &str, at: DateTime<Utc>) -> SessionBump {
    SessionBump {
        app_id,
        session_id: session_id.to_string(),
        distinct_id: Some("p1".to_string()),
        device_key: Some("d1".to_string()),
        first_at: at,
        last_at: at,
        context: serde_json::json!({}),
        release: None,
        environment_id: None,
        ip: None,
        events_delta: 1,
        errors_delta: 0,
        unhandled_delta: 0,
    }
}

/// One committed batch, as `write_rows` runs it. Returns the ids it inserted.
async fn batch(conn: &mut PgConn, rows: &[SessionBump]) -> Vec<String> {
    conn.batch_execute("BEGIN").await.expect("begin");
    let inserted = bump_sessions(conn, rows).await.expect("bump_sessions");
    conn.batch_execute("COMMIT").await.expect("commit");
    let mut ids: Vec<String> = inserted.into_iter().map(|(_, s)| s).collect();
    ids.sort();
    ids
}

/// One item through the unbatched path. `true` when it created the session.
async fn single(conn: &mut PgConn, app_id: Uuid, session_id: &str, at: DateTime<Utc>) -> bool {
    repo::bump_session(
        conn,
        app_id,
        session_id,
        Some("p1"),
        Some("d1"),
        at,
        &serde_json::json!({}),
        None,
        None,
        None,
        1,
        0,
        0,
    )
    .await
    .expect("bump_session")
}

/// How often this connection ran a kept plan for a write to `sessions`. The
/// fixtures write sessions through it too, so compare two readings.
async fn kept_plan_runs(conn: &mut PgConn) -> i64 {
    scalar(
        conn,
        "SELECT COALESCE(sum(generic_plans), 0)::bigint AS n FROM pg_prepared_statements \
         WHERE statement LIKE 'UPDATE sessions%'",
    )
    .await
}

/// Rows read out of one partition. The counters can still hold what earlier
/// transactions on this connection did, so compare a reading before and after.
async fn rows_read(conn: &mut PgConn, partition: &str) -> i64 {
    scalar(
        conn,
        &format!(
            "SELECT (COALESCE(seq_tup_read, 0) + COALESCE(idx_tup_fetch, 0))::bigint AS n \
             FROM pg_stat_xact_all_tables WHERE relname = '{partition}'"
        ),
    )
    .await
}

/// Scans started on one partition. Compare two readings, as for [`rows_read`].
async fn scans(conn: &mut PgConn, partition: &str) -> i64 {
    scalar(
        conn,
        &format!(
            "SELECT (COALESCE(seq_scan, 0) + COALESCE(idx_scan, 0))::bigint AS n \
             FROM pg_stat_xact_all_tables WHERE relname = '{partition}'"
        ),
    )
    .await
}

/// `rows/events` of one session: `1/3` is one row counting three events.
async fn tally(conn: &mut PgConn, session_id: &str) -> String {
    text(
        conn,
        &format!(
            "SELECT count(*) || '/' || COALESCE(sum(events_count), 0) AS t \
             FROM sessions WHERE session_id = '{session_id}'"
        ),
    )
    .await
}

// ---------------------------------------------------------------------------
// What the lookup costs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_batch_for_recent_sessions_does_not_look_in_the_older_days() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    create_day(&mut conn, noon(-10)).await;
    batch(&mut conn, &[bump(app, "today", noon(0))]).await;

    conn.batch_execute("BEGIN").await.expect("begin");
    let old = scans(&mut conn, &partition(noon(-10))).await;
    let today = scans(&mut conn, &partition(noon(0))).await;
    bump_sessions(&mut conn, &[bump(app, "today", noon(0))])
        .await
        .expect("bump_sessions");
    let old = scans(&mut conn, &partition(noon(-10))).await - old;
    let today = scans(&mut conn, &partition(noon(0))).await - today;
    conn.batch_execute("ROLLBACK").await.expect("rollback");

    assert!(today > 0, "the session's own day has to be read");
    assert_eq!(
        old, 0,
        "a session found today was also looked up in old days"
    );

    drop(conn);
    db.cleanup().await;
}

#[tokio::test]
async fn the_older_days_are_planned_once_per_connection() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    create_day(&mut conn, noon(-10)).await;

    let before = kept_plan_runs(&mut conn).await;
    for _ in 0..4 {
        batch(&mut conn, &[bump(app, "old", noon(-10))]).await;
    }

    assert_eq!(
        kept_plan_runs(&mut conn).await - before,
        4,
        "every batch that looks in the older days must reuse the one plan"
    );
    assert_eq!(
        scalar(
            &mut conn,
            "SELECT COALESCE(sum(custom_plans), 0)::bigint AS n FROM pg_prepared_statements \
             WHERE statement LIKE 'UPDATE sessions%'"
        )
        .await,
        0,
        "the kept statement was planned again"
    );

    drop(conn);
    db.cleanup().await;
}

/// The unbatched path is what a failed batch is replayed through, one item at a
/// time, so it pays for the lookup far more often than a batch does.
#[tokio::test]
async fn the_unbatched_path_looks_up_a_session_the_same_way() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    create_day(&mut conn, noon(-10)).await;

    let before = kept_plan_runs(&mut conn).await;
    for _ in 0..4 {
        single(&mut conn, app, "old", noon(-10)).await;
    }
    assert_eq!(kept_plan_runs(&mut conn).await - before, 4);

    single(&mut conn, app, "today", noon(0)).await;
    let before = kept_plan_runs(&mut conn).await;
    single(&mut conn, app, "today", noon(0)).await;
    assert_eq!(
        kept_plan_runs(&mut conn).await,
        before,
        "a session found today was also looked up in old days"
    );

    drop(conn);
    db.cleanup().await;
}

/// A plan is chosen from how big each partition is at that moment. One made
/// just after midnight sees today's as empty, where every index looks equally
/// good, and can settle on one that walks all of the app's rows. Kept, it would
/// go on doing that as the day fills, until autovacuum happened to analyze it:
/// measured at 290 ms a batch by 60,000 rows.
#[tokio::test]
async fn a_batch_stays_cheap_while_a_new_day_fills() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    create_day(&mut conn, noon(-10)).await;
    let today = partition(noon(0));
    // Autovacuum is what would rescue a stale plan; the point is not needing it.
    conn.batch_execute(&format!(
        "TRUNCATE sessions; ALTER TABLE {today} SET (autovacuum_enabled = false)"
    ))
    .await
    .expect("empty the day");

    // Every plan this connection keeps is made while today is empty.
    for _ in 0..3 {
        batch(&mut conn, &[bump(app, "old", noon(-10))]).await;
    }
    assert_eq!(rows_in(&mut conn, &today).await, 0);

    diesel::sql_query(
        "INSERT INTO sessions (app_id, session_id, distinct_id, device_key, started_at, \
                               last_event_at) \
         SELECT $1, 'fill-' || g, 'p' || g, 'd' || g, $2, $2 FROM generate_series(1, 20000) g",
    )
    .bind::<diesel::sql_types::Uuid, _>(app)
    .bind::<diesel::sql_types::Timestamptz, _>(noon(0))
    .execute(&mut conn)
    .await
    .expect("fill today");

    // One of each kind. Few enough that reading the whole day is never the
    // cheaper plan, so any plan that does it is a stale one.
    let rows = [
        bump(app, "fill-1", noon(0)),
        bump(app, "old", noon(0)),
        bump(app, "new", noon(0)),
    ];

    conn.batch_execute("BEGIN").await.expect("begin");
    let before = rows_read(&mut conn, &today).await;
    let inserted = bump_sessions(&mut conn, &rows).await.expect("bump");
    let read = rows_read(&mut conn, &today).await - before;
    conn.batch_execute("COMMIT").await.expect("commit");

    assert_eq!(inserted, vec![(app, "new".to_string())]);
    assert!(
        read < 100,
        "3 sessions read {read} rows of a day that has 20,000: the plan walks it"
    );

    drop(conn);
    db.cleanup().await;
}

async fn rows_in(conn: &mut PgConn, partition: &str) -> i64 {
    scalar(
        conn,
        &format!("SELECT count(*)::bigint AS n FROM {partition}"),
    )
    .await
}

// ---------------------------------------------------------------------------
// That it still finds every session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn one_batch_updates_recent_and_older_sessions_and_inserts_only_the_new() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    create_day(&mut conn, noon(-1)).await;
    create_day(&mut conn, noon(-2)).await;
    create_day(&mut conn, noon(-40)).await;

    // `stray` has no partition for its day, so it lives in DEFAULT.
    let seeded = [
        ("today", 0),
        ("yesterday", -1),
        ("before-that", -2),
        ("ancient", -40),
        ("stray", -20),
    ];
    let rows: Vec<_> = seeded.iter().map(|(s, d)| bump(app, s, noon(*d))).collect();
    assert_eq!(batch(&mut conn, &rows).await.len(), seeded.len());
    assert_eq!(rows_in(&mut conn, "sessions_default").await, 1);

    // All of them are heard from now, together with one never seen before.
    let mut rows: Vec<_> = seeded.iter().map(|(s, _)| bump(app, s, noon(0))).collect();
    rows.push(bump(app, "new", noon(0)));
    assert_eq!(batch(&mut conn, &rows).await, vec!["new".to_string()]);

    for (s, days) in seeded {
        assert_eq!(tally(&mut conn, s).await, "1/2", "{s}");
        assert_eq!(
            text(
                &mut conn,
                &format!(
                    "SELECT (started_at AT TIME ZONE 'UTC')::text AS t \
                     FROM sessions WHERE session_id = '{s}'"
                )
            )
            .await,
            noon(days).format("%Y-%m-%d %H:%M:%S").to_string(),
            "{s} keeps its first start"
        );
    }
    assert_eq!(tally(&mut conn, "new").await, "1/1");

    drop(conn);
    db.cleanup().await;
}

/// An event that arrives late can be older than the session's start, which
/// moves the row to an older day. The next batch must follow it there.
#[tokio::test]
async fn a_session_moved_to_an_older_day_is_still_the_same_session() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    create_day(&mut conn, noon(-10)).await;

    batch(&mut conn, &[bump(app, "s", noon(0))]).await;
    assert!(batch(&mut conn, &[bump(app, "s", noon(-10))])
        .await
        .is_empty());
    assert_eq!(rows_in(&mut conn, &partition(noon(-10))).await, 1);
    assert!(batch(&mut conn, &[bump(app, "s", noon(0))])
        .await
        .is_empty());
    assert_eq!(tally(&mut conn, "s").await, "1/3");

    assert!(!single(&mut conn, app, "s", noon(0)).await);
    assert_eq!(tally(&mut conn, "s").await, "1/4");

    drop(conn);
    db.cleanup().await;
}

/// The same id in another app is another session.
#[tokio::test]
async fn a_session_id_shared_by_two_apps_stays_two_sessions() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    create_day(&mut conn, noon(-10)).await;
    let other = Uuid::new_v4();
    diesel::sql_query(
        "INSERT INTO apps (id, project_id, name, slug, app_type) \
         SELECT $2, project_id, 'other', 'other', app_type FROM apps WHERE id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(app)
    .bind::<diesel::sql_types::Uuid, _>(other)
    .execute(&mut conn)
    .await
    .expect("second app");

    batch(&mut conn, &[bump(app, "s", noon(0))]).await;
    // Known in `app`, new in `other`: found keys must be matched on both parts.
    assert_eq!(
        batch(
            &mut conn,
            &[bump(app, "s", noon(0)), bump(other, "s", noon(0))]
        )
        .await,
        vec!["s".to_string()]
    );
    assert_eq!(tally(&mut conn, "s").await, "2/3");

    drop(conn);
    db.cleanup().await;
}

/// Partitions come and go under a kept plan every day.
#[tokio::test]
async fn a_kept_plan_survives_partitions_being_created_and_dropped() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    let mut ddl = db.conn().await;
    create_day(&mut ddl, noon(-10)).await;
    create_day(&mut ddl, noon(-30)).await;
    batch(&mut conn, &[bump(app, "old", noon(-10))]).await;

    ddl.batch_execute(&format!("DROP TABLE {}", partition(noon(-30))))
        .await
        .expect("drop");
    create_day(&mut ddl, noon(-20)).await;

    // A session in the partition the plan was made without.
    assert_eq!(
        batch(&mut conn, &[bump(app, "later", noon(-20))]).await,
        vec!["later".to_string()]
    );
    assert_eq!(rows_in(&mut conn, &partition(noon(-20))).await, 1);
    let rows = [bump(app, "later", noon(0)), bump(app, "old", noon(0))];
    assert!(batch(&mut conn, &rows).await.is_empty());
    assert_eq!(tally(&mut conn, "later").await, "1/2");
    assert_eq!(tally(&mut conn, "old").await, "1/2");

    drop(conn);
    drop(ddl);
    db.cleanup().await;
}

/// Reusing a plan takes a planner setting, and the batch's other statements
/// share the transaction.
#[tokio::test]
async fn the_planner_setting_does_not_reach_the_rest_of_the_batch() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;

    conn.batch_execute("BEGIN").await.expect("begin");
    bump_sessions(&mut conn, &[bump(app, "new", noon(0))])
        .await
        .expect("bump_sessions");
    let mode = text(&mut conn, "SELECT current_setting('plan_cache_mode') AS t").await;
    conn.batch_execute("COMMIT").await.expect("commit");
    assert_eq!(mode, "auto");

    drop(conn);
    db.cleanup().await;
}
