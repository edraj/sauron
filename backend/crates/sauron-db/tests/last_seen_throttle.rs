//! Migration `2026-11-29-000086_last_seen_hot_updates` and the ingest-side
//! `last_seen` throttle, [`sauron_db::batch::LAST_SEEN_RESOLUTION`].
//!
//! On production (Nov 2026) every signal rewrote `last_seen` on five tables,
//! so no update could be HOT and the `last_seen` indexes bloated to 4-10 GB
//! each. These pin both halves of the fix: what the migration leaves in the
//! catalog, and that a write within the resolution leaves `last_seen` (so
//! every indexed column) alone while one past it advances.

mod common;

use chrono::{DateTime, SubsecRound, Utc};
use common::TestDb;
use diesel::sql_types::{BigInt, Nullable, Text, Timestamptz, Uuid as SqlUuid};
use diesel::QueryableByName;
use diesel_async::{RunQueryDsl, SimpleAsyncConnection};
use sauron_db::batch::{self, LAST_SEEN_RESOLUTION};
use sauron_db::{repo, AsyncPgConnection};
use uuid::Uuid;

const UP_SQL: &str =
    include_str!("../../../migrations/2026-11-29-000086_last_seen_hot_updates/up.sql");
const DOWN_SQL: &str =
    include_str!("../../../migrations/2026-11-29-000086_last_seen_hot_updates/down.sql");

const TABLES: [&str; 5] = [
    "event_users",
    "devices",
    "event_user_environments",
    "person_releases",
    "device_environments",
];
/// Nothing reads these in `last_seen` order (see up.sql).
const DROPPED: [&str; 3] = [
    "devices_app_last_seen_idx",
    "event_user_env_last_seen_idx",
    "device_env_app_env_idx",
];
/// A screen walks these in order and stops at a page (see up.sql).
const KEPT: [&str; 3] = [
    "event_users_app_last_seen_idx",
    "person_releases_last_seen_idx",
    "person_releases_person_idx",
];

#[derive(QueryableByName)]
struct N {
    #[diesel(sql_type = BigInt)]
    n: i64,
}

#[derive(QueryableByName)]
struct Opt {
    #[diesel(sql_type = Nullable<Text>)]
    v: Option<String>,
}

async fn index_exists(conn: &mut AsyncPgConnection, name: &str) -> bool {
    let r: N = diesel::sql_query(
        "SELECT count(*) AS n FROM pg_indexes \
         WHERE schemaname = current_schema() AND indexname = $1",
    )
    .bind::<Text, _>(name)
    .get_result(conn)
    .await
    .expect("pg_indexes");
    r.n == 1
}

async fn fillfactor(conn: &mut AsyncPgConnection, table: &str) -> Option<String> {
    let r: Opt = diesel::sql_query(
        "SELECT (SELECT option_value FROM pg_options_to_table(c.reloptions) \
                  WHERE option_name = 'fillfactor') AS v \
         FROM pg_class c WHERE c.oid = $1::text::regclass",
    )
    .bind::<Text, _>(table)
    .get_result(conn)
    .await
    .expect("reloptions");
    r.v
}

async fn assert_migrated_state(conn: &mut AsyncPgConnection, when: &str) {
    for t in TABLES {
        assert_eq!(
            fillfactor(conn, t).await.as_deref(),
            Some("80"),
            "{when}: {t} must leave HOT room"
        );
    }
    for i in DROPPED {
        assert!(!index_exists(conn, i).await, "{when}: {i} must be gone");
    }
    for i in KEPT {
        assert!(index_exists(conn, i).await, "{when}: {i} must stay");
    }
}

/// What the migration chain leaves behind: room on every page of the five
/// tables, the three unread `last_seen` indexes gone, the two a screen walks
/// (plus `person_releases_person_idx`, the "current release" probe) kept.
#[tokio::test]
async fn migration_drops_only_the_unread_last_seen_indexes() {
    let Some(db) = TestDb::setup().await else {
        panic!("TEST_DATABASE_URL unset — this test must not silently skip");
    };
    let mut conn = db.conn().await;
    assert_migrated_state(&mut conn, "after migrating").await;
    drop(conn);
    db.cleanup().await;
}

/// down.sql restores exactly what up.sql removed, and up.sql applies both over
/// the restored indexes and over none — the operator REINDEXed these under the
/// same names, and sauron-migrate runs at every service start, so either state
/// can be what it meets. Each file runs the way diesel runs it: one
/// multi-statement query.
#[tokio::test]
async fn migration_reverts_and_reapplies_with_or_without_the_indexes() {
    let Some(db) = TestDb::setup().await else {
        panic!("TEST_DATABASE_URL unset — this test must not silently skip");
    };
    let mut conn = db.conn().await;

    conn.batch_execute(DOWN_SQL).await.expect("down.sql");
    for t in TABLES {
        assert_eq!(
            fillfactor(&mut conn, t).await,
            None,
            "down: {t} fillfactor reset"
        );
    }
    for i in DROPPED.into_iter().chain(KEPT) {
        assert!(index_exists(&mut conn, i).await, "down: {i} must exist");
    }

    conn.batch_execute(UP_SQL)
        .await
        .expect("up.sql over the indexes");
    assert_migrated_state(&mut conn, "up over the indexes").await;

    conn.batch_execute(UP_SQL)
        .await
        .expect("up.sql with them already gone");
    assert_migrated_state(&mut conn, "up again").await;

    drop(conn);
    db.cleanup().await;
}

#[derive(QueryableByName, Debug)]
struct Seen {
    #[diesel(sql_type = BigInt)]
    events_count: i64,
    #[diesel(sql_type = Timestamptz)]
    first_seen: DateTime<Utc>,
    #[diesel(sql_type = Timestamptz)]
    last_seen: DateTime<Utc>,
}

/// One row of a rollup table, keyed by `key_col = key` within the app.
async fn seen(
    conn: &mut AsyncPgConnection,
    table: &str,
    key_col: &str,
    app_id: Uuid,
    key: &str,
) -> Seen {
    diesel::sql_query(format!(
        "SELECT events_count, first_seen, last_seen FROM {table} \
         WHERE app_id = $1 AND {key_col} = $2"
    ))
    .bind::<SqlUuid, _>(app_id)
    .bind::<Text, _>(key)
    .get_result(conn)
    .await
    .unwrap_or_else(|e| panic!("read {table}: {e}"))
}

/// HOT updates this transaction has made on `table` so far.
async fn xact_hot_updates(conn: &mut AsyncPgConnection, table: &str) -> i64 {
    let r: N =
        diesel::sql_query("SELECT pg_stat_get_xact_tuples_hot_updated($1::text::regclass) AS n")
            .bind::<Text, _>(table)
            .get_result(conn)
            .await
            .expect("xact stats");
    r.n
}

/// Which of the four `GREATEST`-style rollups a [`Bump`] writes.
#[derive(Clone, Copy, Debug)]
enum Rollup {
    Devices,
    PersonEnvs,
    PersonReleases,
    DeviceEnvs,
}

impl Rollup {
    const ALL: [Rollup; 4] = [
        Rollup::Devices,
        Rollup::PersonEnvs,
        Rollup::PersonReleases,
        Rollup::DeviceEnvs,
    ];

    fn table(self) -> &'static str {
        match self {
            Rollup::Devices => "devices",
            Rollup::PersonEnvs => "event_user_environments",
            Rollup::PersonReleases => "person_releases",
            Rollup::DeviceEnvs => "device_environments",
        }
    }

    fn key_col(self) -> &'static str {
        match self {
            Rollup::Devices | Rollup::DeviceEnvs => "device_key",
            Rollup::PersonEnvs | Rollup::PersonReleases => "distinct_id",
        }
    }

    /// Whether a counter-only update can be HOT. `event_user_environments`
    /// indexes its three counters (`event_user_env_{events,errors,sessions}_idx`),
    /// so an update that bumps one never is, throttle or not.
    fn counter_update_can_be_hot(self) -> bool {
        !matches!(self, Rollup::PersonEnvs)
    }
}

/// One signal at `at` carrying `events` events, through the batched path
/// (`per_item = false`) or its single-row twin in `repo`.
async fn bump(
    conn: &mut AsyncPgConnection,
    rollup: Rollup,
    per_item: bool,
    app_id: Uuid,
    key: &str,
    at: DateTime<Utc>,
    events: i64,
) {
    let r = match (rollup, per_item) {
        (Rollup::Devices, false) => {
            batch::bump_devices(
                conn,
                &[batch::DeviceBump {
                    app_id,
                    device_key: key.into(),
                    family: None,
                    model: None,
                    os_name: None,
                    os_version: None,
                    arch: None,
                    browser: None,
                    distinct_id: None,
                    first_at: at,
                    last_at: at,
                    events_delta: events,
                    errors_delta: 0,
                }],
            )
            .await
        }
        (Rollup::Devices, true) => {
            repo::bump_device(
                conn, app_id, key, None, None, None, None, None, None, None, at, events, 0,
            )
            .await
        }
        (Rollup::PersonEnvs, false) => {
            batch::bump_person_envs(
                conn,
                &[batch::PersonEnvBump {
                    app_id,
                    distinct_id: key.into(),
                    environment_id: None,
                    first_at: at,
                    last_at: at,
                    events_delta: events,
                    errors_delta: 0,
                    sessions_delta: 0,
                }],
            )
            .await
        }
        (Rollup::PersonEnvs, true) => {
            repo::bump_person_env(conn, app_id, key, None, at, events, 0, 0).await
        }
        (Rollup::PersonReleases, false) => {
            batch::bump_person_releases(
                conn,
                &[batch::PersonReleaseBump {
                    app_id,
                    distinct_id: key.into(),
                    environment_id: None,
                    release: "1.0.0".into(),
                    first_at: at,
                    last_at: at,
                    events_delta: events,
                    errors_delta: 0,
                    sessions_delta: 0,
                }],
            )
            .await
        }
        (Rollup::PersonReleases, true) => {
            repo::bump_person_release(conn, app_id, key, None, Some("1.0.0"), at, events, 0, 0)
                .await
        }
        (Rollup::DeviceEnvs, false) => {
            batch::bump_device_envs(
                conn,
                &[batch::DeviceEnvBump {
                    app_id,
                    device_key: key.into(),
                    environment_id: None,
                    first_at: at,
                    last_at: at,
                    events_delta: events,
                    errors_delta: 0,
                    sessions_delta: 0,
                }],
            )
            .await
        }
        (Rollup::DeviceEnvs, true) => {
            repo::bump_device_env(conn, app_id, key, None, at, events, 0, 0).await
        }
    };
    r.unwrap_or_else(|e| panic!("bump {rollup:?} per_item={per_item}: {e}"));
}

/// The throttle on every `GREATEST`-style rollup, both ingest paths.
///
/// A signal within [`LAST_SEEN_RESOLUTION`] of the stored `last_seen` — and
/// one exactly at it: the rule is MORE than — leaves `last_seen` where it was
/// while the counters and `first_seen` move exactly as before; the first
/// signal past it advances `last_seen` to that signal; and the next window is
/// measured from the new stored value, not the first one. Before the
/// throttle, step 2 already moved `last_seen` and this fails there.
///
/// Step 2 also runs inside a transaction and reads that transaction's HOT
/// count: on the three tables whose counters are unindexed, a counter-only
/// update now changes no indexed column at all.
#[tokio::test]
async fn rollup_last_seen_moves_only_past_the_resolution() {
    let Some(db) = TestDb::setup().await else {
        panic!("TEST_DATABASE_URL unset — this test must not silently skip");
    };
    let mut conn = db.conn().await;
    let app_id = db.seed_two_envs().await.app_id;
    let r = LAST_SEEN_RESOLUTION;
    let minute = chrono::TimeDelta::minutes(1);
    // timestamptz keeps microseconds; truncate so equality is exact.
    let t0 = (Utc::now() - chrono::TimeDelta::hours(1)).trunc_subsecs(6);

    for rollup in Rollup::ALL {
        for per_item in [false, true] {
            let who = format!("{rollup:?} per_item={per_item}");
            let key = format!("throttle-{}-{per_item}", rollup.table());
            let (table, key_col) = (rollup.table(), rollup.key_col());

            // 1. Insert: exact.
            bump(&mut conn, rollup, per_item, app_id, &key, t0, 1).await;
            let s = seen(&mut conn, table, key_col, app_id, &key).await;
            assert_eq!(
                (s.events_count, s.first_seen, s.last_seen),
                (1, t0, t0),
                "{who}: insert"
            );

            // 2. A minute later: counted, last_seen untouched, and HOT where
            //    the counters are unindexed.
            conn.batch_execute("BEGIN").await.expect("begin");
            let hot_before = xact_hot_updates(&mut conn, table).await;
            bump(&mut conn, rollup, per_item, app_id, &key, t0 + minute, 2).await;
            let hot = xact_hot_updates(&mut conn, table).await - hot_before;
            conn.batch_execute("COMMIT").await.expect("commit");
            let s = seen(&mut conn, table, key_col, app_id, &key).await;
            assert_eq!(s.events_count, 3, "{who}: counters still accumulate");
            assert_eq!(
                s.last_seen, t0,
                "{who}: a signal within the resolution must not move last_seen"
            );
            if rollup.counter_update_can_be_hot() {
                assert_eq!(hot, 1, "{who}: a counter-only update must be HOT");
            }

            // 3. Backdated: first_seen is not throttled.
            bump(
                &mut conn,
                rollup,
                per_item,
                app_id,
                &key,
                t0 - minute * 10,
                1,
            )
            .await;
            let s = seen(&mut conn, table, key_col, app_id, &key).await;
            assert_eq!(
                (s.events_count, s.first_seen, s.last_seen),
                (4, t0 - minute * 10, t0),
                "{who}: first_seen must still move back"
            );

            // 4. Exactly the resolution later: not MORE than it.
            bump(&mut conn, rollup, per_item, app_id, &key, t0 + r, 1).await;
            let s = seen(&mut conn, table, key_col, app_id, &key).await;
            assert_eq!(
                s.last_seen, t0,
                "{who}: exactly the resolution does not advance"
            );

            // 5. Past it: advances to that signal.
            bump(
                &mut conn,
                rollup,
                per_item,
                app_id,
                &key,
                t0 + r + minute,
                1,
            )
            .await;
            let s = seen(&mut conn, table, key_col, app_id, &key).await;
            assert_eq!(
                s.last_seen,
                t0 + r + minute,
                "{who}: past the resolution advances"
            );

            // 6. The window restarts at the stored value: 2 minutes after step 5
            //    is 8 minutes after t0, but within the resolution of t0 + 6m.
            bump(
                &mut conn,
                rollup,
                per_item,
                app_id,
                &key,
                t0 + r + minute * 3,
                1,
            )
            .await;
            let s = seen(&mut conn, table, key_col, app_id, &key).await;
            assert_eq!(
                (s.events_count, s.last_seen),
                (7, t0 + r + minute),
                "{who}: measured from the stored value, not the first one"
            );
        }
    }

    drop(conn);
    db.cleanup().await;
}

#[derive(QueryableByName)]
struct Person {
    #[diesel(sql_type = Timestamptz)]
    last_seen: DateTime<Utc>,
    #[diesel(sql_type = Text)]
    xmin: String,
    #[diesel(sql_type = Text)]
    properties: String,
}

async fn person(conn: &mut AsyncPgConnection, app_id: Uuid, did: &str) -> Person {
    diesel::sql_query(
        "SELECT last_seen, xmin::text AS xmin, properties::text AS properties \
         FROM event_users WHERE app_id = $1 AND distinct_id = $2",
    )
    .bind::<SqlUuid, _>(app_id)
    .bind::<Text, _>(did)
    .get_result(conn)
    .await
    .expect("read event_users")
}

/// Pretend the person was last written `ago` before now.
async fn age_person(
    conn: &mut AsyncPgConnection,
    app_id: Uuid,
    did: &str,
    ago: chrono::TimeDelta,
) -> DateTime<Utc> {
    let at = (Utc::now() - ago).trunc_subsecs(6);
    diesel::sql_query(
        "UPDATE event_users SET last_seen = $3 WHERE app_id = $1 AND distinct_id = $2",
    )
    .bind::<SqlUuid, _>(app_id)
    .bind::<Text, _>(did)
    .bind::<Timestamptz, _>(at)
    .execute(conn)
    .await
    .expect("age the person");
    at
}

/// The batched touch, or its single-row twin; rows affected.
async fn touch(conn: &mut AsyncPgConnection, per_item: bool, app_id: Uuid, did: &str) -> usize {
    if per_item {
        repo::touch_event_user(conn, app_id, did).await
    } else {
        batch::touch_event_users(conn, &[(app_id, did.to_string())]).await
    }
    .expect("touch")
}

/// The `event_users` touch writes nothing else, so within the resolution it
/// skips the row outright: no new row version (`xmin` unchanged), not merely
/// an unchanged value. Past it, `last_seen` moves to `now()`. Both the batched
/// and the per-item touch.
#[tokio::test]
async fn event_user_touch_skips_a_fresh_row() {
    let Some(db) = TestDb::setup().await else {
        panic!("TEST_DATABASE_URL unset — this test must not silently skip");
    };
    let mut conn = db.conn().await;
    let app_id = db.seed_two_envs().await.app_id;
    let minute = chrono::TimeDelta::minutes(1);

    for per_item in [false, true] {
        let did = format!("touch-{per_item}");

        assert_eq!(
            touch(&mut conn, per_item, app_id, &did).await,
            1,
            "per_item={per_item}: the first touch creates the row"
        );

        let fresh = age_person(&mut conn, app_id, &did, minute).await;
        let before = person(&mut conn, app_id, &did).await;
        assert_eq!(
            touch(&mut conn, per_item, app_id, &did).await,
            0,
            "per_item={per_item}: a fresh row is not updated"
        );
        let after = person(&mut conn, app_id, &did).await;
        assert_eq!(
            after.last_seen, fresh,
            "per_item={per_item}: last_seen unchanged"
        );
        assert_eq!(
            after.xmin, before.xmin,
            "per_item={per_item}: no new row version"
        );

        let stale = age_person(&mut conn, app_id, &did, LAST_SEEN_RESOLUTION + minute).await;
        assert_eq!(
            touch(&mut conn, per_item, app_id, &did).await,
            1,
            "per_item={per_item}: a stale row is updated"
        );
        let after = person(&mut conn, app_id, &did).await;
        assert!(
            after.last_seen > stale + LAST_SEEN_RESOLUTION,
            "per_item={per_item}: last_seen must move to now(), got {} (was {stale})",
            after.last_seen
        );
    }

    drop(conn);
    db.cleanup().await;
}

/// `identify()` always merges the traits, and moves `last_seen` only past the
/// resolution — so a repeat identify changes no indexed column.
#[tokio::test]
async fn identify_merges_traits_and_throttles_last_seen() {
    let Some(db) = TestDb::setup().await else {
        panic!("TEST_DATABASE_URL unset — this test must not silently skip");
    };
    let mut conn = db.conn().await;
    let app_id = db.seed_two_envs().await.app_id;
    let did = "identify-throttle";
    let minute = chrono::TimeDelta::minutes(1);

    repo::upsert_event_user(
        &mut conn,
        app_id,
        did,
        &serde_json::json!({ "plan": "free" }),
    )
    .await
    .expect("first identify");

    let fresh = age_person(&mut conn, app_id, did, minute).await;
    repo::upsert_event_user(
        &mut conn,
        app_id,
        did,
        &serde_json::json!({ "plan": "pro" }),
    )
    .await
    .expect("second identify");
    let p = person(&mut conn, app_id, did).await;
    assert_eq!(
        p.properties, r#"{"plan": "pro"}"#,
        "traits must still merge"
    );
    assert_eq!(p.last_seen, fresh, "a fresh last_seen must not move");

    let stale = age_person(&mut conn, app_id, did, LAST_SEEN_RESOLUTION + minute).await;
    repo::upsert_event_user(&mut conn, app_id, did, &serde_json::json!({ "seats": 3 }))
        .await
        .expect("third identify");
    let p = person(&mut conn, app_id, did).await;
    assert_eq!(p.properties, r#"{"plan": "pro", "seats": 3}"#);
    assert!(
        p.last_seen > stale + LAST_SEEN_RESOLUTION,
        "a stale last_seen moves to now()"
    );

    drop(conn);
    db.cleanup().await;
}
