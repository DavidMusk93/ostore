//! Deduplication & CAS management routes:
//! - `GET  /api/dedup/stats`         — inspect CAS objects, shared references, and bytes reclaimed.
//! - `POST /api/dedup/scan`          — retroactively deduplicate pre-existing files under `OSTORE_ROOT`.
//! - `POST /api/dedup/gc`            — remove unreferenced CAS entries (`nlink <= 1`) and orphaned chunks/manifests.
//! - `HEAD /api/cas/{sha256}`        — check whether a whole-file CAS blob exists (P3).
//! - `PUT  /api/cas/chunks/{sha256}` — upload a verified content-addressed chunk (P4).
//! - `HEAD /api/cas/chunks/{sha256}` — check whether a chunk exists (P4).
//! - `POST /api/cas/chunks/exists`   — batch-check chunk digests in 1 RTT (P4).

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::chunks::normalize_sha256;
use crate::error::ApiError;

pub async fn stats(State(st): State<AppState>) -> Json<Value> {
    let s = st.dedup.stats().await;
    Json(json!(s))
}

pub async fn scan(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let report = st
        .dedup
        .scan_and_dedup(&st.checksum_cache)
        .await
        .map_err(|msg| ApiError::conflict("SCAN_IN_PROGRESS", msg))?;
    tracing::info!(
        scanned = report.scanned_files,
        anchored = report.anchored_new,
        deduplicated = report.deduplicated,
        bytes_saved = report.bytes_saved,
        errors = report.errors,
        "retroactive dedup scan completed"
    );
    Ok(Json(json!(report)))
}

#[derive(Deserialize, Default)]
pub struct GcQuery {
    /// Grace period in seconds before unreferenced chunks are swept (default 3600; 0 for immediate).
    pub chunk_grace_sec: Option<u64>,
}

pub async fn gc(State(st): State<AppState>, Query(q): Query<GcQuery>) -> Json<Value> {
    let report = st.dedup.gc().await;
    let chunk_report = st
        .chunks
        .gc_chunks(&st.dedup, q.chunk_grace_sec.unwrap_or(3600))
        .await;
    tracing::info!(
        removed = report.removed,
        bytes_freed = report.bytes_freed,
        manifests_removed = chunk_report.manifests_removed,
        chunks_removed = chunk_report.chunks_removed,
        chunk_bytes_freed = chunk_report.chunk_bytes_freed,
        "dedup CAS garbage collection completed"
    );
    Json(json!({
        "removed": report.removed,
        "bytes_freed": report.bytes_freed,
        "manifests_removed": chunk_report.manifests_removed,
        "chunks_removed": chunk_report.chunks_removed,
        "chunk_bytes_freed": chunk_report.chunk_bytes_freed,
    }))
}

/// `HEAD /api/cas/{sha256}` — check whether a whole-file CAS blob is present.
pub async fn head_cas(
    State(st): State<AppState>,
    Path(sha256): Path<String>,
) -> Result<Response, ApiError> {
    let Some(norm) = normalize_sha256(&sha256) else {
        return Err(ApiError::bad_request("INVALID_SHA256", "sha256 must be 64 hex characters"));
    };
    let Some((size, nlink)) = st.dedup.stat_cas(&norm).await else {
        return Err(ApiError::not_found(format!("cas/{norm}")));
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header("X-Checksum-Sha256", HeaderValue::from_str(&norm).unwrap())
        .header("X-Cas-Nlink", nlink.to_string())
        .body(Body::empty())
        .map_err(ApiError::internal)
}

/// `PUT /api/cas/chunks/{sha256}` — upload a verified content-addressed chunk.
pub async fn put_chunk(
    State(st): State<AppState>,
    Path(sha256): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let Some(norm) = normalize_sha256(&sha256) else {
        return Err(ApiError::bad_request("INVALID_SHA256", "sha256 must be 64 hex characters"));
    };
    let (size, existed) = st.chunks.put_chunk(&norm, &body).await?;
    Ok(Json(json!({
        "sha256": norm,
        "size": size,
        "existed": existed
    })))
}

/// `HEAD /api/cas/chunks/{sha256}` — probe a content-addressed chunk.
pub async fn head_chunk(
    State(st): State<AppState>,
    Path(sha256): Path<String>,
) -> Result<Response, ApiError> {
    let Some(norm) = normalize_sha256(&sha256) else {
        return Err(ApiError::bad_request("INVALID_SHA256", "sha256 must be 64 hex characters"));
    };
    let Some(size) = st.chunks.head_chunk(&norm).await else {
        return Err(ApiError::not_found(format!("cas/chunks/{norm}")));
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header("X-Checksum-Sha256", HeaderValue::from_str(&norm).unwrap())
        .body(Body::empty())
        .map_err(ApiError::internal)
}

#[derive(Deserialize)]
pub struct ChunksExistsReq {
    pub digests: Vec<String>,
}

/// `POST /api/cas/chunks/exists` — batch-check which chunk digests exist.
pub async fn chunks_exists(
    State(st): State<AppState>,
    Json(req): Json<ChunksExistsReq>,
) -> Result<Response, ApiError> {
    let (present, missing) = st.chunks.check_exists(&req.digests).await?;
    Ok(Json(json!({
        "present": present,
        "missing": missing
    }))
    .into_response())
}
