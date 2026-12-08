//! Large-file ingestion: `POST /api/kex/upload-stream`.
//!
//! The JSON (`ingest_file`) and multipart (`/api/kex/upload`) routes hold the whole
//! file in memory several times over and then push it base64-encoded through the
//! Redis job queue. That is fine up to their 25 MB limit and wrong above it: one
//! 170 MB workbook is ~227 MB inside a queue entry, on a Redis that is sized for
//! job descriptions.
//!
//! This route takes the file as the raw request body instead and never holds more
//! than one network chunk of it:
//!
//!   1. the body is streamed to a spool file on disk while its SHA-256 is computed,
//!   2. the job is created exactly as for any other upload (`submit_upload_body`),
//!      but the queue entry carries only a reference plus a one-time token,
//!   3. the KEX worker fetches the bytes over the internal hop
//!      (`GET /api/internal/kex-upload/:job_id`), deletes the spool file and
//!      extracts.
//!
//! No shared volume is involved, so an existing install gets this with the image
//! update alone. The spool lives under `UPLOAD_DIR` (default `/tmp/gctrl-uploads`);
//! mount a volume there to let queued files survive a container re-creation.
//!
//! Limits (environment, both in megabytes):
//!   - `KEX_MAX_UPLOAD_MB`  one file, default 512. The worker reads a file into
//!     memory once to parse it, so this is bounded by the worker's memory limit.
//!   - `KEX_SPOOL_MAX_MB`   all spooled files together, default 8192.

use axum::{
    body::{Body, Bytes},
    extract::{Extension, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::{error::AppError, middleware::auth::JwtClaims, models::AppState};

const MB: u64 = 1024 * 1024;

fn env_mb(key: &str, default_mb: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default_mb)
        .saturating_mul(MB)
}

/// Largest single file the stream route accepts.
pub(crate) fn max_upload_bytes() -> u64 {
    env_mb("KEX_MAX_UPLOAD_MB", 512)
}

/// Ceiling for all spooled files together (queued large uploads waiting for a worker).
fn spool_cap_bytes() -> u64 {
    env_mb("KEX_SPOOL_MAX_MB", 8192)
}

fn spool_dir(cfg: &crate::config::Config) -> PathBuf {
    PathBuf::from(&cfg.upload_dir).join("kex-spool")
}

/// A fetch token: 64 lowercase hex characters (two v4 UUIDs, 244 random bits).
fn new_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn is_token(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// File name of a spooled upload. Built only from a parsed UUID and a validated
/// token, so no caller-supplied text ever becomes part of a path.
fn spool_file_name(job_id: Uuid, token: &str) -> Option<String> {
    is_token(token).then(|| format!("{job_id}.{token}"))
}

/// Bytes reserved by uploads that are still arriving. The spool cap is checked
/// against finished files plus this figure, so uploads that start at the same
/// moment cannot all pass the check and overshoot the cap together.
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

/// Reserve room for one upload, or `None` when the spool cannot take it.
fn reserve_spool(finished: u64, want: u64, cap: u64) -> Option<u64> {
    let before = IN_FLIGHT.fetch_add(want, Ordering::SeqCst);
    if finished.saturating_add(before).saturating_add(want) > cap {
        IN_FLIGHT.fetch_sub(want, Ordering::SeqCst);
        return None;
    }
    Some(want)
}

/// Removes the spool file when dropped, unless the upload was handed to a job,
/// and gives the reserved room back. Dropping also covers a client that
/// disconnects mid-upload: axum drops the handler future and with it this guard.
struct SpoolGuard {
    path: PathBuf,
    keep: bool,
    reserved: u64,
}

impl Drop for SpoolGuard {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(self.reserved, Ordering::SeqCst);
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn reject(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// Bytes held by finished spool files. Files still arriving (`.part`) are
/// covered by their reservation in `IN_FLIGHT`.
async fn spool_usage(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            if entry.file_name().to_string_lossy().ends_with(".part") {
                continue;
            }
            if let Ok(meta) = entry.metadata().await {
                if meta.is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

#[derive(Deserialize)]
struct StreamUploadQuery {
    #[serde(rename = "fileName")]
    file_name: String,
    #[serde(rename = "compilationId")]
    compilation_id: Option<Uuid>,
    #[serde(rename = "ontologyId")]
    ontology_id: Option<Uuid>,
    #[serde(rename = "classificationLevelId")]
    classification_level_id: Option<Uuid>,
    /// Where the file came from (path, URL); see `submit_upload_body`.
    #[serde(rename = "sourceRef")]
    source_ref: Option<String>,
    /// "true" / "1": extract again although the content is unchanged.
    force: Option<String>,
}

/// POST /api/kex/upload-stream?fileName=…[&compilationId=…&ontologyId=…
/// &classificationLevelId=…&sourceRef=…&force=true]
///
/// Body: the raw file bytes (any content type). Answers like `/api/kex/upload`
/// (`{jobId, status}`), plus `sizeBytes`.
async fn upload_stream(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<AppState>>,
    Query(q): Query<StreamUploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match receive_and_submit(&state, &claims, q, &headers, body).await {
        Ok(v) => Json(v).into_response(),
        Err(resp) => resp,
    }
}

async fn receive_and_submit(
    state: &Arc<AppState>,
    claims: &JwtClaims,
    q: StreamUploadQuery,
    headers: &HeaderMap,
    body: Body,
) -> std::result::Result<Value, Response> {
    let file_name = q.file_name.trim().to_string();
    if file_name.is_empty() {
        return Err(reject(StatusCode::BAD_REQUEST, "fileName is required"));
    }
    if file_name.len() > 512 {
        return Err(reject(StatusCode::BAD_REQUEST, "fileName is too long (max 512 bytes)"));
    }

    // Every permission check runs BEFORE the first body byte is read: a caller
    // that may not write here must not get to fill the disk first.
    crate::routes::kex::enforce_classification_ceiling(&state.db, claims, q.classification_level_id)
        .await
        .map_err(AppError::into_response)?;
    if let Some(cid) = q.compilation_id {
        crate::routes::kg::enforce_kb_write_scope(&state.db, claims, cid)
            .await
            .map_err(AppError::into_response)?;
        crate::routes::kg::enforce_code_capability(&state.db, claims, cid)
            .await
            .map_err(AppError::into_response)?;
    } else if matches!(
        crate::routes::kg::api_key_write_scope(&state.db, claims).await,
        Some(ref scope) if scope.len() != 1
    ) {
        // A scoped key without exactly one writable knowledge base has no default
        // target: the job would be extracted and then left unlinked. For a large
        // file that is hundreds of megabytes and hours of extraction for nothing.
        return Err(reject(
            StatusCode::BAD_REQUEST,
            "compilationId is required - this access token has no single writable knowledge base to default to",
        ));
    }

    let max = max_upload_bytes();
    let too_large = || {
        reject(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("file too large - this instance accepts up to {} MB per file (KEX_MAX_UPLOAD_MB)", max / MB),
        )
    };
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max) {
        return Err(too_large());
    }

    let dir = spool_dir(&state.cfg);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        tracing::error!("kex upload spool {} unavailable: {e}", dir.display());
        reject(StatusCode::INTERNAL_SERVER_ERROR, "upload spool unavailable")
    })?;
    let cap = spool_cap_bytes();
    let used = spool_usage(&dir).await;
    let spool_full = || {
        reject(
            StatusCode::INSUFFICIENT_STORAGE,
            "upload spool is full - large files already queued are waiting for extraction; try again later",
        )
    };
    // Without a declared length the upload may grow to the per-file limit.
    let Some(reserved) = reserve_spool(used, declared.unwrap_or(max), cap) else {
        return Err(spool_full());
    };

    let job_id = Uuid::new_v4();
    let token = new_token();
    let final_name = spool_file_name(job_id, &token).expect("fresh token is valid");
    let mut guard = SpoolGuard { path: dir.join(format!("{final_name}.part")), keep: false, reserved };

    let io_err = |e: std::io::Error| {
        tracing::error!("kex upload spool write failed: {e}");
        reject(StatusCode::INTERNAL_SERVER_ERROR, "could not store the upload")
    };
    let mut file = tokio::fs::File::create(&guard.path).await.map_err(io_err)?;
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk: Bytes = chunk.map_err(|e| {
            reject(StatusCode::BAD_REQUEST, format!("upload interrupted: {e}"))
        })?;
        size = size.saturating_add(chunk.len() as u64);
        if size > max {
            return Err(too_large());
        }
        // A body longer than its declared length never arrives (hyper cuts it at
        // Content-Length), so the reservation always covers what is written.
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(io_err)?;
    }
    file.flush().await.map_err(io_err)?;
    drop(file);
    if size == 0 {
        return Err(reject(StatusCode::BAD_REQUEST, "empty body - send the file bytes as the request body"));
    }

    let final_path = dir.join(&final_name);
    tokio::fs::rename(&guard.path, &final_path).await.map_err(io_err)?;
    guard.path = final_path;

    let content_hash = hex::encode(hasher.finalize());
    let source_ref = q.source_ref.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let force = q.force.as_deref().is_some_and(crate::routes::kex::is_truthy);
    let submitted = crate::routes::kex::submit_upload_body(
        state,
        claims,
        crate::routes::kex::UploadBody::Spooled {
            job_id,
            content_hash: &content_hash,
            size_bytes: size,
            token: &token,
        },
        &file_name,
        q.ontology_id,
        q.classification_level_id,
        q.compilation_id,
        source_ref,
        force,
    )
    .await
    .map_err(AppError::into_response)?;

    // A reused extraction needs no file; only a new job keeps its spool entry.
    guard.keep = !submitted.reused;
    if !submitted.reused {
        tracing::info!("kex: spooled upload {job_id} ({size} bytes) queued by reference");
    }
    let mut out = submitted.response();
    out["sizeBytes"] = json!(size);
    Ok(out)
}

/// The spooled file a worker may fetch: the job id and the token from the queue
/// entry must both match. Anything else is a plain 404.
fn authorised_spool_path(state: &AppState, job_id: Uuid, headers: &HeaderMap) -> Option<PathBuf> {
    let token = headers.get("x-upload-token")?.to_str().ok()?.trim();
    Some(spool_dir(&state.cfg).join(spool_file_name(job_id, token)?))
}

/// GET /api/internal/kex-upload/:job_id (header `X-Upload-Token`): the bytes of a
/// spooled upload, streamed. Worker-to-api hop; the token is the credential.
async fn fetch_spooled(
    State(state): State<Arc<AppState>>,
    Path(job_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let Some(path) = authorised_spool_path(&state, job_id, &headers) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let len = file.metadata().await.map(|m| m.len()).ok();
    let stream = futures::stream::unfold(Some(file), |state| async move {
        let mut file = state?;
        let mut buf = vec![0u8; 256 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), Some(file)))
            }
            // Yield the error once, then end the stream.
            Err(e) => Some((Err(e), None)),
        }
    });
    let mut resp = Response::new(Body::from_stream(stream));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    if let Some(len) = len {
        resp.headers_mut().insert(header::CONTENT_LENGTH, header::HeaderValue::from(len));
    }
    resp
}

/// DELETE /api/internal/kex-upload/:job_id (header `X-Upload-Token`): the worker
/// has the bytes, the spool entry can go.
async fn delete_spooled(
    State(state): State<Arc<AppState>>,
    Path(job_id): Path<Uuid>,
    headers: HeaderMap,
) -> StatusCode {
    let Some(path) = authorised_spool_path(&state, job_id, &headers) else {
        return StatusCode::NOT_FOUND;
    };
    match tokio::fs::remove_file(&path).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::NOT_FOUND,
    }
}

/// The user-facing route. Registered with its FULL path and merged in `main.rs`
/// outside the global 40 MB body limit (and behind `require_auth` there).
pub fn upload_router() -> Router<Arc<AppState>> {
    Router::new().route("/api/kex/upload-stream", post(upload_stream))
}

/// The worker-facing routes. No user session: the per-upload token authorises.
pub fn internal_router() -> Router<Arc<AppState>> {
    Router::new().route("/api/internal/kex-upload/:job_id", get(fetch_spooled).delete(delete_spooled))
}

/// Whether a spool file may be removed, from its job's status and its age.
///
/// - a partial file (`.part`) no upload has touched for two hours is debris,
/// - no job row: the upload never became a job (ten minutes of grace cover the
///   moment between the rename and the insert),
/// - `completed`: the worker is done with it,
/// - `pending` / `processing`: still needed, however long the queue is; two weeks
///   is the backstop for a job that was lost,
/// - anything else (`failed`, `cancelled`): kept three days. The stall watchdog
///   marks a job failed while it may still sit in the queue behind a long batch,
///   and the worker then needs the file after all.
pub(crate) fn spool_file_expired(job_status: Option<&str>, age: Duration, partial: bool) -> bool {
    const HOUR: u64 = 3600;
    if partial {
        return age > Duration::from_secs(2 * HOUR);
    }
    match job_status {
        None => age > Duration::from_secs(600),
        Some("completed") => true,
        Some("pending") | Some("processing") => age > Duration::from_secs(14 * 24 * HOUR),
        Some(_) => age > Duration::from_secs(72 * HOUR),
    }
}

/// Remove spool files nobody needs any more (see `spool_file_expired`). The worker
/// deletes a file right after fetching it; this catches everything else: cancelled
/// and failed jobs, aborted uploads, a worker that died.
pub async fn sweep_spool(state: &AppState) {
    let dir = spool_dir(&state.cfg);
    let Ok(mut rd) = tokio::fs::read_dir(&dir).await else { return };
    let mut removed = 0u32;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let Ok(meta) = entry.metadata().await else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let age = meta.modified().ok().and_then(|m| m.elapsed().ok()).unwrap_or_default();
        let partial = name.ends_with(".part");
        let status: Option<String> = match name.split('.').next().and_then(|s| s.parse::<Uuid>().ok()) {
            Some(job_id) => {
                match sqlx::query_scalar::<_, String>("SELECT status FROM jobs WHERE id = $1")
                    .bind(job_id)
                    .fetch_optional(&state.db)
                    .await
                {
                    Ok(s) => s,
                    // Database unreachable: decide nothing this round.
                    Err(_) => continue,
                }
            }
            None => None,
        };
        if spool_file_expired(status.as_deref(), age, partial)
            && tokio::fs::remove_file(entry.path()).await.is_ok()
        {
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!("kex upload spool: removed {removed} file(s) no job needs any more");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3600;

    #[test]
    fn a_token_is_64_lowercase_hex_and_nothing_else() {
        let t = new_token();
        assert!(is_token(&t), "{t}");
        assert_ne!(t, new_token());
        assert!(!is_token(""));
        assert!(!is_token(&t[..63]));
        assert!(!is_token(&t.to_uppercase().replace(|c: char| c.is_ascii_digit(), "A")));
        // Nothing that could step out of the spool directory.
        assert!(!is_token(&format!("{}/../{}", &t[..30], &t[..30])));
    }

    #[test]
    fn a_spool_name_is_only_ever_uuid_dot_token() {
        let id = Uuid::new_v4();
        let t = new_token();
        assert_eq!(spool_file_name(id, &t).unwrap(), format!("{id}.{t}"));
        assert!(spool_file_name(id, "../../etc/passwd").is_none());
        assert!(spool_file_name(id, "").is_none());
    }

    #[test]
    fn uploads_arriving_together_cannot_overshoot_the_spool_cap() {
        // The only test that touches IN_FLIGHT, so the absolute figures hold.
        let cap = 1000;
        let a = reserve_spool(300, 400, cap).expect("300 finished + 400 fits");
        // A second upload that starts before the first has written a byte sees its reservation.
        assert!(reserve_spool(300, 400, cap).is_none(), "300 + 400 + 400 is over the cap");
        // A refused upload leaves nothing reserved.
        assert_eq!(IN_FLIGHT.load(Ordering::SeqCst), 400);
        let b = reserve_spool(300, 300, cap).expect("exactly at the cap");
        // Dropping the guards (finished, failed or client gone) gives the room back.
        drop(SpoolGuard { path: PathBuf::from("does-not-exist-a.part"), keep: true, reserved: a });
        drop(SpoolGuard { path: PathBuf::from("does-not-exist-b.part"), keep: false, reserved: b });
        assert_eq!(IN_FLIGHT.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn queued_files_stay_and_finished_ones_go() {
        let d = Duration::from_secs;
        // Still needed, however long the queue is.
        assert!(!spool_file_expired(Some("pending"), d(48 * H), false));
        assert!(!spool_file_expired(Some("processing"), d(48 * H), false));
        assert!(spool_file_expired(Some("pending"), d(15 * 24 * H), false));
        // Done.
        assert!(spool_file_expired(Some("completed"), d(1), false));
        // Failed by the stall watchdog while still queued: kept for the worker.
        assert!(!spool_file_expired(Some("failed"), d(24 * H), false));
        assert!(spool_file_expired(Some("failed"), d(73 * H), false));
        // Never became a job.
        assert!(!spool_file_expired(None, d(60), false));
        assert!(spool_file_expired(None, d(601), false));
        // An upload in flight keeps touching its partial file.
        assert!(!spool_file_expired(None, d(H), true));
        assert!(spool_file_expired(Some("pending"), d(3 * H), true));
    }

    #[test]
    fn limits_come_from_the_environment_in_megabytes() {
        assert_eq!(env_mb("KEX_TEST_UNSET_LIMIT", 512), 512 * MB);
        std::env::set_var("KEX_TEST_LIMIT_A", "64");
        assert_eq!(env_mb("KEX_TEST_LIMIT_A", 512), 64 * MB);
        // Zero or garbage would switch the route off or open it wide: use the default.
        std::env::set_var("KEX_TEST_LIMIT_B", "0");
        assert_eq!(env_mb("KEX_TEST_LIMIT_B", 512), 512 * MB);
        std::env::set_var("KEX_TEST_LIMIT_C", "viel");
        assert_eq!(env_mb("KEX_TEST_LIMIT_C", 512), 512 * MB);
    }
}
