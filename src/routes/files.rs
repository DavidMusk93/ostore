//! Object mutation/transfer routes: PUT/GET/DELETE /api/files/{*path},
//! multipart upload, mkdir, move.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use md5::Md5;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::error::ApiError;
use crate::events;
use crate::metrics::GaugeGuard;
use crate::paths;
use crate::range;

fn truthy(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1") | Some("true") | Some("yes"))
}

fn hv(s: String) -> HeaderValue {
    HeaderValue::from_str(&s).unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

fn io_err(e: std::io::Error, not_found: &str) -> ApiError {
    match e.kind() {
        ErrorKind::NotFound => ApiError::not_found(not_found),
        _ => ApiError::internal(e),
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Parse an optional `Content-Length` header into `Option<u64>`, rejecting malformed values.
pub(crate) fn parse_content_length(headers: &HeaderMap) -> Result<Option<u64>, ApiError> {
    let Some(val) = headers.get(header::CONTENT_LENGTH) else {
        return Ok(None);
    };
    let s = val
        .to_str()
        .map_err(|_| ApiError::bad_request("INVALID_CONTENT_LENGTH", "non-ASCII Content-Length"))?
        .trim();
    if s.is_empty() {
        return Ok(None);
    }
    let n = s
        .parse::<u64>()
        .map_err(|_| ApiError::bad_request("INVALID_CONTENT_LENGTH", format!("invalid Content-Length: {s}")))?;
    Ok(Some(n))
}

/// Parse an optional `X-Content-Sha256` header into lowercase 64-char hex.
pub(crate) fn parse_expected_sha256(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(val) = headers.get("x-content-sha256") else {
        return Ok(None);
    };
    let s = val
        .to_str()
        .map_err(|_| ApiError::bad_request("INVALID_SHA256", "non-ASCII X-Content-Sha256"))?
        .trim()
        .to_ascii_lowercase();
    if s.is_empty() {
        return Ok(None);
    }
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("INVALID_SHA256", "X-Content-Sha256 must be 64 hex characters"));
    }
    Ok(Some(s))
}

/// Write a byte stream to `abs` atomically via a unique sibling temp file
/// (`<path>.ostore-tmp-<pid>-<seq>`, so concurrent uploads to one path never
/// share a temp file), fsync'd before the rename so a committed object
/// survives a crash. When `expected_len` or `expected_sha256` is provided,
/// verifies before committing so interrupted/truncated uploads NEVER commit a
/// 0-byte or partial object. Returns `(size, md5_hex, sha256_hex)`.
pub(crate) async fn stream_to_disk<S, E>(
    st: &AppState,
    abs: &std::path::Path,
    mut stream: S,
    expected_len: Option<u64>,
    expected_sha256: Option<&str>,
) -> Result<(u64, String, String), ApiError>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!("{}{}{}-{seq}", abs.display(), crate::TMP_MARKER, std::process::id()));
    let _inflight = GaugeGuard::new(&st.metrics.uploads_in_flight);
    let written: Result<(u64, String, String), ApiError> = async {
        let file = tokio::fs::File::create(&tmp).await.map_err(ApiError::internal)?;
        let mut file = BufWriter::with_capacity(1 << 20, file);
        let mut md5_hasher = Md5::new();
        let mut sha_hasher = Sha256::new();
        let mut size: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ApiError::bad_request("BODY_ERROR", e.to_string()))?;
            file.write_all(&chunk).await.map_err(ApiError::internal)?;
            md5_hasher.update(&chunk);
            sha_hasher.update(&chunk);
            size += chunk.len() as u64;
            st.metrics.upload_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        if let Some(want) = expected_len {
            if size != want {
                return Err(ApiError::bad_request(
                    "INCOMPLETE_BODY",
                    format!("received {size} bytes, expected Content-Length {want}"),
                ));
            }
        }
        let md5_hex = hex::encode(md5_hasher.finalize());
        let sha_hex = hex::encode(sha_hasher.finalize());
        if let Some(want_sha) = expected_sha256 {
            if sha_hex != want_sha {
                return Err(ApiError::bad_request(
                    "CHECKSUM_MISMATCH",
                    format!("sha256 mismatch: expected {want_sha}, got {sha_hex}"),
                ));
            }
        }
        file.flush().await.map_err(ApiError::internal)?;
        file.get_ref().sync_all().await.map_err(ApiError::internal)?;
        Ok((size, md5_hex, sha_hex))
    }
    .await;
    match written {
        Ok(ok) => {
            if let Err(e) = st.dedup.commit_temp(&tmp, abs, ok.0, &ok.2).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(ApiError::internal(e));
            }
            st.metrics.objects_written.fetch_add(1, Ordering::Relaxed);
            Ok(ok)
        }
        Err(e) => {
            st.metrics.upload_failures.fetch_add(1, Ordering::Relaxed);
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(e)
        }
    }
}

/// Strong validator from size + mtime (no content hashing on the hot path).
/// Matches the S3 surface's `strong_etag` and enables RFC 9110 `If-Range`.
fn etag_of(meta: &std::fs::Metadata) -> (String, u128) {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (format!("\"{:x}-{:x}\"", meta.len(), mtime), mtime)
}

/// Result of [`write_object`]: `(size, md5_hex, sha256_hex, existed_before)`.
pub(crate) type WriteOutcome = (u64, String, String, bool);

/// Commit one object at an exact path with full `PUT` semantics, shared by
/// `PUT /api/files/{*path}` and `POST /api/batch` so both produce identical
/// side effects: refuse a directory target (409 `IS_A_DIR`), create parents,
/// write atomically via [`stream_to_disk`] (temp file + fsync + rename, upload
/// metrics), refresh `checksum_cache`, invalidate dir-size/topology caches,
/// publish `object.created` / `object.updated`, and start cluster replication.
/// `abs`/`rel` must come from [`paths::resolve_nonroot`].
pub(crate) async fn write_object<S, E>(st: &AppState, abs: &std::path::Path, rel: &str, stream: S) -> Result<WriteOutcome, ApiError>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    write_object_checked(st, abs, rel, stream, None, None).await
}

pub(crate) async fn write_object_checked<S, E>(
    st: &AppState,
    abs: &std::path::Path,
    rel: &str,
    stream: S,
    expected_len: Option<u64>,
    expected_sha256: Option<&str>,
) -> Result<WriteOutcome, ApiError>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    if tokio::fs::metadata(abs).await.map(|m| m.is_dir()).unwrap_or(false) {
        return Err(ApiError::conflict("IS_A_DIR", format!("{rel} is a directory")));
    }
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
    }
    let existed = tokio::fs::metadata(abs).await.is_ok();
    let (size, md5, sha256) = stream_to_disk(st, abs, stream, expected_len, expected_sha256).await?;
    if let Ok(m) = tokio::fs::metadata(abs).await {
        let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
        st.checksum_cache.insert_both(abs, size, mtime, md5.clone(), sha256.clone()).await;
    } else {
        st.checksum_cache.invalidate(abs).await;
    }
    st.invalidate_caches(abs).await;
    let kind = if existed { events::UPDATED } else { events::CREATED };
    st.publish(kind, rel, false, Some(size), None);
    if let Some(cluster) = &st.cluster {
        cluster.clone().replicate_put_bg(rel.to_string(), abs.to_path_buf());
    }
    tracing::info!(kind, path = %rel, size, "object written");
    Ok((size, md5, sha256, existed))
}

/// Helper: parse truthy header value (`1`, `true`, `yes`).
fn header_truthy(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Helper: parse optional `X-Link-Sha256` header into lowercase 64-char hex.
fn parse_link_sha256(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(val) = headers.get("x-link-sha256") else {
        return Ok(None);
    };
    let s = val
        .to_str()
        .map_err(|_| ApiError::bad_request("INVALID_SHA256", "non-ASCII X-Link-Sha256"))?
        .trim()
        .to_ascii_lowercase();
    if s.is_empty() {
        return Ok(None);
    }
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("INVALID_SHA256", "X-Link-Sha256 must be 64 hex characters"));
    }
    Ok(Some(s))
}

/// Stage raw bytes into a unique sibling temp file, computing MD5 + SHA-256 and calling `sync_all`.
/// Used by atomic batch commit (`POST /api/batch?atomic=1`) so all files are durable before any rename.
pub(crate) async fn stage_temp_bytes(
    abs: &std::path::Path,
    data: &[u8],
) -> Result<(PathBuf, u64, String, String), ApiError> {
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!("{}{}{}-{seq}", abs.display(), crate::TMP_MARKER, std::process::id()));
    let mut f = tokio::fs::File::create(&tmp).await.map_err(ApiError::internal)?;
    if let Err(e) = f.write_all(data).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::internal(e));
    }
    if let Err(e) = f.sync_all().await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::internal(e));
    }
    let md5_hex = hex::encode(Md5::digest(data));
    let sha_hex = hex::encode(Sha256::digest(data));
    Ok((tmp, data.len() as u64, md5_hex, sha_hex))
}

/// Link an existing CAS blob (`sha256`) into `abs` with full `PUT` side effects.
/// Returns `Err(404 CAS_MISS)` if `sha256` is not in `.ostore/cas/`.
pub(crate) async fn link_object_from_cas(
    st: &AppState,
    abs: &std::path::Path,
    rel: &str,
    sha256: &str,
) -> Result<WriteOutcome, ApiError> {
    if tokio::fs::metadata(abs).await.map(|m| m.is_dir()).unwrap_or(false) {
        return Err(ApiError::conflict("IS_A_DIR", format!("{rel} is a directory")));
    }
    let existed = tokio::fs::metadata(abs).await.is_ok();
    let Some(size) = st.dedup.link_from_cas(sha256, abs).await.map_err(ApiError::internal)? else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "CAS_MISS",
            format!("CAS blob {sha256} not found"),
        ));
    };
    let md5 = md5_file(abs).await?;
    if let Ok(m) = tokio::fs::metadata(abs).await {
        let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
        st.checksum_cache.insert_both(abs, size, mtime, md5.clone(), sha256.to_string()).await;
    } else {
        st.checksum_cache.invalidate(abs).await;
    }
    st.invalidate_caches(abs).await;
    st.metrics.objects_written.fetch_add(1, Ordering::Relaxed);
    let kind = if existed { events::UPDATED } else { events::CREATED };
    st.publish(kind, rel, false, Some(size), None);
    if let Some(cluster) = &st.cluster {
        cluster.clone().replicate_put_bg(rel.to_string(), abs.to_path_buf());
    }
    tracing::info!(kind, path = %rel, size, sha256, "object linked from CAS");
    Ok((size, md5, sha256.to_string(), existed))
}

#[derive(Deserialize)]
struct ChunkManifestReq {
    #[serde(default = "default_chunk_size")]
    chunk_size: u64,
    chunks: Vec<ChunkManifestEntry>,
    #[serde(default)]
    sha256: Option<String>,
}

fn default_chunk_size() -> u64 {
    crate::chunks::DEFAULT_CHUNK_SIZE
}

#[derive(Deserialize)]
struct ChunkManifestEntry {
    sha256: String,
    #[serde(default)]
    size: Option<u64>,
}

/// Assemble an object from pre-uploaded CAS chunks (`PUT /api/files/{*path}` with `X-Chunk-Manifest: 1`).
async fn put_chunk_manifest(
    st: &AppState,
    abs: &std::path::Path,
    rel: &str,
    body: Body,
) -> Result<Response, ApiError> {
    if tokio::fs::metadata(abs).await.map(|m| m.is_dir()).unwrap_or(false) {
        return Err(ApiError::conflict("IS_A_DIR", format!("{rel} is a directory")));
    }
    let bytes = axum::body::to_bytes(body, 4 * 1024 * 1024)
        .await
        .map_err(|e| ApiError::bad_request("BODY_ERROR", format!("failed to read chunk manifest: {e}")))?;
    let req: ChunkManifestReq = serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::bad_request("BAD_JSON", format!("invalid chunk manifest: {e}")))?;

    let expected_full_sha = match req.sha256.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(
            crate::chunks::normalize_sha256(s)
                .ok_or_else(|| ApiError::bad_request("INVALID_SHA256", "manifest sha256 must be 64 hex chars"))?,
        ),
        _ => None,
    };

    let mut norm_chunks = Vec::with_capacity(req.chunks.len());
    let mut digests = Vec::with_capacity(req.chunks.len());
    for (i, c) in req.chunks.iter().enumerate() {
        let Some(norm) = crate::chunks::normalize_sha256(&c.sha256) else {
            return Err(ApiError::bad_request("INVALID_SHA256", format!("chunks[{i}] invalid sha256")));
        };
        digests.push(norm.clone());
        norm_chunks.push((norm, c.size));
    }

    let (_, missing) = st.chunks.check_exists(&digests).await?;
    if !missing.is_empty() {
        return Ok((
            StatusCode::CONFLICT,
            [("X-Ostore-Help", "/api/help")],
            Json(json!({
                "code": "MISSING_CHUNKS",
                "error": format!("{} chunk(s) missing from CAS", missing.len()),
                "missing": missing
            })),
        )
            .into_response());
    }

    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
    }
    let existed = tokio::fs::metadata(abs).await.is_ok();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!("{}{}{}-{seq}", abs.display(), crate::TMP_MARKER, std::process::id()));

    let assemble_res: Result<(u64, String, String, Vec<crate::chunks::ChunkRef>), ApiError> = async {
        let file = tokio::fs::File::create(&tmp).await.map_err(ApiError::internal)?;
        let mut writer = BufWriter::with_capacity(1 << 20, file);
        let mut md5_hasher = Md5::new();
        let mut sha_hasher = Sha256::new();
        let mut total_size = 0u64;
        let mut refs = Vec::with_capacity(norm_chunks.len());
        let mut buf = vec![0u8; 256 * 1024];

        for (csha, expected_sz) in &norm_chunks {
            let Some(cpath) = st.chunks.chunk_path(csha) else {
                return Err(ApiError::bad_request("INVALID_SHA256", "invalid chunk digest"));
            };
            let mut cf = tokio::fs::File::open(&cpath).await.map_err(|_| {
                ApiError::conflict("MISSING_CHUNKS", format!("chunk {csha} disappeared during assembly"))
            })?;
            let mut csize = 0u64;
            loop {
                let n = cf.read(&mut buf).await.map_err(ApiError::internal)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n]).await.map_err(ApiError::internal)?;
                md5_hasher.update(&buf[..n]);
                sha_hasher.update(&buf[..n]);
                csize += n as u64;
            }
            if let Some(want) = expected_sz {
                if *want != csize {
                    return Err(ApiError::bad_request(
                        "CHUNK_SIZE_MISMATCH",
                        format!("chunk {csha} size mismatch: expected {want}, got {csize}"),
                    ));
                }
            }
            total_size += csize;
            refs.push(crate::chunks::ChunkRef {
                sha256: csha.clone(),
                size: csize,
            });
        }

        let md5_hex = hex::encode(md5_hasher.finalize());
        let sha_hex = hex::encode(sha_hasher.finalize());
        if let Some(want) = expected_full_sha.as_deref() {
            if sha_hex != want {
                return Err(ApiError::bad_request(
                    "CHECKSUM_MISMATCH",
                    format!("assembled sha256 mismatch: expected {want}, got {sha_hex}"),
                ));
            }
        }
        writer.flush().await.map_err(ApiError::internal)?;
        writer.get_ref().sync_all().await.map_err(ApiError::internal)?;
        Ok((total_size, md5_hex, sha_hex, refs))
    }
    .await;

    let (size, md5, sha256, chunk_refs) = match assemble_res {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
    };

    if let Err(e) = st.dedup.commit_temp(&tmp, abs, size, &sha256).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::internal(e));
    }

    let manifest = crate::chunks::ChunkManifest {
        chunk_size: req.chunk_size,
        total_size: size,
        sha256: sha256.clone(),
        chunks: chunk_refs,
    };
    let chunk_count = manifest.chunks.len();
    st.chunks.save_manifest(&manifest).await?;

    let etag = if let Ok(m) = tokio::fs::metadata(abs).await {
        let (et, mtime) = etag_of(&m);
        st.checksum_cache.insert_both(abs, size, mtime, md5.clone(), sha256.clone()).await;
        Some(et)
    } else {
        st.checksum_cache.invalidate(abs).await;
        None
    };
    st.invalidate_caches(abs).await;
    st.metrics.objects_written.fetch_add(1, Ordering::Relaxed);
    let kind = if existed { events::UPDATED } else { events::CREATED };
    st.publish(kind, rel, false, Some(size), None);
    if let Some(cluster) = &st.cluster {
        cluster.clone().replicate_put_bg(rel.to_string(), abs.to_path_buf());
    }

    let mut resp = Json(json!({
        "path": rel,
        "size": size,
        "md5": md5,
        "sha256": sha256,
        "chunks": chunk_count,
        "existed": existed
    }))
    .into_response();
    if let Some(et) = etag {
        resp.headers_mut().insert(header::ETAG, hv(et));
    }
    Ok(resp)
}

/// PUT /api/files/{*path} — raw-body streaming upload to an exact path.
/// Supports:
/// - `X-Skip-If-Same: 1` + `X-Content-Sha256: <hex>` (checked BEFORE polling body; works with `Expect: 100-continue`)
/// - `X-Link-Sha256: <hex>` (empty body; hardlinks from CAS, 404 CAS_MISS if absent)
/// - `X-Chunk-Manifest: 1` (JSON manifest assembling object from CAS chunks; 409 MISSING_CHUNKS if any missing)
/// - Normal streaming PUT enforcing `Content-Length` and optional `X-Content-Sha256`.
pub async fn put_file(
    State(st): State<AppState>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let (abs, rel) = paths::resolve_nonroot(&st.root, &path)?;
    let expected_len = parse_content_length(&headers)?;
    let expected_sha256 = parse_expected_sha256(&headers)?;
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let if_match = headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let conditional = if_none_match == "*" || !if_match.is_empty();
    let _condition_guard = if conditional { Some(st.condition_lock.lock().await) } else { None };
    if conditional {
        let existing = tokio::fs::metadata(&abs).await.ok();
        if if_none_match == "*" && existing.is_some() {
            return Err(ApiError::precondition_failed(format!("object already exists: {rel}")));
        }
        if !if_match.is_empty() {
            let Some(meta) = existing else {
                return Err(ApiError::precondition_failed(format!("object does not exist for If-Match: {rel}")));
            };
            let (etag, _) = etag_of(&meta);
            let matched = if_match.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*" || candidate == etag
            });
            if !matched {
                return Err(ApiError::precondition_failed(format!(
                    "etag mismatch for {rel}: expected If-Match {if_match}, current {etag}"
                )));
            }
        }
    }

    // P3: X-Skip-If-Same: 1 checked BEFORE polling `body` so hyper does NOT send `100 Continue`.
    if header_truthy(&headers, "x-skip-if-same") {
        let Some(want_sha) = expected_sha256.as_deref() else {
            return Err(ApiError::bad_request(
                "MISSING_SHA256",
                "X-Skip-If-Same requires X-Content-Sha256 header",
            ));
        };
        if let Ok(meta) = tokio::fs::metadata(&abs).await {
            if meta.is_file() {
                let (md5, cur_sha) = st.checksum_cache.get_or_compute_both(&abs, &meta).await?;
                if cur_sha == want_sha {
                    let (etag, _) = etag_of(&meta);
                    let mut resp = Json(json!({
                        "path": rel,
                        "size": meta.len(),
                        "md5": md5,
                        "sha256": cur_sha,
                        "existed": true,
                        "skipped": true
                    }))
                    .into_response();
                    resp.headers_mut().insert(header::ETAG, hv(etag));
                    resp.headers_mut().insert("X-Ostore-Skipped", HeaderValue::from_static("1"));
                    return Ok(resp);
                }
            }
        }
    }

    // P3: X-Link-Sha256: <hex> — hardlink from CAS with empty body.
    if let Some(link_sha) = parse_link_sha256(&headers)? {
        if expected_len.is_some_and(|n| n > 0) {
            return Err(ApiError::bad_request(
                "BODY_NOT_ALLOWED",
                "X-Link-Sha256 requires an empty request body",
            ));
        }
        let peek = axum::body::to_bytes(body, 1)
            .await
            .map_err(|_| ApiError::bad_request("BODY_NOT_ALLOWED", "X-Link-Sha256 requires an empty request body"))?;
        if !peek.is_empty() {
            return Err(ApiError::bad_request(
                "BODY_NOT_ALLOWED",
                "X-Link-Sha256 requires an empty request body",
            ));
        }
        let (size, md5, sha256, existed) = link_object_from_cas(&st, &abs, &rel, &link_sha).await?;
        let mut resp = Json(json!({
            "path": rel,
            "size": size,
            "md5": md5,
            "sha256": sha256,
            "existed": existed,
            "deduped": true,
            "linked": true
        }))
        .into_response();
        if let Ok(m) = tokio::fs::metadata(&abs).await {
            let (etag, _) = etag_of(&m);
            resp.headers_mut().insert(header::ETAG, hv(etag));
        }
        return Ok(resp);
    }

    // P4: X-Chunk-Manifest: 1 — assemble object from CAS chunks.
    if header_truthy(&headers, "x-chunk-manifest") {
        return put_chunk_manifest(&st, &abs, &rel, body).await;
    }

    let (size, md5, sha256, existed) = write_object_checked(
        &st,
        &abs,
        &rel,
        body.into_data_stream(),
        expected_len,
        expected_sha256.as_deref(),
    )
    .await?;
    let mut resp = Json(json!({
        "path": rel,
        "size": size,
        "md5": md5,
        "sha256": sha256,
        "existed": existed
    }))
    .into_response();
    if let Ok(m) = tokio::fs::metadata(&abs).await {
        let (etag, _) = etag_of(&m);
        resp.headers_mut().insert(header::ETAG, hv(etag));
    }
    Ok(resp)
}

#[derive(Deserialize, Default)]
pub struct UploadQuery {
    #[serde(default)]
    path: String,
}

/// POST /api/upload?path=<dir> — multipart/form-data upload; each file
/// field's filename (directory components stripped) becomes the object name.
pub async fn upload_multipart(
    State(st): State<AppState>,
    Query(q): Query<UploadQuery>,
    mut mp: Multipart,
) -> Result<Json<Value>, ApiError> {
    let (dir_abs, dir_rel) = paths::resolve(&st.root, &q.path)?;
    if tokio::fs::metadata(&dir_abs).await.map(|m| !m.is_dir()).unwrap_or(false) {
        return Err(ApiError::bad_request("NOT_A_DIR", format!("{dir_rel} is not a directory")));
    }
    tokio::fs::create_dir_all(&dir_abs).await.map_err(ApiError::internal)?;
    let mut uploaded = Vec::new();
    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request("BAD_MULTIPART", e.body_text()))?
    {
        let Some(name) = field.file_name().map(|s| s.to_string()) else {
            continue;
        };
        // Sanitize: keep only the final path component.
        let fname = name.rsplit(['/', '\\']).next().unwrap_or("").to_string();
        if fname.is_empty() {
            continue;
        }
        let rel = if dir_rel.is_empty() { fname.clone() } else { format!("{dir_rel}/{fname}") };
        let (abs, rel) = paths::resolve_nonroot(&st.root, &rel)?;
        if let Some(parent) = abs.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
        }
        let existed = tokio::fs::metadata(&abs).await.is_ok();
        let stream = field.map(|r| r.map_err(|e| e.to_string()));
        let (size, md5, sha256) = stream_to_disk(&st, &abs, stream, None, None).await?;
        if let Ok(m) = tokio::fs::metadata(&abs).await {
            let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
            st.checksum_cache.insert_both(&abs, size, mtime, md5.clone(), sha256.clone()).await;
        }
        st.invalidate_caches(&abs).await;
        let kind = if existed { events::UPDATED } else { events::CREATED };
        st.publish(kind, &rel, false, Some(size), None);
        if let Some(cluster) = &st.cluster {
            cluster.clone().replicate_put_bg(rel.clone(), abs.clone());
        }
        tracing::info!(kind, path = %rel, size, "multipart object written");
        uploaded.push(json!({ "path": rel, "size": size, "md5": md5, "sha256": sha256, "existed": existed }));
    }
    Ok(Json(json!({ "uploaded": uploaded })))
}

#[derive(Deserialize, Default)]
pub struct FileGetQuery {
    download: Option<String>,
    attachment: Option<String>,
    manifest: Option<String>,
    compute: Option<String>,
    chunk_size: Option<u64>,
}

/// GET|HEAD /api/files/{*path} — download or metadata probe, with Range + If-Range + ?manifest=1 support.
pub async fn get_file(
    State(st): State<AppState>,
    Path(path): Path<String>,
    Query(q): Query<FileGetQuery>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let start_instant = std::time::Instant::now();
    let head_only = method == Method::HEAD;
    let (abs, rel) = paths::resolve_nonroot(&st.root, &path)?;
    let meta = match tokio::fs::metadata(&abs).await {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return serve_from_l3_gdrive(&st, &abs, &rel, &q, head_only, &headers, start_instant).await;
        }
        Err(e) => return Err(io_err(e, &rel)),
    };
    if meta.is_dir() {
        return Err(ApiError::bad_request("IS_A_DIR", format!("{rel} is a directory")));
    }

    // P4: GET /api/files/{*path}?manifest=1 — return stored (or computed if compute=1) chunk manifest.
    if truthy(&q.manifest) {
        let (_, sha256) = st.checksum_cache.get_or_compute_both(&abs, &meta).await?;
        let manifest = match st.chunks.get_manifest(&sha256).await {
            Some(m) => m,
            None if truthy(&q.compute) => {
                crate::chunks::ChunkStore::compute_manifest_for_file(
                    &abs,
                    q.chunk_size.unwrap_or(crate::chunks::DEFAULT_CHUNK_SIZE),
                )
                .await?
            }
            None => {
                return Err(ApiError::new(
                    StatusCode::NOT_FOUND,
                    "NO_MANIFEST",
                    format!("no chunk manifest stored for {rel} (pass compute=1 to compute on the fly)"),
                ));
            }
        };
        return Ok(Json(json!({
            "path": rel,
            "size": manifest.total_size,
            "sha256": manifest.sha256,
            "chunk_size": manifest.chunk_size,
            "chunks": manifest.chunks
        }))
        .into_response());
    }
    let size = meta.len();
    let (etag, mtime_nanos) = etag_of(&meta);
    let last_modified = crate::s3::http_date(meta.modified().ok());
    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',').any(|t| {
                let t = t.trim();
                t == etag || t == "*" || t.trim_start_matches("W/") == etag
            })
        });
    if not_modified {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, hv(etag)),
                (header::LAST_MODIFIED, hv(last_modified)),
            ],
        )
            .into_response());
    }
    let fast_ct = crate::content_type::detect_content_type_from_path(&abs);
    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    // RFC 9110 §13.1.5: if If-Range is present and does not match the current
    // representation, ignore Range and serve the full object (200 OK).
    let effective_range = match (range_hdr, headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok())) {
        (Some(_), Some(ir)) if !range::if_range_matches(ir, &etag, &last_modified) => None,
        (r, _) => r,
    };

    let parsed = match effective_range {
        None => None,
        Some(h) => match range::parse_range(h, size) {
            Ok(r) => r,
            Err(()) => {
                return Ok((
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, hv(format!("bytes */{size}")))],
                    Json(json!({
                        "error": format!("range not satisfiable for object of {size} bytes"),
                        "code": "RANGE_NOT_SATISFIABLE",
                    })),
                )
                    .into_response());
            }
        },
    };

    let (status, start, len) = match parsed {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1),
        None => (StatusCode::OK, 0, size),
    };

    let cached_checksums = st.checksum_cache.get_cached_both(&abs, size, mtime_nanos).await;

    let filename = abs.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let disp_type = if truthy(&q.download) || truthy(&q.attachment) {
        "attachment"
    } else {
        "inline"
    };
    let encoded_fn = urlencoding::encode(filename);
    let ascii_fallback = filename
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect::<String>();
    let disposition = format!(
        "{disp_type}; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded_fn}"
    );

    if head_only {
        let server_time_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
        let timing_hdr = format!("total;dur={server_time_ms:.2}");
        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, hv(fast_ct))
            .header(header::CONTENT_DISPOSITION, hv(disposition))
            .header(header::CONTENT_LENGTH, len.to_string())
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, hv(etag))
            .header(header::LAST_MODIFIED, hv(last_modified))
            .header(header::CACHE_CONTROL, "private, no-cache")
            .header("Server-Timing", timing_hdr);
        if let Some((md5, sha256)) = cached_checksums {
            builder = builder
                .header("X-Checksum-Md5", hv(md5))
                .header("X-Checksum-Sha256", hv(sha256));
        }
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(header::CONTENT_RANGE, hv(format!("bytes {}-{}/{}", start, start + len - 1, size)));
        }
        return builder.body(Body::empty()).map_err(ApiError::internal);
    }

    let mut file = tokio::fs::File::open(&abs).await.map_err(ApiError::internal)?;

    // If MIME couldn't be detected purely from path, peek first 512 bytes for content sniffing.
    let content_type = if fast_ct == "application/octet-stream" && start == 0 && size > 0 {
        use tokio::io::AsyncReadExt;
        let mut peek_buf = [0u8; 512];
        let n = file.read(&mut peek_buf).await.unwrap_or(0);
        if n > 0 {
            file.seek(std::io::SeekFrom::Start(0)).await.map_err(ApiError::internal)?;
            crate::content_type::detect_content_type(&abs, Some(&peek_buf[..n]))
        } else {
            fast_ct
        }
    } else {
        fast_ct
    };

    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await.map_err(ApiError::internal)?;
    }
    let metrics = st.metrics.clone();
    let stream = ReaderStream::with_capacity(file.take(len), 512 * 1024).inspect(move |r| {
        if let Ok(b) = r {
            metrics.download_bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
        }
    });

    let server_time_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
    let timing_hdr = format!("total;dur={server_time_ms:.2}");

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, hv(content_type))
        .header(header::CONTENT_DISPOSITION, hv(disposition))
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, hv(etag))
        .header(header::LAST_MODIFIED, hv(last_modified))
        .header(header::CACHE_CONTROL, "private, no-cache")
        .header("Server-Timing", timing_hdr);
    if let Some((md5, sha256)) = cached_checksums {
        builder = builder
            .header("X-Checksum-Md5", hv(md5))
            .header("X-Checksum-Sha256", hv(sha256));
    }
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, hv(format!("bytes {}-{}/{}", start, start + len - 1, size)));
    }
    builder
        .body(Body::from_stream(stream))
        .map_err(ApiError::internal)
}

/// Transparent L3 (Google Drive) HTTP Range read-through backed by the 4 MiB paged `L3PageCache`.
async fn serve_from_l3_gdrive(
    st: &AppState,
    abs: &std::path::Path,
    rel: &str,
    q: &FileGetQuery,
    head_only: bool,
    headers: &HeaderMap,
    start_instant: std::time::Instant,
) -> Result<Response, ApiError> {
    let Some(cluster) = &st.cluster else {
        return Err(ApiError::not_found(rel));
    };
    if !cluster.should_l3_offload(rel) {
        return Err(ApiError::not_found(rel));
    }
    let Some(gdrive) = cluster.gdrive_client().await else {
        return Err(ApiError::not_found(rel));
    };
    let gmeta = match gdrive.get_file_metadata(rel).await {
        Ok(Some(m)) if !m.is_dir => m,
        Ok(_) => return Err(ApiError::not_found(rel)),
        Err(e) => {
            // Optional L3 plugin failure must never break primary ostore 404/GET.
            tracing::warn!(path = %rel, error = %e, "l3 gdrive plugin degraded; returning 404");
            return Err(ApiError::not_found(rel));
        }
    };

    let size = gmeta.size;
    let etag = match &gmeta.md5 {
        Some(md5) => format!("\"{md5}\""),
        None => format!("\"{}-{}\"", gmeta.id, size),
    };
    let content_type = if gmeta.mime_type.is_empty() || gmeta.mime_type == "application/octet-stream" {
        crate::content_type::detect_content_type_from_path(abs)
    } else {
        gmeta.mime_type.clone()
    };

    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let parsed = match range_hdr {
        None => None,
        Some(h) => match range::parse_range(h, size) {
            Ok(r) => r,
            Err(()) => {
                return Ok((
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, hv(format!("bytes */{size}")))],
                    Json(json!({
                        "error": format!("range not satisfiable for object of {size} bytes"),
                        "code": "RANGE_NOT_SATISFIABLE",
                    })),
                )
                    .into_response());
            }
        },
    };

    let (status, start, len) = match parsed {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1),
        None => (StatusCode::OK, 0, size),
    };

    let filename = abs.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let disp_type = if truthy(&q.download) || truthy(&q.attachment) {
        "attachment"
    } else {
        "inline"
    };
    let encoded_fn = urlencoding::encode(filename);
    let ascii_fallback = filename
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect::<String>();
    let disposition = format!(
        "{disp_type}; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded_fn}"
    );

    if head_only {
        let server_time_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, hv(content_type))
            .header(header::CONTENT_DISPOSITION, hv(disposition))
            .header(header::CONTENT_LENGTH, len.to_string())
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, hv(etag))
            .header(header::CACHE_CONTROL, "private, no-cache")
            .header("X-Ostore-Tier", "l3-gdrive")
            .header("Server-Timing", format!("total;dur={server_time_ms:.2}"));
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                header::CONTENT_RANGE,
                hv(format!("bytes {}-{}/{}", start, start + len - 1, size)),
            );
        }
        return builder.body(Body::empty()).map_err(ApiError::internal);
    }

    // For bounded Range reads (<= 16 MiB, covering all video player & ML shard chunks),
    // serve via the 4 MiB aligned L3PageCache with adaptive concurrent prefetch and zero-copy chunks.
    if size > 0 && len <= crate::l3_cache::L3_CACHE_MAX_RANGE_BYTES {
        let end = start + len - 1;
        let (chunks, total_len, cache_hit) = st
            .l3_cache
            .read_range_chunks(&gdrive, &gmeta.id, size, start, end)
            .await
            .map_err(|e| ApiError::internal(format!("l3 gdrive read error: {e}")))?;
        st.metrics
            .download_bytes
            .fetch_add(total_len, Ordering::Relaxed);
        let tier = if cache_hit {
            "l3-gdrive-cache"
        } else {
            "l3-gdrive"
        };
        let server_time_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, hv(content_type))
            .header(header::CONTENT_DISPOSITION, hv(disposition))
            .header(header::CONTENT_LENGTH, total_len.to_string())
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, hv(etag))
            .header(header::CACHE_CONTROL, "private, no-cache")
            .header("X-Ostore-Tier", tier)
            .header("Server-Timing", format!("total;dur={server_time_ms:.2}"));
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                header::CONTENT_RANGE,
                hv(format!("bytes {start}-{end}/{size}")),
            );
        }
        let body_stream = futures::stream::iter(chunks.into_iter().map(Ok::<Bytes, std::io::Error>));
        return builder
            .body(Body::from_stream(body_stream))
            .map_err(ApiError::internal);
    }

    // Large streaming download (> 16 MiB): stream straight from Google Drive without polluting L3 cache.
    let fwd_range = (status == StatusCode::PARTIAL_CONTENT)
        .then(|| format!("bytes={}-{}", start, start + len - 1));
    let upstream = gdrive
        .stream_range(&gmeta.id, fwd_range.as_deref())
        .await
        .map_err(|e| ApiError::internal(format!("l3 gdrive stream error: {e}")))?;
    let metrics = st.metrics.clone();
    let stream = upstream.bytes_stream().inspect(move |r| {
        if let Ok(b) = r {
            metrics.download_bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
        }
    });
    let server_time_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, hv(content_type))
        .header(header::CONTENT_DISPOSITION, hv(disposition))
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, hv(etag))
        .header(header::CACHE_CONTROL, "private, no-cache")
        .header("X-Ostore-Tier", "l3-gdrive-stream")
        .header("Server-Timing", format!("total;dur={server_time_ms:.2}"));
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            header::CONTENT_RANGE,
            hv(format!("bytes {}-{}/{}", start, start + len - 1, size)),
        );
    }
    builder
        .body(Body::from_stream(stream))
        .map_err(ApiError::internal)
}

#[derive(Deserialize, Default)]
pub struct DeleteQuery {
    recursive: Option<String>,
    prune_empty: Option<String>,
    idempotent: Option<String>,
}

/// Walk a directory subtree, collect descendant files + sizes, remove them (skipping `.ostore`),
/// invalidate caches, opportunistically GC CAS hashes, and emit `dir.deleted`.
/// Returns `(files_removed, dirs_removed, bytes_freed)`.
pub(crate) async fn delete_dir_subtree(
    st: &AppState,
    abs: &std::path::Path,
    rel: &str,
    dry_run: bool,
) -> Result<(u64, u64, u64), ApiError> {
    let walk_abs = abs.to_path_buf();
    let (files, dirs, bytes) = tokio::task::spawn_blocking(move || -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>, u64)> {
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut bytes = 0u64;
        let mut stack = vec![walk_abs];
        while let Some(d) = stack.pop() {
            dirs.push(d.clone());
            let rd = match std::fs::read_dir(&d) {
                Ok(r) => r,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for de in rd {
                let de = de?;
                let name = de.file_name().to_string_lossy().into_owned();
                if name == paths::META_DIR {
                    continue;
                }
                let p = de.path();
                let m = de.metadata()?;
                if m.is_dir() {
                    stack.push(p);
                } else {
                    bytes = bytes.saturating_add(m.len());
                    files.push(p);
                }
            }
        }
        Ok((files, dirs, bytes))
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(|e| io_err(e, rel))?;

    let files_count = files.len() as u64;
    let dirs_count = dirs.len() as u64;
    if dry_run {
        return Ok((files_count, dirs_count, bytes));
    }

    // Collect cached sha256s before unlinking so CAS can opportunistically GC.
    let mut shas = Vec::new();
    for f in &files {
        if let Some(sha) = st.checksum_cache.get_cached_sha256(f).await {
            shas.push(sha);
        }
        st.checksum_cache.invalidate(f).await;
    }

    // Remove files, then directories deepest-first.
    let del_files = files;
    let mut del_dirs = dirs;
    del_dirs.reverse();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        for f in del_files {
            match std::fs::remove_file(&f) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        for d in del_dirs {
            match std::fs::remove_dir(&d) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(|e| io_err(e, rel))?;

    for sha in shas {
        st.dedup.maybe_gc_hash(&sha).await;
    }
    st.invalidate_caches(abs).await;
    st.publish(events::DIR_DELETED, rel, true, Some(bytes), None);
    if let Some(cluster) = &st.cluster {
        cluster.clone().replicate_delete_bg(rel.to_string(), true);
    }
    tracing::info!(path = %rel, files_removed = files_count, dirs_removed = dirs_count, bytes_freed = bytes, "directory subtree deleted");
    Ok((files_count, dirs_count, bytes))
}

/// Walk upward from `start_dir` (exclusive of `st.root`), removing empty ancestor directories
/// and emitting `dir.deleted` for each. Returns list of removed relative paths.
pub(crate) async fn prune_empty_ancestors(st: &AppState, start_dir: &std::path::Path) -> Vec<String> {
    let mut removed = Vec::new();
    let mut cur = start_dir.to_path_buf();
    while cur != st.root && cur.starts_with(&st.root) {
        let is_empty = match tokio::fs::read_dir(&cur).await {
            Ok(mut rd) => match rd.next_entry().await {
                Ok(None) => true,
                _ => false,
            },
            Err(_) => false,
        };
        if !is_empty {
            break;
        }
        if tokio::fs::remove_dir(&cur).await.is_ok() {
            if let Ok(rel) = cur.strip_prefix(&st.root) {
                let rel_s = rel.to_string_lossy().replace('\\', "/");
                if !rel_s.is_empty() {
                    st.invalidate_caches(&cur).await;
                    st.publish(events::DIR_DELETED, &rel_s, true, None, None);
                    removed.push(rel_s);
                }
            }
            match cur.parent() {
                Some(p) => cur = p.to_path_buf(),
                None => break,
            }
        } else {
            break;
        }
    }
    removed
}

#[derive(Deserialize, Default)]
pub struct DeleteDirQuery {
    #[serde(default)]
    path: String,
    recursive: Option<String>,
    dry_run: Option<String>,
    idempotent: Option<String>,
}

/// DELETE /api/dir?path=<rel>&recursive=1&dry_run=0&idempotent=0 — delete a directory (recursively if requested).
pub async fn delete_dir(
    State(st): State<AppState>,
    Query(q): Query<DeleteDirQuery>,
) -> Result<Json<Value>, ApiError> {
    let (abs, rel) = paths::resolve_nonroot(&st.root, &q.path)?;
    let meta = match tokio::fs::metadata(&abs).await {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if truthy(&q.idempotent) {
                return Ok(Json(json!({
                    "deleted": rel,
                    "existed": false,
                    "files_removed": 0,
                    "dirs_removed": 0,
                    "bytes_freed": 0,
                    "dry_run": truthy(&q.dry_run)
                })));
            }
            return Err(ApiError::not_found(&rel));
        }
        Err(e) => return Err(ApiError::internal(e)),
    };
    if !meta.is_dir() {
        return Err(ApiError::bad_request("NOT_A_DIR", format!("{rel} is not a directory")));
    }
    let dry_run = truthy(&q.dry_run);
    if truthy(&q.recursive) {
        let (files_removed, dirs_removed, bytes_freed) = delete_dir_subtree(&st, &abs, &rel, dry_run).await?;
        return Ok(Json(json!({
            "deleted": rel,
            "existed": true,
            "files_removed": files_removed,
            "dirs_removed": dirs_removed,
            "bytes_freed": bytes_freed,
            "dry_run": dry_run
        })));
    }
    // Non-recursive: must be empty.
    let mut rd = tokio::fs::read_dir(&abs).await.map_err(ApiError::internal)?;
    if rd.next_entry().await.map_err(ApiError::internal)?.is_some() {
        return Err(ApiError::conflict("DIR_NOT_EMPTY", format!("{rel} is not empty; pass recursive=1")));
    }
    if !dry_run {
        tokio::fs::remove_dir(&abs).await.map_err(|e| match e.kind() {
            ErrorKind::NotFound => ApiError::not_found(&rel),
            ErrorKind::DirectoryNotEmpty => {
                ApiError::conflict("DIR_NOT_EMPTY", format!("{rel} is not empty; pass recursive=1"))
            }
            _ => ApiError::internal(e),
        })?;
        st.invalidate_caches(&abs).await;
        st.publish(events::DIR_DELETED, &rel, true, None, None);
        if let Some(cluster) = &st.cluster {
            cluster.clone().replicate_delete_bg(rel.clone(), false);
        }
    }
    Ok(Json(json!({
        "deleted": rel,
        "existed": true,
        "files_removed": 0,
        "dirs_removed": 1,
        "bytes_freed": 0,
        "dry_run": dry_run
    })))
}

#[derive(Deserialize, Default)]
pub struct PruneQuery {
    #[serde(default)]
    path: String,
    dry_run: Option<String>,
    include_self: Option<String>,
}

/// POST /api/prune?path=<rel>&dry_run=0&include_self=0 — sweep empty directory tombstones bottom-up.
pub async fn prune_dirs(
    State(st): State<AppState>,
    Query(q): Query<PruneQuery>,
) -> Result<Json<Value>, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, &q.path)?;
    let meta = tokio::fs::metadata(&abs).await.map_err(|e| io_err(e, if rel.is_empty() { "/" } else { &rel }))?;
    if !meta.is_dir() {
        return Err(ApiError::bad_request("NOT_A_DIR", format!("{rel} is not a directory")));
    }
    let dry_run = truthy(&q.dry_run);
    let include_self = truthy(&q.include_self) && !rel.is_empty();
    let root_clone = st.root.clone();
    let start_abs = abs.clone();

    let removed_rels = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<String>> {
        fn sweep(
            dir: &std::path::Path,
            root: &std::path::Path,
            allow_remove_self: bool,
            dry_run: bool,
            out: &mut Vec<String>,
        ) -> std::io::Result<bool> {
            let mut has_live = false;
            let rd = match std::fs::read_dir(dir) {
                Ok(r) => r,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
                Err(e) => return Err(e),
            };
            for de in rd {
                let de = de?;
                let name = de.file_name().to_string_lossy().into_owned();
                if name == paths::META_DIR || name.contains(crate::TMP_MARKER) {
                    has_live = true;
                    continue;
                }
                let p = de.path();
                let m = de.metadata()?;
                if m.is_dir() {
                    let child_empty = sweep(&p, root, true, dry_run, out)?;
                    if !child_empty {
                        has_live = true;
                    }
                } else {
                    has_live = true;
                }
            }
            if !has_live && allow_remove_self && dir != root {
                if !dry_run {
                    match std::fs::remove_dir(dir) {
                        Ok(()) => {}
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => return Ok(false),
                        Err(e) => return Err(e),
                    }
                }
                if let Ok(r) = dir.strip_prefix(root) {
                    let s = r.to_string_lossy().replace('\\', "/");
                    if !s.is_empty() {
                        out.push(s);
                    }
                }
                return Ok(true);
            }
            Ok(!has_live)
        }
        let mut out = Vec::new();
        sweep(&start_abs, &root_clone, include_self, dry_run, &mut out)?;
        Ok(out)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;

    if !dry_run && !removed_rels.is_empty() {
        st.invalidate_caches(&abs).await;
        for r in &removed_rels {
            st.publish(events::DIR_DELETED, r, true, None, None);
        }
    }
    Ok(Json(json!({
        "path": rel,
        "removed": removed_rels,
        "dirs_removed": removed_rels.len(),
        "dry_run": dry_run
    })))
}

/// DELETE /api/files/{*path}?recursive=<bool>&prune_empty=<bool>&idempotent=<bool> —
/// delete a file, or a dir only if empty unless recursive=1.
pub async fn delete_file(
    State(st): State<AppState>,
    Path(path): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<Value>, ApiError> {
    let (abs, rel) = paths::resolve_nonroot(&st.root, &path)?;
    let meta = match tokio::fs::metadata(&abs).await {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(cluster) = &st.cluster {
                if cluster.should_l3_offload(&rel) {
                    if let Some(gdrive) = cluster.gdrive_client().await {
                        match gdrive.get_file_metadata(&rel).await {
                            Ok(Some(gmeta)) => {
                                gdrive
                                    .delete_file(&rel)
                                    .await
                                    .map_err(|ge| ApiError::internal(format!("l3 gdrive delete error: {ge}")))?;
                                st.invalidate_caches(&abs).await;
                                st.publish(events::DELETED, &rel, gmeta.is_dir, None, None);
                                cluster.invalidate_topology_cache().await;
                                tracing::info!(path = %rel, "L3-only object deleted from Google Drive");
                                return Ok(Json(json!({ "deleted": rel, "existed": true, "tier": "l3-gdrive" })));
                            }
                            Ok(None) => {
                                if truthy(&q.idempotent) {
                                    return Ok(Json(json!({ "deleted": rel, "existed": false })));
                                }
                                return Err(ApiError::not_found(&rel));
                            }
                            Err(ge) => {
                                // Optional L3 plugin failure must never turn local NotFound into 500.
                                tracing::warn!(path = %rel, error = %ge, "l3 gdrive plugin degraded on delete; treating as missing");
                            }
                        }
                    }
                }
            }
            if truthy(&q.idempotent) {
                return Ok(Json(json!({ "deleted": rel, "existed": false })));
            }
            return Err(ApiError::not_found(&rel));
        }
        Err(e) => return Err(ApiError::internal(e)),
    };
    if meta.is_dir() {
        if truthy(&q.recursive) {
            delete_dir_subtree(&st, &abs, &rel, false).await?;
            return Ok(Json(json!({ "deleted": rel, "existed": true })));
        } else if let Err(e) = tokio::fs::remove_dir(&abs).await {
            return Err(match e.kind() {
                ErrorKind::NotFound => ApiError::not_found(&rel),
                ErrorKind::DirectoryNotEmpty => {
                    ApiError::conflict("DIR_NOT_EMPTY", format!("{rel} is not empty; pass recursive=1"))
                }
                _ => ApiError::internal(e),
            });
        }
        st.invalidate_caches(&abs).await;
        st.publish(events::DIR_DELETED, &rel, true, None, None);
        if let Some(cluster) = &st.cluster {
            cluster.clone().replicate_delete_bg(rel.clone(), false);
        }
    } else {
        let cached_sha = st.checksum_cache.get_cached_sha256(&abs).await;
        st.checksum_cache.invalidate(&abs).await;
        st.invalidate_caches(&abs).await;
        tokio::fs::remove_file(&abs).await.map_err(|e| io_err(e, &rel))?;
        if let Some(sha) = cached_sha {
            st.dedup.maybe_gc_hash(&sha).await;
        }
        st.publish(events::DELETED, &rel, false, None, None);
        if let Some(cluster) = &st.cluster {
            cluster.clone().replicate_delete_bg(rel.clone(), false);
        }
        if truthy(&q.prune_empty) {
            if let Some(parent) = abs.parent() {
                prune_empty_ancestors(&st, parent).await;
            }
        }
    }
    tracing::info!(path = %rel, "object deleted");
    Ok(Json(json!({ "deleted": rel, "existed": true })))
}

#[derive(Deserialize)]
pub struct MkdirReq {
    path: String,
}

/// POST /api/mkdir {"path"} — mkdir -p semantics (idempotent).
pub async fn mkdir(
    State(st): State<AppState>,
    principal: Option<axum::Extension<crate::auth::AuthPrincipal>>,
    Json(req): Json<MkdirReq>,
) -> Result<Json<Value>, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, &req.path)?;
    if let Some(axum::Extension(p)) = principal {
        p.require_write(&rel)?;
    }
    let existed = tokio::fs::metadata(&abs).await.map(|m| m.is_dir()).unwrap_or(false);
    tokio::fs::create_dir_all(&abs).await.map_err(ApiError::internal)?;
    if !existed && !rel.is_empty() {
        st.invalidate_caches(&abs).await;
        st.publish(events::MKDIR, &rel, true, None, None);
        tracing::info!(path = %rel, "directory created");
    }
    Ok(Json(json!({ "path": rel })))
}

#[derive(Deserialize)]
pub struct MoveReq {
    from: String,
    to: String,
    #[serde(default)]
    if_absent: bool,
}

/// POST /api/move {"from","to"} — rename/move; destination parents are
/// auto-created; overwriting a file is fine, overwriting a non-empty
/// directory is refused.
pub async fn mv(
    State(st): State<AppState>,
    principal: Option<axum::Extension<crate::auth::AuthPrincipal>>,
    Json(req): Json<MoveReq>,
) -> Result<Json<Value>, ApiError> {
    let (from_abs, from_rel) = paths::resolve_nonroot(&st.root, &req.from)?;
    let (to_abs, to_rel) = paths::resolve_nonroot(&st.root, &req.to)?;
    if let Some(axum::Extension(p)) = principal {
        p.require_write(&from_rel)?;
        p.require_write(&to_rel)?;
    }
    if from_rel == to_rel {
        return Err(ApiError::bad_path("from and to are the same"));
    }
    if to_rel.starts_with(&format!("{from_rel}/")) {
        return Err(ApiError::bad_path("cannot move a directory into itself"));
    }
    let _condition_guard = if req.if_absent { Some(st.condition_lock.lock().await) } else { None };
    let from_meta = tokio::fs::metadata(&from_abs).await.map_err(|e| io_err(e, &from_rel))?;
    if req.if_absent && tokio::fs::metadata(&to_abs).await.is_ok() {
        return Err(ApiError::conflict("ALREADY_EXISTS", format!("{to_rel} already exists")));
    }
    if let Ok(to_meta) = tokio::fs::metadata(&to_abs).await {
        if to_meta.is_dir() {
            if from_meta.is_file() {
                return Err(ApiError::conflict("CANNOT_OVERWRITE", format!("{to_rel} is an existing directory")));
            }
            let mut rd = tokio::fs::read_dir(&to_abs).await.map_err(ApiError::internal)?;
            if rd.next_entry().await.map_err(ApiError::internal)?.is_some() {
                return Err(ApiError::conflict("DIR_NOT_EMPTY", format!("{to_rel} is a non-empty directory")));
            }
        }
    }
    if let Some(parent) = to_abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
    }
    tokio::fs::rename(&from_abs, &to_abs).await.map_err(ApiError::internal)?;
    st.checksum_cache.invalidate(&from_abs).await;
    st.checksum_cache.invalidate(&to_abs).await;
    st.invalidate_caches(&from_abs).await;
    st.invalidate_caches(&to_abs).await;
    let size = if from_meta.is_file() { Some(from_meta.len()) } else { None };
    st.publish(events::MOVED, &to_rel, from_meta.is_dir(), size, Some(from_rel.clone()));
    tracing::info!(from = %from_rel, to = %to_rel, "object moved");
    Ok(Json(json!({ "from": from_rel, "to": to_rel })))
}

#[derive(Deserialize)]
pub struct CommitDirReq {
    pub staging_dir: String,
    pub target_dir: String,
}

/// POST /api/commit {"staging_dir","target_dir"} — kernel-atomic directory swap
/// for committing a staged snapshot directory into its final location.
pub async fn commit_dir(
    State(st): State<AppState>,
    principal: Option<axum::Extension<crate::auth::AuthPrincipal>>,
    Json(req): Json<CommitDirReq>,
) -> Result<Json<Value>, ApiError> {
    let (src_abs, src_rel) = paths::resolve_nonroot(&st.root, &req.staging_dir)?;
    let (dst_abs, dst_rel) = paths::resolve_nonroot(&st.root, &req.target_dir)?;
    if let Some(axum::Extension(p)) = principal {
        p.require_write(&src_rel)?;
        p.require_write(&dst_rel)?;
    }
    if src_rel == dst_rel {
        return Err(ApiError::bad_path("staging_dir and target_dir are the same"));
    }
    if dst_rel.starts_with(&format!("{src_rel}/")) {
        return Err(ApiError::bad_path("cannot commit a directory into itself"));
    }
    let src_meta = tokio::fs::metadata(&src_abs).await.map_err(|e| io_err(e, &src_rel))?;
    if !src_meta.is_dir() {
        return Err(ApiError::bad_request("NOT_A_DIR", format!("{src_rel} is not a directory")));
    }
    if tokio::fs::metadata(&dst_abs).await.is_ok() {
        return Err(ApiError::conflict("ALREADY_EXISTS", format!("{dst_rel} already exists")));
    }
    if let Some(parent) = dst_abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
    }
    tokio::fs::rename(&src_abs, &dst_abs).await.map_err(ApiError::internal)?;
    st.invalidate_caches(&src_abs).await;
    st.invalidate_caches(&dst_abs).await;
    st.publish(events::MOVED, &dst_rel, true, None, Some(src_rel.clone()));
    tracing::info!(staging_dir = %src_rel, target_dir = %dst_rel, "directory committed atomically");
    Ok(Json(json!({
        "staging_dir": src_rel,
        "target_dir": dst_rel,
        "committed": true
    })))
}

/// Streaming MD5 of a file on disk (used by list/stat checksums, aligned with Google Drive md5Checksum).
pub async fn md5_file(abs: &std::path::Path) -> Result<String, ApiError> {
    let mut file = tokio::fs::File::open(abs).await.map_err(ApiError::internal)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await.map_err(ApiError::internal)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Real streaming SHA-256 for backwards-compatible node verification against older ostore nodes.
pub async fn sha256_file_real(abs: &std::path::Path) -> Result<String, ApiError> {
    let mut file = tokio::fs::File::open(abs).await.map_err(ApiError::internal)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await.map_err(ApiError::internal)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compute both MD5 and SHA-256 simultaneously in a single streaming pass over the file.
pub async fn md5_and_sha256_file(abs: &std::path::Path) -> Result<(String, String), ApiError> {
    let mut file = tokio::fs::File::open(abs).await.map_err(ApiError::internal)?;
    let mut md5_hasher = Md5::new();
    let mut sha_hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await.map_err(ApiError::internal)?;
        if n == 0 {
            break;
        }
        md5_hasher.update(&buf[..n]);
        sha_hasher.update(&buf[..n]);
    }
    Ok((hex::encode(md5_hasher.finalize()), hex::encode(sha_hasher.finalize())))
}

/// Backwards-compatible sha256_file wrapper returning the MD5 digest.
pub async fn sha256_file(abs: &std::path::Path) -> Result<String, ApiError> {
    md5_file(abs).await
}
