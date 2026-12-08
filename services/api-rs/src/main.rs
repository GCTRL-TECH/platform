// tool_schema()'s json! macro in routes::agent has grown large enough (one entry
// per agent tool) to hit the default macro recursion limit; raise it rather than
// splitting the literal.
#![recursion_limit = "256"]

mod config;
mod db;
mod error;
mod middleware;
mod models;
mod routes;
mod services;
mod background;

use std::sync::Arc;
use axum::Router;
use tower_http::limit::RequestBodyLimitLayer;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    // Tracing init: plain fmt by default; adds an OTLP→Phoenix layer when
    // PHOENIX_OTLP_URL is set (services::telemetry, off by default).
    services::telemetry::init();

    let cfg   = Arc::new(config::Config::from_env());

    // Initialise the at-rest encryption key (GCTRL_SECRET_KEY, or stable dev key
    // derived from JWT_SECRET) before anything reads/writes sealed secrets.
    services::crypto::init(&cfg.jwt_secret);

    let jobs_env = std::env::var("GCTRL_BACKGROUND_JOBS").ok();
    match background::jobs_switch_notice(jobs_env.as_deref()) {
        Ok((true, msg)) => tracing::warn!("{msg}"),
        Ok((false, msg)) => tracing::info!("{msg}"),
        // A value that is neither on nor off: guessing could migrate a database the
        // operator meant to leave alone, so nothing runs.
        Err(msg) => {
            tracing::error!("{msg}");
            std::process::exit(1);
        }
    }
    let jobs_on = background::jobs_enabled(jobs_env.as_deref());
    let db    = db::connect(&cfg.database_url).await;
    if jobs_on {
        db::MIGRATOR.run(&db).await.expect("DB migrations failed");

        // Encrypt any legacy plaintext secrets in place (idempotent, skips v1:* rows).
        services::crypto::backfill_encrypt_secrets(&db).await;
        // Self-heal admin access (single-tenant instances must always have one admin).
        ensure_admin_exists(&db).await;
        // Ensure the system 'gctrl-memory' skill is present/current (single source).
        routes::agent::ensure_system_skills(&db).await;
    } else if let Err(why) = db::verify_schema(&db).await {
        // HTTP-only instance on the productive database: it never migrates and never
        // writes at boot. A newer binary would otherwise migrate the shared database and
        // the older productive binary would panic on its next start (sqlx
        // VersionMissing); an older one would serve on a schema it does not know.
        tracing::error!("GCTRL_BACKGROUND_JOBS is off, refusing to start: {why}");
        std::process::exit(1);
    }
    let neo   = services::neo4j::connect(&cfg.neo4j_uri, &cfg.neo4j_user, &cfg.neo4j_password).await;
    let redis = services::redis::connect(&cfg.redis_url).await;

    let state = Arc::new(models::AppState {
        cfg: cfg.clone(),
        db,
        neo,
        redis,
        // Sized from runtime_config.max_concurrency lazily on first use (see
        // llm::acquire_slot); 4 only seeds the tuple so the first compare resizes.
        llm_gate: Arc::new(tokio::sync::Mutex::new((4, Arc::new(tokio::sync::Semaphore::new(4))))),
    });

    if jobs_on {
        background::spawn_all(state.clone());
        // Tell the agent which version is running (manual updates never did) —
        // best-effort, off the boot path. See routes::update::sync_agent_version.
        tokio::spawn(routes::update::sync_agent_version());
    }

    let app = build_router(state);
    let addr = format!("0.0.0.0:{}", cfg.port);
    tracing::info!("GCTRL API on {addr}");
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

/// Guarantee a single-tenant instance always has a working admin. The first
/// registered user is meant to be the admin (see `auth.rs`), but instances
/// created before that logic — or where another account took the first slot —
/// can end up with NO admin, leaving the operator unable to configure OAuth
/// connectors, SSO, etc. (the "Connect → go to Settings → can't add credentials"
/// dead-end). This runs every boot and is fully idempotent:
///   1. `BOOTSTRAP_ADMIN_EMAIL` (comma-separated) → always promote those emails.
///   2. Otherwise, if NO admin exists but users do, promote the earliest user.
async fn ensure_admin_exists(db: &sqlx::PgPool) {
    // 1. Explicit operator-driven promotion via env (highest priority).
    let env_emails = std::env::var("BOOTSTRAP_ADMIN_EMAIL")
        .or_else(|_| std::env::var("GCTRL_BOOTSTRAP_ADMIN"))
        .unwrap_or_default();
    for email in env_emails
        .split(',')
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty())
    {
        match sqlx::query(
            "UPDATE users SET role = 'admin', clearance = 'INTERNAL'
             WHERE lower(email) = $1 AND role <> 'admin'",
        )
        .bind(&email)
        .execute(db)
        .await
        {
            Ok(r) if r.rows_affected() > 0 =>
                tracing::warn!("Bootstrapped admin: promoted {email} (BOOTSTRAP_ADMIN_EMAIL)"),
            Ok(_) => {}
            Err(e) => tracing::warn!("Bootstrap admin promote failed for {email}: {e}"),
        }
    }

    // 2. Self-heal: if there's still no admin at all but users exist, promote the
    //    earliest-created account — the de-facto operator on a single-tenant box.
    let admin_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'admin'")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    if admin_count == 0 {
        match sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT id FROM users ORDER BY created_at ASC, id ASC LIMIT 1",
        )
        .fetch_optional(db)
        .await
        {
            Ok(Some(id)) => {
                match sqlx::query(
                    "UPDATE users SET role = 'admin', clearance = 'INTERNAL' WHERE id = $1",
                )
                .bind(id)
                .execute(db)
                .await
                {
                    Ok(_) => tracing::warn!(
                        "No admin found — promoted earliest user ({id}) to admin (self-heal)"
                    ),
                    Err(e) => tracing::warn!("Self-heal admin promote failed: {e}"),
                }
            }
            Ok(None) => {} // No users yet; the first registrant becomes admin via auth.rs.
            Err(e) => tracing::warn!("Admin self-heal query failed: {e}"),
        }
    }
}

fn build_router(state: Arc<models::AppState>) -> Router {
    use axum::middleware;
    use crate::middleware::auth::{require_auth, optional_auth};

    let protected = Router::new()
        .nest("/api/users",       routes::users::router().merge(routes::api_keys::router()))
        .nest("/api/kex",         routes::kex::router())
        .nest("/api/crawler",     routes::crawler::router())
        .nest("/api/fuse",        routes::fuse::router())
        .nest("/api/kg",          routes::kg::router())
        .nest("/api/billing",     routes::billing::router())
        .nest("/api/admin",       routes::admin::router().merge(routes::bugs::admin_router()))
        .nest("/api/bugs",        routes::bugs::router())
        .nest("/api/update",      routes::update::router())
        .nest("/api/connectors",  routes::connectors::router()
                                        .merge(routes::connector_configs::router()))
        .nest("/api/ontologies",      routes::ontologies::router())
        .nest("/api/agent",           routes::agent::router().merge(routes::agent_gateway::router()))
        .nest("/api/skills",          routes::skills::router())
        .nest("/api/llm",             routes::llm::router())
        .nest("/api/classification",  routes::classification::router())
        .nest("/api/audit",           routes::audit::router())
        .nest("/api/auth/sso",        routes::sso::protected_router())
        .nest("/api/webhooks",        routes::webhooks::router())
        .nest("/api/triggers",        routes::triggers::router())
        .nest("/api/infra",           routes::infra::router())
        .nest("/api/memory",          routes::memory::router())
        .nest("/api/user",            routes::profile::router())
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let optional = Router::new()
        .nest("/api/rag", routes::rag::router())
        // GET /api/update/agent-status — probed by ActivationGate BEFORE any login
        // (a fresh install has no users yet), so it must not 401. Optional auth,
        // not none: with a session it returns the full agent payload, without one
        // only `reachable`/`activated`. Carries its own full path — a second
        // `.nest("/api/update", …)` beside the protected one below would collide.
        .merge(routes::update::public_router())
        .layer(middleware::from_fn_with_state(state.clone(), optional_auth));

    let large_upload = routes::kex_stream::upload_router()
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(state.clone(), require_auth))
        .layer(tower_http::cors::CorsLayer::permissive());

    Router::new()
        .merge(routes::discovery::router())   // /.well-known/agent.json + /llms.txt (public discovery)
        .nest("/api/health", routes::health::router())
        .nest("/api/config", routes::config::router())
        .nest("/api/auth",   routes::auth::router())
        .nest("/api/auth/sso", routes::sso::public_router())
        .nest("/api/scim",   routes::sso::scim_router())
        .nest("/api/setup",  routes::setup::router())
        .nest("/api/public", routes::kg::public_router())
        .merge(routes::connectors::public_router())
        // GET /api/internal/generation-credential — worker-to-api hop guarded by
        // X-Internal-Secret, not a user session (see routes::infra::public_router).
        .merge(routes::infra::public_router())
        // GET/DELETE /api/internal/kex-upload/:job_id — the KEX worker fetches a
        // spooled large upload with the one-time token from its queue entry
        // (see routes::kex_stream).
        .merge(routes::kex_stream::internal_router())
        // Cloaking LLM gateway: POST /v1/chat/completions (OpenAI-compatible) and
        // POST /v1/messages (+ count_tokens, GET /v1/models; Anthropic). Mounted
        // OUTSIDE the auth middleware — it does its own auth so it can accept a gctrl
        // token sent as either `ApiKey <t>` or `Bearer <t>` (some OpenAI clients force
        // Bearer). See routes::llm_gateway.
        .merge(routes::llm_gateway::router())
        .merge(protected)
        .merge(optional)
        .layer(tower_http::cors::CorsLayer::permissive())
        // 40MB: the agent `ingest_file` tool accepts 25MB (decoded) files, which
        // arrive as base64 inside a JSON body (×4/3 ≈ 33.4MB + envelope). The
        // previous 10MB limit rejected any file >~7.5MB with a 413 before the
        // tool's own size check ever ran (bug-hunt W7).
        .layer(RequestBodyLimitLayer::new(40 * 1024 * 1024))
        // AND axum's own DefaultBodyLimit: the tower-http layer above does NOT
        // replace it — the Multipart/Json EXTRACTORS still enforced axum's 2MB
        // default, so any upload >2MB died as "Error parsing multipart/form-data
        // request" (kex /upload) before the 40MB layer ever mattered.
        .layer(axum::extract::DefaultBodyLimit::max(40 * 1024 * 1024))
        // POST /api/kex/upload-stream — merged AFTER the two limits above so they do
        // not apply: the route streams the body to disk and enforces its own size
        // limit (KEX_MAX_UPLOAD_MB) chunk by chunk. `Router::layer` only wraps routes
        // that exist when it is called, which is what keeps every other route at 40MB.
        .merge(large_upload)
        .with_state(state)
}

#[cfg(test)]
mod router_shape_tests {
    use axum::{body::Body, http::{Request, StatusCode}, routing::get, Router};
    use tower::util::ServiceExt;

    async fn ok() -> &'static str { "ok" }

    /// `GET /api/update/agent-status` must answer without a session (ActivationGate
    /// probes it before any login), while the rest of `/api/update` stays behind
    /// `require_auth`. axum cannot carry two `.nest("/api/update", …)` — the second
    /// insertion panics at startup — so the public half is registered with its FULL
    /// path and merged instead (see `routes::update::public_router`).
    ///
    /// This pins that shape: a future refactor back to a second nest fails here
    /// rather than in a container that then restart-loops.
    #[tokio::test]
    async fn public_agent_status_coexists_with_the_protected_update_nest() {
        let protected = Router::new().nest(
            "/api/update",
            Router::new().route("/", get(ok)).route("/check", get(ok)),
        );
        let public = Router::new().route("/api/update/agent-status", get(ok));
        let app: Router = Router::new().merge(public).merge(protected);

        // `nest("/api/update", route("/"))` yields `/api/update`, not `/api/update/`.
        for path in ["/api/update/agent-status", "/api/update", "/api/update/check"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "route missing: {path}");
        }
    }

    /// `POST /api/kex/upload-stream` takes files far above the 40 MB every other
    /// route is limited to. It gets there by being merged AFTER the limit layers
    /// (`Router::layer` wraps only the routes that exist at that point) and it must
    /// coexist with the `/api/kex` nest. Both are properties of axum this pins: if
    /// either changes, a large upload dies with 413 again, or the api panics at boot.
    #[tokio::test]
    async fn the_stream_route_escapes_the_body_limit_and_the_kex_nest_keeps_it() {
        use axum::routing::post;
        use tower_http::limit::RequestBodyLimitLayer;

        async fn swallow(body: Body) -> String {
            axum::body::to_bytes(body, usize::MAX).await.map(|b| b.len().to_string()).unwrap_or_default()
        }

        let limited = Router::new().nest("/api/kex", Router::new().route("/upload", post(swallow)));
        let large = Router::new()
            .route("/api/kex/upload-stream", post(swallow))
            .layer(axum::extract::DefaultBodyLimit::disable());
        let app: Router = Router::new()
            .merge(limited)
            .layer(RequestBodyLimitLayer::new(16))
            .layer(axum::extract::DefaultBodyLimit::max(16))
            .merge(large);

        let send = |path: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder().method("POST").uri(path)
                        .header("content-length", "4096")
                        .body(Body::from(vec![7u8; 4096])).unwrap(),
                ).await.unwrap()
            }
        };
        assert_eq!(send("/api/kex/upload").await.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let res = send("/api/kex/upload-stream").await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"4096");
    }
}
