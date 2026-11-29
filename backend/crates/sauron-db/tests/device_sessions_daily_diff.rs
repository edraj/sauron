//! `device_sessions_daily` is REPLACE-maintained by writing the difference
//! only (`rollups::replace_device_session_days`): a recompute that produces
//! the same count for a (device, day, environment) must leave that row
//! unwritten, a changed count must be updated in place, a row the recompute
//! no longer produces must go, a new one must appear, and days outside the
//! dirty set must be untouched.
//!
//! "Unwritten" is checked through `xmin`: any UPDATE (or delete + insert)
//! gives the row a new tuple version with the writing transaction's id.
//!
//! Skips (does not fail) when `TEST_DATABASE_URL` is unset — see `common/mod.rs`.

mod common;

use chrono::NaiveDate;
use common::TestDb;
use diesel::sql_types::{BigInt, Date, Nullable, Text, Uuid as SqlUuid};
use diesel_async::RunQueryDsl;
use sauron_db::rollups::{replace_device_session_days, DeviceDayRow};
use uuid::Uuid;

#[derive(diesel::QueryableByName, Debug, Clone, PartialEq)]
struct Stored {
    #[diesel(sql_type = Text)]
    device_key: String,
    #[diesel(sql_type = Nullable<SqlUuid>)]
    environment_id: Option<Uuid>,
    #[diesel(sql_type = Date)]
    day: NaiveDate,
    #[diesel(sql_type = BigInt)]
    sessions: i64,
    #[diesel(sql_type = Text)]
    xmin: String,
}

async fn stored(conn: &mut sauron_db::PgConn, app: Uuid) -> Vec<Stored> {
    diesel::sql_query(
        "SELECT device_key, environment_id, day, sessions, xmin::text AS xmin \
         FROM device_sessions_daily WHERE app_id = $1 AND day < '2021-01-01' \
         ORDER BY day, device_key, environment_id NULLS FIRST",
    )
    .bind::<SqlUuid, _>(app)
    .get_results(conn)
    .await
    .unwrap()
}

fn row(app: Uuid, device: &str, env: Option<Uuid>, day: NaiveDate, sessions: i64) -> DeviceDayRow {
    DeviceDayRow {
        app,
        device_key: device.to_string(),
        env,
        day,
        sessions,
    }
}

fn find<'a>(
    rows: &'a [Stored],
    device: &str,
    env: Option<Uuid>,
    day: NaiveDate,
) -> Option<&'a Stored> {
    rows.iter()
        .find(|r| r.device_key == device && r.environment_id == env && r.day == day)
}

#[tokio::test]
async fn replace_writes_only_the_difference() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let ids = db.seed_two_envs().await;
    let app = ids.app_id;
    let env = Some(ids.env_a);
    let d1 = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2020, 1, 2).unwrap();
    let mut conn = db.conn().await;

    // First cycle: both days dirty.
    let first = vec![
        row(app, "same", env, d1, 1),
        row(app, "same-null-env", None, d1, 4),
        row(app, "changes", env, d1, 2),
        row(app, "vanishes", env, d1, 3),
        row(app, "other-day", env, d2, 7),
    ];
    replace_device_session_days(&mut conn, &[(app, d1), (app, d2)], &first)
        .await
        .unwrap();
    let before = stored(&mut conn, app).await;
    assert_eq!(before.len(), 5, "first cycle stores every row: {before:?}");

    // Second cycle, a separate transaction: only d1 dirty. "same" and
    // "same-null-env" recompute to the same counts, "changes" to a new one,
    // "vanishes" is gone, "appears" is new.
    let second = vec![
        row(app, "same", env, d1, 1),
        row(app, "same-null-env", None, d1, 4),
        row(app, "changes", env, d1, 5),
        row(app, "appears", env, d1, 1),
    ];
    replace_device_session_days(&mut conn, &[(app, d1)], &second)
        .await
        .unwrap();
    let after = stored(&mut conn, app).await;

    for (device, e) in [("same", env), ("same-null-env", None)] {
        let b = find(&before, device, e, d1).unwrap();
        let a = find(&after, device, e, d1).unwrap_or_else(|| panic!("{device} lost"));
        assert_eq!(a.sessions, b.sessions);
        assert_eq!(
            a.xmin, b.xmin,
            "{device}: an unchanged row must not be rewritten"
        );
    }
    let changed = find(&after, "changes", env, d1).expect("changed row kept");
    assert_eq!(changed.sessions, 5);
    assert_ne!(
        changed.xmin,
        find(&before, "changes", env, d1).unwrap().xmin
    );
    assert!(
        find(&after, "vanishes", env, d1).is_none(),
        "a row the recompute dropped must go"
    );
    assert_eq!(
        find(&after, "appears", env, d1).map(|r| r.sessions),
        Some(1)
    );
    // d2 was not dirty: untouched.
    let b2 = find(&before, "other-day", env, d2).unwrap();
    let a2 = find(&after, "other-day", env, d2).expect("non-dirty day kept");
    assert_eq!((a2.sessions, &a2.xmin), (b2.sessions, &b2.xmin));
    assert_eq!(after.len(), 5, "{after:?}");

    // A dirty day the recompute now finds empty loses all its rows.
    replace_device_session_days(&mut conn, &[(app, d2)], &[])
        .await
        .unwrap();
    assert!(find(&stored(&mut conn, app).await, "other-day", env, d2).is_none());

    drop(conn);
    db.cleanup().await;
}
