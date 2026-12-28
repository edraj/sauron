//! `repo::create_range_partition` — pre-creating a day's partition must not
//! fight ingest.
//!
//! `CREATE TABLE … PARTITION OF` takes ACCESS EXCLUSIVE on the parent, reads
//! the whole DEFAULT partition to prove no row belongs to the new one, and
//! locks every table the foreign keys reference. Done as one bare statement it
//! deadlocks with an ingest batch, blocks the table for as long as that read
//! takes, and queues ingest behind any long dashboard query. These tests pin
//! each of those on a real Postgres, on the real tables, so a foreign key
//! added later is covered too.

mod common;

use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use common::TestDb;
use diesel::sql_types::BigInt;
use diesel_async::{RunQueryDsl, SimpleAsyncConnection};
use sauron_db::repo::{self, CreateOutcome};
use sauron_db::rollups::fold;

#[derive(diesel::QueryableByName)]
struct N {
    #[diesel(sql_type = BigInt)]
    n: i64,
}

async fn scalar(conn: &mut sauron_db::PgConn, sql: &str) -> i64 {
    diesel::sql_query(sql)
        .get_result::<N>(conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .n
}

async fn exists(conn: &mut sauron_db::PgConn, table: &str) -> bool {
    scalar(
        conn,
        &format!("SELECT count(*)::bigint AS n FROM pg_class WHERE relname = '{table}'"),
    )
    .await
        == 1
}

/// The day `days` from now: its partition suffix and bounds.
fn day(days: i64) -> (String, DateTime<Utc>, DateTime<Utc>) {
    let d: NaiveDate = Utc::now().date_naive() + Duration::days(days);
    let start = d.and_hms_opt(0, 0, 0).expect("valid").and_utc();
    (
        d.format("%Y_%m_%d").to_string(),
        start,
        start + Duration::days(1),
    )
}

/// CHECK constraints on a DEFAULT partition. The pre-check adds one and must
/// always take it away again: while it is there, rows for that day are refused.
async fn checks_on_default(conn: &mut sauron_db::PgConn, table: &str) -> i64 {
    scalar(
        conn,
        &format!(
            "SELECT count(*)::bigint AS n FROM pg_constraint \
             WHERE conrelid = '{table}_default'::regclass AND contype = 'c'"
        ),
    )
    .await
}

/// Until some backend of this database waits for a lock on `table`.
async fn wait_for_a_waiter_on(conn: &mut sauron_db::PgConn, table: &str) {
    for _ in 0..200 {
        let waiting = scalar(
            conn,
            &format!(
                "SELECT count(*)::bigint AS n FROM pg_locks \
                 WHERE NOT granted AND relation = '{table}'::regclass \
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())"
            ),
        )
        .await;
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    panic!("nothing ever waited for a lock on {table}");
}

/// An ingest batch writes the referenced tables first (`error_stack_blobs`,
/// then the event that points at it), and only then takes the event table. A
/// create that holds the event table while asking for the referenced ones is
/// the other half of a deadlock.
#[tokio::test]
async fn creating_a_partition_does_not_deadlock_with_a_batch() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let mut conn = db.conn().await;
    let (suffix, start, end) = day(30);

    for table in [
        "error_events",
        "analytics_events",
        "transactions",
        "sessions",
    ] {
        let mut writer = db.extra_conn().await;
        writer
            .batch_execute(
                "BEGIN; LOCK TABLE apps, app_environments, issues, error_stack_blobs \
                 IN ROW EXCLUSIVE MODE;",
            )
            .await
            .unwrap();

        let mut creator = db.extra_conn().await;
        let suffix_ = suffix.clone();
        let create = tokio::spawn(async move {
            repo::create_range_partition(&mut creator, table, &suffix_, start, end).await
        });
        // Every one of these tables references `apps`, so the create is stuck
        // there now — holding whatever it locked before it.
        wait_for_a_waiter_on(&mut conn, "apps").await;

        writer
            .batch_execute(&format!(
                "LOCK TABLE {table} IN ROW EXCLUSIVE MODE; COMMIT;"
            ))
            .await
            .unwrap_or_else(|e| panic!("{table}: the batch must not lose a deadlock: {e}"));
        let out = create
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("{table}: the create must not lose a deadlock: {e}"));
        assert_eq!(out, CreateOutcome::Created, "{table}");
        assert!(exists(&mut conn, &format!("{table}_{suffix}")).await);
    }
    db.cleanup().await;
}

/// While the create waits for the table, every later query on it queues
/// behind, ingest included. A long reader must make it give up, leave nothing
/// behind, and leave the connection usable; the next pass creates.
#[tokio::test]
async fn creation_gives_up_on_a_busy_table_and_succeeds_next_time() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let mut conn = db.conn().await;
    let (suffix, start, end) = day(30);

    let mut reader = db.extra_conn().await;
    reader
        .batch_execute("BEGIN; LOCK TABLE ONLY transactions IN ACCESS SHARE MODE;")
        .await
        .unwrap();
    let out = tokio::time::timeout(
        StdDuration::from_secs(20),
        repo::create_range_partition(&mut conn, "transactions", &suffix, start, end),
    )
    .await
    .expect("the create must give up, not wait for the reader")
    .expect("a busy table is not an error");
    assert_eq!(out, CreateOutcome::LockBusy);
    assert_eq!(
        checks_on_default(&mut conn, "transactions").await,
        0,
        "a create that gave up must not leave its check behind"
    );

    reader.batch_execute("ROLLBACK").await.unwrap();
    let out = repo::create_range_partition(&mut conn, "transactions", &suffix, start, end)
        .await
        .unwrap();
    assert_eq!(out, CreateOutcome::Created);
    let out = repo::create_range_partition(&mut conn, "transactions", &suffix, start, end)
        .await
        .unwrap();
    assert_eq!(out, CreateOutcome::Exists);
    db.cleanup().await;
}

/// The read of the DEFAULT partition must happen BEFORE the table is locked,
/// and must not be repeated once it is. On a production host that partition
/// was 9.6 GB: read under ACCESS EXCLUSIVE, it stops ingest and every
/// dashboard query on the table.
#[tokio::test]
async fn the_default_partition_is_read_before_the_table_is_locked() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let ids = db.seed_two_envs().await;
    let mut conn = db.conn().await;
    let (suffix, start, end) = day(30);
    conn.batch_execute(&format!(
        "INSERT INTO transactions (app_id, op, name, duration_ms, occurred_at) \
         SELECT '{}', 'http', 'GET /', 1, now() - interval '60 days' \
           FROM generate_series(1, 5000)",
        ids.app_id
    ))
    .await
    .unwrap();
    const SEQ_ROWS: &str = "SELECT seq_tup_read::bigint AS n FROM pg_stat_user_tables \
         WHERE relid = 'transactions_default'::regclass";
    let rows = scalar(
        &mut conn,
        "SELECT count(*)::bigint AS n FROM transactions_default",
    )
    .await;
    conn.batch_execute("SELECT pg_stat_force_next_flush()")
        .await
        .unwrap();
    let before = scalar(&mut conn, SEQ_ROWS).await;

    // Holds the parent only, so the create gets as far as asking for it.
    let mut reader = db.extra_conn().await;
    reader
        .batch_execute("BEGIN; LOCK TABLE ONLY transactions IN ACCESS SHARE MODE;")
        .await
        .unwrap();
    let mut creator = db.extra_conn().await;
    let create = tokio::spawn(async move {
        let out =
            repo::create_range_partition(&mut creator, "transactions", &suffix, start, end).await;
        creator
            .batch_execute("SELECT pg_stat_force_next_flush()")
            .await
            .unwrap();
        out
    });
    wait_for_a_waiter_on(&mut conn, "transactions").await;
    let proven = scalar(
        &mut conn,
        "SELECT count(*)::bigint AS n FROM pg_constraint \
         WHERE conrelid = 'transactions_default'::regclass AND contype = 'c' AND convalidated",
    )
    .await;
    assert_eq!(
        proven, 1,
        "the default partition must be proven empty for the day before the \
         table is locked"
    );
    reader.batch_execute("ROLLBACK").await.unwrap();

    assert_eq!(create.await.unwrap().unwrap(), CreateOutcome::Created);
    let read = scalar(&mut conn, SEQ_ROWS).await - before;
    assert_eq!(
        read, rows,
        "the default rows must be read once, by the pre-check, and not again \
         under the lock"
    );
    assert_eq!(checks_on_default(&mut conn, "transactions").await, 0);
    db.cleanup().await;
}

/// The pre-check refuses rows for the new day while it is in place. For a day
/// whose events may already be arriving — the worker was down, or this is a
/// fresh install — that would lose them, so such a day goes without it.
#[tokio::test]
async fn a_day_that_may_already_have_events_is_never_refused_rows() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let mut conn = db.conn().await;

    for ahead in [0, 1] {
        let (suffix, start, end) = day(ahead);
        let mut reader = db.extra_conn().await;
        reader
            .batch_execute("BEGIN; LOCK TABLE ONLY transactions IN ACCESS SHARE MODE;")
            .await
            .unwrap();
        let mut creator = db.extra_conn().await;
        let create = tokio::spawn(async move {
            repo::create_range_partition(&mut creator, "transactions", &suffix, start, end).await
        });
        wait_for_a_waiter_on(&mut conn, "transactions").await;
        assert_eq!(
            checks_on_default(&mut conn, "transactions").await,
            0,
            "{ahead} day(s) ahead"
        );
        reader.batch_execute("ROLLBACK").await.unwrap();
        assert_eq!(create.await.unwrap().unwrap(), CreateOutcome::Created);
    }
    db.cleanup().await;
}

/// A check left by a worker that was killed mid-create must not outlive the
/// next create on the table, whichever day that one is for.
#[tokio::test]
async fn a_check_left_by_a_killed_worker_is_cleared() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let mut conn = db.conn().await;
    for ahead in [1, 30] {
        let (suffix, start, end) = day(ahead);
        conn.batch_execute(&format!(
            "ALTER TABLE transactions_default ADD CONSTRAINT {} \
             CHECK (occurred_at < '2099-01-01' OR occurred_at >= '2099-01-02') NOT VALID",
            repo::PRECREATE_CHECK
        ))
        .await
        .unwrap();
        let out = repo::create_range_partition(&mut conn, "transactions", &suffix, start, end)
            .await
            .unwrap();
        assert_eq!(out, CreateOutcome::Created);
        assert_eq!(
            checks_on_default(&mut conn, "transactions").await,
            0,
            "{ahead} day(s) ahead"
        );
    }
    db.cleanup().await;
}

/// A day whose rows are already in the DEFAULT partition can never get its own
/// (Postgres refuses). That is an error for that day only: if it stopped the
/// days after it, each of them would start without a partition in turn, and
/// the worker would never recover from having been down for a week.
#[tokio::test]
async fn a_day_that_cannot_be_created_does_not_stop_the_days_after_it() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let ids = db.seed_two_envs().await;
    let mut conn = db.conn().await;

    // Rows for today and for a far day, in the default of each table.
    let days: Vec<_> = [0, 1, 30, 31].into_iter().map(day).collect();
    for (suffix, ..) in &days {
        conn.batch_execute(&format!("DROP TABLE IF EXISTS sessions_{suffix}"))
            .await
            .unwrap();
    }
    conn.batch_execute(&format!(
        "INSERT INTO transactions (app_id, op, name, duration_ms, occurred_at) \
         VALUES ('{app}', 'http', 'GET /', 1, now()), \
                ('{app}', 'http', 'GET /', 1, now() + interval '30 days'); \
         INSERT INTO sessions (app_id, session_id, started_at, last_event_at) \
         VALUES ('{app}', 's', now(), now());",
        app = ids.app_id
    ))
    .await
    .unwrap();

    repo::create_range_partitions(&mut conn, "transactions", &days)
        .await
        .expect_err("two of the days hold rows in the default partition");
    let mut made = Vec::new();
    for (suffix, ..) in &days {
        made.push(exists(&mut conn, &format!("transactions_{suffix}")).await);
    }
    assert_eq!(made, [false, true, false, true], "transactions");
    assert_eq!(checks_on_default(&mut conn, "transactions").await, 0);

    fold::ensure_session_partitions(&mut conn)
        .await
        .expect_err("today's session is in the default partition");
    assert!(
        exists(&mut conn, &format!("sessions_{}", days[1].0)).await,
        "tomorrow's sessions partition must still be created"
    );
    db.cleanup().await;
}

/// One busy pass costs ingest one lock wait, however many days are missing.
#[tokio::test]
async fn a_busy_table_is_waited_for_once_per_pass() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let mut conn = db.conn().await;
    let days: Vec<_> = (30..34).map(day).collect();

    let mut reader = db.extra_conn().await;
    reader
        .batch_execute("BEGIN; LOCK TABLE ONLY transactions IN ACCESS SHARE MODE;")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let made = repo::create_range_partitions(&mut conn, "transactions", &days)
        .await
        .expect("a busy table is not an error");
    let waited = started.elapsed();
    assert_eq!(made, 0);
    assert!(
        waited < StdDuration::from_secs(9),
        "four missing days waited {waited:?}; the lock timeout is 5 s"
    );
    reader.batch_execute("ROLLBACK").await.unwrap();
    db.cleanup().await;
}

/// `sessions` rows are updated for as long as the session lasts, so its
/// partitions carry their own autovacuum settings, not the event tables'.
#[tokio::test]
async fn a_new_sessions_partition_keeps_its_own_autovacuum_settings() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let mut conn = db.conn().await;
    let part = format!("sessions_{}", day(5).0);
    conn.batch_execute(&format!("DROP TABLE {part}"))
        .await
        .unwrap();
    assert_eq!(fold::ensure_session_partitions(&mut conn).await.unwrap(), 1);
    let set = scalar(
        &mut conn,
        &format!(
            "SELECT count(*)::bigint AS n FROM pg_class c, unnest(c.reloptions) o \
             WHERE c.relname = '{part}' AND o IN ( \
               'autovacuum_vacuum_scale_factor=0.0', 'autovacuum_vacuum_threshold=5000', \
               'autovacuum_analyze_scale_factor=0.0', 'autovacuum_analyze_threshold=5000')"
        ),
    )
    .await;
    assert_eq!(set, 4, "{part} must carry all four settings");
    db.cleanup().await;
}
