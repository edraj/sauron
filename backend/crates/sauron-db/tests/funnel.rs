//! The funnel's fetch, against a real database.
//!
//! What the rules MEAN is settled by the unit tests in `funnel::eval`, with no
//! database. What only Postgres can answer is here: that each step's filter
//! reaches the right events, that breakdown values come from where they claim
//! to, that strict order sees the events in between, and — because no result
//! can show it — that the query never opens a partition outside its window.

mod common;

use chrono::{DateTime, Duration, Utc};
use common::TestDb;
use diesel::pg::Pg;
use diesel::query_builder::{AstPass, Query, QueryFragment, QueryId};
use diesel::sql_types::{Jsonb, Nullable, Text, Timestamptz, Uuid as SqlUuid};
use diesel::QueryResult;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use sauron_db::funnel::def::FunnelDef;
use sauron_db::funnel::eval::{Buckets, Outcome, PeopleQuery, Totals, NO_VALUE};
use sauron_db::funnel::fetch::{self, FunnelQuery, ReadyFilter, ReadyFunnel, Values};
use sauron_db::query_plan::prepare::prepare;
use sauron_db::scope::{Range, ReadScope};
use sauron_query::{parse, resolve, Resource};
use serde_json::{json, Value};
use uuid::Uuid;

fn t0() -> DateTime<Utc> {
    "2026-03-02T09:00:00Z".parse().unwrap()
}

fn window() -> Range {
    Range::new(t0() - Duration::days(1), Some(t0() + Duration::days(6)))
}

struct Row<'a> {
    who: &'a str,
    name: &'a str,
    minute: i64,
    props: Value,
}

fn row<'a>(who: &'a str, name: &'a str, minute: i64, props: Value) -> Row<'a> {
    Row {
        who,
        name,
        minute,
        props,
    }
}

async fn insert(conn: &mut AsyncPgConnection, app: Uuid, env: Option<Uuid>, rows: &[Row<'_>]) {
    for r in rows {
        diesel::sql_query(
            "INSERT INTO analytics_events \
               (app_id, environment_id, name, distinct_id, properties, release, occurred_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind::<SqlUuid, _>(app)
        .bind::<Nullable<SqlUuid>, _>(env)
        .bind::<Text, _>(r.name)
        .bind::<Text, _>(r.who)
        .bind::<Jsonb, _>(&r.props)
        .bind::<Text, _>("9.9")
        .bind::<Timestamptz, _>(t0() + Duration::minutes(r.minute))
        .execute(conn)
        .await
        .unwrap();
    }
}

async fn ready(
    conn: &mut AsyncPgConnection,
    app: Uuid,
    steps: Value,
    options: Value,
) -> ReadyFunnel {
    let def = FunnelDef::new(
        serde_json::from_value(steps).unwrap(),
        serde_json::from_value(options).unwrap(),
    );
    def.validate().unwrap();
    let mut step_filters = Vec::new();
    for s in &def.steps {
        step_filters.push(filter(conn, app, s.filter.as_deref()).await);
    }
    ReadyFunnel {
        filter: filter(conn, app, def.options.filter.as_deref()).await,
        step_filters,
        def,
    }
}

async fn filter(conn: &mut AsyncPgConnection, app: Uuid, q: Option<&str>) -> Option<ReadyFilter> {
    let node = resolve(&parse(q?).unwrap(), Resource::Events).unwrap();
    let ctx = prepare(&node, Resource::Events, app, Utc::now(), conn)
        .await
        .unwrap()
        .ctx;
    Some(ReadyFilter { node, ctx })
}

fn buckets() -> Buckets {
    Buckets {
        origin_us: window().from.timestamp_micros(),
        width_us: 86_400_000_000,
        count: 7,
    }
}

async fn totals(
    conn: &mut AsyncPgConnection,
    app: Uuid,
    steps: Value,
    options: Value,
) -> (Totals, std::collections::HashMap<u32, String>) {
    let f = ready(conn, app, steps, options).await;
    let attribution = f
        .def
        .options
        .breakdown
        .as_ref()
        .map(|b| (b.attribution, b.step));
    let mut t = Totals::new(f.rules(), attribution, buckets());
    let mut values = Values::default();
    let q = FunnelQuery::new(&f, &ReadScope::all(app), &window()).unwrap();
    fetch::run(conn, q, &mut t, &mut values).await.unwrap();
    (t, values.names())
}

async fn counts(conn: &mut AsyncPgConnection, app: Uuid, steps: Value, options: Value) -> Vec<i64> {
    let n = steps.as_array().unwrap().len();
    totals(conn, app, steps, options).await.0.counts[..n].to_vec()
}

#[tokio::test]
async fn steps_filters_and_order_reach_the_right_events() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    insert(
        &mut conn,
        app,
        None,
        &[
            row("ann", "fx.open", 0, json!({ "src": "ad" })),
            row("ann", "fx.idle", 1, json!({})),
            row("ann", "fx.buy", 2, json!({ "plan": "pro" })),
            row("bob", "fx.open", 0, json!({ "src": "ad" })),
            row("bob", "fx.subscribe", 1, json!({ "plan": "free" })),
            row("cat", "fx.open", 0, json!({ "src": "mail" })),
            row("cat", "$screen", 1, json!({})),
            row("cat", "fx.buy", 2, json!({ "plan": "free" })),
            row("dan", "fx.buy", 0, json!({ "plan": "pro" })),
            row("dan", "fx.open", 5, json!({ "src": "ad" })),
        ],
    )
    .await;
    let mut c = async |steps: Value, options: Value| counts(&mut conn, app, steps, options).await;

    assert_eq!(c(json!(["fx.open", "fx.buy"]), json!({})).await, [4, 2]);
    let either = json!(["fx.open", { "events": ["fx.buy", "fx.subscribe"] }]);
    assert_eq!(c(either.clone(), json!({})).await, [4, 3], "either event");
    assert_eq!(
        c(either.clone(), json!({ "order": "any" })).await,
        [4, 4],
        "dan bought first"
    );
    assert_eq!(
        c(either.clone(), json!({ "order": "strict" })).await,
        [4, 2],
        "ann's idle came between; cat's synthetic $screen row does not count"
    );
    assert_eq!(
        c(
            json!(["fx.open", { "events": ["fx.buy", "fx.subscribe"], "filter": "properties.plan:free" }]),
            json!({})
        )
        .await,
        [4, 2],
        "a step's filter narrows that step only"
    );
    assert_eq!(
        c(either.clone(), json!({ "filter": "properties.plan:free" })).await,
        [0, 0],
        "the funnel's filter applies to every event, and no open carries a plan"
    );
    assert_eq!(
        c(
            either.clone(),
            json!({ "exclusions": [{ "event": "fx.idle", "from": 0, "to": 1 }] })
        )
        .await,
        [3, 2],
        "ann is gone from every step"
    );
    assert_eq!(
        c(
            either,
            json!({ "window": { "value": 1, "unit": "minute" } })
        )
        .await,
        [4, 1]
    );

    drop(conn);
    db.cleanup().await;
}

#[tokio::test]
async fn breakdowns_read_the_value_they_name() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let app = db.seed_two_envs().await.app_id;
    let mut conn = db.conn().await;
    insert(
        &mut conn,
        app,
        None,
        &[
            row(
                "ann",
                "fx.open",
                0,
                json!({ "geo": { "cc": "DZ" }, "a.b": "dot" }),
            ),
            row("ann", "fx.buy", 2, json!({})),
            row("bob", "fx.open", 0, json!({ "geo": { "cc": "FR" } })),
            row("cat", "fx.open", 0, json!({})),
        ],
    )
    .await;
    diesel::sql_query(
        "INSERT INTO event_users (app_id, distinct_id, properties, first_seen, last_seen) \
         VALUES ($1, 'ann', '{\"tier\":\"gold\"}', now(), now()), ($1, 'bob', '{\"tier\":\"tin\"}', now(), now())",
    )
    .bind::<SqlUuid, _>(app)
    .execute(&mut conn)
    .await
    .unwrap();

    let mut by = async |kind: &str, key: &str| {
        let (t, names) = totals(
            &mut conn,
            app,
            json!(["fx.open", "fx.buy"]),
            json!({ "breakdown": { "kind": kind, "key": key } }),
        )
        .await;
        let mut v: Vec<(String, i64, i64)> = t
            .by_value
            .iter()
            .map(|(id, c)| {
                let name = if *id == NO_VALUE {
                    "-"
                } else {
                    names[id].as_str()
                };
                (name.to_string(), c[0], c[1])
            })
            .collect();
        v.sort();
        v
    };
    let want = |v: &[(&str, i64, i64)]| -> Vec<(String, i64, i64)> {
        v.iter().map(|(n, a, b)| (n.to_string(), *a, *b)).collect()
    };
    assert_eq!(
        by("event_property", "geo.cc").await,
        want(&[("-", 1, 0), ("DZ", 1, 1), ("FR", 1, 0)])
    );
    assert_eq!(
        by("event_property", "a.b").await,
        want(&[("-", 2, 0), ("dot", 1, 1)]),
        "a key that itself contains a dot"
    );
    assert_eq!(
        by("person_property", "tier").await,
        want(&[("-", 1, 0), ("gold", 1, 1), ("tin", 1, 0)])
    );
    assert_eq!(by("release", "").await, want(&[("9.9", 3, 1)]));

    // The people behind one bar, for one breakdown value.
    let f = ready(
        &mut conn,
        app,
        json!(["fx.open", "fx.buy"]),
        json!({ "breakdown": { "kind": "person_property", "key": "tier" } }),
    )
    .await;
    let mut values = Values::default();
    let want_tin = PeopleQuery {
        step: 1,
        outcome: Outcome::Dropped,
        value: Some(values.id_of(Some("tin"))),
        limit: 10,
    };
    let mut t = Totals::people(f.rules(), Some((Default::default(), 0)), want_tin);
    let q = FunnelQuery::new(&f, &ReadScope::all(app), &window()).unwrap();
    fetch::run(&mut conn, q, &mut t, &mut values).await.unwrap();
    let (people, total) = t.into_people();
    assert_eq!(total, 1);
    assert_eq!(people[0].distinct_id, "bob");

    drop(conn);
    db.cleanup().await;
}

/// `EXPLAIN` of the query the engine really runs. A retyped copy would stay
/// green while the shipped SQL regressed.
struct Explain(FunnelQuery);

impl QueryId for Explain {
    type QueryId = ();
    const HAS_STATIC_QUERY_ID: bool = false;
}

impl Query for Explain {
    type SqlType = Text;
}

impl QueryFragment<Pg> for Explain {
    fn walk_ast<'b>(&'b self, mut out: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        out.push_sql("EXPLAIN ");
        self.0.walk_ast(out)
    }
}

/// Every read of `analytics_events` has to be pruned to the window. Losing that
/// changes no count — it makes a funnel cost what the app has RETAINED instead
/// of what was asked for, which once meant 5.3 s against 51 ms for ten steps.
#[tokio::test]
async fn no_step_reads_outside_the_window() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("TEST_DATABASE_URL unset — skipping");
        return;
    };
    let ids = db.seed_two_envs().await;
    let mut conn = db.conn().await;
    for (name, from, to) in [
        ("before", "2020-01-01", "2020-02-01"),
        ("inside", "2020-02-01", "2020-03-01"),
        ("after", "2020-03-01", "2020-04-01"),
    ] {
        diesel::sql_query(format!(
            "CREATE TABLE analytics_events_probe_{name} PARTITION OF analytics_events \
             FOR VALUES FROM ('{from}') TO ('{to}')"
        ))
        .execute(&mut conn)
        .await
        .unwrap();
    }
    let range = Range::new(
        "2020-02-03T00:00:00Z".parse().unwrap(),
        Some("2020-02-20T00:00:00Z".parse().unwrap()),
    );
    for order in ["sequential", "strict", "any"] {
        let f = ready(
            &mut conn,
            ids.app_id,
            json!(["a", "b", "c", "d"]),
            json!({ "order": order }),
        )
        .await;
        let q = FunnelQuery::new(&f, &ReadScope::all(ids.app_id), &range).unwrap();
        let plan: Vec<String> = Explain(q).load(&mut conn).await.unwrap();
        let plan = plan.join("\n");
        assert!(
            plan.contains("probe_inside"),
            "{order}: reads nothing\n{plan}"
        );
        for outside in ["probe_before", "probe_after"] {
            assert!(!plan.contains(outside), "{order} opened {outside}:\n{plan}");
        }
    }

    drop(conn);
    db.cleanup().await;
}
