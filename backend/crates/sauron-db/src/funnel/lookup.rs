//! The small reads around a funnel: which properties can be filtered or broken
//! down by, who the listed people are, and which part of the window is gone.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Text, Timestamptz, Uuid as SqlUuid};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde_json::Value;
use uuid::Uuid;

use crate::schema::event_users;
use crate::scope::{Range, ReadScope};

/// How many of the app's most recent events are looked at for property names.
const SAMPLE_EVENTS: i64 = 5_000;
const SAMPLE_DAYS: i64 = 30;
/// Most names offered per kind.
const MAX_KEYS: usize = 200;

#[derive(Debug, QueryableByName)]
struct KeyRow {
    #[diesel(sql_type = Text)]
    kind: String,
    #[diesel(sql_type = Text)]
    key: String,
}

/// Property names seen recently, most common first.
///
/// A hint for the pickers, not a full list: a property only older events carry
/// is missing here and still works when typed.
#[derive(
    Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub struct PropertyKeys {
    pub event: Vec<String>,
    pub person: Vec<String>,
    pub tag: Vec<String>,
}

/// Scoped like the funnel itself: someone who can read one environment must not
/// learn another one's property names from a dropdown.
pub async fn property_keys(
    conn: &mut AsyncPgConnection,
    scope: &ReadScope,
    now: DateTime<Utc>,
) -> QueryResult<PropertyKeys> {
    // The sample is bounded before anything is expanded, so the cost follows
    // the sample size and never the app's history.
    let sql = format!(
        "WITH s AS MATERIALIZED ( \
           SELECT distinct_id, properties, tags FROM analytics_events \
           WHERE app_id = $1 AND occurred_at > $2{env} \
           ORDER BY occurred_at DESC LIMIT $3), \
         k AS ( \
           SELECT 'event' AS kind, j.key FROM s, LATERAL jsonb_each(CASE WHEN jsonb_typeof(s.properties) = 'object' THEN s.properties ELSE '{{}}' END) j \
           UNION ALL \
           SELECT 'tag', j.key FROM s, LATERAL jsonb_each(CASE WHEN jsonb_typeof(s.tags) = 'object' THEN s.tags ELSE '{{}}' END) j \
           UNION ALL \
           SELECT 'person', j.key FROM event_users eu, LATERAL jsonb_each(CASE WHEN jsonb_typeof(eu.properties) = 'object' THEN eu.properties ELSE '{{}}' END) j \
           WHERE eu.app_id = $1 AND eu.distinct_id IN (SELECT distinct_id FROM s)) \
         SELECT kind, key FROM k GROUP BY kind, key ORDER BY kind, count(*) DESC, key",
        env = scope.env.sql_fragment(4)
    );
    let query = diesel::sql_query(sql)
        .into_boxed::<diesel::pg::Pg>()
        .bind::<SqlUuid, _>(scope.app_id)
        .bind::<Timestamptz, _>(now - chrono::Duration::days(SAMPLE_DAYS))
        .bind::<BigInt, _>(SAMPLE_EVENTS);
    let rows: Vec<KeyRow> = crate::bind_env!(query, &scope.env).load(conn).await?;
    let mut out = PropertyKeys::default();
    for r in rows {
        let list = match r.kind.as_str() {
            "event" => &mut out.event,
            "person" => &mut out.person,
            _ => &mut out.tag,
        };
        if list.len() < MAX_KEYS {
            list.push(r.key);
        }
    }
    Ok(out)
}

/// The stored properties of the people named. Anyone never identified is absent.
pub async fn person_properties(
    conn: &mut AsyncPgConnection,
    app_id: Uuid,
    distinct_ids: &[String],
) -> QueryResult<HashMap<String, Value>> {
    let rows: Vec<(String, Value)> = event_users::table
        .filter(event_users::app_id.eq(app_id))
        .filter(event_users::distinct_id.eq_any(distinct_ids))
        .select((event_users::distinct_id, event_users::properties))
        .load(conn)
        .await?;
    Ok(rows.into_iter().collect())
}

/// If part of `range` has been moved to cold storage, the time before which
/// events are no longer in Postgres. A funnel reads Postgres only, so without
/// this it would quietly report on less than the window it was asked for.
pub async fn archived_before(
    conn: &mut AsyncPgConnection,
    range: &Range,
) -> QueryResult<Option<DateTime<Utc>>> {
    const TABLE: &str = "analytics_events";
    let Some(dropped) = crate::repo::get_dropped_thru(conn, TABLE).await? else {
        return Ok(None);
    };
    let restored = crate::repo::restored_ranges(conn, TABLE).await?;
    Ok(missing(range.from, range.to, dropped, &restored).then_some(dropped))
}

/// Whether any of `[from, to)` lies before `dropped` and outside every range
/// that was restored. `restored` is ordered by start.
fn missing(
    from: DateTime<Utc>,
    to: Option<DateTime<Utc>>,
    dropped: DateTime<Utc>,
    restored: &[(DateTime<Utc>, DateTime<Utc>)],
) -> bool {
    let end = to.map_or(dropped, |t| t.min(dropped));
    let mut covered = from;
    for &(start, stop) in restored {
        if start <= covered {
            covered = covered.max(stop);
        }
    }
    covered < end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_missing_events_only_where_nothing_was_restored() {
        let d = |n: i64| {
            "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + chrono::Duration::days(n)
        };
        assert!(missing(d(0), None, d(10), &[]));
        assert!(!missing(d(10), None, d(10), &[]), "starts at the cut");
        assert!(missing(d(0), Some(d(5)), d(10), &[]));
        assert!(!missing(d(0), None, d(10), &[(d(0), d(4)), (d(4), d(10))]));
        assert!(missing(d(0), None, d(10), &[(d(0), d(4)), (d(5), d(10))]));
        assert!(!missing(d(2), Some(d(3)), d(10), &[(d(1), d(4))]));
    }
}
