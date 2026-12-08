use std::sync::Arc;
use tokio::time::{sleep, Duration};
use serde_json::{json, Value};
use uuid::Uuid;
use crate::models::AppState;

pub mod guardrail;

/// `GCTRL_BACKGROUND_JOBS` (default on). Off (`0|false|no|off`) = this process serves
/// HTTP only: no [`spawn_all`] loops and no agent version sync. For a SECOND API
/// instance on the same Postgres/Redis/Neo4j (a gateway test next to the productive
/// one): result subscriber, stale-job recovery, license heartbeat, memory cycle,
/// cron triggers and guardrail must run exactly once per installation. Off also skips
/// the migrations and the boot writes (secret backfill, admin self-heal, system skills);
/// `main` then refuses to start unless the database carries exactly this binary's
/// migrations (`db::verify_schema`). Surrounding quotes and whitespace are ignored (a
/// compose list entry `- GCTRL_BACKGROUND_JOBS="off"` keeps its quotes in the value).
/// Any other value refuses the start: `main` logs it and exits with status 1
/// ([`jobs_switch_notice`]), since running would migrate a database the operator meant
/// to leave alone. `main` logs the effective state once at startup.
pub fn jobs_enabled(v: Option<&str>) -> bool {
    jobs_switch(v) == JobsSwitch::On
}

/// How a `GCTRL_BACKGROUND_JOBS` value resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobsSwitch {
    /// Unset, empty or `1|true|yes|on`.
    On,
    /// `0|false|no|off`.
    Off,
    /// Any other value (a typo such as `of`): the process refuses to start.
    Unrecognized(String),
}

pub fn jobs_switch(v: Option<&str>) -> JobsSwitch {
    let Some(raw) = v else { return JobsSwitch::On };
    let value = raw.trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
    match value.to_ascii_lowercase().as_str() {
        "" | "1" | "true" | "yes" | "on" => JobsSwitch::On,
        "0" | "false" | "no" | "off" => JobsSwitch::Off,
        _ => JobsSwitch::Unrecognized(raw.to_string()),
    }
}

/// The one startup line for the effective state of `GCTRL_BACKGROUND_JOBS`:
/// `Ok((warn, message))` to log and run (warn when off), `Err(message)` for an
/// unrecognized value, which `main` logs as an error before exiting with status 1.
pub fn jobs_switch_notice(v: Option<&str>) -> Result<(bool, String), String> {
    match jobs_switch(v) {
        JobsSwitch::On => Ok((
            false,
            "GCTRL_BACKGROUND_JOBS is on: migrations, boot writes and background jobs run in this process".into(),
        )),
        JobsSwitch::Off => Ok((
            true,
            "GCTRL_BACKGROUND_JOBS is off: HTTP only, no migrations or boot writes, no background jobs, no agent version sync"
                .into(),
        )),
        JobsSwitch::Unrecognized(raw) => Err(format!(
            "GCTRL_BACKGROUND_JOBS={raw:?} is not a known value (off: 0|false|no|off, on: 1|true|yes|on or unset); \
             refusing to start: set one of these values or remove the variable"
        )),
    }
}

pub fn spawn_all(state: Arc<AppState>) {
    let s = state.clone();
    tokio::spawn(async move { subscribe_results(s).await });

    let s = state.clone();
    tokio::spawn(async move {
        recover_stale_jobs(&s).await;
        loop {
            sleep(Duration::from_secs(300)).await;
            recover_stale_jobs(&s).await;
        }
    });

    // Upload spool: large files wait on disk for the KEX worker, which deletes
    // each one after fetching it. This sweep removes what is left behind
    // (cancelled or failed jobs, aborted uploads) - see routes::kex_stream.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(60)).await;
        loop {
            crate::routes::kex_stream::sweep_spool(&s).await;
            sleep(Duration::from_secs(1800)).await;
        }
    });

    // License heartbeat: ship local token_usage deltas to the central
    // license-api so the user's dashboard at gctrl.tech mirrors local truth.
    let s = state.clone();
    tokio::spawn(async move {
        // Small initial delay so the migrations + DB pool are fully ready.
        sleep(Duration::from_secs(10)).await;
        loop {
            if let Err(e) = run_license_heartbeat(&s).await {
                tracing::warn!("license heartbeat tick failed: {e}");
            }
            sleep(Duration::from_secs(60)).await;
        }
    });

    // Retention cleanup: delete expired compilations and jobs nightly.
    let s = state.clone();
    tokio::spawn(async move {
        // Initial delay: 1h after startup so migrations + seed data are settled
        sleep(Duration::from_secs(3600)).await;
        loop {
            run_retention_cleanup(&s).await;
            sleep(Duration::from_secs(86400)).await; // 24h
        }
    });

    // Embed-token pruning: auto-minted iframe-embed keys (Anvil's 15-min ones,
    // EmbedShareDialog's) are hidden from the token list, but nothing ever deleted
    // the EXPIRED ones — the table grew unbounded. Delete expired embed keys daily
    // (grants cascade). Only embed=true AND a set, past expires_at, so ExpireLESS
    // "Embed:" tokens stay (they're still hidden). Auth already rejects expired keys.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(1800)).await; // 30m after startup
        loop {
            match sqlx::query(
                "DELETE FROM api_keys \
                 WHERE embed = true AND expires_at IS NOT NULL AND expires_at < NOW()"
            ).execute(&s.db).await {
                Ok(r) if r.rows_affected() > 0 =>
                    tracing::info!("embed-token cleanup: pruned {} expired embed key(s)", r.rows_affected()),
                Ok(_) => {}
                Err(e) => tracing::warn!("embed-token cleanup failed: {e}"),
            }
            sleep(Duration::from_secs(86400)).await; // 24h
        }
    });

    // License-resume watcher: KEX parks jobs denied by a TRANSIENT license state
    // (agent /check hold=true) on 'kex:jobs:license_held' instead of failing them.
    // This loop polls the agent's /health (200 = license enforceable, incl. grace)
    // and, once healthy, drains the held payloads back onto 'kex:jobs' and clears
    // the license_hold marker — jobs resume automatically after (re-)activation,
    // closing the "43 jobs terminally failed during a 4h license outage" incident.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(60)).await;
        let agent_base = std::env::var("GCTRL_AGENT_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "http://gctrl-agent:7070".into());
        let client = reqwest::Client::new();
        loop {
            let held = crate::services::redis::llen(&s.redis, "kex:jobs:license_held").await.unwrap_or(0);
            if held > 0 {
                let healthy = client
                    .get(format!("{}/health", agent_base.trim_end_matches('/')))
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false);
                if healthy {
                    let mut moved = 0usize;
                    while let Ok(Some(_)) = crate::services::redis::lmove(&s.redis, "kex:jobs:license_held", "kex:jobs").await {
                        moved += 1;
                        if moved as i64 >= held { break; } // don't chase concurrent re-parks forever
                    }
                    if moved > 0 {
                        let _ = sqlx::query(
                            "UPDATE jobs SET error = NULL, updated_at = NOW()
                             WHERE status = 'pending' AND error = 'license_hold'"
                        ).execute(&s.db).await;
                        tracing::info!("license resume: released {moved} held job(s) back to the queue");
                    }
                }
            }
            sleep(Duration::from_secs(60)).await;
        }
    });

    // Free monthly token grant: every user gets 1,000,000 tokens/month at no cost.
    // A daily tick tops each user back up to the 1M floor once their rolling
    // one-month window elapses. GREATEST never reduces a larger balance, so a
    // manual admin top-up or heavier grant is preserved.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(90)).await; // let migrations + pool settle
        loop {
            match sqlx::query(
                "UPDATE users \
                 SET tokens_balance = GREATEST(tokens_balance, 1000000), tokens_granted_at = NOW() \
                 WHERE tokens_granted_at < NOW() - INTERVAL '1 month'"
            ).execute(&s.db).await {
                Ok(r) if r.rows_affected() > 0 =>
                    tracing::info!("free monthly grant: topped up {} user(s) to 1M", r.rows_affected()),
                Ok(_) => {}
                Err(e) => tracing::warn!("free monthly grant tick failed: {e}"),
            }
            sleep(Duration::from_secs(86400)).await; // daily
        }
    });

    // One-time graph backfill: give every pre-existing node/relationship the
    // `_source_jobs` membership list the scoping and deletion paths now read.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(45)).await; // after migrations
        backfill_source_jobs(&s).await;
    });

    // One-time (idempotent) filing sweep: CODE compilations created before
    // `Users/<name>/Code` became the default sit unfiled at the KB-tree root.
    // File them the same way a fresh create() now does — safe on every boot,
    // since the `folder_id IS NULL` filter naturally finds nothing after the
    // first successful pass.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(45)).await; // after migrations
        file_unfiled_code_compilations(&s).await;
    });

    // A4/A5/A7 — Memory-governance cycle: ONE ordered pass (decay → dedup →
    // promote → evict → dossier-refresh) on a slow cadence (default 600s, env
    // GCTRL_MEMORY_TICK_SECS), independent of the 60s cron. Each run records a
    // structured summary in memory_cycle_runs so the Memory Health panel can show
    // when maintenance last ran and what it did.
    let s = state.clone();
    tokio::spawn(async move {
        // Initial delay so migrations + pool + seed are settled before the first pass.
        sleep(Duration::from_secs(120)).await;
        let period = memory_tick_secs();
        loop {
            let _ = run_memory_cycle(&s, "scheduled").await;
            sleep(Duration::from_secs(period)).await;
        }
    });

    // Liveness watchdog: probe the platform's OWN services (Postgres, Neo4j, KEX,
    // FUSE) on a slow cadence and log a WARN when one is unreachable, so a dead
    // worker surfaces in logs/observability instead of failing silently. Safe by
    // design — it only observes + logs; self-healing is an explicit operator/agent
    // action (the restart_service tool), NEVER automatic, to avoid restart storms.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(45)).await;
        let period = std::env::var("GCTRL_WATCHDOG_SECS")
            .ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(120);
        loop {
            run_watchdog(&s).await;
            sleep(Duration::from_secs(period)).await;
        }
    });

    // Cron / heartbeat executor: ticks ~every 60s and re-ingests Obsidian vaults
    // whose triggers are due. This is the only thing that actually executes the
    // `triggers` table — without it, vaults can only be synced manually.
    let s = state.clone();
    tokio::spawn(async move {
        // Small initial delay so migrations + DB pool are ready.
        sleep(Duration::from_secs(15)).await;
        loop {
            let n = run_cron_tick(&s).await;
            if n > 0 {
                tracing::info!("cron executor: fired {n} due trigger(s)");
            }
            sleep(Duration::from_secs(60)).await;
        }
    });

    // Vision probe (v0.9.7): learn once whether the active runtime's model accepts
    // images (runtime_config.vision = 'auto' and no verdict yet), retrying while a
    // busy server answers inconclusively. Cheap: one SELECT per pass, one tiny
    // request only when unknown.
    let s = state.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(90)).await;
        loop {
            let (mode, detected) = crate::services::llm::runtime_vision(&s.db).await;
            if mode == "auto" && detected.is_none() {
                crate::services::llm::refresh_runtime_vision(&s.db).await;
            }
            sleep(Duration::from_secs(300)).await;
        }
    });

    // Runtime guardrail: a SEPARATE loop (never folds into run_watchdog, which
    // stays observe-only) that probes the active generation runtime and
    // auto-reverts to bundled Ollama after repeated real failures. See
    // background::guardrail for the full design.
    guardrail::spawn(state.clone());
}

/// One liveness probe of the platform's own services. Logs a WARN listing any that
/// are unreachable; DEBUG when all healthy. Observation only — never restarts.
async fn run_watchdog(state: &Arc<AppState>) {
    let pg = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.db).await.is_ok();
    let neo = state.neo.execute(neo4rs::query("RETURN 1 AS x")).await.is_ok();
    let client = reqwest::Client::new();
    let probe = |url: String| {
        let c = client.clone();
        async move {
            c.get(url).timeout(Duration::from_secs(5)).send().await
                .map(|r| r.status().is_success()).unwrap_or(false)
        }
    };
    let kex = probe(format!("{}/health", state.cfg.kex_worker_url)).await;
    let fuse = probe(format!("{}/health", state.cfg.fuse_url)).await;
    let mut down: Vec<&str> = Vec::new();
    if !pg { down.push("postgres"); }
    if !neo { down.push("neo4j"); }
    if !kex { down.push("kex"); }
    if !fuse { down.push("fuse"); }
    if down.is_empty() {
        tracing::debug!("watchdog: all services healthy");
    } else {
        tracing::warn!(
            "watchdog: service(s) unreachable: {} — use the restart_service tool or check the stack",
            down.join(", ")
        );
    }
}

// ── Cron / heartbeat executor ────────────────────────────────────────────────
//
// Finds every active Obsidian trigger that is due and re-ingests its vault via
// the shared `services::obsidian::reingest_vault` helper (the same path the HTTP
// sync handlers use). Resilient: one bad trigger (missing/unreachable vault,
// malformed config) is logged and skipped — it never kills the loop.
//
// Due semantics:
//   * type = 'cron'             → due when next_run_at IS NULL or <= now.
//   * type = 'change_detection' → heartbeat: runs every tick (next_run_at is
//     always set to "now" so it re-fires next pass). KEX-side dedup keeps this
//     cheap (re-extracting unchanged notes is idempotent at the graph layer).
//
// Returns the number of triggers that were executed (success or handled error).

pub async fn run_cron_tick(state: &AppState) -> usize {
    let rows = sqlx::query_as::<_, (Uuid, Uuid, String, String, Option<String>, Value)>(
        "SELECT id, user_id, module::text, type::text, cron_schedule, config
         FROM triggers
         WHERE status IN ('active', 'error')
           AND module::text IN ('obsidian', 'google_drive', 'microsoft')
           AND (next_run_at IS NULL OR next_run_at <= NOW())",
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let mut executed = 0usize;
    for (trigger_id, user_id, module, kind, cron_schedule, config) in rows {
        // Wrap each run so a single failure never aborts the whole tick. Each
        // module dispatches to its own executor; all share the same success/
        // error bookkeeping on the trigger row below.
        let res = match module.as_str() {
            "obsidian"     => run_one_obsidian_trigger(state, trigger_id, user_id, &config).await,
            "google_drive" => run_one_drive_trigger(state, user_id, &config).await,
            "microsoft"    => run_one_sharepoint_trigger(state, user_id, &config).await,
            other          => Err(format!("unsupported trigger module '{other}'")),
        };
        match res {
            Ok(synced) => {
                let next = compute_next_run(&kind, cron_schedule.as_deref());
                let _ = sqlx::query(
                    "UPDATE triggers SET last_run_at = NOW(), next_run_at = $1,
                        run_count = run_count + CASE WHEN $2 > 0 THEN 1 ELSE 0 END,
                        last_error = NULL, status = 'active', updated_at = NOW()
                     WHERE id = $3",
                )
                .bind(next)
                .bind(synced as i64)
                .bind(trigger_id)
                .execute(&state.db)
                .await;
            }
            Err(e) => {
                tracing::warn!("cron trigger {trigger_id} failed: {e}");
                // Record the error (status 'error' is a DISPLAY state — the
                // selects above still pick it up, only 'paused' stops a
                // trigger) and back off so a permanently-broken vault isn't
                // retried every tick.
                let next = compute_next_run_after_error(&kind, cron_schedule.as_deref());
                let _ = sqlx::query(
                    "UPDATE triggers SET last_run_at = NOW(), next_run_at = $1,
                        last_error = $2, status = 'error', updated_at = NOW()
                     WHERE id = $3",
                )
                .bind(next)
                .bind(e)
                .bind(trigger_id)
                .execute(&state.db)
                .await;
            }
        }
        executed += 1;
    }

    // Also run any due distill triggers (the "automatically maintained" wiki).
    executed += run_distill_triggers(state).await;
    executed
}

// ── Auto-distill executor ────────────────────────────────────────────────────
//
// Finds every active `distill` trigger that is due and enqueues a `distill_wiki`
// job on the `distill:jobs` Redis queue (the same queue the FUSE worker consumes).
// The job re-distils the WIKI compilation from its (multi-)sources.
//
// Idempotent + debounced: before enqueuing we check for an already pending/
// processing `distill_wiki` job for the SAME compilation and skip if one exists —
// so a slow LLM run never lets distill jobs pile up (mirrors the compilation-
// refresh debounce intent). next_run_at is advanced every tick regardless, so a
// misconfigured trigger never busy-loops; a failed run backs off (see
// `compute_next_run_after_error`) but is retried — 'error' is not a stop state.
//
// Returns the number of distill triggers processed (enqueued or debounced-skip).

async fn run_distill_triggers(state: &AppState) -> usize {
    let rows = sqlx::query_as::<_, (Uuid, Uuid, String, Option<String>, Value)>(
        "SELECT id, user_id, type::text, cron_schedule, config
         FROM triggers
         WHERE status IN ('active', 'error')
           AND module = 'distill'
           AND (next_run_at IS NULL OR next_run_at <= NOW())",
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let mut executed = 0usize;
    for (trigger_id, user_id, kind, cron_schedule, config) in rows {
        let res = enqueue_one_distill(state, user_id, &kind, &config).await;
        match res {
            Ok(enqueued) => {
                let next = compute_next_run(&kind, cron_schedule.as_deref());
                let _ = sqlx::query(
                    "UPDATE triggers SET last_run_at = NOW(), next_run_at = $1,
                        run_count = run_count + CASE WHEN $2 THEN 1 ELSE 0 END,
                        last_error = NULL, status = 'active', updated_at = NOW()
                     WHERE id = $3",
                )
                .bind(next)
                .bind(enqueued)
                .bind(trigger_id)
                .execute(&state.db)
                .await;
            }
            Err(e) => {
                tracing::warn!("distill trigger {trigger_id} failed: {e}");
                // Same bookkeeping as the cron executor: 'error' is retried
                // (with backoff), never a permanent stop. Asgard 2026-09-07:
                // one transient "pool timed out" flipped both auto-distill
                // triggers to 'error' and the old `status = 'active'` select
                // never touched them again — the wiki went stale for days.
                let next = compute_next_run_after_error(&kind, cron_schedule.as_deref());
                let _ = sqlx::query(
                    "UPDATE triggers SET last_run_at = NOW(), next_run_at = $1,
                        last_error = $2, status = 'error', updated_at = NOW()
                     WHERE id = $3",
                )
                .bind(next)
                .bind(e)
                .bind(trigger_id)
                .execute(&state.db)
                .await;
            }
        }
        executed += 1;
    }
    executed
}

/// Resolve the WIKI compilation from the trigger config and enqueue a
/// `distill_wiki` job — unless a job for that compilation is already in flight.
/// Returns Ok(true) when a job was enqueued, Ok(false) when debounced (skipped).
async fn enqueue_one_distill(
    state: &AppState,
    user_id: Uuid,
    kind: &str,
    config: &Value,
) -> std::result::Result<bool, String> {
    let compilation_id = config
        .get("compilationId")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<Uuid>().ok())
        .ok_or_else(|| "trigger config missing/invalid compilationId".to_string())?;

    // Safety: the wiki must belong to the trigger's user and still be a WIKI.
    let owner_type: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT user_id, type::text FROM compilations WHERE id = $1",
    )
    .bind(compilation_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    match owner_type {
        None => return Err(format!("wiki compilation {compilation_id} not found")),
        Some((owner, _)) if owner != user_id => {
            return Err(format!("wiki {compilation_id} not owned by trigger user"));
        }
        Some((_, ref t)) if t != "WIKI" => {
            return Err(format!("compilation {compilation_id} is {t}, not WIKI"));
        }
        _ => {}
    }

    // Private Memory: don't distill a local_only wiki (or one built from a
    // local_only source graph) through a CLOUD-configured runtime — the distill
    // LLM call would send graph content off-box. See `distill_paused_by_privacy`
    // for why `cloaked` no longer pauses. Skips (not an error) — mirrors the
    // debounce below rather than flipping the trigger to 'error' status, so it
    // just retries next tick once the runtime/mode changes. Minimal enforcement:
    // log-only. There is no cheap field on the wiki page list response to
    // surface "distill paused" today, so a user won't see WHY a privacy-scoped
    // wiki stopped refreshing except via server logs — documented gap.
    {
        let mut privacy_scope: Vec<Uuid> = vec![compilation_id];
        let sources: Vec<Uuid> = sqlx::query_scalar(
            "SELECT source_compilation_id FROM wiki_sources WHERE wiki_compilation_id = $1",
        )
        .bind(compilation_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        privacy_scope.extend(sources);
        let decision = crate::services::privacy::resolve_privacy(&state.db, &privacy_scope).await;
        if decision.mode != crate::services::privacy::PrivacyMode::Open {
            let runtime_row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT provider, base_url FROM runtime_config WHERE id = 1",
            )
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
            if let Some((Some(provider), base_url)) = runtime_row {
                let cloud = crate::services::privacy::is_cloud_target(&provider, base_url.as_deref(), None);
                if distill_paused_by_privacy(decision.mode, cloud) {
                    tracing::warn!(
                        "distill paused for wiki {compilation_id}: privacy mode {:?} but the active runtime ({provider}) is cloud — distill (privacy: local runtime required)",
                        decision.mode
                    );
                    return Ok(false);
                }
            }
        }
    }

    // Heartbeat mode (`change_detection`): only distil when there's actually new
    // content since the last distil — otherwise the heartbeat is a silent no-op.
    // Cron triggers always fire on their schedule (the interval is the throttle;
    // the distiller is incremental and cheap when nothing changed).
    if kind == "change_detection" && !wiki_has_new_content(state, compilation_id).await? {
        tracing::debug!("distill heartbeat: nothing new for {compilation_id}, skipped");
        return Ok(false);
    }

    // Debounce: skip if a distill_wiki job for this comp is already pending/
    // processing (don't pile up jobs behind a slow LLM run).
    let in_flight: Option<bool> = sqlx::query_scalar(
        "SELECT true FROM jobs
         WHERE type = 'distill_wiki'
           AND status IN ('pending', 'processing')
           AND input->>'compilation_id' = $1
         LIMIT 1",
    )
    .bind(compilation_id.to_string())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    if in_flight.is_some() {
        tracing::debug!("distill: job already in flight for {compilation_id}, debounced");
        return Ok(false);
    }

    // Record the job (authoritative status) then enqueue on the shared queue.
    let job_id = Uuid::new_v4();
    let input = json!({ "compilation_id": compilation_id.to_string(), "user_id": user_id.to_string() });
    sqlx::query(
        "INSERT INTO jobs (id, user_id, type, status, input) VALUES ($1, $2, 'distill_wiki', 'pending', $3)",
    )
    .bind(job_id)
    .bind(user_id)
    .bind(&input)
    .execute(&state.db)
    .await
    .map_err(|e| e.to_string())?;

    // Per-user distill model + Ollama base + generation_* (Settings → AI Models /
    // Infra). Unset → FUSE uses its env defaults, so scheduled distills match the
    // sync HTTP path. No key: this payload goes through Redis.
    let mut distill_payload = json!({
        "job_id": job_id.to_string(),
        "compilation_id": compilation_id.to_string(),
        "user_id": user_id.to_string(),
    });
    if let Some(map) = distill_payload.as_object_mut() {
        map.extend(crate::services::llm::distill_payload_fields(&state.db, user_id, false).await);
    }
    crate::services::redis::lpush(
        &state.redis,
        "distill:jobs",
        &distill_payload.to_string(),
    )
    .await
    .map_err(|e| e.to_string())?;

    tracing::info!("distill trigger enqueued distill_wiki job {job_id} for wiki {compilation_id}");
    Ok(true)
}

/// Has the wiki gained anything to distil since its last distillation?
///
/// "New content" = the wiki was never distilled, OR its source set changed
/// (`compilations.updated_at` bumps when sources are edited), OR any extraction/
/// fuse job feeding one of its source graphs completed after the last distil.
/// Used to make a heartbeat (`change_detection`) distill trigger a no-op when
/// idle, so it doesn't enqueue pointless jobs every tick.
async fn wiki_has_new_content(
    state: &AppState,
    wiki_id: Uuid,
) -> std::result::Result<bool, String> {
    // last_distill_at NULL → never distilled → always "new".
    let row: Option<(Option<chrono::DateTime<chrono::Utc>>, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT last_distill_at, updated_at FROM compilations WHERE id = $1")
            .bind(wiki_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| e.to_string())?;
    let (last_distill_at, updated_at) = match row {
        Some(v) => v,
        None => return Ok(false),
    };
    let Some(last) = last_distill_at else { return Ok(true); };
    // Source set changed after the last distil.
    if updated_at > last {
        return Ok(true);
    }
    // Any job feeding the wiki's source graphs completed after the last distil.
    let newer: Option<bool> = sqlx::query_scalar(
        "WITH src AS (
             SELECT source_compilation_id AS cid FROM wiki_sources WHERE wiki_compilation_id = $1
             UNION
             SELECT wiki_source_compilation_id FROM compilations
               WHERE id = $1 AND wiki_source_compilation_id IS NOT NULL
         )
         SELECT true FROM compilations c
         JOIN src ON src.cid = c.id
         CROSS JOIN LATERAL unnest(COALESCE(c.source_job_ids, '{}'::uuid[])) AS jid
         JOIN jobs j ON j.id = jid
         WHERE j.completed_at IS NOT NULL AND j.completed_at > $2
         LIMIT 1",
    )
    .bind(wiki_id)
    .bind(last)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    if newer.is_some() {
        return Ok(true);
    }
    // A lesson of the source graphs was USED since the last distil: its heat
    // changed, so the playbook page's order may have changed too.
    let used: Option<bool> = sqlx::query_scalar(
        "WITH src AS (
             SELECT source_compilation_id AS cid FROM wiki_sources WHERE wiki_compilation_id = $1
             UNION
             SELECT wiki_source_compilation_id FROM compilations
               WHERE id = $1 AND wiki_source_compilation_id IS NOT NULL
         )
         SELECT true FROM compilations c
         JOIN src ON src.cid = c.id
         JOIN text_chunks t ON t.job_id = ANY(COALESCE(c.source_job_ids, '{}'::uuid[]))
         WHERE t.kind = 'lesson' AND t.last_accessed > $2
         LIMIT 1",
    )
    .bind(wiki_id)
    .bind(last)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(used.is_some())
}

/// Does the privacy mode of a wiki (and its sources) pause the SCHEDULED distill
/// on this runtime? Only `local_only` on a cloud runtime does.
///
/// `cloaked` paused too until 2026-11-02, and that was the only place it did: the
/// manual `POST /compilations/:id/distill` never checked it, RAG routes cloaked
/// scopes through the cloak gateway, and KEX relation extraction sends the raw
/// text of a cloaked graph to the same cloud runtime. Anvil creates every room
/// knowledge base `cloaked`, so on an install without a GPU (cloud runtime) the
/// wiki of every room stopped refreshing for good while protecting nothing the
/// ingest had not already sent (Bifroest demo). FUSE does not pseudonymize distill
/// prompts yet — that is the follow-up that makes `cloaked` mean what it says here.
fn distill_paused_by_privacy(mode: crate::services::privacy::PrivacyMode, cloud_runtime: bool) -> bool {
    cloud_runtime && mode == crate::services::privacy::PrivacyMode::LocalOnly
}

#[cfg(test)]
mod distill_privacy_tests {
    use super::distill_paused_by_privacy;
    use crate::services::privacy::PrivacyMode;

    #[test]
    fn only_local_only_on_a_cloud_runtime_pauses() {
        assert!(distill_paused_by_privacy(PrivacyMode::LocalOnly, true));
        assert!(!distill_paused_by_privacy(PrivacyMode::Cloaked, true));
        assert!(!distill_paused_by_privacy(PrivacyMode::Open, true));
        for mode in [PrivacyMode::Open, PrivacyMode::Cloaked, PrivacyMode::LocalOnly] {
            assert!(!distill_paused_by_privacy(mode, false), "{mode:?} on a local runtime");
        }
    }
}

/// Compute the next run instant. change_detection → always due next tick (now);
/// cron → parsed from the schedule.
fn compute_next_run(kind: &str, cron_schedule: Option<&str>) -> chrono::DateTime<chrono::Utc> {
    compute_next_run_at(kind, cron_schedule, chrono::Utc::now())
}

fn compute_next_run_at(
    kind: &str,
    cron_schedule: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    if kind == "change_detection" {
        return now;
    }
    match cron_schedule.filter(|s| !s.is_empty()) {
        Some(c) => crate::services::cron::next_run_from_cron(c, now),
        None => now + chrono::Duration::hours(24),
    }
}

/// Minimum gap before a FAILED trigger run is retried. Heartbeats would
/// otherwise re-fire (and re-log the failure) every executor tick.
const ERROR_RETRY_BACKOFF: chrono::Duration = chrono::Duration::minutes(5);

/// `next_run_at` after a failed run: the regular schedule, but never sooner
/// than `ERROR_RETRY_BACKOFF` from now. Transient failures (DB pool timeout,
/// LLM runtime hiccup) recover on their own; permanent ones (bad config) stay
/// visible as `status = 'error'` + `last_error` without spamming the log.
fn compute_next_run_after_error(kind: &str, cron_schedule: Option<&str>) -> chrono::DateTime<chrono::Utc> {
    compute_next_run_after_error_at(kind, cron_schedule, chrono::Utc::now())
}

fn compute_next_run_after_error_at(
    kind: &str,
    cron_schedule: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    let scheduled = compute_next_run_at(kind, cron_schedule, now);
    scheduled.max(now + ERROR_RETRY_BACKOFF)
}

#[cfg(test)]
mod jobs_switch_tests {
    use super::jobs_enabled;

    #[test]
    fn background_jobs_default_on_and_switch_off() {
        for on in [None, Some(""), Some("1"), Some("on"), Some("true")] {
            assert!(jobs_enabled(on), "{on:?}");
        }
        for off in ["0", "false", "no", "off", " OFF ", "False"] {
            assert!(!jobs_enabled(Some(off)), "{off}");
        }
    }

    #[test]
    fn the_effective_state_is_logged_and_an_unknown_value_refuses_the_start() {
        use super::{jobs_switch, jobs_switch_notice, JobsSwitch};
        // A typo never runs: neither on (it would migrate) nor silently off.
        assert_eq!(jobs_switch(Some("of")), JobsSwitch::Unrecognized("of".into()));
        let msg = jobs_switch_notice(Some("of")).expect_err("an unknown value refuses the start");
        assert!(msg.contains("\"of\"") && msg.contains("not a known value") && msg.contains("refusing to start"), "{msg}");
        for on in [None, Some(""), Some("1"), Some(" Yes "), Some("TRUE"), Some("on")] {
            assert_eq!(jobs_switch(on), JobsSwitch::On, "{on:?}");
            let (warn, msg) = jobs_switch_notice(on).expect("known value");
            assert!(!warn && msg.contains("is on"), "{on:?}: {msg}");
        }
        let (warn, msg) = jobs_switch_notice(Some(" OFF ")).expect("known value");
        assert!(warn && msg.contains("is off: HTTP only"), "{msg}");
    }

    #[test]
    fn quoted_values_count_and_an_unknown_value_never_runs_the_jobs() {
        use super::{jobs_switch, JobsSwitch};
        // A compose list entry `- GCTRL_BACKGROUND_JOBS="off"` keeps the quotes in the value.
        for off in ["\"off\"", "'off'", " \"OFF\" ", "\"0\"", "'false'"] {
            assert_eq!(jobs_switch(Some(off)), JobsSwitch::Off, "{off}");
            assert!(!jobs_enabled(Some(off)), "{off}");
        }
        for on in ["\"on\"", "'1'", "\"\"", "''"] {
            assert_eq!(jobs_switch(Some(on)), JobsSwitch::On, "{on}");
        }
        for unknown in ["of", "\"of\"", "anything", "off,"] {
            assert_eq!(jobs_switch(Some(unknown)), JobsSwitch::Unrecognized(unknown.into()), "{unknown}");
            assert!(!jobs_enabled(Some(unknown)), "{unknown}");
        }
    }
}

#[cfg(test)]
mod dedup_window_tests {
    use super::dedup_due_at;
    use chrono::Datelike;

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&chrono::Utc)
    }
    // 2026-11-06 = day 739926 since CE; the tests only compare days relatively.
    #[test]
    fn manual_always_dedups() {
        assert!(dedup_due_at("manual", Some(3), at("2026-11-06T15:00:00Z"), None).0);
    }
    #[test]
    fn tick_mode_dedups_every_cycle() {
        assert!(dedup_due_at("scheduled", None, at("2026-11-06T15:00:00Z"), None).0);
    }
    #[test]
    fn boot_after_window_counts_today_as_done() {
        let (due, day) = dedup_due_at("scheduled", Some(3), at("2026-11-06T20:02:00Z"), None);
        assert!(!due);
        // next tick the same evening: still not due
        let (due2, _) = dedup_due_at("scheduled", Some(3), at("2026-11-06T21:02:00Z"), day);
        assert!(!due2);
        // next morning before 03:00 UTC: not due; at/after 03:00: due exactly once
        let (due3, day3) = dedup_due_at("scheduled", Some(3), at("2026-11-07T02:02:00Z"), day);
        assert!(!due3);
        let (due4, day4) = dedup_due_at("scheduled", Some(3), at("2026-11-07T03:02:00Z"), day3);
        assert!(due4);
        let (due5, _) = dedup_due_at("scheduled", Some(3), at("2026-11-07T04:02:00Z"), day4);
        assert!(!due5);
    }
    #[test]
    fn boot_before_window_runs_at_the_window() {
        let (due, day) = dedup_due_at("scheduled", Some(3), at("2026-11-07T01:30:00Z"), None);
        assert!(!due);
        let (due2, _) = dedup_due_at("scheduled", Some(3), at("2026-11-07T03:30:00Z"), day);
        assert!(due2);
    }
    #[test]
    fn a_skipped_window_catches_up_later_the_same_day() {
        let day = Some(at("2026-11-06T03:00:00Z").date_naive().num_days_from_ce() as i64);
        let (due, _) = dedup_due_at("scheduled", Some(3), at("2026-11-07T11:00:00Z"), day);
        assert!(due);
    }
}

#[cfg(test)]
mod next_run_tests {
    use super::*;

    fn t0() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-09-07T07:16:00Z").unwrap().with_timezone(&chrono::Utc)
    }

    #[test]
    fn heartbeat_success_refires_next_tick() {
        assert_eq!(compute_next_run_at("change_detection", None, t0()), t0());
    }

    #[test]
    fn heartbeat_failure_backs_off_instead_of_refiring_every_tick() {
        let next = compute_next_run_after_error_at("change_detection", None, t0());
        assert_eq!(next, t0() + ERROR_RETRY_BACKOFF);
    }

    #[test]
    fn cron_failure_keeps_schedule_when_it_is_later_than_the_backoff() {
        // Hourly schedule → next slot 08:00, well past the 5-minute floor.
        let next = compute_next_run_after_error_at("cron", Some("0 * * * *"), t0());
        assert_eq!(next, compute_next_run_at("cron", Some("0 * * * *"), t0()));
        assert!(next >= t0() + ERROR_RETRY_BACKOFF);
    }

    #[test]
    fn cron_failure_never_retries_sooner_than_the_backoff() {
        // Every-minute schedule → 07:17 would be sooner than the floor.
        let next = compute_next_run_after_error_at("cron", Some("* * * * *"), t0());
        assert_eq!(next, t0() + ERROR_RETRY_BACKOFF);
    }
}

/// Load the vault referenced by `config.vaultId`, build re-ingest options from
/// the trigger config, and run the shared re-ingest. Returns the number of notes
/// enqueued.
async fn run_one_obsidian_trigger(
    state: &AppState,
    _trigger_id: Uuid,
    user_id: Uuid,
    config: &Value,
) -> std::result::Result<u32, String> {
    use crate::services::obsidian::{self, ReingestMode, ReingestOpts};

    let vault_id = config
        .get("vaultId")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<Uuid>().ok())
        .ok_or_else(|| "trigger config missing/invalid vaultId".to_string())?;

    let vault = obsidian::load_vault(&state.db, vault_id).await?;
    // Safety: the trigger and the vault must belong to the same user.
    if vault.user_id != user_id {
        return Err(format!("vault {vault_id} not owned by trigger user"));
    }

    // Resolve ontology entity types + classification name the same way the HTTP
    // sync does, so scheduled jobs carry identical extraction options.
    let ontology_id = config
        .get("ontologyId")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<Uuid>().ok());
    let (ontology_id, entity_types) =
        crate::routes::kex::resolve_ontology(&state.db, user_id, ontology_id).await;

    let classification_level_id = config
        .get("classificationLevelId")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<Uuid>().ok());
    let classification_name = if let Some(cid) = classification_level_id {
        sqlx::query_scalar::<_, String>("SELECT name FROM classification_levels WHERE id = $1")
            .bind(cid)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let mode = ReingestMode::from_str(config.get("mode").and_then(|v| v.as_str()));

    let opts = ReingestOpts {
        ontology_id,
        entity_types,
        discovery_mode: config
            .get("discoveryMode")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        compilation_id: config
            .get("compilationId")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Uuid>().ok()),
        classification_level_id,
        classification_name,
        mode,
        // Incremental: only re-ingest notes changed since the last run.
        since: if mode == ReingestMode::Incremental {
            sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
                "SELECT last_run_at FROM triggers WHERE id = $1",
            )
            .bind(_trigger_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            .flatten()
        } else {
            None
        },
    };

    let http = reqwest::Client::builder()
        // REST vaults are loopback self-signed; folder vaults don't use HTTP.
        .danger_accept_invalid_certs(true)
        .build()
        .map_err(|e| format!("http client: {e}"))?;

    let res = obsidian::reingest_vault(
        &state.db,
        &state.redis,
        &http,
        &state.cfg.vaults_root,
        &vault,
        &opts,
    )
    .await?;

    Ok(res.synced)
}

/// Scheduled Google Drive re-sync: config carries `connectorId` + optional
/// `folderId` (default "root"), `maxDepth`, and the same extraction options the
/// manual sync accepts (ontologyId / discoveryMode / compilationId /
/// classificationLevelId — parsed straight into DriveExtractReqOpts). Runs the
/// SAME core the POST /google/drive/sync/folder handler uses, so scheduled and
/// manual syncs behave identically (incl. opt-in file-asset capture).
async fn run_one_drive_trigger(
    state: &AppState,
    user_id: Uuid,
    config: &Value,
) -> std::result::Result<u32, String> {
    let connector_id = config
        .get("connectorId")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<Uuid>().ok())
        .ok_or_else(|| "trigger config missing/invalid connectorId".to_string())?;

    let folder_id = config
        .get("folderId")
        .and_then(|v| v.as_str())
        .unwrap_or("root")
        .to_string();
    let max_depth = config
        .get("maxDepth")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .min(10) as u32;

    // Extraction options use the same camelCase keys as the HTTP sync request.
    let opts: crate::routes::connectors::DriveExtractReqOpts =
        serde_json::from_value(config.clone()).unwrap_or_default();

    // Ownership is enforced inside the core (fetch_connector is user-scoped).
    let outcome = crate::routes::connectors::run_drive_folder_sync(
        state, user_id, connector_id, &folder_id, max_depth, &opts,
    )
    .await
    .map_err(|e| e.to_string())?;

    if outcome.failed > 0 {
        tracing::warn!(
            "drive trigger: {} of {} file(s) failed to enqueue for connector {connector_id}",
            outcome.failed, outcome.total
        );
    }
    tracing::info!(
        "drive trigger: {} new or changed, {} unchanged of {} file(s) (connector {connector_id})",
        outcome.synced, outcome.unchanged, outcome.total
    );
    Ok(outcome.synced)
}

/// Scheduled SharePoint re-sync: config carries `tenantConfigId` + `siteId` +
/// `driveId`, optional `folderId` (default: drive root), `maxDepth` and
/// `classificationLevelId`. Walks the drive tree and enqueues every extractable
/// file via the same enqueue path as the manual sync handler.
async fn run_one_sharepoint_trigger(
    state: &AppState,
    user_id: Uuid,
    config: &Value,
) -> std::result::Result<u32, String> {
    let get_uuid = |key: &str| {
        config.get(key).and_then(|v| v.as_str()).and_then(|s| s.parse::<Uuid>().ok())
    };
    let tenant_config_id =
        get_uuid("tenantConfigId").ok_or_else(|| "trigger config missing/invalid tenantConfigId".to_string())?;
    let site_id = config
        .get("siteId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "trigger config missing siteId".to_string())?;
    let drive_id = config
        .get("driveId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "trigger config missing driveId".to_string())?;
    let folder_id = config.get("folderId").and_then(|v| v.as_str());
    let max_depth = config
        .get("maxDepth")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .min(10) as u32;
    let classification_level_id = get_uuid("classificationLevelId");
    let compilation_id = get_uuid("compilationId");

    let outcome = crate::routes::connectors::run_sharepoint_folder_sync(
        state,
        user_id,
        tenant_config_id,
        site_id,
        drive_id,
        folder_id,
        max_depth,
        classification_level_id,
        compilation_id,
    )
    .await
    .map_err(|e| e.to_string())?;

    tracing::info!(
        "sharepoint trigger: {} new or changed, {} unchanged, {} failed (tenant {tenant_config_id})",
        outcome.synced, outcome.unchanged, outcome.failed
    );
    Ok(outcome.synced)
}

/// Job results from kex/fuse/distill. Resubscribes after a Redis restart (see
/// `services::redis::subscribe_forever`); this task used to end on the first
/// break, after which no job ever left `pending` until the api restarted.
async fn subscribe_results(state: Arc<AppState>) {
    let url = state.cfg.redis_url.clone();
    crate::services::redis::subscribe_forever(
        &url,
        &["kex:results", "fuse:results", "distill:results"],
        |payload| {
            let state = state.clone();
            async move {
                if let Ok(result) = serde_json::from_str::<Value>(&payload) {
                    process_job_result(&state, result).await;
                }
            }
        },
    ).await;
}

async fn process_job_result(state: &AppState, result: Value) {
    let job_id = match result["job_id"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) {
        Some(id) => id,
        None => return,
    };
    let status = result["status"].as_str().unwrap_or("failed");

    let _ = match status {
        "completed" => sqlx::query(
            "UPDATE jobs SET status='completed', result=$1, updated_at=NOW(), completed_at=NOW() WHERE id=$2"
        )
        .bind(result.get("result").cloned().unwrap_or_default())
        .bind(job_id)
        .execute(&state.db).await,

        "processing" => sqlx::query("UPDATE jobs SET status='processing', updated_at=NOW() WHERE id=$1")
            .bind(job_id).execute(&state.db).await,

        _ => sqlx::query(
            "UPDATE jobs SET status='failed', error=$1, updated_at=NOW(), completed_at=NOW() WHERE id=$2"
        )
        .bind(result["error"].as_str().unwrap_or("Unknown error"))
        .bind(job_id)
        .execute(&state.db).await,
    };

    // Fire webhook for job completion
    if status == "completed" {
        let user_id: Option<Uuid> = sqlx::query_scalar("SELECT user_id FROM jobs WHERE id=$1")
            .bind(job_id).fetch_optional(&state.db).await.ok().flatten();
        if let Some(uid) = user_id {
            let wh_payload = json!({
                "event": "job.completed",
                "jobId": job_id,
                "userId": uid,
            });
            crate::routes::webhooks::deliver_event(&state.db, uid, "job.completed", &wh_payload).await;
            // Learning loop (migration 086): a finished KEX/FUSE job may have
            // written new classification / fact conflicts. Those whose signature
            // the decision memory knows well enough are resolved the way the
            // humans did before and marked auto_resolved. Returns at once when
            // the memory is empty or GCTRL_CONFLICT_AUTO_MIN_SUPPORT < 1.
            crate::services::conflict_memory::auto_resolve_for_user(state, uid).await;
        }
    }
}

async fn recover_stale_jobs(state: &AppState) {
    let now = chrono::Utc::now();
    // Jobs in 'processing' for >5 min: worker likely died mid-pipeline.
    let five_min_ago = now - chrono::Duration::minutes(5);
    let _ = sqlx::query(
        "UPDATE jobs SET status='failed', error='Worker died mid-processing (>5min)', completed_at=NOW(), updated_at=NOW()
         WHERE status='processing' AND COALESCE(updated_at, created_at) < $1"
    )
    .bind(five_min_ago)
    .execute(&state.db).await;

    // Jobs in 'pending' for >10 min while the queue is NOT draining: mark failed so
    // the user sees something.
    // - keyed on updated_at (not created_at): a RESUMED/re-pushed job bumps
    //   updated_at and gets a fresh 10-minute window — the old created_at key
    //   made any retried/held job older than 10 minutes instantly "stalled".
    // - license-held jobs (error='license_hold') are exempt: they wait, visibly,
    //   for the resume watcher — a hold may legitimately outlive any timeout and
    //   customer data must never be failed because of a license state.
    // - "stalled" means the WORKER is not making progress, not that a job has
    //   been waiting. A folder import enqueues dozens of documents at once and
    //   the single KEX worker takes 30-120 s each, so the tail of the queue
    //   legitimately waits far longer than 10 minutes (Asgard, 2026-09-08: 69
    //   jobs, 43 of them — every image — marked "Queue stalled" at minute ten
    //   while the worker was busy completing them; the worker then flipped them
    //   back to completed one by one, and the UI had already shown failures).
    //   While any job was picked up or finished within the window the queue is
    //   alive and pending rows keep waiting. A job pending for more than
    //   STALL_HARD_LIMIT hours is failed regardless (lost from Redis).
    let ten_min_ago = now - chrono::Duration::minutes(10);
    let hard_limit = now - chrono::Duration::hours(6);
    let _ = sqlx::query(
        "UPDATE jobs SET status='failed', error='Queue stalled (>10min pending)', completed_at=NOW(), updated_at=NOW()
         WHERE status='pending' AND COALESCE(updated_at, created_at) < $1
           AND (error IS NULL OR error <> 'license_hold')
           AND (
                COALESCE(updated_at, created_at) < $2
                OR NOT EXISTS (
                    SELECT 1 FROM jobs w
                     WHERE w.status IN ('processing', 'completed')
                       AND COALESCE(w.updated_at, w.completed_at, w.created_at) >= $1
                )
           )"
    )
    .bind(ten_min_ago)
    .bind(hard_limit)
    .execute(&state.db).await;
}

// ── License heartbeat ───────────────────────────────────────────────────────
//
// For every (user, active license w/ JWT), batch up to 100 unsynced
// token_usage rows and POST them to `${GCTRL_LICENSE_API_URL}/v1/heartbeat`.
// On 200: mark the rows synced and store the refreshed JWT + canonical
// credits balance. On 401: clear the JWT (forces the user to re-activate).
// On network failure: log and leave rows for the next tick.

async fn run_license_heartbeat(state: &AppState) -> Result<(), String> {
    // Cheap pre-check: any unsynced rows at all? Skip the per-user fan-out
    // when the table is quiet.
    let pending: (Option<i64>,) = sqlx::query_as(
        "SELECT COUNT(*) FROM token_usage WHERE synced_to_license_api = false"
    )
    .fetch_one(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    if pending.0.unwrap_or(0) == 0 {
        return Ok(());
    }

    // Find (user_id, license_id, license_jwt) for users with usage to ship.
    // A user can in principle have multiple licenses; we pick the most
    // recently activated active one. license_jwt = NULL means we can't
    // authenticate to /v1/heartbeat → skip until the user re-activates.
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (l.user_id) l.user_id, l.id, l.license_jwt \
         FROM licenses l \
         WHERE l.status = 'active' \
           AND l.license_jwt IS NOT NULL \
           AND EXISTS ( \
             SELECT 1 FROM token_usage t \
              WHERE t.user_id = l.user_id AND t.synced_to_license_api = false \
           ) \
         ORDER BY l.user_id, l.activated_at DESC"
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;

    if rows.is_empty() {
        return Ok(());
    }

    let license_api_url = std::env::var("GCTRL_LICENSE_API_URL")
        .unwrap_or_else(|_| "https://api.gctrl.tech".into());
    let heartbeat_url = format!("{license_api_url}/v1/heartbeat");
    let client = reqwest::Client::new();

    for (user_id, license_id, license_jwt) in rows {
        if let Err(e) = ship_one_user(state, &client, &heartbeat_url, user_id, license_id, &license_jwt).await {
            tracing::warn!("heartbeat for user {user_id}: {e}");
        }
    }
    Ok(())
}

async fn ship_one_user(
    state: &AppState,
    client: &reqwest::Client,
    heartbeat_url: &str,
    user_id: Uuid,
    license_id: Uuid,
    license_jwt: &str,
) -> Result<(), String> {
    // Up to 100 unsynced rows at a time → keeps each request bounded.
    let usage: Vec<(Uuid, String, i32, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "SELECT id, action, tokens_spent, created_at FROM token_usage \
         WHERE user_id = $1 AND synced_to_license_api = false \
         ORDER BY created_at ASC LIMIT 100"
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;

    if usage.is_empty() {
        return Ok(());
    }

    let usage_ids: Vec<Uuid> = usage.iter().map(|r| r.0).collect();
    let usage_report: Vec<Value> = usage
        .iter()
        .map(|(_, action, tokens_spent, created_at)| {
            // license-api heartbeat expects: action, chars_processed, credits_spent, timestamp.
            // We don't track chars_processed locally (KEX has it, FUSE doesn't), so
            // we approximate as credits_spent — the central side mostly cares about credits.
            json!({
                "action": action,
                "chars_processed": *tokens_spent as i64,
                "credits_spent": *tokens_spent,
                "timestamp": created_at.to_rfc3339(),
            })
        })
        .collect();

    let resp = client
        .post(heartbeat_url)
        .bearer_auth(license_jwt)
        .json(&json!({ "usage_report": usage_report }))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("network: {e}"))?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        // Stale or revoked JWT — clear it so we stop hammering. User must re-activate.
        let _ = sqlx::query(
            "UPDATE licenses SET license_jwt = NULL, license_jwt_updated_at = NOW() WHERE id = $1"
        )
        .bind(license_id)
        .execute(&state.db)
        .await;
        tracing::warn!("heartbeat 401 for user {user_id} — cleared license_jwt; awaiting re-activate");
        return Ok(());
    }

    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("HTTP {status}: {body}"));
    }

    let body: Value = resp.json().await.unwrap_or(Value::Null);

    // Mark the rows synced. Do this BEFORE updating the local credits mirror so
    // a downstream failure can't double-count them on the next tick.
    let _ = sqlx::query(
        "UPDATE token_usage SET synced_to_license_api = true WHERE id = ANY($1)"
    )
    .bind(&usage_ids)
    .execute(&state.db)
    .await
    .map_err(|e| e.to_string())?;

    // Persist refreshed JWT if the server rotated it.
    if let Some(new_jwt) = body["license_jwt"].as_str() {
        if !new_jwt.is_empty() && new_jwt != license_jwt {
            let _ = sqlx::query(
                "UPDATE licenses SET license_jwt = $1, license_jwt_updated_at = NOW() WHERE id = $2"
            )
            .bind(new_jwt)
            .bind(license_id)
            .execute(&state.db)
            .await;
        }
    }

    // Mirror the canonical balance returned by license-api into the local
    // licenses row so /api/billing/balance returns server-side truth.
    if let Some(credits_balance) = body["credits_balance"].as_i64() {
        let _ = sqlx::query(
            "UPDATE licenses \
             SET credits_used = GREATEST(0, credits_allocated - $1), updated_at = NOW() \
             WHERE id = $2"
        )
        .bind(credits_balance as i32)
        .bind(license_id)
        .execute(&state.db)
        .await;
    }

    tracing::debug!("heartbeat ok for user {user_id}: shipped {} rows", usage_ids.len());
    Ok(())
}

// ── Retention cleanup ───────────────────────────────────────────────────────
//
// Runs nightly (every 24h, after a 1h startup delay).
// Deletes compilations and jobs whose `expires_at` has passed.
// Compilation deletes also remove the corresponding Neo4j nodes.

async fn run_retention_cleanup(state: &AppState) {
    // 1. Find expired compilations
    let expired = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, name FROM compilations WHERE expires_at IS NOT NULL AND expires_at < NOW()"
    ).fetch_all(&state.db).await.unwrap_or_default();

    for (comp_id, comp_name) in &expired {
        tracing::info!("retention: deleting expired compilation {comp_name} ({comp_id})");

        // Delete from Neo4j. This used to be `MATCH (n {compilation_id: $cid})`,
        // which matched ONLY the `(:Compilation)` container node — that property
        // exists on nothing else, so every entity survived its own compilation.
        let _ = crate::routes::kg::purge_compilation_graph(&state.db, &state.neo, *comp_id).await;

        // Audit log — insert before the DELETE so the FK to compilations still resolves
        let _ = sqlx::query(
            "INSERT INTO audit_log (user_id, action, entity_type, entity_id, details)
             SELECT user_id, 'retention_delete', 'compilation', $1, $2
             FROM compilations WHERE id = $1"
        ).bind(comp_id)
         .bind(serde_json::json!({"reason": "retention_policy_expired", "name": comp_name}))
         .execute(&state.db).await;

        // Delete from Postgres (cascades to related records)
        let _ = sqlx::query("DELETE FROM compilations WHERE id = $1")
            .bind(comp_id).execute(&state.db).await;
    }

    // 2. Expired jobs. Their graph elements go first, for the same reason: once
    //    the row is gone nothing can map an entity back to the job that made it.
    let expired_jobs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM jobs WHERE expires_at IS NOT NULL AND expires_at < NOW()"
    ).fetch_all(&state.db).await.unwrap_or_default();
    if !expired_jobs.is_empty() {
        let purged = crate::services::neo4j::purge_jobs(&state.neo, &expired_jobs).await;
        tracing::info!(
            "retention: {} expired jobs took {} nodes and {} relationships with them",
            expired_jobs.len(), purged.nodes_deleted, purged.rels_deleted
        );
    }
    let _ = sqlx::query(
        "DELETE FROM jobs WHERE expires_at IS NOT NULL AND expires_at < NOW()"
    ).execute(&state.db).await;

    if !expired.is_empty() {
        tracing::info!("retention: cleaned up {} expired compilations", expired.len());
    }

    // 3. Sweep whatever earlier versions left behind.
    sweep_orphaned_graph(state).await;
}

const BACKFILL_SOURCE_JOBS: &str = "2026_08_14_source_jobs_list";

/// Give every element written before the membership list existed a
/// `_source_jobs` of `[_source_job]`.
///
/// Queries carry a `coalesce(x._source_jobs, [x._source_job])` fallback, so the
/// graph is correct with or without this — the backfill is what lets deletion be
/// precise (a list can lose one contributor and keep the rest; a single value
/// cannot) and what lets the fallback eventually be dropped.
///
/// Batched by LIMIT rather than `CALL … IN TRANSACTIONS` so it stays interruptible
/// and driver-agnostic: a restart mid-backfill simply resumes, because the marker
/// is only written once nothing is left to convert.
async fn backfill_source_jobs(state: &AppState) {
    let done: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM neo4j_migrations WHERE name = $1"
    ).bind(BACKFILL_SOURCE_JOBS).fetch_optional(&state.db).await.ok().flatten();
    if done.is_some() {
        return;
    }

    let mut nodes = 0i64;
    let mut rels = 0i64;

    for (label, cypher, counter) in [
        ("nodes",
         "MATCH (n) WHERE n._source_job IS NOT NULL AND n._source_jobs IS NULL \
          WITH n LIMIT 5000 SET n._source_jobs = [n._source_job] RETURN count(*) AS c",
         &mut nodes),
        ("relationships",
         "MATCH ()-[r]->() WHERE r._source_job IS NOT NULL AND r._source_jobs IS NULL \
          WITH r LIMIT 5000 SET r._source_jobs = [r._source_job] RETURN count(*) AS c",
         &mut rels),
    ] {
        loop {
            let converted = match state.neo.execute(neo4rs::query(cypher)).await {
                Ok(mut s) => match s.next().await {
                    Ok(Some(row)) => row.get::<i64>("c").unwrap_or(0),
                    _ => 0,
                },
                Err(e) => {
                    // Leave the marker unwritten so the next boot retries.
                    tracing::warn!("backfill {label}: {e} — will retry on next start");
                    return;
                }
            };
            *counter += converted;
            if converted == 0 {
                break;
            }
        }
    }

    let _ = sqlx::query(
        "INSERT INTO neo4j_migrations (name, details) VALUES ($1, $2) ON CONFLICT DO NOTHING"
    )
    .bind(BACKFILL_SOURCE_JOBS)
    .bind(serde_json::json!({ "nodes": nodes, "relationships": rels }))
    .execute(&state.db)
    .await;

    if nodes + rels > 0 {
        tracing::info!("backfill: gave {nodes} nodes and {rels} relationships a _source_jobs list");
    }
}

/// Move every pre-existing CODE compilation that predates the
/// `Users/<name>/Code` default into that folder. Idempotent by construction:
/// the WHERE clause only ever matches rows still at `folder_id IS NULL`, so a
/// repeat boot after the first successful pass simply finds nothing to do —
/// no separate marker table needed.
async fn file_unfiled_code_compilations(state: &AppState) {
    let rows: Vec<(Uuid, Uuid)> = match sqlx::query_as(
        "SELECT id, user_id FROM compilations WHERE type::text = 'CODE' AND folder_id IS NULL"
    ).fetch_all(&state.db).await {
        Ok(rows) => rows,
        Err(e) => { tracing::warn!("file_unfiled_code_compilations: query failed: {e}"); return; }
    };
    if rows.is_empty() {
        return;
    }

    let mut filed = 0i64;
    for (id, user_id) in rows {
        let folder_id = match crate::routes::kg::default_code_folder(&state.db, user_id).await {
            Ok(fid) => fid,
            Err(e) => {
                tracing::warn!(%id, %user_id, "file_unfiled_code_compilations: default_code_folder failed: {e}");
                continue;
            }
        };
        match sqlx::query(
            "UPDATE compilations SET folder_id = $1, updated_at = NOW() WHERE id = $2"
        ).bind(folder_id).bind(id).execute(&state.db).await {
            Ok(_) => filed += 1,
            Err(e) => tracing::warn!(%id, "file_unfiled_code_compilations: update failed: {e}"),
        }
    }
    if filed > 0 {
        tracing::info!("file_unfiled_code_compilations: filed {filed} unfiled CODE compilation(s) under Users/<name>/Code");
    }
}

/// Delete graph elements whose owner in Postgres is gone.
///
/// Every delete path now cleans up after itself, but for most of this codebase's
/// life none of them did: the only `DETACH DELETE` matched a property no entity
/// ever carried, so deleted knowledge bases and expired jobs left their nodes in
/// Neo4j permanently. Those leftovers are not merely wasted disk — they still
/// answer an owner's unscoped queries, so they pollute search results too.
///
/// The test is conservative and cross-store: an element goes only when NO job in
/// its membership list still exists as a row in `jobs`. A brand-new extraction
/// whose compilation has not been created yet therefore stays (its job row is
/// there); only elements whose every source has been deleted qualify.
async fn sweep_orphaned_graph(state: &AppState) {
    // Job ids the graph still references (bounded by the number of extractions,
    // not by node count).
    let graph_jobs: Vec<String> = match state.neo.execute(neo4rs::query(
        "MATCH (n) WHERE n._source_jobs IS NOT NULL OR n._source_job IS NOT NULL \
         UNWIND coalesce(n._source_jobs, [n._source_job]) AS j \
         RETURN DISTINCT j AS j"
    )).await {
        Ok(mut s) => {
            let mut out = vec![];
            while let Ok(Some(row)) = s.next().await {
                if let Ok(j) = row.get::<String>("j") { out.push(j); }
            }
            out
        }
        Err(e) => {
            tracing::warn!("sweep: could not list graph jobs: {e}");
            return;
        }
    };
    if graph_jobs.is_empty() {
        return;
    }

    let parsed: Vec<Uuid> = graph_jobs.iter().filter_map(|j| j.parse::<Uuid>().ok()).collect();
    let live: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM jobs WHERE id = ANY($1)")
        .bind(&parsed)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
    let live: std::collections::HashSet<Uuid> = live.into_iter().collect();
    let dead: Vec<Uuid> = parsed.into_iter().filter(|j| !live.contains(j)).collect();

    if !dead.is_empty() {
        let purged = crate::services::neo4j::purge_jobs(&state.neo, &dead).await;
        tracing::info!(
            "sweep: {} jobs no longer exist in Postgres — removed {} nodes, {} relationships",
            dead.len(), purged.nodes_deleted, purged.rels_deleted
        );
    }

    // FUSE-merged entities + their container node, for compilations that are gone.
    let graph_comps: Vec<String> = match state.neo.execute(neo4rs::query(
        "MATCH (n) WHERE n._compilation IS NOT NULL OR n.compilation_id IS NOT NULL \
         RETURN DISTINCT coalesce(n._compilation, n.compilation_id) AS c"
    )).await {
        Ok(mut s) => {
            let mut out = vec![];
            while let Ok(Some(row)) = s.next().await {
                if let Ok(c) = row.get::<String>("c") { out.push(c); }
            }
            out
        }
        Err(_) => vec![],
    };
    let parsed_comps: Vec<Uuid> = graph_comps.iter().filter_map(|c| c.parse::<Uuid>().ok()).collect();
    if parsed_comps.is_empty() {
        return;
    }
    let live_comps: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM compilations WHERE id = ANY($1)")
        .bind(&parsed_comps)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
    let live_comps: std::collections::HashSet<Uuid> = live_comps.into_iter().collect();

    let mut merged_removed = 0i64;
    for cid in parsed_comps.iter().filter(|c| !live_comps.contains(c)) {
        merged_removed += crate::services::neo4j::purge_compilation(&state.neo, *cid).await.nodes_deleted;
    }
    if merged_removed > 0 {
        tracing::info!("sweep: removed {merged_removed} merged nodes of deleted compilations");
    }

    // Stale merged elements of compilations that still EXIST: a merged node or
    // edge whose `_source_jobs` no longer overlap the compilation's
    // `source_job_ids` (the job was removed from the compilation, or purged,
    // and no FUSE re-run has rewritten the compiled graph since). A FUSE
    // re-run clears and rewrites the whole compilation itself; this pass only
    // catches what sits there until that happens. Best-effort per compilation.
    let live_ids: Vec<Uuid> = parsed_comps.iter().copied().filter(|c| live_comps.contains(c)).collect();
    if live_ids.is_empty() {
        return;
    }
    let comp_jobs: Vec<(Uuid, Vec<Uuid>)> = sqlx::query_as(
        "SELECT id, COALESCE(source_job_ids, '{}'::uuid[]) FROM compilations WHERE id = ANY($1)"
    )
    .bind(&live_ids)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let mut stale = crate::services::neo4j::PurgeStats::default();
    let mut touched = 0usize;
    for (cid, jobs) in &comp_jobs {
        let s = crate::services::neo4j::sweep_stale_merged(&state.neo, *cid, jobs).await;
        if s.total() > 0 {
            touched += 1;
            tracing::info!(
                "sweep: compilation {cid} had {} merged nodes and {} merged relationships \
                 no longer backed by its source jobs",
                s.nodes_deleted, s.rels_deleted
            );
        }
        stale.nodes_deleted += s.nodes_deleted;
        stale.rels_deleted += s.rels_deleted;
    }
    if stale.total() > 0 {
        tracing::info!(
            "sweep: removed {} stale merged nodes and {} stale merged relationships across {touched} compilations",
            stale.nodes_deleted, stale.rels_deleted
        );
    }
}

// ── A4/A5/A7: Memory-governance cycle ─────────────────────────────────────────
//
// The dynamics layer over the HOT (dossier) + COLD (chunk) memory tiers. A7
// consolidates the A4 passes into ONE ordered cycle, run on a slow cadence
// (default 600s, env GCTRL_MEMORY_TICK_SECS) and also on demand via
// POST /api/memory/maintenance/run. Every run is idempotent, loudly logged, and
// recorded as a structured summary in `memory_cycle_runs`:
//
//   1. DECAY    heat *= 0.5^(tick / half_life_secs) on dossiers + chunks NOT
//               accessed within IDLE_SECS (1h) — a per-item half-life that every
//               use lengthens (services/hebb.rs: 7 d initial, ×1.5 per use, cap
//               180 d). Co-activation pairs decay the same way (30 d half-life)
//               and faded pairs are pruned. Recently-touched items are skipped
//               so a hot item isn't decayed the same tick it was used.
//   2. DEDUP    (A5) near-duplicate chunks (embedding cosine > τ 0.92) are merged
//               into one canonical chunk — union provenance, most-restrictive
//               clearance kept — and the duplicates soft-archived. Per-user only.
//               Delegated to KEX POST /dedup (it owns Qdrant + the chunk rows).
//   3. PROMOTE  (A4-refined) a non-dossiered entity whose surrounding chunk-heat
//               crosses PROMOTE_HEAT *AND* that exists as a real owned :Entity graph
//               node with degree ≥ PROMOTE_MIN_DEGREE → build a dossier via FUSE.
//               The degree gate stops noisy GLiNER mentions ("PS", "Self-driven")
//               from ever acquiring dossiers. Debounced (skip if dossier exists).
//   4. EVICT    dossiers/chunks whose heat < EVICT_FLOOR AND not `pinned` AND idle
//               → soft-archive (archived = true). Pinned items are NEVER evicted.
//               Nothing is hard-deleted; a later access revives it (archived→false).
//   5. REFRESH  count of promotions doubles as the dossier-refresh signal (new
//               dossiers are freshly built); reported in the run summary.
//
// Tunables: IDLE_SECS 3600, PROMOTE_HEAT 5.0, PROMOTE_MIN_DEGREE 2,
// PROMOTE_BUILD_CAP 3 (bounded LLM work), EVICT_FLOOR 0.5, DEDUP_TAU 0.92; the
// half-life / reinforcement constants live in services/hebb.rs.

const MEM_IDLE_SECS: i64 = 3600;          // only decay/evict items idle ≥ 1h

/// Cadence of the governance cycle (env GCTRL_MEMORY_TICK_SECS, default 600 s).
/// Also the elapsed time the half-life decay assumes per run.
pub(crate) fn memory_tick_secs() -> u64 {
    std::env::var("GCTRL_MEMORY_TICK_SECS")
        .ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(600)
}
/// When the SCHEDULED cycle may run the dedup sweep (A5). Dedup is a corpus sweep:
/// on Asgard one run meant 500-1200 merges = hundreds of `points/delete?wait=true`
/// against Qdrant for ~10 min, every hour, during office hours (06.11.2026, while
/// the VM was already under IO pressure every delete timed out). Since then the
/// scheduled cycle dedups ONCE per day, at the first tick at or after this UTC hour
/// (env GCTRL_DEDUP_HOUR, default 3 = night). "tick" restores the old every-cycle
/// behaviour; a manual run (POST /api/memory/maintenance/run) always dedups.
fn dedup_hour() -> Option<u32> {
    match std::env::var("GCTRL_DEDUP_HOUR").ok().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "tick" || v == "always" => None,
        Some(v) => Some(v.parse::<u32>().ok().filter(|h| *h < 24).unwrap_or(3)),
        None => Some(3),
    }
}

/// Day number (days since CE) of the last scheduled dedup; -2 = not initialised.
static LAST_DEDUP_DAY: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-2);

/// Pure decision: is a dedup due now? `last_day` is the day of the last scheduled run,
/// `None` on the first call after boot. Returns the decision and the day to remember.
/// On boot after the window has already passed today, today counts as done — otherwise
/// every restart in the afternoon would trigger a full sweep two minutes later.
pub(crate) fn dedup_due_at(
    trigger: &str,
    hour: Option<u32>,
    now: chrono::DateTime<chrono::Utc>,
    last_day: Option<i64>,
) -> (bool, Option<i64>) {
    use chrono::{Datelike, Timelike};
    if trigger == "manual" {
        return (true, last_day);
    }
    let Some(hour) = hour else { return (true, last_day) };
    let today = now.date_naive().num_days_from_ce() as i64;
    let in_window = now.hour() >= hour;
    match last_day {
        None => {
            if in_window { (false, Some(today)) } else { (false, Some(today - 1)) }
        }
        Some(d) if d >= today => (false, Some(d)),
        Some(_) => {
            if in_window { (true, Some(today)) } else { (false, last_day) }
        }
    }
}

fn dedup_due(trigger: &str) -> bool {
    use std::sync::atomic::Ordering;
    let last = LAST_DEDUP_DAY.load(Ordering::SeqCst);
    let (due, remember) = dedup_due_at(
        trigger,
        dedup_hour(),
        chrono::Utc::now(),
        if last == -2 { None } else { Some(last) },
    );
    if let Some(d) = remember {
        LAST_DEDUP_DAY.store(d, Ordering::SeqCst);
    }
    due
}

const MEM_PROMOTE_HEAT: f64 = 5.0;        // chunk-heat-around-entity threshold
// We SCAN up to this many hot candidate names per tick but only BUILD up to
// MEM_PROMOTE_BUILD_CAP of them — most candidates are noisy entity_mentions that
// aren't real owned graph nodes, so a wider scan is needed to reach the genuine
// high-degree entities worth a dossier.
const MEM_PROMOTE_SCAN: i64 = 25;
const MEM_PROMOTE_BUILD_CAP: usize = 3;   // bound the per-tick dossier builds (LLM)
const MEM_PROMOTE_MIN_DEGREE: i64 = 2;    // A4 refinement: real node must have degree ≥ this
const MEM_EVICT_FLOOR: f64 = 0.5;         // heat below this (and idle) → archive
// Eviction is a LONG-idle decision, decoupled from the decay tick. With decay
// alone (×0.95 per 600s tick once idle ≥ 1h) a dossier seeded at heat 5 fell
// below the floor after ~8h and a chunk used once (heat 1) after ~3.5h — so an
// office that stops at 17:00 found its whole HOT tier archived by 09:00, every
// `get_dossier` failed once and rebuilt via LLM, and every chunk that had ever
// grounded an answer vanished from lexical retrieval (archived = false filters).
// Heat still ranks; archiving now needs 7 idle days (dossier) / 30 (chunk).
const MEM_EVICT_IDLE_DOSSIER_SECS: i64 = 7 * 86_400;
const MEM_EVICT_IDLE_CHUNK_SECS: i64 = 30 * 86_400;
const MEM_DEDUP_TAU: f64 = 0.92;          // cosine threshold for near-dup chunks

/// Structured summary of one governance cycle — persisted to memory_cycle_runs and
/// returned by POST /api/memory/maintenance/run.
#[derive(Default, Clone, serde::Serialize)]
pub struct MemoryCycleSummary {
    pub decayed_dossiers: i64,
    pub decayed_chunks:   i64,
    pub deduped_chunks:   i64,
    pub promoted:         i64,
    pub evicted_dossiers: i64,
    pub evicted_chunks:   i64,
    /// Co-activation pairs decayed / pruned this run (Hebbian association layer).
    pub decayed_pairs:    i64,
    pub pruned_pairs:     i64,
    pub duration_ms:      i64,
    pub trigger:          String,
}

/// Run the full memory-governance cycle once (ordered: decay → dedup → promote →
/// evict → refresh), persist a run summary, and return it. `trigger` is
/// "scheduled" (600s tick) or "manual" (operator-pressed). Each step is
/// independently best-effort — a failure in one never aborts the cycle.
pub async fn run_memory_cycle(state: &AppState, trigger: &str) -> MemoryCycleSummary {
    let started = std::time::Instant::now();

    let tick_secs = memory_tick_secs() as f64;
    let decayed_d = decay_dossiers(state, tick_secs).await;
    let decayed_c = decay_chunks(state, tick_secs).await;
    let (decayed_p, pruned_p) =
        crate::services::hebb::decay_coactivation(&state.db, tick_secs, MEM_IDLE_SECS).await;
    // A5 — once per night on the scheduled cycle (dedup_due), always on a manual run.
    let deduped = if dedup_due(trigger) {
        dedup_chunks(state).await
    } else {
        tracing::debug!("memory-cycle [{trigger}]: dedup skipped (outside the nightly window)");
        0
    };
    let promoted  = promote_hot_entities(state).await;  // A4-refined (degree gate)
    // Lessons proven in several projects become team lessons (routes/lessons.rs).
    let promoted_lessons = crate::routes::lessons::promote_recurring_lessons(state).await;
    if promoted_lessons > 0 {
        tracing::info!("memory cycle: {promoted_lessons} lesson(s) promoted to team knowledge");
    }
    let evicted_d = evict_cold_dossiers(state).await;
    let evicted_c = evict_cold_chunks(state).await;

    let summary = MemoryCycleSummary {
        decayed_dossiers: decayed_d,
        decayed_chunks:   decayed_c,
        deduped_chunks:   deduped,
        promoted,
        evicted_dossiers: evicted_d,
        evicted_chunks:   evicted_c,
        decayed_pairs:    decayed_p,
        pruned_pairs:     pruned_p,
        duration_ms:      started.elapsed().as_millis() as i64,
        trigger:          trigger.to_string(),
    };

    if decayed_d + decayed_c + deduped + promoted + evicted_d + evicted_c + pruned_p > 0 {
        tracing::info!(
            "memory-cycle [{trigger}]: decayed {decayed_d} dossier(s)/{decayed_c} chunk(s)/{decayed_p} pair(s), \
             pruned {pruned_p} pair(s), deduped {deduped} chunk(s), promoted {promoted} entity→dossier, \
             evicted {evicted_d} dossier(s)/{evicted_c} chunk(s) in {}ms",
            summary.duration_ms
        );
    } else {
        tracing::debug!("memory-cycle [{trigger}]: nothing to do ({}ms)", summary.duration_ms);
    }

    persist_cycle_run(state, &summary).await;
    summary
}

/// Persist the cycle summary as a row in memory_cycle_runs, then prune to the last
/// 200 rows so the log can't grow unbounded. Best-effort.
async fn persist_cycle_run(state: &AppState, s: &MemoryCycleSummary) {
    let summary_json = serde_json::to_value(s).unwrap_or_else(|_| json!({}));
    let _ = sqlx::query(
        "INSERT INTO memory_cycle_runs \
            (finished_at, duration_ms, trigger, decayed_dossiers, decayed_chunks, \
             deduped_chunks, promoted, evicted_dossiers, evicted_chunks, summary) \
         VALUES (NOW(), $1, $2, $3, $4, $5, $6, $7, $8, $9)"
    )
    .bind(s.duration_ms)
    .bind(&s.trigger)
    .bind(s.decayed_dossiers)
    .bind(s.decayed_chunks)
    .bind(s.deduped_chunks)
    .bind(s.promoted)
    .bind(s.evicted_dossiers)
    .bind(s.evicted_chunks)
    .bind(&summary_json)
    .execute(&state.db)
    .await;

    let _ = sqlx::query(
        "DELETE FROM memory_cycle_runs WHERE id NOT IN \
            (SELECT id FROM memory_cycle_runs ORDER BY started_at DESC LIMIT 200)"
    ).execute(&state.db).await;
}

/// A5 — DEDUP: ask KEX to find near-duplicate chunks (cosine > τ) and merge each
/// cluster into one canonical chunk (union provenance, most-restrictive clearance,
/// duplicates soft-archived). KEX owns Qdrant + the chunk rows, so this is one HTTP
/// call (mirrors the FUSE /dossier/build promotion call). Returns merged count.
async fn dedup_chunks(state: &AppState) -> i64 {
    let url = format!("{}/dedup", state.cfg.kex_worker_url);
    let resp = reqwest::Client::new()
        .post(&url)
        .json(&json!({ "tau": MEM_DEDUP_TAU }))
        // Dedup is a corpus sweep — generous timeout, still bounded by KEX MAX_SCAN.
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => {
            let body: Value = r.json().await.unwrap_or(Value::Null);
            let merged = body.get("merged").and_then(|v| v.as_i64()).unwrap_or(0);
            if merged > 0 {
                let clusters = body.get("clusters").and_then(|v| v.as_i64()).unwrap_or(0);
                let scanned = body.get("scanned").and_then(|v| v.as_i64()).unwrap_or(0);
                tracing::info!(
                    "memory-cycle: DEDUP merged {merged} duplicate chunk(s) across {clusters} cluster(s) (scanned {scanned})"
                );
            }
            merged
        }
        Ok(r) => {
            tracing::warn!("memory-cycle: dedup KEX {}", r.status());
            0
        }
        Err(e) => {
            tracing::warn!("memory-cycle: dedup KEX unreachable: {e}");
            0
        }
    }
}

/// A4 refinement helper — does this (user, name) exist as a REAL owned graph entity
/// with degree ≥ MEM_PROMOTE_MIN_DEGREE? Noisy GLiNER mentions ("PS") have a hot
/// chunk-mention count but no high-degree node, so they fail this gate and are never
/// promoted. Matches by node `name` scoped to the user's owned subgraph (_owner).
async fn entity_has_degree(state: &AppState, user_id: Uuid, name: &str) -> bool {
    let cypher =
        "MATCH (n {name: $name}) WHERE n._owner = $uid \
         OPTIONAL MATCH (n)-[ro]->() \
         OPTIONAL MATCH ()-[ri]->(n) \
         WITH count(DISTINCT ro) AS outd, count(DISTINCT ri) AS ind \
         RETURN (outd + ind) AS degree ORDER BY degree DESC LIMIT 1";
    let mut stream = match state.neo
        .execute(
            neo4rs::query(cypher)
                .param("name", name)
                .param("uid", user_id.to_string().as_str()),
        )
        .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!("memory-cycle: degree check failed for '{name}': {e}");
            return false;
        }
    };
    match stream.next().await {
        Ok(Some(row)) => row.get::<i64>("degree").unwrap_or(0) >= MEM_PROMOTE_MIN_DEGREE,
        _ => false,
    }
}

/// Decay heat on dossiers idle ≥ MEM_IDLE_SECS by one tick of their own
/// half-life: heat *= 0.5^(tick / half_life_secs). Heat that falls under 0.01 is
/// snapped to 0 so a faded row stops counting as "decayed" every run. Returns
/// rows touched.
async fn decay_dossiers(state: &AppState, tick_secs: f64) -> i64 {
    sqlx::query(
        "UPDATE entity_dossiers \
            SET heat = CASE WHEN heat * power(0.5, $1::float8 / GREATEST(half_life_secs, 1)) < 0.01 \
                            THEN 0 ELSE heat * power(0.5, $1::float8 / GREATEST(half_life_secs, 1)) END \
          WHERE archived = false AND heat > 0 \
            AND (last_accessed IS NULL OR last_accessed < NOW() - ($2 || ' seconds')::interval)"
    )
    .bind(tick_secs)
    .bind(MEM_IDLE_SECS.to_string())
    .execute(&state.db)
    .await
    .map(|r| r.rows_affected() as i64)
    .unwrap_or(0)
}

/// Decay heat on chunks idle ≥ MEM_IDLE_SECS by one tick of their own half-life
/// (same rule as dossiers). Returns rows touched.
async fn decay_chunks(state: &AppState, tick_secs: f64) -> i64 {
    sqlx::query(
        "UPDATE text_chunks \
            SET heat = CASE WHEN heat * power(0.5, $1::float8 / GREATEST(half_life_secs, 1)) < 0.01 \
                            THEN 0 ELSE heat * power(0.5, $1::float8 / GREATEST(half_life_secs, 1)) END \
          WHERE archived = false AND heat > 0 \
            AND (last_accessed IS NULL OR last_accessed < NOW() - ($2 || ' seconds')::interval)"
    )
    .bind(tick_secs)
    .bind(MEM_IDLE_SECS.to_string())
    .execute(&state.db)
    .await
    .map(|r| r.rows_affected() as i64)
    .unwrap_or(0)
}

/// PROMOTE: find (user, entity) pairs whose surrounding chunk-heat crosses
/// MEM_PROMOTE_HEAT and that DON'T already have a (live) dossier, then build one
/// via FUSE. Aggregates heat over `text_chunks.entity_mentions[].name`. Bounded to
/// MEM_PROMOTE_MAX_PER_TICK builds per tick (LLM-bound). Idempotent: an existing
/// dossier (archived or not) for the same (user, name) is skipped via NOT EXISTS,
/// and the FUSE upsert itself is keyed by (user_id, entity_uri).
async fn promote_hot_entities(state: &AppState) -> i64 {
    // Top hot non-dossiered entities. lower(name) join makes the dossier check
    // case-insensitive (matches fetch_dossier_row's lower(entity_name) lookup).
    let rows: Vec<(Uuid, String, f64)> = sqlx::query_as(
        // SUM(real) returns `real` in Postgres — cast to float8 so it decodes into
        // the Rust f64 (a `real` SUM silently fails the (Uuid,String,f64) decode and
        // returns an empty set, which would silently disable promotion).
        "SELECT tc.user_id, em.name, SUM(tc.heat)::float8 AS hot \
           FROM text_chunks tc \
           CROSS JOIN LATERAL jsonb_array_elements(tc.entity_mentions) AS e(val) \
           CROSS JOIN LATERAL (SELECT e.val->>'name' AS name) AS em \
          WHERE tc.archived = false AND tc.heat > 0 AND em.name IS NOT NULL AND em.name <> '' \
            AND NOT EXISTS ( \
                SELECT 1 FROM entity_dossiers d \
                 WHERE d.user_id = tc.user_id \
                   AND lower(d.entity_name) = lower(em.name) \
            ) \
          GROUP BY tc.user_id, em.name \
         HAVING SUM(tc.heat) >= $1 \
          ORDER BY hot DESC \
          LIMIT $2"
    )
    .bind(MEM_PROMOTE_HEAT)
    .bind(MEM_PROMOTE_SCAN)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let mut built = 0i64;
    for (user_id, name, hot) in rows {
        // Stop once we've BUILT the per-tick cap (real builds are LLM-bound). We
        // keep scanning past skips above this point, but never build more.
        if built as usize >= MEM_PROMOTE_BUILD_CAP { break; }

        // A4 REFINEMENT — the noisy-promotion fix. Before spending an LLM dossier
        // build, require the candidate to be a REAL owned graph entity with degree
        // ≥ MEM_PROMOTE_MIN_DEGREE. Hot chunk-mention heat alone is not enough:
        // GLiNER emits noisy mentions ("PS", "Self-driven") that accumulate heat but
        // are not high-degree :Entity nodes. This gate filters them out cheaply
        // (one Cypher) BEFORE the FUSE call, so they never get dossiers.
        if !entity_has_degree(state, user_id, &name).await {
            tracing::debug!(
                "memory-cycle: promote skip '{name}' — no owned node with degree ≥ {MEM_PROMOTE_MIN_DEGREE}"
            );
            continue;
        }

        // With the DISTILL runtime (spec D8) like every other /dossier/build call:
        // a bare body made FUSE fall back to its env model on Ollama, loading a
        // second model on every promotion tick (Asgard, 2026-09-30).
        let url = format!("{}/dossier/build", state.cfg.fuse_url);
        let body = crate::routes::kg::dossier_build_body(
            state,
            user_id,
            json!({ "user_id": user_id.to_string(), "entity_name": name }),
        )
        .await;
        let resp = reqwest::Client::new()
            .post(&url)
            .json(&body)
            .timeout(std::time::Duration::from_secs(180))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => {
                tracing::info!(
                    "memory-maintenance: PROMOTED '{name}' (chunk-heat {hot:.1}) → dossier for user {user_id}"
                );
                // Seed the new dossier with a little heat so it isn't immediately
                // re-evicted before it gets accessed.
                let _ = sqlx::query(
                    "UPDATE entity_dossiers SET heat = GREATEST(heat, $1), last_accessed = NOW() \
                      WHERE user_id = $2 AND lower(entity_name) = lower($3)"
                )
                .bind(MEM_PROMOTE_HEAT)
                .bind(user_id)
                .bind(&name)
                .execute(&state.db)
                .await;
                built += 1;
            }
            Ok(r) if r.status().as_u16() == 404 => {
                tracing::debug!("memory-maintenance: promote skip '{name}' — FUSE found no such owned entity");
            }
            Ok(r) => tracing::warn!("memory-maintenance: promote '{name}' FUSE {}", r.status()),
            Err(e) => tracing::warn!("memory-maintenance: promote '{name}' FUSE unreachable: {e}"),
        }
    }
    built
}

/// EVICT cold, non-pinned dossiers (soft-archive). Pinned never evicted, and —
/// mirroring the chunk guard — neither is a dossier that was never read: what
/// never had the chance to be used cannot be "forgotten for disuse".
async fn evict_cold_dossiers(state: &AppState) -> i64 {
    sqlx::query(
        "UPDATE entity_dossiers \
            SET archived = true, archived_reason = 'evict', updated_at = NOW() \
          WHERE archived = false AND pinned = false AND heat < $1 \
            AND last_accessed IS NOT NULL \
            AND last_accessed < NOW() - ($2 || ' seconds')::interval"
    )
    .bind(MEM_EVICT_FLOOR)
    .bind(MEM_EVICT_IDLE_DOSSIER_SECS.to_string())
    .execute(&state.db)
    .await
    .map(|r| r.rows_affected() as i64)
    .unwrap_or(0)
}

/// EVICT cold chunks (soft-archive). text_chunks have no pin concept. CRUCIAL
/// guard: only chunks that were ACCESSED at least once (last_accessed IS NOT NULL)
/// and then cooled are evicted — a never-yet-retrieved chunk (the bulk of a fresh
/// KB, heat 0 / last_accessed NULL) stays LIVE so retrieval is never starved. A
/// later retrieval bump revives an evicted chunk (archived→false).
async fn evict_cold_chunks(state: &AppState) -> i64 {
    sqlx::query(
        "UPDATE text_chunks \
            SET archived = true, archived_reason = 'evict' \
          WHERE archived = false AND heat < $1 \
            AND last_accessed IS NOT NULL \
            AND last_accessed < NOW() - ($2 || ' seconds')::interval"
    )
    .bind(MEM_EVICT_FLOOR)
    .bind(MEM_EVICT_IDLE_CHUNK_SECS.to_string())
    .execute(&state.db)
    .await
    .map(|r| r.rows_affected() as i64)
    .unwrap_or(0)
}
