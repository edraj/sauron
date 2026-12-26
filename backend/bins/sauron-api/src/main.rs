//! `sauron-api` — the JWT-authed dashboard API.
//!
//! Auth (register/login/refresh/logout), org/project management, the issues
//! API, and product-analytics queries. Every data route is scoped to the
//! caller's org/project membership.

mod admin_storage;
mod audit;
mod csv;
mod error;
mod mail;
mod mcp;
mod openapi;
mod overview_cache;
mod release_guard;
/// Test-only: parses this file's own route table so `openapi`'s parity test can
/// compare the document against the routes actually served.
#[cfg(test)]
mod route_table;
mod routes;
mod symbolicate;
mod tasks;
mod tier_read;
mod view_cache;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, FromRef};
use axum::http::header::{self, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderValue, Method};
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use tower::limit::ConcurrencyLimitLayer;
use tower_http::cors::CorsLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use utoipa::OpenApi;

/// Hard ceiling on a JSON request body. Large binary uploads go through the
/// separately-merged artifact routes, which carry their own raised limit.
const API_JSON_BODY_LIMIT: usize = 1024 * 1024;
// The per-request wall-clock budget is `Config::api_request_timeout_secs`
// (`API_REQUEST_TIMEOUT_SECS`, default 60). History: 30 → 60 on 2026-08-26 for
// large deployments on the legacy analytics shapes; since 2026-09-13 the
// request pool's `statement_timeout` follows it one second under, so a query
// is cancelled with the response instead of running on and pinning its pool
// connection.
/// Requests admitted concurrently before the service starts shedding load.
const MAX_INFLIGHT_REQUESTS: usize = 512;
/// How often the outbox is expired, scrubbed and pruned. A compile-time constant
/// rather than a variable: three files of documentation for a number nobody tunes
/// is how a config surface becomes unmaintainable.
const MAIL_HYGIENE_INTERVAL: Duration = Duration::from_secs(900);
/// How long a reset row survives, consumed or not.
///
/// This table is the only audit trail the deployment has that an admin forced a
/// reset on someone — there is no `audit_events` table — so this constant also
/// caps how far back that question can be answered. A compile-time constant
/// rather than an env var: a handful of tiny short-lived rows do not justify
/// three files of documentation.
const PASSWORD_RESET_RETENTION_DAYS: i64 = 30;
/// Matches `PASSWORD_RESET_RETENTION_DAYS`, and for the same reason: an
/// `email_change_requests` row is the only record that an admin tried to move
/// someone's login identity.
const EMAIL_CHANGE_RETENTION_DAYS: i64 = 30;
/// Footer line on every product email. Deliberately says nothing about why the
/// recipient is receiving it — each sender's own footnotes do that.
const MAIL_FOOTER: &str = "Sent by Sauron. This mailbox is not monitored.";

use sauron_auth::JwtKeys;
use sauron_core::Config;
use sauron_db::PgPool;
use sauron_redis::{RedisStore, SymbolBlobCache};

#[derive(Clone)]
pub struct AppState {
    /// Request-scoped connections: `statement_timeout` = the request budget.
    pub pool: PgPool,
    /// Unbounded connections for work that outlives a request — see
    /// `routes::bg_db`.
    pub bg_pool: PgPool,
    pub redis: RedisStore,
    pub keys: JwtKeys,
    pub cfg: Arc<Config>,
    /// Isolated warm-blob cache for symbol artifacts (no-op when unconfigured).
    pub symbols: SymbolBlobCache,
    /// Shared symbolication engine (holds the in-process parsed-map cache).
    pub symbolicator: Arc<sauron_symbols::Symbolicator>,
    /// Alert dispatch (channel secret crypto + SSRF-safe delivery).
    pub alerts: sauron_alerts::AlertEngine,
    /// Revoked sessions this replica knows about. Read by the `AuthUser`
    /// extractor on every authenticated request; refreshed by the
    /// `revocation-poll` background task.
    pub revocations: sauron_auth::SessionRevocations,
    /// `None` when SMTP is unconfigured. Every caller must degrade rather than
    /// fail: the API has to boot and serve everything else on a deployment with
    /// no relay. An unauthenticated route's response must be identical either
    /// way — a response that distinguishes configured from unconfigured is a
    /// config oracle handed to anyone on the internet.
    pub mail: Option<crate::mail::MailSender>,
    /// Admission gate for the active-users report — the heaviest query in the
    /// product, runnable by the lowest-privileged role. Three permits, and a
    /// 503 rather than a queue: the DB pool is 16 for the whole process, so
    /// queueing here would surface as pool-checkout 500s on unrelated
    /// endpoints, including /v1/auth/login and /health.
    pub active_users_gate: std::sync::Arc<tokio::sync::Semaphore>,
    /// Result cache, recompute single-flight and SSE fan-out for the Overview
    /// page. Its aggregates outgrew the 30s request timeout, so they no longer
    /// run on the request path at all — see `overview_cache`'s module docs.
    pub overview_cache: crate::overview_cache::OverviewCache,
    /// Single-flight + the recompute ceiling for every OTHER cached route.
    /// Separate from `overview_cache` only because that one also owns an SSE
    /// bus; the caching half is the same mechanism (`crate::view_cache`).
    pub view_cache: crate::view_cache::ViewCache,
    /// Whether `event_users.identified_at` exists, probed once at boot.
    ///
    /// Probed rather than assumed because RPM upgrades do not re-run
    /// `sauron-migrate`. Refusing to START would be an unnecessary
    /// deployment-wide outage over one endpoint, so this only turns the
    /// active-users routes into a 503 that names the fix.
    pub event_users_identified: bool,
}

impl FromRef<AppState> for JwtKeys {
    fn from_ref(state: &AppState) -> JwtKeys {
        state.keys.clone()
    }
}

impl FromRef<AppState> for sauron_auth::SessionRevocations {
    fn from_ref(state: &AppState) -> sauron_auth::SessionRevocations {
        state.revocations.clone()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    sauron_telemetry::init("sauron-api");
    // Behind an Arc from the start: the background tasks below capture settings
    // out of it, and the state build would otherwise move it first.
    let cfg = Arc::new(Config::from_env()?);

    // Request pool: every statement carries the request budget as a server-side
    // `statement_timeout`, so a request the TimeoutLayer abandons does not leave
    // its query running (measured: 182 s past a 60 s 503, pool slot held
    // throughout — see `sauron_db::build_pool_with_statement_timeout`).
    // One second inside the TimeoutLayer's budget so the cancellation reaches
    // the handler first: the client then gets the `query_timeout` body
    // instead of the layer's bare 503, and the dashboard can say what to do.
    let request_timeout_secs = cfg.api_request_timeout_secs;
    let pool = sauron_db::build_pool_with_statement_timeout(
        &cfg.database_url,
        16,
        request_timeout_secs * 1000 - 1000,
    )?;
    // Background pool: cache recomputes and reapers that legitimately outlive a
    // request. Small on purpose — the view/overview caches already bound their
    // own concurrency with semaphores.
    let bg_pool = sauron_db::build_pool(&cfg.database_url, 4)?;
    let redis = RedisStore::connect(&cfg.redis_url).await?;
    let keys = JwtKeys::new(cfg.require_jwt_secret()?, cfg.jwt_access_ttl_secs);
    let symbols = SymbolBlobCache::connect(
        cfg.symbols_redis_url.as_deref(),
        cfg.symbols_redis_max_blob_mb * 1024 * 1024,
    )
    .await;
    let symbolicator = Arc::new(sauron_symbols::Symbolicator::new(
        cfg.symbols_cache_mb * 1024 * 1024,
    ));
    // Allow artifact uploads well above axum's 2 MB default body limit.
    let artifact_body_limit = (cfg.symbols_max_artifact_mb + 8) * 1024 * 1024;

    // Keep the seeded preset roles in sync with code, and learn once whether
    // the schema is ahead of or behind this binary.
    let event_users_identified = {
        let mut conn = sauron_db::conn(&pool).await?;
        // FIRST, before anything else touches a table: does this binary's
        // embedded migration set match what the database has applied? An
        // upgrade that skipped `sauron-migrate` otherwise surfaces as a 500 per
        // request forever, under a boot log that says everything is fine. One
        // query; refuses to boot when the database is behind (see
        // `sauron_db::require_current_schema` for why refusing beats degrading,
        // and for the `SAURON_ALLOW_SCHEMA_DRIFT` escape hatch).
        //
        // Ordered ahead of `ensure_preset_roles` on purpose: that call is
        // itself a schema-dependent write, so on a drifting database it would
        // otherwise fail first and report a diesel column error instead of the
        // remedy.
        sauron_db::require_current_schema(&mut conn, "sauron-api").await?;
        sauron_auth::ensure_preset_roles(&mut conn).await?;
        let present = sauron_db::repo::probe_event_users_identified(&mut conn)
            .await
            .is_ok();
        drop(conn);
        if !present {
            tracing::error!(
                "event_users.identified_at is missing — run sauron-migrate (see \
                 packaging/rpm/SETUP.md §11). GET /v1/projects/{{project_id}}/active-users \
                 will return 503 schema_migration_required until it is applied."
            );
        }
        present
    };

    let port = cfg.api_port;
    let origins: Vec<HeaderValue> = cfg
        .cors_allowed_origins
        .iter()
        .filter_map(|o| o.parse().ok())
        .collect();

    // The channel cipher. Fail-closed, with no JWT_SECRET fallback: this key
    // decrypts both halves of every notification channel, and deriving it from
    // a value operators are told to rotate turned a routine rotation into
    // silent, total loss of every stored credential.
    let notify_cipher = sauron_alerts::SecretCipher::new(cfg.require_notify_secret_key()?);

    // Migration 000046 moved `config` behind the cipher; the row conversion
    // cannot run in SQL (no pgcrypto, and the key lives in the environment) and
    // must not run in `sauron-migrate` (no cipher there, and RPM upgrades never
    // re-run it). It happens here, once, idempotently — and a failure takes the
    // boot with it rather than leaving the table half-converted.
    sauron_alerts::crypto::seal_legacy_channel_configs(&pool, &notify_cipher).await?;

    let alerts = sauron_alerts::AlertEngine::new(
        notify_cipher,
        cfg.alerts_allow_private,
        cfg.alerts_deliver_timeout_ms,
    );

    // The pool is moved into the state below; the hygiene task needs its own
    // handle.
    let hygiene_pool = pool.clone();

    let branding = sauron_mail::Branding {
        product_name: "Sauron".to_string(),
        // `.ok()` on purpose: an unset DASHBOARD_URL disables link-bearing mail
        // at render time with a message naming the variable, rather than
        // preventing the process from booting.
        dashboard_url: cfg.require_dashboard_url().ok().map(|s| s.to_string()),
        footer: MAIL_FOOTER.to_string(),
    };

    let mail = match cfg.require_smtp() {
        Err(e) => {
            // Two very different situations reach here, and logging them at the
            // same level buried the second one. Nothing configured is the
            // ordinary state of a deployment that never wanted transactional
            // email — one INFO line, not a warning and not a failure. But a
            // relay that WAS configured and then refused (a bad SMTP_FROM, a
            // cleartext relay off-box) is a misconfiguration whose entire
            // visible symptom is that password reset silently never arrives.
            // That one an operator has to be able to find, and an INFO line
            // identical to "you didn't set this up" is not findable.
            if std::env::var("SMTP_HOST").is_ok_and(|v| !v.trim().is_empty()) {
                warn!(reason = %e, "SMTP_HOST is set but the relay was refused; password reset and every other transactional email is DISABLED");
            } else {
                info!(reason = %e, "transactional email disabled");
            }
            None
        }
        Ok(s) => {
            let mut params = sauron_mail::SmtpParams::from_settings(s);
            // Two explicit variables, because logs are routinely shipped to an
            // aggregator with a broader reader set and a longer retention than the
            // database. RUST_LOG is no gate: the shipped default is
            // `info,sauron=debug` and EnvFilter matches targets by prefix.
            params.sink_log_body = s.sink && cfg.dev_mode;
            if s.sink {
                tracing::warn!(
                    log_bodies = params.sink_log_body,
                    "SMTP_SINK=1: transactional email is written to the log and NEVER \
                     transmitted; rows are recorded as status='sink'"
                );
            }
            Some(mail::MailSender::new(
                pool.clone(),
                params,
                s.from_address.clone(),
                s.from_name.clone(),
                branding,
            ))
        }
    };

    // The drain only exists where a relay does.
    if let Some(sender) = mail.clone() {
        let tick = Duration::from_secs(cfg.mail_drain_tick_secs);
        tasks::supervise("mail_drain", tick, move || {
            let s = sender.clone();
            async move {
                s.drain_once().await;
                Ok(())
            }
        });
    }

    // UNCONDITIONAL, and that is the whole point of splitting it out. An operator
    // who enables SMTP, sends reset mail, then unsets SMTP_HOST — rotating
    // relays, cutting cost, or responding to an incident — would otherwise leave
    // every pending row, each holding a working reset URL, in Postgres
    // permanently, backed up and replicated, with no code path that will ever
    // touch it again.
    let retention_days = cfg.mail_outbox_retention_days;
    tasks::supervise("mail_hygiene", MAIL_HYGIENE_INTERVAL, move || {
        let p = hygiene_pool.clone();
        async move { mail::hygiene(&p, retention_days).await }
    });

    let state = AppState {
        pool,
        bg_pool,
        redis,
        keys,
        cfg: cfg.clone(),
        symbols,
        symbolicator,
        alerts,
        revocations: sauron_auth::SessionRevocations::new(),
        mail,
        active_users_gate: Arc::new(tokio::sync::Semaphore::new(3)),
        overview_cache: crate::overview_cache::OverviewCache::new(),
        view_cache: crate::view_cache::ViewCache::new(3),
        event_users_identified,
    };

    // Floored at 900 on purpose. The correctness argument — "a token minted
    // before a revocation older than the access TTL has already expired on its
    // own exp" — only holds if the TTL never DECREASES. An operator hardening
    // 900 -> 120 and restarting leaves pre-restart tokens alive for 900s against
    // a 240s window: ~11 minutes of accepted-but-revoked access, with no error
    // and no log. Clamped above because JWT_ACCESS_TTL_SECS is an unvalidated
    // i64 from the environment; `parse()` has no floor, no ceiling and no sign
    // check, and a negative value cast to u64 wraps to ~1.8e19.
    let revocation_window_secs = state.cfg.jwt_access_ttl_secs.clamp(900, 86_400) + 120;
    let revocation_poll = Duration::from_secs(state.cfg.auth_revocation_poll_secs.clamp(1, 60));

    // Deliberately NOT preceded by a synchronous `revocations.refresh(..).await?`
    // before the listener binds — see tasks.rs. The snapshot starts empty and the
    // supervisor retries; one poll interval of stale revocation data on a cold
    // start is strictly smaller than the 900-second window that exists today.
    {
        let revocations = state.revocations.clone();
        let pool = state.bg_pool.clone();
        tasks::supervise("revocation-poll", revocation_poll, move || {
            let revocations = revocations.clone();
            let pool = pool.clone();
            async move {
                revocations.refresh(&pool, revocation_window_secs).await?;
                Ok(())
            }
        });
    }

    {
        // `auth_sessions` is a permanent per-user record of where and on what
        // device someone signed in, and its partial index is proportional to
        // lifetime logins, not to live sessions — nothing writes `revoked_at`
        // when a session merely expires. The reaper lives here because the rule
        // is that a table's reaper runs in the process that owns its write path.
        let pool = state.bg_pool.clone();
        tasks::supervise(
            "auth-session-reaper",
            Duration::from_secs(86_400),
            move || {
                let pool = pool.clone();
                async move {
                    let mut conn = sauron_db::conn(&pool).await?;
                    let deleted = sauron_db::repo::prune_auth_sessions(
                        &mut conn,
                        sauron_db::repo::AUTH_SESSION_RETENTION_DAYS,
                    )
                    .await?;
                    // The API pool is 16 for the whole process; never hold a slot
                    // across work that does not need one.
                    drop(conn);
                    if deleted > 0 {
                        tracing::info!(deleted, "pruned expired and long-revoked auth_sessions");
                    }
                    Ok(())
                }
            },
        );
    }

    {
        // `symbol_blobs` orphans: migration 0067's trigger keeps refcounts
        // honest for every blob an artifact has pointed at, but a blob whose
        // artifact insert never happened (the upload race) is invisible to a
        // trigger on `symbol_artifacts`. This sweeps from ground truth — no
        // referring artifact row — behind a grace age covering in-flight
        // uploads. Lives here because artifact upload is this process's route,
        // per the same write-path-owner rule as the reapers above.
        let pool = state.bg_pool.clone();
        tasks::supervise(
            "symbol-blob-sweeper",
            Duration::from_secs(86_400),
            move || {
                let pool = pool.clone();
                async move {
                    let mut conn = sauron_db::conn(&pool).await?;
                    let swept = sauron_db::repo::sweep_orphan_symbol_blobs(
                        &mut conn,
                        sauron_db::repo::SYMBOL_BLOB_SWEEP_GRACE_HOURS,
                    )
                    .await?;
                    drop(conn);
                    if swept > 0 {
                        tracing::info!(swept, "swept orphaned symbol_blobs");
                    }
                    Ok(())
                }
            },
        );
    }

    {
        // Lives here, not in `sauron-alerts`. packaging/rpm/SETUP.md's shipped
        // install line is
        // `systemctl enable --now sauron-api sauron-ingest sauron-monitor sauron-tier`,
        // there is no preset file under packaging/rpm/, and `%systemd_post` falls
        // through to the distro default of `disable` — so on every RPM deployment a
        // reaper in that binary would simply never run, while this table's write
        // path is an unauthenticated endpoint. The rule is that a table's reaper
        // lives in the process that owns its write path.
        //
        // Deleting these rows disables nothing: unlike `refresh_tokens`, whose
        // revoked rows are load-bearing for replay detection, nothing reads a dead
        // reset row.
        let pool = state.bg_pool.clone();
        // One task, two tables. Both are reaped hourly, both are owned by this
        // process because their write paths are here, and folding them together
        // means one connection checkout per tick against a pool of 16 rather
        // than two loops competing for it.
        tasks::supervise(
            "credential_token_reaper",
            Duration::from_secs(3600),
            move || {
                let pool = pool.clone();
                async move {
                    let mut conn = sauron_db::conn(&pool).await?;
                    let removed = sauron_db::repo::prune_password_reset_tokens(
                        &mut conn,
                        PASSWORD_RESET_RETENTION_DAYS,
                    )
                    .await?;
                    let removed_changes = sauron_db::repo::prune_email_change_requests(
                        &mut conn,
                        EMAIL_CHANGE_RETENTION_DAYS,
                    )
                    .await?;
                    // Checked out, worked, dropped — the API pool is 16 for the
                    // whole process and this loop must not hold one between ticks.
                    drop(conn);
                    if removed > 0 || removed_changes > 0 {
                        tracing::info!(
                            reset_tokens = removed,
                            email_changes = removed_changes,
                            "pruned expired credential tokens"
                        );
                    }
                    Ok(())
                }
            },
        );
    }

    // Symbol-artifact routes carry large binary uploads, so they get their own
    // raised body limit (merged separately from the JSON API).
    let artifact_routes = Router::new()
        .route(
            "/v1/apps/{app_id}/artifacts",
            post(routes::artifacts::upload).get(routes::artifacts::list),
        )
        .route(
            "/v1/apps/{app_id}/artifacts/{artifact_id}",
            delete(routes::artifacts::delete),
        )
        .layer(DefaultBodyLimit::max(artifact_body_limit));

    let docs_routes = docs_router(cfg.api_docs_enabled, cfg.api_docs_ingest_url.as_deref());

    let cors = CorsLayer::new()
        .allow_origin(origins)
        // Every method any route actually uses. Omitting one does NOT surface
        // as a failing preflight — the OPTIONS still answers 200 — it surfaces
        // as `net::ERR_FAILED` on the real request, from the browser only. No
        // Rust test can catch it, because none of them are subject to CORS.
        // `PUT` arrived with the store-connection upsert.
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([AUTHORIZATION, CONTENT_TYPE])
        // In BOTH shipped topologies the dashboard origin is not the API
        // origin (nginx serves the SPA on :80 with API_BASE_URL elsewhere; dev
        // is :3000 vs :8090), so without this
        // `res.headers['content-disposition']` is `undefined` in the browser
        // and every CSV download silently falls back to a generic filename —
        // a bug that reproduces in dev AND in production.
        .expose_headers([header::CONTENT_DISPOSITION]);

    let app = Router::new()
        .route("/health", get(health))
        // --- auth ---
        .route("/v1/auth/register", post(routes::auth::register))
        .route("/v1/auth/login", post(routes::auth::login))
        .route("/v1/auth/refresh", post(routes::auth::refresh))
        .route("/v1/auth/logout", post(routes::auth::logout))
        // Unauthenticated by design: the reset token travels in the body/URL
        // fragment, never as a bearer, so `password_change_gate` is never
        // reached and the extractor's allowlist stays exactly two paths.
        .route(
            "/v1/auth/forgot-password",
            post(routes::auth::forgot_password),
        )
        .route(
            "/v1/auth/reset-password",
            post(routes::auth::reset_password),
        )
        // Unauthenticated for the same reason and in the same way: the token
        // travels in the request BODY (never a query string, and it reaches the
        // page in a URL fragment), so no bearer is involved and
        // `password_change_gate` is never reached.
        .route(
            "/v1/auth/email-change/preview",
            post(routes::auth::preview_email_change),
        )
        .route(
            "/v1/auth/email-change/confirm",
            post(routes::auth::confirm_email_change),
        )
        .route(
            "/v1/auth/email-change/cancel",
            post(routes::auth::cancel_email_change),
        )
        // Path must match the extractor's forced-change allowlist exactly.
        .route("/v1/auth/password", post(routes::auth::change_password))
        .route("/v1/me", get(routes::auth::me))
        // --- the caller's own account ---
        // Not `/v1/sessions` — that name is taken by product telemetry
        // (`GET /v1/apps/{app_id}/sessions`). None of these match
        // `/v1/apps/{app_id}/...`, so `routes::scope::reject_environment_id` is
        // not required and the env-scoping router enumeration does not see them.
        .route(
            "/v1/me/api-keys",
            get(routes::account::list_api_keys).post(routes::account::create_api_key),
        )
        .route(
            "/v1/me/api-keys/{key_id}",
            delete(routes::account::delete_api_key),
        )
        .route("/v1/me/sessions", get(routes::account::list_sessions))
        .route(
            "/v1/me/sessions/{session_id}",
            delete(routes::account::revoke_session),
        )
        .route(
            "/v1/me/sessions/revoke-others",
            post(routes::account::revoke_other_sessions),
        )
        // --- orgs, members, grants, roles ---
        .route(
            "/v1/orgs",
            get(routes::orgs::list_orgs).post(routes::orgs::create_org),
        )
        .route("/v1/orgs/{org_id}/access", get(routes::orgs::access))
        .route(
            "/v1/orgs/{org_id}/settings",
            get(routes::orgs::get_org_settings).patch(routes::orgs::update_org_settings),
        )
        .route(
            "/v1/orgs/{org_id}/members",
            get(routes::orgs::list_members).post(routes::orgs::create_member),
        )
        .route(
            "/v1/orgs/{org_id}/members/{user_id}",
            patch(routes::orgs::set_member_active),
        )
        .route(
            "/v1/orgs/{org_id}/members/{user_id}/password-reset",
            post(routes::orgs::reset_member_password),
        )
        .route(
            "/v1/orgs/{org_id}/members/{user_id}/email-change",
            post(routes::orgs::request_member_email_change)
                .delete(routes::orgs::cancel_member_email_change),
        )
        .route(
            "/v1/orgs/{org_id}/members/{user_id}/revoke-sessions",
            post(routes::orgs::revoke_member_sessions),
        )
        .route(
            "/v1/orgs/{org_id}/members/revoke-api-keys",
            post(routes::orgs::revoke_member_api_keys),
        )
        .route("/v1/orgs/{org_id}/grants", post(routes::orgs::create_grant))
        .route(
            "/v1/grants/{grant_id}",
            delete(routes::orgs::delete_grant).patch(routes::orgs::update_grant_handler),
        )
        .route(
            "/v1/orgs/{org_id}/roles",
            get(routes::orgs::list_roles).post(routes::orgs::create_role),
        )
        .route(
            "/v1/orgs/{org_id}/roles/{role_id}",
            patch(routes::orgs::update_role_handler).delete(routes::orgs::delete_role_handler),
        )
        // --- projects (grouping) ---
        .route(
            "/v1/orgs/{org_id}/projects",
            get(routes::projects::list_projects).post(routes::projects::create_project),
        )
        .route(
            "/v1/projects/{project_id}",
            get(routes::projects::get_project)
                .patch(routes::projects::update_project)
                .delete(routes::projects::delete_project),
        )
        .route(
            "/v1/projects/{project_id}/apps",
            get(routes::projects::list_apps).post(routes::projects::create_app),
        )
        // --- apps ---
        .route(
            "/v1/apps/{app_id}",
            get(routes::apps::get_app)
                .patch(routes::apps::update_app)
                .delete(routes::apps::delete_app),
        )
        // --- app stores ---
        // Credentials are write-only: no response here carries a secret. The
        // sync itself belongs to `sauron-storesync`; `/sync` only queues.
        .route(
            "/v1/apps/{app_id}/store-connections",
            get(routes::stores::list),
        )
        .route(
            "/v1/apps/{app_id}/store-connections/{store}",
            put(routes::stores::upsert).delete(routes::stores::delete),
        )
        .route(
            "/v1/apps/{app_id}/store-connections/{store}/sync",
            post(routes::stores::queue_sync),
        )
        .route(
            "/v1/apps/{app_id}/store-metrics",
            get(routes::stores::metrics),
        )
        // The catalogue: environments as a project defines them. There is no
        // POST under `/v1/apps/{app_id}/environments` any more — an app does not
        // get to invent an environment its siblings have never heard of.
        .route(
            "/v1/projects/{project_id}/environments",
            get(routes::environments::list_project_environments)
                .post(routes::environments::create_project_environment),
        )
        .route(
            "/v1/environments/{env_id}",
            patch(routes::environments::update_project_environment)
                .delete(routes::environments::retire_project_environment),
        )
        // Enrollments: one app's membership in one environment, which is what
        // carries the ingest key and the per-app switches.
        .route(
            "/v1/apps/{app_id}/environments",
            get(routes::environments::list_app_environments),
        )
        // The release switcher's list: every `release` seen in this app's
        // telemetry, folded across the caller's environment reach. Not on the
        // `release_guard` allowlist — see `routes::releases`'s module docs.
        .route(
            "/v1/apps/{app_id}/releases",
            get(routes::releases::list_app_releases),
        )
        // No DELETE here on purpose. Withdrawing one app from an environment
        // would be a one-way door: enrollment happens only when an environment
        // or an app is created, so there is no path back short of retiring the
        // environment project-wide and recreating it, which re-keys every
        // sibling app. `PATCH { ingest_enabled: false }` expresses the same
        // intent — "this app should not report here" — and is reversible.
        .route(
            "/v1/app-environments/{id}",
            patch(routes::environments::update_app_environment),
        )
        .route(
            "/v1/app-environments/{id}/rotate-key",
            post(routes::environments::rotate_app_environment_key),
        )
        .route(
            "/v1/apps/{app_id}/first-event",
            get(routes::apps::first_event),
        )
        // --- issues (app-scoped) ---
        .route("/v1/apps/{app_id}/issues", get(routes::issues::list))
        .route(
            "/v1/apps/{app_id}/issues/{issue_id}",
            get(routes::issues::detail).patch(routes::issues::update),
        )
        // The same data as the route above, addressable one section at a
        // time, so the issue page paints its header off a keyed lookup instead
        // of waiting on the series and a symbolicated event. The composite
        // stays for API callers that want it whole.
        .route(
            "/v1/apps/{app_id}/issues/{issue_id}/summary",
            get(routes::issues::detail_summary),
        )
        .route(
            "/v1/apps/{app_id}/issues/{issue_id}/latest-event",
            get(routes::issues::detail_latest_event),
        )
        .route(
            "/v1/apps/{app_id}/issues/{issue_id}/series",
            get(routes::issues::detail_series),
        )
        .route(
            "/v1/apps/{app_id}/issues/{issue_id}/events",
            get(routes::issues::events),
        )
        .route(
            "/v1/apps/{app_id}/issues/{issue_id}/events/stats",
            get(routes::issues::event_stats),
        )
        // --- analytics (app-scoped) ---
        .route(
            "/v1/apps/{app_id}/events/top",
            get(routes::analytics::top_events),
        )
        .route(
            "/v1/apps/{app_id}/events/series",
            get(routes::analytics::event_series),
        )
        .route(
            "/v1/apps/{app_id}/events/list",
            get(routes::analytics::events_list),
        )
        .route(
            "/v1/apps/{app_id}/persons",
            get(routes::analytics::persons_list),
        )
        .route(
            "/v1/apps/{app_id}/persons/{distinct_id}",
            get(routes::analytics::person),
        )
        .route(
            "/v1/apps/{app_id}/persons/{distinct_id}/summary",
            get(routes::analytics::person_summary),
        )
        .route(
            "/v1/apps/{app_id}/persons/{distinct_id}/timeline",
            get(routes::analytics::person_timeline_section),
        )
        .route(
            "/v1/apps/{app_id}/overview",
            get(routes::analytics::overview),
        )
        // The same data as `/overview`, addressable one section at a time, so the
        // dashboard can render each card as its own answer lands instead of
        // waiting on the sum of five sequential aggregates. `/overview` stays for
        // callers that want one round trip.
        .route(
            "/v1/apps/{app_id}/analytics/active-users",
            get(routes::analytics::active_users_series),
        )
        .route(
            "/v1/apps/{app_id}/overview/totals",
            get(routes::analytics::overview_totals),
        )
        .route(
            "/v1/apps/{app_id}/overview/series",
            get(routes::analytics::overview_series),
        )
        .route(
            "/v1/apps/{app_id}/overview/top-issues",
            get(routes::analytics::overview_top_issues),
        )
        .route(
            "/v1/apps/{app_id}/overview/top-events",
            get(routes::analytics::overview_top_events),
        )
        // The push half of the Overview cache: the five sections above now
        // answer instantly from Redis and enqueue their own recompute, and the
        // finished aggregate arrives here rather than on the request that
        // triggered it.
        .route(
            "/v1/apps/{app_id}/overview/stream",
            get(routes::analytics::overview_stream),
        )
        .route(
            "/v1/apps/{app_id}/overview/refresh",
            post(routes::analytics::overview_refresh),
        )
        .route(
            "/v1/apps/{app_id}/rollups/status",
            get(routes::analytics::rollups_status),
        )
        .route(
            "/v1/apps/{app_id}/rollups/refresh",
            post(routes::analytics::rollups_refresh),
        )
        .route(
            "/v1/apps/{app_id}/users/summary",
            get(routes::analytics::users_summary),
        )
        .route("/v1/apps/{app_id}/retention", get(routes::retention::grid))
        .route(
            "/v1/apps/{app_id}/retention/lifecycle",
            get(routes::retention::lifecycle),
        )
        .route(
            "/v1/apps/{app_id}/retention/churn",
            get(routes::retention::churn),
        )
        .route(
            "/v1/apps/{app_id}/errors/timeseries",
            get(routes::analytics::error_timeseries),
        )
        .route(
            "/v1/apps/{app_id}/events/timeseries",
            get(routes::analytics::event_timeseries),
        )
        .route(
            "/v1/apps/{app_id}/transactions/timeseries",
            get(routes::analytics::transaction_timeseries),
        )
        // The searched per-span list, as opposed to the two aggregates above
        // and under `/performance`. Registered AFTER `/transactions/timeseries`
        // so the literal segment keeps winning; axum matches literals over the
        // bare path regardless, but the order states the intent.
        .route(
            "/v1/apps/{app_id}/transactions",
            get(routes::transactions::list),
        )
        // --- exceptions dashboard ---
        .route("/v1/apps/{app_id}/issues/stats", get(routes::issues::stats))
        // --- search schema ---
        .route(
            "/v1/apps/{app_id}/search/schema",
            get(routes::search::schema),
        )
        // --- sessions (app-scoped) ---
        .route("/v1/apps/{app_id}/sessions", get(routes::sessions::list))
        .route(
            "/v1/apps/{app_id}/sessions/summary",
            get(routes::analytics::sessions_summary),
        )
        .route(
            "/v1/apps/{app_id}/sessions/{session_id}",
            get(routes::sessions::detail),
        )
        .route(
            "/v1/apps/{app_id}/sessions/{session_id}/summary",
            get(routes::sessions::detail_summary),
        )
        .route(
            "/v1/apps/{app_id}/sessions/{session_id}/timeline",
            get(routes::sessions::detail_timeline),
        )
        .route(
            "/v1/apps/{app_id}/sessions/{session_id}/workflows",
            get(routes::workflows::session_spans),
        )
        // --- devices (app-scoped) ---
        .route("/v1/apps/{app_id}/devices", get(routes::devices::list))
        .route(
            "/v1/apps/{app_id}/device-groups",
            get(routes::devices::groups),
        )
        .route("/v1/apps/{app_id}/device", get(routes::devices::detail))
        .route(
            "/v1/apps/{app_id}/device/summary",
            get(routes::devices::detail_summary),
        )
        .route(
            "/v1/apps/{app_id}/device/sessions",
            get(routes::devices::detail_sessions),
        )
        .route(
            "/v1/apps/{app_id}/device/errors",
            get(routes::devices::detail_errors),
        )
        .route(
            "/v1/apps/{app_id}/device/perf",
            get(routes::devices::detail_perf),
        )
        // --- row counts for the offset-paged lists ---
        //
        // Separate routes rather than a `total` on each list response: these
        // four lists page by a `limit + 1` over-fetch probe and have no total,
        // which is why they could only ever offer Prev/Next. Counting on its
        // own request keeps a slow count off the latency path of the table it
        // captions — the rows paint at the speed they always did and the page
        // strip resolves a beat later.
        //
        // `/counts/{resource}` and NOT `{resource}/count`. The nested form
        // collides on persons: `/v1/apps/{app_id}/persons/{distinct_id}` is
        // already registered, axum resolves a static segment ahead of a
        // `{param}` capture, and distinct IDs are arbitrary strings from SDK
        // `identify()` calls — so `/persons/count` would permanently shadow the
        // profile page of anyone identified as `count`. One prefix with no
        // dynamic sibling avoids having to dodge that per resource, the way
        // `/device` (singular) already dodges it for `/devices`.
        .route(
            "/v1/apps/{app_id}/counts/screens",
            get(routes::screens::count),
        )
        .route(
            "/v1/apps/{app_id}/counts/devices",
            get(routes::devices::count),
        )
        .route(
            "/v1/apps/{app_id}/counts/persons",
            get(routes::analytics::persons_count),
        )
        .route(
            "/v1/apps/{app_id}/counts/workflows",
            get(routes::workflows::count),
        )
        // --- screens (app-scoped) ---
        .route("/v1/apps/{app_id}/screens", get(routes::screens::list))
        .route(
            "/v1/apps/{app_id}/screens/detail",
            get(routes::screens::detail),
        )
        // The four collapsible sections on the screen detail page. Static
        // path segments, so they cannot collide with `screens/detail` or with
        // the `screens` list above.
        .route(
            "/v1/apps/{app_id}/screens/events",
            get(routes::screens::section_events),
        )
        .route(
            "/v1/apps/{app_id}/screens/exceptions",
            get(routes::screens::section_exceptions),
        )
        .route(
            "/v1/apps/{app_id}/screens/devices",
            get(routes::screens::section_devices),
        )
        .route(
            "/v1/apps/{app_id}/screens/users",
            get(routes::screens::section_users),
        )
        // --- funnels & journeys ---
        .route("/v1/apps/{app_id}/funnel", post(routes::funnels::compute))
        .route(
            "/v1/apps/{app_id}/funnel/people",
            post(routes::funnels::people),
        )
        .route(
            "/v1/apps/{app_id}/funnel/properties",
            get(routes::funnels::properties),
        )
        .route(
            "/v1/apps/{app_id}/funnels",
            get(routes::funnels::list_saved).post(routes::funnels::create_saved),
        )
        .route(
            "/v1/apps/{app_id}/funnels/{funnel_id}",
            patch(routes::funnels::update_saved).delete(routes::funnels::delete_saved),
        )
        .route("/v1/apps/{app_id}/journeys", get(routes::journeys::explore))
        // --- workflows (app-scoped) ---
        .route("/v1/apps/{app_id}/workflows", get(routes::workflows::list))
        .route(
            "/v1/apps/{app_id}/workflows/{name}",
            get(routes::workflows::detail),
        )
        .route(
            "/v1/apps/{app_id}/workflows/{name}/runs",
            get(routes::workflows::runs),
        )
        // --- uptime monitors (project-scoped) ---
        .route(
            "/v1/projects/{project_id}/monitors",
            get(routes::monitors::list).post(routes::monitors::create),
        )
        .route(
            "/v1/monitors/{monitor_id}",
            get(routes::monitors::detail)
                .patch(routes::monitors::update)
                .delete(routes::monitors::delete),
        )
        .route(
            "/v1/monitors/{monitor_id}/checks",
            get(routes::monitors::checks),
        )
        .route(
            "/v1/monitors/{monitor_id}/incidents",
            get(routes::monitors::incidents),
        )
        .route(
            "/v1/monitors/{monitor_id}/summary",
            get(routes::monitors::detail_summary),
        )
        .route(
            "/v1/monitors/{monitor_id}/uptime",
            get(routes::monitors::detail_uptime),
        )
        // --- combined active users (project-scoped) ---
        .route(
            "/v1/projects/{project_id}/active-users",
            get(routes::active_users::active_users),
        )
        // A separate route, not `?format=csv`: browsers download GETs, the view
        // must stay bookmarkable, and one handler returning two content types
        // collapses its success type to `Response` for both.
        .route(
            "/v1/projects/{project_id}/active-users.csv",
            get(routes::active_users::active_users_csv),
        )
        // --- performance (app-scoped) ---
        .route(
            "/v1/apps/{app_id}/performance/summary",
            get(routes::performance::summary),
        )
        .route(
            "/v1/apps/{app_id}/performance/series",
            get(routes::performance::series),
        )
        // --- alerting: channels, rules, history (org-scoped, alert:* gated) ---
        .route(
            "/v1/orgs/{org_id}/notification-channels",
            get(routes::notifications::list_channels).post(routes::notifications::create_channel),
        )
        .route(
            "/v1/notification-channels/{channel_id}",
            get(routes::notifications::get_channel)
                .patch(routes::notifications::update_channel)
                .delete(routes::notifications::delete_channel),
        )
        .route(
            "/v1/notification-channels/{channel_id}/test",
            post(routes::notifications::test_channel),
        )
        .route(
            "/v1/orgs/{org_id}/alert-rules",
            get(routes::notifications::list_rules).post(routes::notifications::create_rule),
        )
        .route(
            "/v1/alert-rules/{rule_id}",
            get(routes::notifications::get_rule)
                .patch(routes::notifications::update_rule)
                .delete(routes::notifications::delete_rule),
        )
        .route(
            "/v1/orgs/{org_id}/alert-events",
            get(routes::notifications::list_history),
        )
        .route("/v1/alert-meta", get(routes::notifications::meta))
        .route(
            "/v1/me/notification-subscriptions",
            get(routes::notification_prefs::list_subscriptions)
                .post(routes::notification_prefs::create_subscription),
        )
        .route(
            "/v1/me/notification-subscriptions/{id}",
            patch(routes::notification_prefs::patch_subscription)
                .delete(routes::notification_prefs::delete_subscription_route),
        )
        .route(
            "/v1/me/notifications",
            get(routes::notification_prefs::list_notifications),
        )
        .route(
            "/v1/notifications/unsubscribe",
            post(routes::notification_prefs::unsubscribe),
        )
        // --- pii inspector ---
        .route(
            "/v1/orgs/{org_id}/inspector/policies",
            get(routes::inspector::list_policies).post(routes::inspector::create_policy),
        )
        .route(
            "/v1/inspector/policies/{policy_id}",
            get(routes::inspector::get_policy)
                .patch(routes::inspector::patch_policy)
                .delete(routes::inspector::delete_policy),
        )
        .route(
            "/v1/apps/{app_id}/inspector/policy",
            get(routes::inspector::effective_policy),
        )
        .route(
            "/v1/inspector/policies/{policy_id}/scans",
            get(routes::inspector::list_scans).post(routes::inspector::start_scan),
        )
        .route(
            "/v1/inspector/scans/{scan_id}",
            get(routes::inspector::get_scan),
        )
        .route(
            "/v1/inspector/scans/{scan_id}/cancel",
            post(routes::inspector::cancel_scan),
        )
        .route(
            "/v1/inspector/scans/{scan_id}/findings",
            get(routes::inspector::list_findings),
        )
        .route(
            "/v1/inspector/findings/{finding_id}/reveal",
            post(routes::inspector::reveal_finding),
        )
        .route(
            "/v1/apps/{app_id}/inspector/mask-preview",
            post(routes::inspector::mask_preview),
        )
        .route(
            "/v1/apps/{app_id}/inspector/mask-actions",
            get(routes::inspector::list_app_mask_actions),
        )
        .route(
            "/v1/apps/{app_id}/inspector/masked-keys",
            get(routes::inspector::list_app_masked_keys),
        )
        .route(
            "/v1/inspector/mask-actions/{action_id}",
            get(routes::inspector::get_mask_action_handler),
        )
        .route(
            "/v1/inspector/mask-actions/{action_id}/confirm",
            post(routes::inspector::confirm_mask),
        )
        .route(
            "/v1/inspector/mask-actions/{action_id}/cancel",
            post(routes::inspector::cancel_mask),
        )
        .route(
            "/v1/orgs/{org_id}/inspector/mask-actions",
            get(routes::inspector::list_org_mask_actions),
        )
        // --- storage & records (org:manage required) ---
        .route("/v1/admin/storage", get(routes::admin::storage))
        // --- Wall of Shame: the administrative trail for one org ---
        // `org_id` is a required query parameter and is authorized against the
        // caller's grants inside the handler, so this is org-partitioned even
        // though the path is not.
        .route("/v1/admin/audit", get(routes::audit::list))
        // Same filters, same gate, whole filtered set rather than one page.
        .route("/v1/admin/audit.csv", get(routes::audit::export_csv))
        // Deployment-wide rotation policy. Gated on holding org:manage in EVERY
        // org (see require_deployment_admin) — a single tenant's admin must not be
        // able to move the hot/cold boundary for everyone.
        .route(
            "/v1/admin/tier-policy",
            get(routes::admin::get_tier_policy).put(routes::admin::set_tier_policy),
        )
        .route(
            "/v1/admin/session-retention",
            put(routes::admin::set_session_retention),
        )
        .route(
            "/v1/admin/restore",
            get(routes::admin::list_restores).post(routes::admin::create_restore),
        )
        .route("/v1/admin/restore/{id}", get(routes::admin::get_restore))
        .route(
            "/v1/admin/tier-pins/{id}",
            axum::routing::delete(routes::admin::release_pin),
        )
        .route(
            "/v1/admin/tier-pins/{id}/extend",
            post(routes::admin::extend_pin),
        )
        // Admin data purge. Deployment-admin for the same reason as the tier
        // routes: it is irreversible, and in a multi-tenant deployment a single
        // tenant's admin must not be able to destroy signal data.
        //
        // `preview` returns 202 and a job the client polls — counting three
        // partitioned tables on a badly-polluted app is exactly the workload
        // that would sit past the TimeoutLayer's request budget, and that app
        // is the one that most needs purging.
        .route(
            "/v1/admin/purge",
            get(routes::purge::list_jobs).post(routes::purge::preview),
        )
        .route("/v1/admin/purge/{id}", get(routes::purge::get_job))
        .route("/v1/admin/purge/{id}/confirm", post(routes::purge::confirm))
        .route("/v1/admin/purge/{id}/cancel", post(routes::purge::cancel))
        // Ingest failures. Deployment-wide for the same reason as the tier
        // routes above, plus one of its own: the dominant failure never
        // decoded, so it carries no org_id to scope an org-level grant against.
        .route("/v1/admin/ingest-failures", get(routes::failures::list))
        .route(
            "/v1/admin/ingest-failures/{id}",
            axum::routing::delete(routes::failures::drop_group),
        )
        .route(
            "/v1/admin/ingest-failures/{id}/payloads",
            get(routes::failures::payloads),
        )
        .route(
            "/v1/admin/ingest-failures/{id}/retry",
            post(routes::failures::retry),
        )
        // The read-only MCP endpoint, `/v1/mcp`, authenticated by personal API
        // keys rather than JWTs (see `mcp`'s module docs). Merged HERE, ahead of
        // every layer below, so the release guard, CORS, concurrency limit,
        // timeout, security headers and tracing all wrap it. The
        // `DefaultBodyLimit` just below does NOT bound it: that layer only
        // configures axum's body extractors, and the MCP service is a raw
        // tower service that reads the body itself. Its ceiling is rmcp's own
        // `with_max_request_body_bytes`, set in `mcp::router`. It is mounted
        // with `nest_service` inside `mcp::router`, so it is
        // deliberately absent from the route-call scans in `route_table.rs`
        // and `tests/audit_coverage.rs` (both read only this file). Keep the
        // literal route-call spelling out of this comment: those scanners
        // match on it, comments included.
        .merge(mcp::router(state.clone()))
        // A JSON API body never legitimately reaches megabytes; the artifact
        // routes below are merged separately with their own raised limit.
        .layer(DefaultBodyLimit::max(API_JSON_BODY_LIMIT))
        .merge(artifact_routes)
        .merge(docs_routes)
        // Added BEFORE `cors`, not after: a layer added later is OUTERMOST
        // (see the comment on the timeout/concurrency pair below), and this
        // middleware can short-circuit with its own 400 before the request
        // ever reaches an inner layer. If `cors` were inside this one, a
        // `release=`-rejected response would skip it entirely and go out with
        // no CORS headers — invisible to every Rust test here (none of them
        // are subject to CORS; see the `cors` layer's own comment on that
        // blind spot) and visible only as `net::ERR_FAILED` in a browser.
        // Keeping `cors` outermost of the two means it post-processes this
        // middleware's response the same as any handler's.
        .layer(axum::middleware::from_fn(
            release_guard::reject_release_outside_allowlist,
        ))
        .layer(cors)
        // Shed load before it reaches a handler: an unbounded queue of slow
        // requests otherwise pins connections and pool slots indefinitely.
        //
        // Order matters, and it is the reverse of how it reads: the LAST layer
        // added is the OUTERMOST. The timeout must therefore be added last so it
        // wraps the concurrency limit. `ConcurrencyLimit` applies backpressure by
        // parking in `poll_ready` rather than shedding, so with the two swapped
        // the wait for a permit sat *outside* the timeout and was never bounded
        // — exactly the unbounded, untimed queue this is meant to prevent.
        .layer(ConcurrencyLimitLayer::new(MAX_INFLIGHT_REQUESTS))
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Duration::from_secs(request_timeout_secs),
        ));

    // Security headers, then tracing outermost — the same order as before this
    // was extracted. `apply_security_headers` is shared with the tests at the
    // bottom of this file so what they exercise is this exact composition.
    let app = apply_security_headers(app)
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!(%addr, "sauron-api listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // `into_make_service_with_connect_info` is required for the `ConnectInfo`
    // extractor the auth rate limiters use to key on the peer address.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// The OpenAPI document + Swagger UI router, or an empty one when disabled.
///
/// Takes the two settings it needs rather than `&Config` so it can be built in
/// a unit test with no database, no Redis and no environment — see the tests at
/// the bottom of this file, which exist because the failure this router can
/// suffer is invisible to every other kind of test here.
///
/// Generic over state for the same reason: the docs router touches no state, so
/// a test can instantiate it at `()` instead of constructing an `AppState`
/// (which would require live connections).
fn docs_router<S>(docs_enabled: bool, ingest_doc_url: Option<&str>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    if !docs_enabled {
        // Not registered at all, so the paths answer 404 rather than 403 — a
        // 403 would confirm to an unauthenticated caller that docs exist.
        return Router::new();
    }

    // Swagger UI is HTML + CSS + JS, which the API-wide `default-src 'none'`
    // blocks outright: every asset returns 200 and the browser then refuses to
    // execute it, so the page renders blank. This shipped once; the header that
    // actually goes out is now pinned by
    // `docs_serving_tests::docs_csp_allows_swagger_ui_to_load_its_own_assets`.
    //
    // Still tight: same-origin scripts only (the shipped `index.html` has no
    // inline `<script>`), `unsafe-inline` for STYLES only, which Swagger UI
    // injects at runtime, and `frame-ancestors 'none'` preserved.
    let docs_csp = {
        let mut policy = String::from(
            "default-src 'none'; \
             script-src 'self'; \
             style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; \
             font-src 'self'; \
             frame-ancestors 'none'; \
             connect-src 'self'",
        );
        // The ingest document is fetched cross-origin by the browser, so its
        // ORIGIN (not the full URL — a path is not a valid CSP source) has to
        // be allowed or the second selector entry fails to load.
        if let Some(origin) = ingest_doc_url.and_then(origin_of) {
            policy.push(' ');
            policy.push_str(&origin);
        }
        policy.push(';');
        HeaderValue::from_str(&policy).expect("docs CSP is header-safe")
    };

    let ui =
        utoipa_swagger_ui::SwaggerUi::new("/docs").url("/openapi.json", openapi::ApiDoc::openapi());

    // The ingest gateway is a separate service on a separate origin, so its
    // document is listed only when an operator says where it is. Guessing would
    // produce a selector entry that fails to load with a console-only error.
    //
    // Listed through `Config` rather than `external_url_unchecked`: that method
    // embeds a document this process would have to hold, whereas these URLs are
    // fetched by the browser from the gateway itself, which is what keeps the
    // two documents independently deployable.
    let ui = match ingest_doc_url.map(|u| &*Box::leak(u.to_string().into_boxed_str())) {
        Some(ingest) => {
            info!(url = %ingest, "listing the ingest document in the docs selector");
            // Named, not bare URLs: the name is what the selector shows, and a
            // dropdown reading "http://host:8081/openapi.json" tells a reader
            // nothing about which API they are looking at.
            ui.config(utoipa_swagger_ui::Config::new([
                utoipa_swagger_ui::Url::new("Sauron API", "/openapi.json"),
                utoipa_swagger_ui::Url::new("Sauron Ingest", ingest),
            ]))
        }
        None => ui,
    };

    // Convert to a Router first: `SwaggerUi` is not itself a `Router`.
    //
    // This also covers `/openapi.json`, which `SwaggerUi` serves, so that
    // response carries the docs policy rather than the strict JSON one.
    // Accepted rather than worked around: it is `application/json` under
    // `nosniff`, so it cannot execute as a document under either policy, and
    // splitting it into its own `.route()` would put it in this file's literal
    // route table, where `openapi::tests::router_parity` would then demand the
    // document describe itself.
    Router::from(ui).layer(SetResponseHeaderLayer::overriding(
        header::CONTENT_SECURITY_POLICY,
        docs_csp,
    ))
}

/// The response headers applied to every route, outermost.
///
/// Extracted so the tests can compose it over [`docs_router`] exactly as `main`
/// does. Testing the two separately would miss the thing that actually broke:
/// the CSP here is outermost, and an `overriding` layer would silently replace
/// the policy the docs router sets for itself.
fn apply_security_headers<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        // Every route except `/docs` returns JSON, so a maximally restrictive
        // CSP is safe there and stops a sniffed response executing as a
        // document.
        //
        // `if_not_present`, NOT `overriding`: this layer is outermost, so
        // overriding would replace the policy `docs_router` sets for itself and
        // blank the UI. Nothing else in the API sets this header, so every JSON
        // response still gets the strict policy.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
        ))
}

/// The `scheme://host[:port]` of an absolute URL, for use as a CSP source.
///
/// A CSP source expression may not carry a path, so the configured document URL
/// cannot be dropped into the policy verbatim.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// ALWAYS 200. `packaging/rpm/SETUP.md` documents `curl -fsS .../health` and
/// `tests/http_env_scoping.rs` polls it for readiness; both read a non-2xx as
/// "the API is down", which a stalled reaper is not. The task list is the signal;
/// the status code is not.
#[utoipa::path(
    get,
    path = "/health",
    tag = "Health",
    summary = "Liveness probe",
    description = "\
Always answers `200`, by design. `packaging/rpm/SETUP.md` documents \
`curl -fsS .../health` as the liveness check, and a non-2xx here is read as \
\"the API is down\" — which a stalled background task is not. Inspect the \
`tasks` object to judge worker health; do not infer it from the status code.",
    security(),
    responses(
        (status = 200, description = "The API is serving.", body = serde_json::Value,
         example = json!({
             "status": "ok",
             "tasks": {
                 "revocation-poll": { "last_ok_at": "2026-08-28T10:15:00Z", "consecutive_failures": 0 }
             }
         })),
    ),
)]
async fn health() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "status": "ok",
        "tasks": tasks::snapshot(),
    }))
}

#[cfg(test)]
mod docs_serving_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    const INGEST: &str = "http://localhost:8081/openapi.json";

    /// The router `main` actually serves, minus the state-carrying API routes.
    ///
    /// Composed through the same [`docs_router`] and [`apply_security_headers`]
    /// the binary uses, so a change to either is exercised here. `()` state
    /// because the docs router needs none — which is what lets these tests run
    /// with no Postgres and no Redis, and therefore never skip.
    fn app(docs_enabled: bool, ingest: Option<&str>) -> Router {
        let router = Router::new()
            // Stands in for the JSON API: any route that is not the docs.
            .route("/health", axum::routing::get(|| async { "ok" }))
            .merge(docs_router::<()>(docs_enabled, ingest));
        apply_security_headers(router).with_state(())
    }

    async fn get(docs_enabled: bool, ingest: Option<&str>, path: &str) -> (StatusCode, String) {
        let res = app(docs_enabled, ingest)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .expect("router responds");
        let status = res.status();
        let csp = res
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        (status, csp)
    }

    /// **The blank-page regression test.**
    ///
    /// Swagger UI is HTML that loads its own CSS and JS. Under the API-wide
    /// `default-src 'none'` every one of those assets is delivered with a 200
    /// and then refused by the browser, so `/docs` renders as an empty page.
    ///
    /// This cannot be caught by asserting status codes — they were all 200 when
    /// the bug shipped — nor by unit-testing the policy string, which was
    /// already correct: the defect was that the outermost `SetResponseHeaderLayer`
    /// *overrode* it. Only composing the real layers and reading the header that
    /// actually goes out catches it.
    #[tokio::test]
    async fn docs_csp_allows_swagger_ui_to_load_its_own_assets() {
        for path in [
            "/docs/",
            "/docs/swagger-ui-bundle.js",
            "/docs/swagger-ui.css",
        ] {
            let (status, csp) = get(true, Some(INGEST), path).await;
            assert_eq!(status, StatusCode::OK, "{path} should be served");

            assert!(
                csp.contains("script-src 'self'"),
                "{path} is served with a CSP that blocks its own scripts, so the \
                 docs page renders blank in a browser while every request still \
                 returns 200. Check that the outermost CSP layer in \
                 `apply_security_headers` is `if_not_present`, not `overriding`. \
                 CSP was: {csp:?}"
            );
            assert!(
                csp.contains("style-src 'self'"),
                "{path} is served with a CSP that blocks its own stylesheets. \
                 CSP was: {csp:?}"
            );
            assert!(
                csp.contains("img-src 'self' data:"),
                "Swagger UI renders inline `data:` images; this CSP blocks them. \
                 CSP was: {csp:?}"
            );
        }
    }

    /// The strict policy must survive for everything that is not the docs —
    /// the fix must not have relaxed the whole API.
    #[tokio::test]
    async fn non_docs_routes_keep_the_strict_json_policy() {
        let (status, csp) = get(true, Some(INGEST), "/health").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            csp, "default-src 'none'; frame-ancestors 'none'",
            "a JSON route must keep the maximally restrictive policy; relaxing \
             it API-wide would be the wrong fix for the docs page"
        );
    }

    /// The selector's second entry is fetched cross-origin, so the ingest
    /// origin has to be in `connect-src` or it fails to load with an error
    /// visible only in a browser console.
    #[tokio::test]
    async fn the_ingest_origin_is_allowed_when_configured() {
        let (_, csp) = get(true, Some(INGEST), "/docs/").await;
        assert!(
            csp.contains("connect-src 'self' http://localhost:8081"),
            "the configured ingest document's origin must be allowed by \
             `connect-src`, and as an ORIGIN — a CSP source may not carry a \
             path. CSP was: {csp:?}"
        );
        assert!(
            !csp.contains("openapi.json"),
            "the full URL leaked into the policy; a path is not a valid CSP \
             source and browsers ignore the whole source expression. CSP was: {csp:?}"
        );

        // Without the setting there is nothing to allow, and the policy must
        // not widen speculatively.
        let (_, csp) = get(true, None, "/docs/").await;
        assert!(
            csp.contains("connect-src 'self';"),
            "with no ingest URL configured, `connect-src` should be 'self' \
             alone. CSP was: {csp:?}"
        );
    }

    /// The gate answers 404, not 403: a 403 confirms to an unauthenticated
    /// caller that the deployment has docs to find.
    #[tokio::test]
    async fn disabled_docs_are_absent_rather_than_forbidden() {
        for path in ["/docs/", "/docs/index.html", "/openapi.json"] {
            let (status, _) = get(false, Some(INGEST), path).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{path} must 404 when API_DOCS_ENABLED is off, not 403"
            );
        }
        // ...and the rest of the API is unaffected by the gate.
        let (status, _) = get(false, Some(INGEST), "/health").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn origin_of_strips_paths_and_refuses_non_http_schemes() {
        assert_eq!(
            origin_of("http://localhost:8081/openapi.json").as_deref(),
            Some("http://localhost:8081")
        );
        assert_eq!(
            origin_of("https://sauron.example.com/openapi.json?v=1").as_deref(),
            Some("https://sauron.example.com")
        );
        assert_eq!(
            origin_of("https://sauron.example.com").as_deref(),
            Some("https://sauron.example.com")
        );
        // A `javascript:` or `data:` source in a CSP would be a real hole.
        assert_eq!(origin_of("javascript:alert(1)"), None);
        assert_eq!(origin_of("not-a-url"), None);
        assert_eq!(origin_of("http://"), None);
    }
}
