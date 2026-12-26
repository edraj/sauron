//! Funnels: how many people got through an ordered list of steps, how long
//! they took, how that changed over time, and who they are.
//!
//! The counting rules live in `sauron_db::funnel`. This file authorizes, caches
//! and shapes the answer.

use std::collections::HashMap;
use std::future::Future;

use axum::extract::{Path, Query, RawQuery, State};
use axum::Json;
use chrono::{DateTime, Datelike, Duration, NaiveTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use sauron_auth::{authorize_app, perm, AuthUser};
use sauron_db::funnel::def::{FunnelDef, FunnelOptions, StepDef, MAX_KEY_LEN};
use sauron_db::funnel::eval::{
    summarize, Buckets, Outcome, PeopleQuery, StepCounts, TimeSummary, Totals, NO_VALUE,
};
use sauron_db::funnel::fetch::{
    self, FunnelQuery, ReadyFilter, ReadyFunnel, Values, OVERFLOW_VALUE,
};
use sauron_db::funnel::lookup::{self, PropertyKeys};
use sauron_db::repo;
use sauron_db::scope::{Range, ReadScope};

use super::db;
use crate::error::ApiError;
use crate::openapi::ErrorResponse;
use crate::routes::analytics::ForceQuery;
use crate::view_cache::{CacheEntry, CachePolicy, Envelope, InflightGuard, ViewCache};
use crate::AppState;

const MAX_DAYS: i64 = 365;
/// Breakdown values named individually; the rest are added up as "other".
const BREAKDOWN_ROWS: usize = 10;
/// People listed behind one bar. The total is always exact.
const PEOPLE_LIMIT: usize = 200;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct FunnelReq {
    /// 2 to 10 steps. Each is an event name, or an object that matches any of
    /// several events, optionally narrowed by a search query.
    pub steps: Vec<StepDef>,
    /// Order, conversion window, exclusions, filter and breakdown.
    #[serde(default)]
    pub options: FunnelOptions,
    #[serde(default = "default_days")]
    pub since_days: i64,
    /// Absolute window bounds, `from` INCLUSIVE and `to` EXCLUSIVE, overriding
    /// `since_days` when either is present.
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

fn default_days() -> i64 {
    30
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FunnelStep {
    pub name: String,
    pub count: i64,
    /// Conversion from the very first step (0..=1).
    pub conv_from_start: f64,
    /// Conversion from the immediately preceding step (0..=1).
    pub conv_from_prev: f64,
    /// How long people took to get here from the previous step. Absent on the
    /// first step, and when nobody got here.
    pub time_from_prev: Option<TimeSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrendInterval {
    Hour,
    Day,
    Week,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FunnelTrendPoint {
    /// Start of the period, UTC.
    pub start: DateTime<Utc>,
    pub entered: i64,
    pub converted: i64,
    /// Some people who entered in this period still have time to convert, so
    /// its rate can only go up.
    pub incomplete: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FunnelTrend {
    pub interval: TrendInterval,
    pub points: Vec<FunnelTrendPoint>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FunnelBreakdownRow {
    /// `null` for people whose events carry no value.
    pub value: Option<String>,
    /// Every value past the ones listed, added together.
    pub other: bool,
    /// People per step, parallel to `steps`.
    pub counts: Vec<i64>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FunnelResult {
    pub total_entered: i64,
    /// People removed by an exclusion. They are in none of the other numbers.
    pub excluded: i64,
    pub steps: Vec<FunnelStep>,
    /// First step to last. Absent when nobody finished.
    pub time_to_convert: Option<TimeSummary>,
    /// People by when they entered. Someone who started again in a later period
    /// counts in both, so these can add up to more than `total_entered`.
    pub trend: FunnelTrend,
    /// Largest first, "other" last. Absent without a breakdown.
    pub breakdown: Option<Vec<FunnelBreakdownRow>>,
    /// Set when the window reaches further back than the events still held in
    /// the database: anything before this time is archived and not counted.
    pub archived_before: Option<DateTime<Utc>>,
}

#[utoipa::path(
    post, path = "/v1/apps/{app_id}/funnel", tag = "Analytics",
    summary = "Compute a funnel",
    description = "\
Conversion through an ordered list of steps, with the time people took, a trend \
and an optional breakdown.

A person counts once, at the furthest step they reached within the conversion \
window (14 days from their first step unless `options.window` says otherwise). \
One event satisfies one step, so a funnel that repeats an event needs it to \
happen twice.

The definition goes in the **JSON body**, not the query string.

The answer is computed in the background. `state` is `computing` with `data: \
null` until it is ready: ask again with the same body. If it fails, `error` is \
`query_timeout` or `compute_failed`.",
    params(("app_id" = Uuid, Path, description = "The app."), ForceQuery), security(("bearerAuth" = [])),
    request_body(content = FunnelReq, description = "Steps, rules and the window.", example = json!({
        "steps": [
            "app_open",
            { "events": ["product_viewed", "search_used"], "label": "Browsed" },
            { "events": ["checkout_completed"], "filter": "properties.plan:pro" }
        ],
        "options": {
            "order": "sequential",
            "window": { "value": 7, "unit": "day" },
            "exclusions": [{ "event": "support_opened", "from": 0, "to": 2 }],
            "breakdown": { "kind": "event_property", "key": "country" }
        },
        "since_days": 30
    })),
    responses(
        (status = 200, description = "The cached answer, or `computing`. `data` is a FunnelResult.", body = FunnelResult),
        (status = 400, description = "A malformed step, rule or filter. The message says which.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid access token.", body = ErrorResponse), (status = 403, description = "No grant covers this scope.", body = ErrorResponse),
        (status = 422, description = "The body is not a funnel.", body = ErrorResponse),
    ),
)]
pub async fn compute(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(app_id): Path<Uuid>,
    // Before the `Json` body, which must stay last — body-consuming extractors
    // have to come after every other one.
    Query(f): Query<ForceQuery>,
    RawQuery(raw_query): RawQuery,
    Json(req): Json<FunnelReq>,
) -> Result<Json<Envelope>, ApiError> {
    let job = Job::accept(&state, &auth, app_id, raw_query.as_deref(), req).await?;
    let key = job.cache_key("funnel:v2", &())?;
    cached(&state, auth.user_id, key, f.force, |state| {
        job.compute(state)
    })
    .await
}

/// One breakdown value, as the people list names it.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct FunnelSegment {
    /// `null` for people without a value.
    pub value: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct FunnelPeopleReq {
    /// The funnel, exactly as it was computed.
    pub funnel: FunnelReq,
    /// Zero-based step index.
    pub step: usize,
    /// `converted`: completed this step. `dropped`: completed the one before
    /// it and went no further.
    pub outcome: FunnelOutcome,
    /// Only people counted under this breakdown value.
    #[serde(default)]
    pub segment: Option<FunnelSegment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FunnelOutcome {
    Converted,
    Dropped,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FunnelPerson {
    pub distinct_id: String,
    #[schema(value_type = Object)]
    pub properties: Value,
    /// When the attempt that got furthest began.
    pub entered_at: DateTime<Utc>,
    pub last_step_at: DateTime<Utc>,
    pub steps_completed: usize,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct FunnelPeople {
    /// Everyone, not just the people listed.
    pub total: i64,
    /// The most recent entrants, newest first, at most 200.
    pub people: Vec<FunnelPerson>,
}

#[utoipa::path(
    post, path = "/v1/apps/{app_id}/funnel/people", tag = "Analytics",
    summary = "List the people behind a funnel step",
    description = "\
Who completed a step, or stopped just before it. Computed in the background \
like the funnel itself: `state` is `computing` until the list is ready.",
    params(("app_id" = Uuid, Path, description = "The app."), ForceQuery), security(("bearerAuth" = [])),
    request_body(content = FunnelPeopleReq, example = json!({
        "funnel": { "steps": ["app_open", "checkout_completed"], "since_days": 30 },
        "step": 1,
        "outcome": "dropped"
    })),
    responses(
        (status = 200, description = "The cached answer, or `computing`. `data` is a FunnelPeople.", body = FunnelPeople),
        (status = 400, description = "A malformed funnel, or a step it does not have.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid access token.", body = ErrorResponse), (status = 403, description = "No grant covers this scope.", body = ErrorResponse),
    ),
)]
pub async fn people(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(app_id): Path<Uuid>,
    Query(f): Query<ForceQuery>,
    RawQuery(raw_query): RawQuery,
    Json(req): Json<FunnelPeopleReq>,
) -> Result<Json<Envelope>, ApiError> {
    if req.step >= req.funnel.steps.len() {
        return Err(ApiError::BadRequest(
            "the funnel does not have that step".into(),
        ));
    }
    if req.outcome == FunnelOutcome::Dropped && req.step == 0 {
        return Err(ApiError::BadRequest(
            "nobody can drop off before the first step".into(),
        ));
    }
    if req.segment.is_some() && req.funnel.options.breakdown.is_none() {
        return Err(ApiError::BadRequest(
            "a segment needs a funnel with a breakdown".into(),
        ));
    }
    if req
        .segment
        .as_ref()
        .and_then(|s| s.value.as_ref())
        .is_some_and(|v| v.len() > MAX_KEY_LEN * 4)
    {
        return Err(ApiError::BadRequest(
            "that segment value is too long".into(),
        ));
    }
    let job = Job::accept(&state, &auth, app_id, raw_query.as_deref(), req.funnel).await?;
    let key = job.cache_key("funnel_people:v1", &(req.step, req.outcome, &req.segment))?;
    cached(&state, auth.user_id, key, f.force, |state| {
        job.people(state, req.step, req.outcome, req.segment)
    })
    .await
}

#[utoipa::path(
    get, path = "/v1/apps/{app_id}/funnel/properties", tag = "Analytics",
    summary = "List properties to filter or break a funnel down by",
    description = "Names seen on recent events, their tags and the people behind them, most common first. A suggestion list, not a full one: any other name works too.",
    params(("app_id" = Uuid, Path, description = "The app.")), security(("bearerAuth" = [])),
    responses((status = 200, description = "Property names.", body = PropertyKeys), (status = 401, description = "Missing or invalid access token.", body = ErrorResponse), (status = 403, description = "No grant covers this scope.", body = ErrorResponse)),
)]
pub async fn properties(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(app_id): Path<Uuid>,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<PropertyKeys>, ApiError> {
    const TTL_SECS: u64 = 300;
    let mut conn = db(&state).await?;
    let scope = super::scope::authorized_read_scope(
        &mut conn,
        auth.user_id,
        app_id,
        perm::EVENT_READ,
        raw_query.as_deref(),
    )
    .await?;
    let key = format!(
        "sauron:funnel_properties:v1:{app_id}:{}",
        sauron_auth::hash_token(&crate::view_cache::env_token(&scope.env))
    );
    if let Some(hit) = crate::view_cache::cache_get(&state.redis, &key).await {
        if let Ok(keys) = serde_json::from_value(hit.data) {
            return Ok(Json(keys));
        }
    }
    let now = Utc::now();
    let keys = lookup::property_keys(&mut conn, &scope, now).await?;
    if let Ok(data) = serde_json::to_value(&keys) {
        let entry = CacheEntry {
            data,
            computed_at: now,
        };
        crate::view_cache::cache_put(&state.redis, &key, &entry, TTL_SECS).await;
    }
    Ok(Json(keys))
}

/// A funnel is re-run from the builder as the user edits it, so the freshness
/// window is short — a stale answer to a funnel someone is actively editing is
/// worth less than for a dashboard tile. The TTL is long so returning to a
/// funnel already computed is instant.
const FUNNEL_POLICY: CachePolicy = CachePolicy {
    fresh_for: Duration::minutes(10),
    ttl_secs: 24 * 60 * 60,
    fail_backoff_secs: 60,
};

/// The window as it was ASKED for, which is what the cache key hashes.
///
/// Never the resolved bounds of a relative window: those move with the clock,
/// so every poll for "last 30 days" would ask for a funnel nobody had computed
/// yet and the page would wait forever.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum AskedWindow {
    LastDays(i64),
    Between(Option<DateTime<Utc>>, Option<DateTime<Utc>>),
}

/// An authorized, validated request, ready to be answered from the cache or run.
struct Job {
    funnel: ReadyFunnel,
    scope: ReadScope,
    asked: AskedWindow,
    range: Range,
    now: DateTime<Utc>,
}

/// The document a cache key hashes.
///
/// JSON, never a join: steps and filters are free-form text, so any flattening
/// lets two different funnels collide — and an entry holds one app's counts,
/// which makes a collision a cross-tenant data leak rather than a staleness
/// bug. Same rule as `active_users::cache_key`; treat deviation as Critical in
/// review.
#[derive(Serialize)]
struct Fingerprint<'a, T: Serialize> {
    app_id: Uuid,
    /// The RESOLVED environment filter, never the requested token — that is
    /// what stops a caller with app-wide reach sharing an entry with one that
    /// can only see a single environment.
    env: String,
    window: AskedWindow,
    funnel: &'a FunnelDef,
    extra: &'a T,
}

impl Job {
    async fn accept(
        state: &AppState,
        auth: &AuthUser,
        app_id: Uuid,
        raw_query: Option<&str>,
        req: FunnelReq,
    ) -> Result<Self, ApiError> {
        let def = FunnelDef::new(req.steps, req.options);
        def.validate().map_err(ApiError::BadRequest)?;
        let now = Utc::now();
        let range = super::search::resolve_range(
            "occurred_at",
            req.from,
            req.to,
            req.since_days,
            now,
            MAX_DAYS,
        )?;
        let asked = if req.from.is_some() || req.to.is_some() {
            AskedWindow::Between(req.from, req.to)
        } else {
            // Clamped as `resolve_range` clamps it: one window, one entry.
            AskedWindow::LastDays(req.since_days.clamp(1, MAX_DAYS))
        };

        let mut conn = db(state).await?;
        let (scope, perms) = super::scope::authorized_read_scope_with_perms(
            &mut conn,
            auth.user_id,
            app_id,
            perm::EVENT_READ,
            raw_query,
        )
        .await?;
        let env_names = super::search::EnvNameReach::for_perms(&perms);
        let mut step_filters = Vec::with_capacity(def.steps.len());
        for s in &def.steps {
            step_filters
                .push(ready_filter(&mut conn, app_id, env_names, s.filter.as_deref(), now).await?);
        }
        let filter = ready_filter(
            &mut conn,
            app_id,
            env_names,
            def.options.filter.as_deref(),
            now,
        )
        .await?;
        let funnel = ReadyFunnel {
            def,
            step_filters,
            filter,
        };
        // Built once here only for its errors, so a filter this table cannot
        // answer is a 400 now rather than a failed computation later.
        FunnelQuery::new(&funnel, &scope, &range).map_err(super::search::map_plan_error)?;
        Ok(Self {
            funnel,
            scope,
            asked,
            range,
            now,
        })
    }

    fn cache_key<T: Serialize>(&self, prefix: &str, extra: &T) -> Result<String, ApiError> {
        let json = serde_json::to_string(&Fingerprint {
            app_id: self.scope.app_id,
            env: crate::view_cache::env_token(&self.scope.env),
            window: self.asked,
            funnel: &self.funnel.def,
            extra,
        })
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        Ok(format!(
            "sauron:{prefix}:{}",
            sauron_auth::hash_token(&json)
        ))
    }

    fn attribution(&self) -> Option<(sauron_db::funnel::def::Attribution, usize)> {
        let b = self.funnel.def.options.breakdown.as_ref()?;
        Some((b.attribution, b.step))
    }

    async fn compute(self, state: AppState) -> Result<FunnelResult, ApiError> {
        let mut conn = crate::routes::bg_db(&state).await?;
        let archived_before = lookup::archived_before(&mut conn, &self.range).await?;
        // An open window ends when the request was made: later events exist by
        // now, but no bucket covers them.
        let end = self.range.to.map_or(self.now, |to| to.min(self.now));
        let (interval, buckets) = trend_buckets(self.range.from, end);
        let mut totals = Totals::new(self.funnel.rules(), self.attribution(), buckets);
        let mut values = Values::default();
        let query = FunnelQuery::new(&self.funnel, &self.scope, &self.range)
            .map_err(super::search::map_plan_error)?;
        fetch::run(&mut conn, query, &mut totals, &mut values).await?;
        let mut result = assemble(
            &self.funnel.def,
            totals,
            values.names(),
            interval,
            buckets,
            end,
        );
        result.archived_before = archived_before;
        Ok(result)
    }

    async fn people(
        self,
        state: AppState,
        step: usize,
        outcome: FunnelOutcome,
        segment: Option<FunnelSegment>,
    ) -> Result<FunnelPeople, ApiError> {
        let mut conn = crate::routes::bg_db(&state).await?;
        let mut values = Values::default();
        let want = PeopleQuery {
            step,
            outcome: match outcome {
                FunnelOutcome::Converted => Outcome::Converted,
                FunnelOutcome::Dropped => Outcome::Dropped,
            },
            value: segment.map(|s| values.id_of(s.value.as_deref())),
            limit: PEOPLE_LIMIT,
        };
        let mut totals = Totals::people(self.funnel.rules(), self.attribution(), want);
        let query = FunnelQuery::new(&self.funnel, &self.scope, &self.range)
            .map_err(super::search::map_plan_error)?;
        fetch::run(&mut conn, query, &mut totals, &mut values).await?;
        let (found, total) = totals.into_people();
        let ids: Vec<String> = found.iter().map(|p| p.distinct_id.clone()).collect();
        let mut known = lookup::person_properties(&mut conn, self.scope.app_id, &ids).await?;
        let at = |us: i64| DateTime::from_timestamp_micros(us).unwrap_or_default();
        Ok(FunnelPeople {
            total,
            people: found
                .into_iter()
                .map(|p| FunnelPerson {
                    properties: known
                        .remove(&p.distinct_id)
                        .unwrap_or_else(|| serde_json::json!({})),
                    distinct_id: p.distinct_id,
                    entered_at: at(p.entered_us),
                    last_step_at: at(p.last_step_us),
                    steps_completed: p.steps_completed,
                })
                .collect(),
        })
    }
}

/// Resolve one text filter through the same steps, in the same order, as the
/// Events list (`analytics::events_list`, which explains each): parse, refuse
/// what this caller may not ask about, and only then look anything up.
async fn ready_filter(
    conn: &mut sauron_db::PgConn,
    app_id: Uuid,
    env_names: super::search::EnvNameReach,
    text: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<ReadyFilter>, ApiError> {
    let Some(text) = text else { return Ok(None) };
    let resource = sauron_query::Resource::Events;
    let node = super::search::resolve_query(Some(text), &[], None, resource)?;
    super::search::reject_withheld_dimensions(
        &node,
        repo::TextSearchReach::IncludingBody,
        env_names,
    )?;
    let ctx = sauron_db::query_plan::prepare::prepare(&node, resource, app_id, now, conn)
        .await
        .map_err(super::search::map_plan_error)?
        .ctx;
    Ok(Some(ReadyFilter { node, ctx }))
}

/// Funnels one person can have running, or waiting to run, at a time.
///
/// Every edit in the builder is a different funnel, so without a limit one
/// person (or one script) could fill the recompute queue every other view
/// shares. Two, so that opening a people list does not wait for the funnel.
const RUNNING_PER_USER: usize = 2;

fn user_slot(running: &ViewCache, user_id: Uuid) -> Option<InflightGuard> {
    (0..RUNNING_PER_USER).find_map(|i| running.claim(&format!("sauron:funnel_slot:{user_id}:{i}")))
}

/// Answer from the cache, starting `job` in the background when what is there
/// is missing or old.
///
/// The request never waits for a funnel. Four steps over 9M events take about
/// two seconds and a busy app's month takes many times that, which on the
/// request path is a 503 with nothing behind it.
async fn cached<T, Fut>(
    state: &AppState,
    user_id: Uuid,
    key: String,
    force: bool,
    job: impl FnOnce(AppState) -> Fut,
) -> Result<Json<Envelope>, ApiError>
where
    T: Serialize,
    Fut: Future<Output = Result<T, ApiError>> + Send + 'static,
{
    let force = crate::view_cache::honour_force(state, force, &key).await;
    let (envelope, should_recompute) =
        crate::view_cache::read(&state.redis, &key, &FUNNEL_POLICY, force).await;
    if !should_recompute {
        return Ok(Json(envelope));
    }
    // Already running for someone else: both read the entry when it lands.
    let Some(guard) = state.view_cache.claim(&key) else {
        return Ok(Json(envelope));
    };
    // No slot is not an error: a missing or old answer still says so in `state`,
    // and the client's next poll tries again. A funnel nobody asks about any
    // more, as most are while someone is editing, is then never run at all.
    // `recomputing` has to say that nothing was started: a client that forced a
    // refresh of a fresh answer would otherwise wait for a new one for good.
    let Some(slot) = user_slot(&state.view_cache, user_id) else {
        return Ok(Json(Envelope {
            recomputing: false,
            ..envelope
        }));
    };
    let work = job(state.clone());
    let state = state.clone();
    tokio::spawn(async move {
        let _held = (guard, slot);
        let Ok(_permit) = state.view_cache.permits().acquire_owned().await else {
            return; // semaphore closed — shutting down
        };
        let started = Utc::now();
        let outcome = work
            .await
            .and_then(|r| serde_json::to_value(r).map_err(|e| ApiError::Internal(e.to_string())));
        match outcome {
            Ok(data) => {
                let entry = CacheEntry {
                    data,
                    computed_at: started,
                };
                crate::view_cache::cache_put(&state.redis, &key, &entry, FUNNEL_POLICY.ttl_secs)
                    .await;
            }
            Err(e) => {
                tracing::warn!(error = ?e, "funnel recompute failed");
                // A code, not the error: the reader is a person building a
                // funnel, and the detail is in the log line above.
                let code = match e {
                    ApiError::Unavailable(code, _) => code,
                    _ => "compute_failed",
                };
                crate::view_cache::fail_put(
                    &state.redis,
                    &key,
                    code,
                    FUNNEL_POLICY.fail_backoff_secs,
                )
                .await;
            }
        }
    });
    Ok(Json(envelope))
}

/// Periods for the trend: hours up to two days, days up to about three months,
/// then weeks. Aligned to UTC, so the first period can start before the window.
fn trend_buckets(from: DateTime<Utc>, end: DateTime<Utc>) -> (TrendInterval, Buckets) {
    let span = end - from;
    let midnight = Utc.from_utc_datetime(&from.date_naive().and_time(NaiveTime::MIN));
    let (interval, origin, width) = if span <= Duration::days(2) {
        let hour = midnight + Duration::hours(i64::from(from.hour()));
        (TrendInterval::Hour, hour, Duration::hours(1))
    } else if span <= Duration::days(93) {
        (TrendInterval::Day, midnight, Duration::days(1))
    } else {
        let monday = midnight - Duration::days(i64::from(from.weekday().num_days_from_monday()));
        (TrendInterval::Week, monday, Duration::weeks(1))
    };
    let width_us = width.num_microseconds().unwrap_or(1);
    let covered = (end - origin).num_microseconds().unwrap_or(0).max(1);
    let buckets = Buckets {
        origin_us: origin.timestamp_micros(),
        width_us,
        count: usize::try_from((covered - 1) / width_us + 1).unwrap_or(1),
    };
    (interval, buckets)
}

fn assemble(
    def: &FunnelDef,
    totals: Totals,
    names: HashMap<u32, String>,
    interval: TrendInterval,
    buckets: Buckets,
    end: DateTime<Utc>,
) -> FunnelResult {
    let counts = &totals.counts[..def.steps.len()];
    let entered = counts[0];
    let mut gaps = totals.gaps.into_iter();
    let steps = def
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| FunnelStep {
            name: s.display_name(),
            count: counts[i],
            conv_from_start: ratio(counts[i], entered),
            conv_from_prev: ratio(counts[i], if i == 0 { entered } else { counts[i - 1] }),
            time_from_prev: if i == 0 {
                None
            } else {
                gaps.next().and_then(summarize)
            },
        })
        .collect();
    let end_us = end.timestamp_micros();
    let window_us = def.options.window.secs().saturating_mul(1_000_000);
    let points = totals
        .trend
        .iter()
        .enumerate()
        .map(|(i, p)| FunnelTrendPoint {
            start: DateTime::from_timestamp_micros(buckets.start(i)).unwrap_or_default(),
            entered: p.entered,
            converted: p.converted,
            incomplete: buckets.start(i + 1).saturating_add(window_us) > end_us,
        })
        .collect();
    FunnelResult {
        total_entered: entered,
        excluded: totals.excluded,
        steps,
        time_to_convert: summarize(totals.whole),
        trend: FunnelTrend { interval, points },
        breakdown: def
            .options
            .breakdown
            .is_some()
            .then(|| breakdown_rows(totals.by_value, &names, def.steps.len())),
        archived_before: None,
    }
}

/// The largest values by name, everything else in one last row.
fn breakdown_rows(
    by_value: HashMap<u32, StepCounts>,
    names: &HashMap<u32, String>,
    steps: usize,
) -> Vec<FunnelBreakdownRow> {
    let mut other: Vec<i64> = vec![0; steps];
    let mut has_other = false;
    let mut add_other = |c: &StepCounts| {
        has_other = true;
        for (sum, n) in other.iter_mut().zip(c) {
            *sum += n;
        }
    };
    let mut rows: Vec<(Option<&String>, StepCounts)> = Vec::new();
    for (id, c) in &by_value {
        match names.get(id) {
            Some(name) => rows.push((Some(name), *c)),
            None if *id == NO_VALUE => rows.push((None, *c)),
            None => {
                debug_assert_eq!(*id, OVERFLOW_VALUE);
                add_other(c);
            }
        }
    }
    // By size, then name, so equal values keep their places between refreshes.
    rows.sort_by(|a, b| b.1[0].cmp(&a.1[0]).then_with(|| a.0.cmp(&b.0)));
    for (_, c) in rows.iter().skip(BREAKDOWN_ROWS) {
        add_other(c);
    }
    let mut out: Vec<FunnelBreakdownRow> = rows
        .into_iter()
        .take(BREAKDOWN_ROWS)
        .map(|(value, c)| FunnelBreakdownRow {
            value: value.cloned(),
            other: false,
            counts: c[..steps].to_vec(),
        })
        .collect();
    if has_other {
        out.push(FunnelBreakdownRow {
            value: None,
            other: true,
            counts: other,
        });
    }
    out
}

fn ratio(num: i64, den: i64) -> f64 {
    if den <= 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

// ---------------------------------------------------------------------------
// Saved funnel templates (CRUD)
// ---------------------------------------------------------------------------

/// Bounds on a saved funnel's own metadata.
pub const MAX_FUNNEL_NAME_LEN: usize = 120;
pub const MAX_FUNNEL_DESCRIPTION_LEN: usize = 1000;

/// Validate a saved funnel's name/description lengths.
pub fn validate_metadata(name: &str, description: Option<&str>) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("a funnel name is required".into());
    }
    if name.len() > MAX_FUNNEL_NAME_LEN {
        return Err(format!(
            "name may be at most {MAX_FUNNEL_NAME_LEN} characters"
        ));
    }
    if description.is_some_and(|d| d.len() > MAX_FUNNEL_DESCRIPTION_LEN) {
        return Err(format!(
            "description may be at most {MAX_FUNNEL_DESCRIPTION_LEN} characters"
        ));
    }
    Ok(())
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SaveFunnelReq {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub steps: Vec<StepDef>,
    /// Left out: every default on a new funnel, no change on an existing one.
    #[serde(default)]
    pub options: Option<FunnelOptions>,
}

impl SaveFunnelReq {
    /// The definition as it is stored, under the same rules `compute` applies,
    /// so nothing can be saved that could not be run. `current` is what an
    /// absent `options` means.
    fn stored(
        self,
        current: FunnelOptions,
    ) -> Result<(String, Option<String>, Value, Value), ApiError> {
        validate_metadata(&self.name, self.description.as_deref()).map_err(ApiError::BadRequest)?;
        let def = FunnelDef::new(self.steps, self.options.unwrap_or(current));
        def.validate().map_err(ApiError::BadRequest)?;
        Ok((
            self.name.trim().to_string(),
            self.description,
            serde_json::json!(def.steps),
            serde_json::json!(def.options),
        ))
    }
}

/// Saved funnel *definitions* have no environment dimension at all (a
/// funnel's steps are app-wide; only `compute`'s live counts are scoped) —
/// `environment_id` is rejected rather than silently accepted-and-ignored,
/// same reasoning as monitors/alert config/artifacts/admin storage.
#[utoipa::path(
    get, path = "/v1/apps/{app_id}/funnels", tag = "Analytics",
    summary = "List saved funnels",
    params(("app_id" = Uuid, Path, description = "The app.")), security(("bearerAuth" = [])),
    responses((status = 200, description = "Saved funnels.", body = Vec<repo::SavedFunnelRow>), (status = 401, description = "Missing or invalid access token.", body = ErrorResponse), (status = 403, description = "No grant covers this scope.", body = ErrorResponse)),
)]
pub async fn list_saved(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(app_id): Path<Uuid>,
    Query(env): Query<super::scope::RejectEnvQuery>,
) -> Result<Json<Vec<repo::SavedFunnelRow>>, ApiError> {
    super::scope::reject_environment_id(env.environment_id.as_deref())?;
    let mut conn = db(&state).await?;
    authorize_app(&mut conn, auth.user_id, app_id, perm::EVENT_READ).await?;
    Ok(Json(repo::list_saved_funnels(&mut conn, app_id).await?))
}

#[utoipa::path(
    post, path = "/v1/apps/{app_id}/funnels", tag = "Analytics",
    summary = "Save a funnel definition",
    description = "Stores the step definition for reuse. Saving does not compute it — POST to `/v1/apps/{app_id}/funnel` for that.",
    params(("app_id" = Uuid, Path, description = "The app.")), security(("bearerAuth" = [])),
    request_body(content = SaveFunnelReq),
    responses((status = 200, description = "The saved funnel.", body = repo::SavedFunnelRow),
              (status = 400, description = "Malformed definition.", body = ErrorResponse), (status = 401, description = "Missing or invalid access token.", body = ErrorResponse), (status = 403, description = "No grant covers this scope.", body = ErrorResponse)),
)]
pub async fn create_saved(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(app_id): Path<Uuid>,
    Query(env): Query<super::scope::RejectEnvQuery>,
    Json(req): Json<SaveFunnelReq>,
) -> Result<Json<repo::SavedFunnelRow>, ApiError> {
    super::scope::reject_environment_id(env.environment_id.as_deref())?;
    let (name, description, steps, options) = req.stored(FunnelOptions::default())?;
    let mut conn = db(&state).await?;
    authorize_app(&mut conn, auth.user_id, app_id, perm::FUNNEL_WRITE).await?;
    let row = repo::create_saved_funnel(
        &mut conn,
        app_id,
        auth.user_id,
        &name,
        description.as_deref(),
        &steps,
        &options,
    )
    .await?;
    Ok(Json(row))
}

#[utoipa::path(
    patch, path = "/v1/apps/{app_id}/funnels/{funnel_id}", tag = "Analytics",
    summary = "Update a saved funnel",
    params(("app_id" = Uuid, Path, description = "The app."), ("funnel_id" = Uuid, Path, description = "The saved funnel.")),
    security(("bearerAuth" = [])), request_body(content = SaveFunnelReq),
    responses((status = 200, description = "Updated.", body = serde_json::Value),
              (status = 400, description = "Malformed definition.", body = ErrorResponse), (status = 401, description = "Missing or invalid access token.", body = ErrorResponse), (status = 403, description = "No grant covers this scope.", body = ErrorResponse), (status = 404, description = "No such saved funnel.", body = ErrorResponse)),
)]
pub async fn update_saved(
    auth: AuthUser,
    State(state): State<AppState>,
    Path((app_id, funnel_id)): Path<(Uuid, Uuid)>,
    Query(env): Query<super::scope::RejectEnvQuery>,
    Json(req): Json<SaveFunnelReq>,
) -> Result<Json<serde_json::Value>, ApiError> {
    super::scope::reject_environment_id(env.environment_id.as_deref())?;
    let mut conn = db(&state).await?;
    authorize_app(&mut conn, auth.user_id, app_id, perm::FUNNEL_WRITE).await?;
    // A client from before funnels had rules renames one by sending its name
    // and steps. That must not quietly reset the rules somebody else set.
    let current = match &req.options {
        Some(_) => FunnelOptions::default(),
        None => {
            let stored = repo::saved_funnel_options(&mut conn, app_id, funnel_id)
                .await?
                .ok_or(ApiError::NotFound)?;
            serde_json::from_value(stored).map_err(|e| ApiError::Internal(e.to_string()))?
        }
    };
    let (name, description, steps, options) = req.stored(current)?;
    let n = repo::update_saved_funnel(
        &mut conn,
        app_id,
        funnel_id,
        &name,
        description.as_deref(),
        &steps,
        &options,
    )
    .await?;
    if n == 0 {
        return Err(ApiError::NotFound);
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[utoipa::path(
    delete, path = "/v1/apps/{app_id}/funnels/{funnel_id}", tag = "Analytics",
    summary = "Delete a saved funnel",
    params(("app_id" = Uuid, Path, description = "The app."), ("funnel_id" = Uuid, Path, description = "The saved funnel.")),
    security(("bearerAuth" = [])),
    responses((status = 200, description = "Deleted.", body = serde_json::Value), (status = 401, description = "Missing or invalid access token.", body = ErrorResponse), (status = 403, description = "No grant covers this scope.", body = ErrorResponse), (status = 404, description = "No such saved funnel.", body = ErrorResponse)),
)]
pub async fn delete_saved(
    auth: AuthUser,
    State(state): State<AppState>,
    Path((app_id, funnel_id)): Path<(Uuid, Uuid)>,
    Query(env): Query<super::scope::RejectEnvQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    super::scope::reject_environment_id(env.environment_id.as_deref())?;
    let mut conn = db(&state).await?;
    authorize_app(&mut conn, auth.user_id, app_id, perm::FUNNEL_WRITE).await?;
    let n = repo::delete_saved_funnel(&mut conn, app_id, funnel_id).await?;
    if n == 0 {
        return Err(ApiError::NotFound);
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn saved_metadata_is_bounded() {
        assert!(validate_metadata("", None).is_err());
        assert!(validate_metadata(&"n".repeat(MAX_FUNNEL_NAME_LEN + 1), None).is_err());
        assert!(
            validate_metadata("ok", Some(&"d".repeat(MAX_FUNNEL_DESCRIPTION_LEN + 1))).is_err()
        );
        assert!(validate_metadata("ok", Some("fine")).is_ok());
    }

    /// The bug this guards: the key once hashed the resolved bounds, so every
    /// poll for a preset range asked about a funnel nobody had computed.
    #[test]
    fn a_relative_window_keeps_its_cache_key_as_time_passes() {
        let job = |days: i64, now: &str, steps: Value| Job {
            funnel: ReadyFunnel::unfiltered(FunnelDef::new(
                serde_json::from_value(steps).unwrap(),
                FunnelOptions::default(),
            )),
            scope: ReadScope::all(Uuid::nil()),
            asked: AskedWindow::LastDays(days),
            range: Range::since(at(now) - Duration::days(days)),
            now: at(now),
        };
        let key = |j: Job| j.cache_key("funnel:v2", &()).unwrap();
        let first = key(job(30, "2026-03-01T10:00:00Z", json!(["a", "b"])));
        assert_eq!(
            first,
            key(job(30, "2026-03-01T10:00:02Z", json!(["a", "b"])))
        );
        assert_ne!(
            first,
            key(job(7, "2026-03-01T10:00:00Z", json!(["a", "b"])))
        );
        // Every part of the definition has to reach the key.
        for other in [
            json!(["a", "c"]),
            json!(["a", { "events": ["b", "c"] }]),
            json!(["a", { "events": ["b"], "filter": "release:1" }]),
        ] {
            assert_ne!(first, key(job(30, "2026-03-01T10:00:00Z", other)));
        }
        for options in [
            json!({ "order": "any" }),
            json!({ "window": { "value": 1, "unit": "day" } }),
            json!({ "exclusions": [{ "event": "x", "from": 0, "to": 1 }] }),
            json!({ "filter": "release:1" }),
            json!({ "breakdown": { "kind": "release" } }),
        ] {
            let mut j = job(30, "2026-03-01T10:00:00Z", json!(["a", "b"]));
            j.funnel.def.options = serde_json::from_value(options.clone()).unwrap();
            assert_ne!(first, key(j), "{options}");
        }
    }

    #[test]
    fn one_person_cannot_fill_the_queue() {
        let (running, me, other) = (ViewCache::new(3), Uuid::from_u128(1), Uuid::from_u128(2));
        let first = user_slot(&running, me);
        let second = user_slot(&running, me);
        assert!(first.is_some() && second.is_some());
        assert!(user_slot(&running, me).is_none());
        assert!(user_slot(&running, other).is_some(), "others still can");
        drop(first);
        assert!(user_slot(&running, me).is_some(), "a finished one frees it");
    }

    #[test]
    fn trend_periods_cover_the_window() {
        let end = at("2026-03-04T12:30:00Z");
        for (from, interval, start, count) in [
            (
                "2026-03-04T02:10:00Z",
                TrendInterval::Hour,
                "2026-03-04T02:00:00Z",
                11,
            ),
            (
                "2026-02-25T12:30:00Z",
                TrendInterval::Day,
                "2026-02-25T00:00:00Z",
                8,
            ),
            // 2025-09-04 is a Thursday; its week starts on Monday the 1st.
            (
                "2025-09-04T12:30:00Z",
                TrendInterval::Week,
                "2025-09-01T00:00:00Z",
                27,
            ),
        ] {
            let (got, b) = trend_buckets(at(from), end);
            assert_eq!((got, b.count), (interval, count), "{from}");
            assert_eq!(b.start(0), at(start).timestamp_micros());
            assert!(b.start(b.count) >= end.timestamp_micros());
            assert!(b.start(b.count - 1) < end.timestamp_micros());
        }
        let (_, b) = trend_buckets(at("2026-03-01T00:00:00Z"), at("2026-03-04T00:00:00Z"));
        assert_eq!(b.count, 3, "an exact end adds no empty period");
    }

    #[test]
    fn small_breakdown_values_are_added_up_as_other() {
        let mut by_value = HashMap::new();
        let mut names = HashMap::new();
        let counts = |a: i64, b: i64| {
            let mut c = StepCounts::default();
            c[0] = a;
            c[1] = b;
            c
        };
        for i in 0..12u32 {
            by_value.insert(i, counts(100 - i64::from(i), 10));
            names.insert(i, format!("v{i:02}"));
        }
        by_value.insert(NO_VALUE, counts(500, 1));
        by_value.insert(OVERFLOW_VALUE, counts(7, 3));
        let rows = breakdown_rows(by_value, &names, 2);
        assert_eq!(rows.len(), BREAKDOWN_ROWS + 1);
        assert_eq!((rows[0].value.as_deref(), rows[0].other), (None, false));
        assert_eq!(rows[1].value.as_deref(), Some("v00"));
        let last = rows.last().unwrap();
        // v09, v10 and v11 did not fit, plus what was past the value ceiling.
        assert!(last.other);
        assert_eq!(last.counts, [91 + 90 + 89 + 7, 33]);
    }

    /// Nobody can still convert once the conversion window has passed.
    #[test]
    fn a_period_is_incomplete_until_its_window_has_passed() {
        let def = FunnelDef::new(
            serde_json::from_value(json!(["a", "b"])).unwrap(),
            serde_json::from_value(json!({ "window": { "value": 2, "unit": "day" } })).unwrap(),
        );
        let (from, end) = (at("2026-03-01T00:00:00Z"), at("2026-03-06T00:00:00Z"));
        let (interval, buckets) = trend_buckets(from, end);
        let rules = ReadyFunnel::unfiltered(def.clone()).rules();
        let totals = Totals::new(rules, None, buckets);
        let r = assemble(&def, totals, HashMap::new(), interval, buckets, end);
        let incomplete: Vec<bool> = r.trend.points.iter().map(|p| p.incomplete).collect();
        assert_eq!(incomplete, [false, false, false, true, true]);
    }
}
