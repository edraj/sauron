//! Streaming the events a funnel needs out of Postgres, one person at a time.
//!
//! One query, ordered by person and then time. Measured on 9M events / 30 days
//! with 4M matching: 1.9 s, against 1.6 s for a time-ordered stream (which
//! would have to hold every person's state at once) and 2.5 s for the chained
//! joins this replaces.
//!
//! Two properties of the SQL matter and neither shows in a result:
//!
//! * the window is a pair of CONSTANT bounds on `occurred_at`, so partitions
//!   outside it are never opened;
//! * the sort uses `COLLATE "C"`. Only grouping matters here, and byte order is
//!   a third faster than the database's locale.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use diesel::pg::Pg;
use diesel::query_builder::{AstPass, Query, QueryFragment, QueryId};
use diesel::sql_types::{Array, Integer, Nullable, Text, Timestamptz, Uuid as SqlUuid};
use diesel::QueryResult;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use futures_util::TryStreamExt;
use uuid::Uuid;

use sauron_query::ResolvedNode;

use super::def::{BreakdownDef, BreakdownKind, FunnelDef, StepOrder, MAX_STEPS};
use super::eval::{Ev, Rules, Totals, NO_VALUE};
use crate::query_plan::events::EventsLower;
use crate::query_plan::{lower, Frag, PlanError, PrepCtx};
use crate::schema::analytics_events;
use crate::scope::{EnvFilter, Range, ReadScope};

/// How long one funnel may run. It is computed off the request path, on a pool
/// with no budget of its own, so without this a pathological filter would hold
/// a connection for as long as it liked.
const STATEMENT_TIMEOUT_MS: i64 = 120_000;
/// Longest breakdown value kept; the rest is cut.
const MAX_VALUE_CHARS: i32 = 200;
/// Distinct breakdown values tracked before the rest are counted as "other".
/// Breaking down by something unique per event (an order id) must cost a
/// useless chart, not the server's memory.
const MAX_DISTINCT_VALUES: usize = 20_000;
/// Interned id for values past [`MAX_DISTINCT_VALUES`].
pub const OVERFLOW_VALUE: u32 = u32::MAX - 1;

/// A search query that has been resolved and had its environment names looked
/// up, ready to become SQL.
#[derive(Debug, Clone)]
pub struct ReadyFilter {
    pub node: ResolvedNode,
    pub ctx: PrepCtx,
}

/// A funnel with its text filters resolved. `step_filters` is parallel to
/// `def.steps`.
#[derive(Debug, Clone)]
pub struct ReadyFunnel {
    pub def: FunnelDef,
    pub step_filters: Vec<Option<ReadyFilter>>,
    pub filter: Option<ReadyFilter>,
}

impl ReadyFunnel {
    /// A funnel with no text filters, which needs no resolving.
    pub fn unfiltered(def: FunnelDef) -> Self {
        Self {
            step_filters: vec![None; def.steps.len()],
            filter: None,
            def,
        }
    }

    pub fn rules(&self) -> Rules {
        let o = &self.def.options;
        Rules {
            steps: self.def.steps.len(),
            order: o.order,
            window_us: o.window.secs().saturating_mul(1_000_000),
            exclusions: o.exclusions.iter().map(|x| (x.from, x.to)).collect(),
        }
    }
}

/// `CASE WHEN <name matches [AND filter]> THEN <bit> ELSE 0 END`
struct Matcher {
    names: Vec<String>,
    filter: Option<Frag<analytics_events::table>>,
    bit: i32,
}

enum ValueSource {
    None,
    /// `(literal key, dotted path)` into a JSON column of the event.
    EventJson(&'static str, String, Vec<String>),
    EventColumn(&'static str),
    PersonProperty(String, Vec<String>),
}

impl ValueSource {
    fn of(b: Option<&BreakdownDef>) -> Self {
        let Some(b) = b else { return ValueSource::None };
        let path = || b.key.split('.').map(str::to_string).collect();
        match b.kind {
            BreakdownKind::EventProperty => {
                ValueSource::EventJson("properties", b.key.clone(), path())
            }
            BreakdownKind::Tag => ValueSource::EventJson("tags", b.key.clone(), path()),
            BreakdownKind::Release => ValueSource::EventColumn("release"),
            BreakdownKind::Screen => ValueSource::EventColumn("screen"),
            BreakdownKind::PersonProperty => ValueSource::PersonProperty(b.key.clone(), path()),
        }
    }
}

/// The one query a funnel runs. Built with [`FunnelQuery::new`], which is also
/// where a filter the Events table cannot answer is reported.
pub struct FunnelQuery {
    app_id: Uuid,
    env: EnvFilter,
    from: DateTime<Utc>,
    to: Option<DateTime<Utc>>,
    /// Every event name any step or exclusion mentions.
    names: Vec<String>,
    /// Strict order only: the first step's names. See `walk_ast`.
    entrants: Option<Vec<String>>,
    filter: Option<Frag<analytics_events::table>>,
    matchers: Vec<Matcher>,
    value: ValueSource,
}

impl FunnelQuery {
    pub fn new(funnel: &ReadyFunnel, scope: &ReadScope, range: &Range) -> Result<Self, PlanError> {
        let lowerer = EventsLower {
            app_id: scope.app_id,
        };
        let frag = |f: &Option<ReadyFilter>| {
            f.as_ref()
                .map(|f| lower(&f.node, &lowerer, &f.ctx))
                .transpose()
        };
        let mut matchers = Vec::new();
        for (i, (step, filter)) in funnel
            .def
            .steps
            .iter()
            .zip(&funnel.step_filters)
            .enumerate()
        {
            matchers.push(Matcher {
                names: step.events.clone(),
                filter: frag(filter)?,
                bit: 1 << i,
            });
        }
        for (k, x) in funnel.def.options.exclusions.iter().enumerate() {
            matchers.push(Matcher {
                names: vec![x.event.clone()],
                filter: None,
                bit: 1 << (MAX_STEPS + k),
            });
        }
        let mut names: Vec<String> = matchers.iter().flat_map(|m| m.names.clone()).collect();
        names.sort_unstable();
        names.dedup();
        Ok(Self {
            app_id: scope.app_id,
            env: scope.env.clone(),
            from: range.from,
            to: range.to,
            names,
            entrants: (funnel.def.options.order == StepOrder::Strict)
                .then(|| funnel.def.steps[0].events.clone()),
            filter: frag(&funnel.filter)?,
            matchers,
            value: ValueSource::of(funnel.def.options.breakdown.as_ref()),
        })
    }

    /// Tenant, environment and window. Used by BOTH reads of the table, so the
    /// strict-order subquery cannot see further than the query around it.
    fn walk_scope<'b>(&'b self, out: &mut AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        out.push_sql(r#""analytics_events"."app_id" = "#);
        out.push_bind_param::<SqlUuid, _>(&self.app_id)?;
        out.push_sql(r#" AND "analytics_events"."occurred_at" >= "#);
        out.push_bind_param::<Timestamptz, _>(&self.from)?;
        if let Some(to) = &self.to {
            out.push_sql(r#" AND "analytics_events"."occurred_at" < "#);
            out.push_bind_param::<Timestamptz, _>(to)?;
        }
        match &self.env {
            EnvFilter::All => {}
            EnvFilter::One(id) => {
                out.push_sql(r#" AND "analytics_events"."environment_id" = "#);
                out.push_bind_param::<SqlUuid, _>(id)?;
            }
            EnvFilter::Subset(ids) => {
                out.push_sql(r#" AND "analytics_events"."environment_id" = ANY("#);
                out.push_bind_param::<Array<SqlUuid>, _>(ids)?;
                out.push_sql(")");
            }
            EnvFilter::Unattributed => {
                out.push_sql(r#" AND "analytics_events"."environment_id" IS NULL"#);
            }
        }
        Ok(())
    }

    /// A JSON value by its literal key first, then as a dotted path, so both a
    /// key that contains a dot and a nested one resolve.
    fn walk_json_value<'b>(
        out: &mut AstPass<'_, 'b, Pg>,
        column: &str,
        key: &'b String,
        path: &'b Vec<String>,
    ) -> QueryResult<()> {
        out.push_sql("left(COALESCE(");
        out.push_sql(column);
        out.push_sql(" ->> ");
        out.push_bind_param::<Text, _>(key)?;
        out.push_sql(", ");
        out.push_sql(column);
        out.push_sql(" #>> ");
        out.push_bind_param::<Array<Text>, _>(path)?;
        out.push_sql("), ");
        out.push_bind_param::<Integer, _>(&MAX_VALUE_CHARS)?;
        out.push_sql(")");
        Ok(())
    }
}

impl QueryId for FunnelQuery {
    type QueryId = ();
    const HAS_STATIC_QUERY_ID: bool = false;
}

impl Query for FunnelQuery {
    type SqlType = (Text, Timestamptz, Integer, Nullable<Text>);
}

impl QueryFragment<Pg> for FunnelQuery {
    fn walk_ast<'b>(&'b self, mut out: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
        out.unsafe_to_cache_prepared();
        out.push_sql("SELECT e.distinct_id, e.occurred_at, e.mask, ");
        match &self.value {
            ValueSource::None => out.push_sql("NULL::text"),
            ValueSource::PersonProperty(key, path) => {
                Self::walk_json_value(&mut out, "eu.properties", key, path)?;
            }
            _ => out.push_sql("e.val"),
        }
        out.push_sql(
            r#" FROM (SELECT "analytics_events"."distinct_id", "analytics_events"."occurred_at", "analytics_events"."id", ("#,
        );
        for (i, m) in self.matchers.iter().enumerate() {
            if i > 0 {
                out.push_sql(" + ");
            }
            out.push_sql(r#"CASE WHEN "analytics_events"."name" = ANY("#);
            out.push_bind_param::<Array<Text>, _>(&m.names)?;
            out.push_sql(")");
            if let Some(f) = &m.filter {
                out.push_sql(" AND (");
                f.walk_ast(out.reborrow())?;
                out.push_sql(")");
            }
            out.push_sql(" THEN ");
            out.push_bind_param::<Integer, _>(&m.bit)?;
            out.push_sql(" ELSE 0 END");
        }
        out.push_sql(") AS mask, ");
        match &self.value {
            ValueSource::EventJson(column, key, path) => {
                let column = match *column {
                    "tags" => r#""analytics_events"."tags""#,
                    _ => r#""analytics_events"."properties""#,
                };
                Self::walk_json_value(&mut out, column, key, path)?;
            }
            ValueSource::EventColumn(column) => {
                out.push_sql(r#""analytics_events"."#);
                out.push_identifier(column)?;
            }
            _ => out.push_sql("NULL::text"),
        }
        out.push_sql(r#" AS val FROM "analytics_events" WHERE "#);
        self.walk_scope(&mut out)?;
        match &self.entrants {
            None => {
                out.push_sql(r#" AND "analytics_events"."name" = ANY("#);
                out.push_bind_param::<Array<Text>, _>(&self.names)?;
                out.push_sql(")");
            }
            // "The very next event" can only be judged by looking at every
            // event, not just the ones that are steps — but only for people who
            // did the first step. `$screen` rows are synthetic (they belong to
            // the Screens page, not the event stream), so they do not come
            // between two steps unless a step asks for them. Then every screen
            // counts, whatever that step's filter: "Home, then directly to
            // Checkout" is only true if no other screen came between.
            Some(first) => {
                out.push_sql(r#" AND ("analytics_events"."name" <> '$screen' OR "analytics_events"."name" = ANY("#);
                out.push_bind_param::<Array<Text>, _>(&self.names)?;
                out.push_sql(r#")) AND "analytics_events"."distinct_id" IN (SELECT "analytics_events"."distinct_id" FROM "analytics_events" WHERE "#);
                self.walk_scope(&mut out)?;
                out.push_sql(r#" AND "analytics_events"."name" = ANY("#);
                out.push_bind_param::<Array<Text>, _>(first)?;
                out.push_sql("))");
            }
        }
        if let Some(f) = &self.filter {
            out.push_sql(" AND (");
            f.walk_ast(out.reborrow())?;
            out.push_sql(")");
        }
        out.push_sql(") e");
        if matches!(self.value, ValueSource::PersonProperty(..)) {
            out.push_sql(" LEFT JOIN event_users eu ON eu.app_id = ");
            out.push_bind_param::<SqlUuid, _>(&self.app_id)?;
            out.push_sql(" AND eu.distinct_id = e.distinct_id");
        }
        if self.entrants.is_none() {
            out.push_sql(" WHERE e.mask <> 0");
        }
        out.push_sql(r#" ORDER BY e.distinct_id COLLATE "C", e.occurred_at, e.id"#);
        Ok(())
    }
}

/// Breakdown values, each held once and passed around as a number.
#[derive(Default)]
pub struct Values {
    ids: HashMap<String, u32>,
}

impl Values {
    fn intern(&mut self, v: Option<String>) -> u32 {
        let Some(v) = v else { return NO_VALUE };
        if let Some(&id) = self.ids.get(&v) {
            return id;
        }
        if self.ids.len() >= MAX_DISTINCT_VALUES {
            return OVERFLOW_VALUE;
        }
        let id = self.ids.len() as u32;
        self.ids.insert(v, id);
        id
    }

    /// Reserve a value before the read, so a people list can ask for it by id.
    pub fn id_of(&mut self, v: Option<&str>) -> u32 {
        self.intern(v.map(str::to_string))
    }

    /// Id to text, for naming the totals afterwards.
    pub fn names(self) -> HashMap<u32, String> {
        self.ids.into_iter().map(|(v, id)| (id, v)).collect()
    }
}

/// Run the funnel, feeding every person into `totals`.
///
/// In a transaction only so the statement timeout is `SET LOCAL`: it cannot
/// outlive this funnel on a pooled connection, even if the task is dropped.
pub async fn run(
    conn: &mut AsyncPgConnection,
    query: FunnelQuery,
    totals: &mut Totals,
    values: &mut Values,
) -> QueryResult<()> {
    conn.transaction::<_, diesel::result::Error, _>(async move |conn| {
        diesel::sql_query(format!(
            "SET LOCAL statement_timeout = {STATEMENT_TIMEOUT_MS}"
        ))
        .execute(conn)
        .await?;
        let mut rows = query
            .load_stream::<(String, DateTime<Utc>, i32, Option<String>)>(conn)
            .await?;
        let mut person = String::new();
        let mut events: Vec<Ev> = Vec::new();
        while let Some((who, at, mask, value)) = rows.try_next().await? {
            if who != person {
                if !events.is_empty() {
                    totals.add(&person, &mut events);
                    events.clear();
                }
                person = who;
            }
            events.push(Ev {
                at: at.timestamp_micros(),
                steps: (mask & ((1 << MAX_STEPS) - 1)) as u16,
                excl: (mask >> MAX_STEPS) as u16,
                value: values.intern(value),
            });
        }
        if !events.is_empty() {
            totals.add(&person, &mut events);
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::funnel::def::FunnelOptions;
    use serde_json::json;

    fn sql(steps: serde_json::Value, options: serde_json::Value, env: EnvFilter) -> String {
        let options: FunnelOptions = serde_json::from_value(options).unwrap();
        let def = FunnelDef::new(serde_json::from_value(steps).unwrap(), options);
        let range = Range::new(Utc::now() - chrono::Duration::days(7), Some(Utc::now()));
        let q = FunnelQuery::new(
            &ReadyFunnel::unfiltered(def),
            &ReadScope::new(Uuid::nil(), env),
            &range,
        )
        .unwrap();
        diesel::debug_query::<Pg, _>(&q).to_string()
    }

    /// Tenant, environment and both window bounds have to be on every read of
    /// the table. Strict order reads it twice.
    #[test]
    fn every_read_of_the_table_is_scoped() {
        for (order, reads) in [("sequential", 1), ("any", 1), ("strict", 2)] {
            let s = sql(
                json!(["a", "b"]),
                json!({ "order": order }),
                EnvFilter::One(Uuid::nil()),
            );
            for needle in [
                r#"FROM "analytics_events" WHERE "analytics_events"."app_id" ="#,
                r#""occurred_at" >="#,
                r#""occurred_at" <"#,
                r#""environment_id" ="#,
            ] {
                assert_eq!(s.matches(needle).count(), reads, "{order}: {needle}\n{s}");
            }
        }
    }

    #[test]
    fn only_a_person_breakdown_joins_people() {
        let with = |b: serde_json::Value| {
            sql(json!(["a", "b"]), json!({ "breakdown": b }), EnvFilter::All)
        };
        assert!(with(json!({ "kind": "person_property", "key": "plan" })).contains("event_users"));
        assert!(!with(json!({ "kind": "event_property", "key": "plan" })).contains("event_users"));
        assert!(with(json!({ "kind": "release" })).contains(r#""analytics_events"."release""#));
    }

    #[test]
    fn values_past_the_ceiling_share_one_id() {
        let mut v = Values::default();
        assert_eq!(v.intern(None), NO_VALUE);
        assert_eq!(v.intern(Some("a".into())), v.intern(Some("a".into())));
        for i in 0..MAX_DISTINCT_VALUES {
            v.intern(Some(i.to_string()));
        }
        assert_eq!(v.intern(Some("one too many".into())), OVERFLOW_VALUE);
        assert_ne!(v.intern(Some("a".into())), OVERFLOW_VALUE, "already known");
    }
}
