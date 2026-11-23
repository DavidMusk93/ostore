//! Resumable chunked / multipart upload routes:
//!
//! - `POST   /api/uploads`                    — initiate upload session
//! - `GET    /api/uploads/{id}`               — inspect session & uploaded parts (for resume)
//! - `PUT    /api/uploads/{id}/parts/{part}`  — upload one part (1-based, idempotent, optional X-Content-Sha256)
//! - `POST   /api/uploads/{id}/complete`      — assemble parts atomically into the target object
//! - `DELETE /api/uploads/{id}`               — abort and remove session + parts
//!
//! Sessions are persisted under `<root>/.ostore/uploads/<upload_id>/` so they
//! survive daemon restarts and allow clients to resume after timeouts or
//! disconnects without re-uploading completed parts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use md5::Md5;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};

use crate::AppState;
use crate::error::ApiError;
use crate::events;
use crate::metrics::GaugeGuard;
use crate::paths;

const UPLOADS_SUBDIR: &str = "uploads";
const DEFAULT_CHUNK_SIZE: u64 = 8 * 1024 * 1024; // 8 MiB
const MIN_CHUNK_SIZE: u64 = 64 * 1024; // 64 KiB
const MAX_CHUNK_SIZE: u64 = 128 * 1024 * 1024; // 128 MiB
const MAX_PART_NUMBER: u32 = 100_000;

static UPLOAD_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct UploadMeta {
    upload_id: String,
    path: String,
    #[serde(default)]
    size: Option<u64>,
    chunk_size: u64,
    #[serde(default)]
    sha256: Option<String>,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PartMeta {
    part: u32,
    size: u64,
    sha256: String,
}

#[derive(Debug, Deserialize)]
pub struct InitUploadReq {
    path: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    chunk_size: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct CompleteUploadReq {
    #[serde(default)]
    parts: Option<Vec<u32>>,
    #[serde(default)]
    sha256: Option<String>,
}

fn uploads_root(root: &Path) -> PathBuf {
    root.join(paths::META_DIR).join(UPLOADS_SUBDIR)
}

fn validate_upload_id(id: &str) -> Result<(), ApiError> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-' || b == b'_') {
        return Err(ApiError::bad_request("INVALID_UPLOAD_ID", "invalid upload id"));
    }
    Ok(())
}

fn session_dir(root: &Path, id: &str) -> Result<PathBuf, ApiError> {
    validate_upload_id(id)?;
    Ok(uploads_root(root).join(id))
}

fn part_data_path(dir: &Path, part: u32) -> PathBuf {
    dir.join(format!("part-{part:08}"))
}

fn part_meta_path(dir: &Path, part: u32) -> PathBuf {
    dir.join(format!("part-{part:08}.json"))
}

fn generate_upload_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("{now:020x}-{pid:06x}-{seq:06x}")
}

async fn load_meta(dir: &Path, id: &str) -> Result<UploadMeta, ApiError> {
    let bytes = tokio::fs::read(dir.join("meta.json"))
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ApiError::not_found(format!("upload {id}")),
            _ => ApiError::internal(e),
        })?;
    serde_json::from_slice(&bytes).map_err(ApiError::internal)
}

async fn list_parts(dir: &Path) -> Result<Vec<PartMeta>, ApiError> {
    let mut rd = tokio::fs::read_dir(dir).await.map_err(ApiError::internal)?;
    let mut parts = Vec::new();
    while let Some(de) = rd.next_entry().await.map_err(ApiError::internal)? {
        let name = de.file_name().to_string_lossy().into_owned();
        if name.starts_with("part-") && name.ends_with(".json") {
            if let Ok(bytes) = tokio::fs::read(de.path()).await
                && let Ok(pm) = serde_json::from_slice::<PartMeta>(&bytes)
            {
                parts.push(pm);
            }
        }
    }
    parts.sort_by_key(|p| p.part);
    Ok(parts)
}

/// `POST /api/uploads` — create a new resumable multipart upload session.
pub async fn init_upload(
    State(st): State<AppState>,
    Json(req): Json<InitUploadReq>,
) -> Result<Json<Value>, ApiError> {
    let (abs, rel) = paths::resolve_nonroot(&st.root, &req.path)?;
    if tokio::fs::metadata(&abs).await.map(|m| m.is_dir()).unwrap_or(false) {
        return Err(ApiError::conflict("IS_A_DIR", format!("{rel} is a directory")));
    }

    let chunk_size = req
        .chunk_size
        .unwrap_or(DEFAULT_CHUNK_SIZE)
        .clamp(MIN_CHUNK_SIZE, MAX_CHUNK_SIZE);
    let sha256 = req.sha256.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    if let Some(ref h) = sha256 {
        if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::bad_request("INVALID_SHA256", "sha256 must be 64 hex characters"));
        }
    }

    let upload_id = generate_upload_id();
    let dir = session_dir(&st.root, &upload_id)?;
    tokio::fs::create_dir_all(&dir).await.map_err(ApiError::internal)?;

    let meta = UploadMeta {
        upload_id: upload_id.clone(),
        path: rel.clone(),
        size: req.size,
        chunk_size,
        sha256: sha256.clone(),
        created_at: Utc::now(),
    };
    let meta_bytes = serde_json::to_vec(&meta).map_err(ApiError::internal)?;
    tokio::fs::write(dir.join("meta.json"), meta_bytes)
        .await
        .map_err(ApiError::internal)?;

    let total_parts = req.size.map(|sz| if sz == 0 { 1 } else { sz.div_ceil(chunk_size) });

    tracing::info!(upload_id = %upload_id, path = %rel, size = ?req.size, chunk_size, "multipart upload initiated");
    Ok(Json(json!({
        "upload_id": upload_id,
        "path": rel,
        "size": req.size,
        "chunk_size": chunk_size,
        "total_parts": total_parts,
        "sha256": sha256,
        "uploaded_parts": []
    })))
}

/// `GET /api/uploads/{id}` — inspect an upload session and its completed parts.
pub async fn get_upload(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let dir = session_dir(&st.root, &id)?;
    let meta = load_meta(&dir, &id).await?;
    let parts = list_parts(&dir).await?;
    let uploaded_bytes: u64 = parts.iter().map(|p| p.size).sum();
    let total_parts = meta.size.map(|sz| if sz == 0 { 1 } else { sz.div_ceil(meta.chunk_size) });
    Ok(Json(json!({
        "upload_id": meta.upload_id,
        "path": meta.path,
        "size": meta.size,
        "chunk_size": meta.chunk_size,
        "total_parts": total_parts,
        "sha256": meta.sha256,
        "created_at": meta.created_at,
        "uploaded_bytes": uploaded_bytes,
        "uploaded_parts": parts
    })))
}

/// `PUT /api/uploads/{id}/parts/{part}` — upload one 1-based part.
pub async fn put_part(
    State(st): State<AppState>,
    AxumPath((id, part)): AxumPath<(String, u32)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    if part == 0 || part > MAX_PART_NUMBER {
        return Err(ApiError::bad_request(
            "INVALID_PART_NUMBER",
            format!("part number must be between 1 and {MAX_PART_NUMBER}"),
        ));
    }
    let dir = session_dir(&st.root, &id)?;
    let _meta = load_meta(&dir, &id).await?;

    let expected_len = crate::routes::files::parse_content_length(&headers)?;
    let expected_sha = crate::routes::files::parse_expected_sha256(&headers)?;

    let seq = UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("part-{part:08}.tmp-{}-{seq}", std::process::id()));
    let final_path = part_data_path(&dir, part);

    let _inflight = GaugeGuard::new(&st.metrics.uploads_in_flight);
    let mut stream = body.into_data_stream();

    let written: Result<(u64, String), ApiError> = async {
        let file = tokio::fs::File::create(&tmp).await.map_err(ApiError::internal)?;
        let mut writer = BufWriter::with_capacity(512 * 1024, file);
        let mut sha = Sha256::new();
        let mut size = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ApiError::bad_request("BODY_ERROR", e.to_string()))?;
            writer.write_all(&chunk).await.map_err(ApiError::internal)?;
            sha.update(&chunk);
            size += chunk.len() as u64;
            st.metrics.upload_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        if let Some(want) = expected_len {
            if size != want {
                return Err(ApiError::bad_request(
                    "INCOMPLETE_BODY",
                    format!("part {part} received {size} bytes, expected Content-Length {want}"),
                ));
            }
        }
        writer.flush().await.map_err(ApiError::internal)?;
        writer.get_ref().sync_all().await.map_err(ApiError::internal)?;
        Ok((size, hex::encode(sha.finalize())))
    }
    .await;

    let (size, sha256) = match written {
        Ok(v) => v,
        Err(e) => {
            st.metrics.upload_failures.fetch_add(1, Ordering::Relaxed);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
    };

    if let Some(ref want) = expected_sha {
        if *want != sha256 {
            st.metrics.upload_failures.fetch_add(1, Ordering::Relaxed);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(ApiError::bad_request(
                "CHECKSUM_MISMATCH",
                format!("part {part} sha256 mismatch: expected {want}, got {sha256}"),
            ));
        }
    }

    if let Err(e) = tokio::fs::rename(&tmp, &final_path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::internal(e));
    }

    let pm = PartMeta { part, size, sha256: sha256.clone() };
    let pm_bytes = serde_json::to_vec(&pm).map_err(ApiError::internal)?;
    let pm_tmp = dir.join(format!("part-{part:08}.json.tmp-{}-{seq}", std::process::id()));
    tokio::fs::write(&pm_tmp, pm_bytes).await.map_err(ApiError::internal)?;
    tokio::fs::rename(&pm_tmp, part_meta_path(&dir, part))
        .await
        .map_err(ApiError::internal)?;

    Ok(Json(json!({
        "upload_id": id,
        "part": part,
        "size": size,
        "sha256": sha256
    })))
}

/// `POST /api/uploads/{id}/complete` — assemble parts atomically into the target object.
pub async fn complete_upload(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let req: CompleteUploadReq = if body.is_empty() {
        CompleteUploadReq::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("BAD_JSON", format!("invalid complete body: {e}")))?
    };

    let dir = session_dir(&st.root, &id)?;
    let meta = load_meta(&dir, &id).await?;
    let (abs, rel) = paths::resolve_nonroot(&st.root, &meta.path)?;
    if tokio::fs::metadata(&abs).await.map(|m| m.is_dir()).unwrap_or(false) {
        return Err(ApiError::conflict("IS_A_DIR", format!("{rel} is a directory")));
    }

    let part_numbers: Vec<u32> = match req.parts {
        Some(mut list) => {
            if list.is_empty() {
                return Err(ApiError::bad_request("NO_PARTS", "parts list must not be empty"));
            }
            list.sort_unstable();
            list.dedup();
            list
        }
        None => {
            let uploaded = list_parts(&dir).await?;
            if uploaded.is_empty() {
                return Err(ApiError::bad_request("NO_PARTS", "no parts uploaded yet"));
            }
            let nums: Vec<u32> = uploaded.into_iter().map(|p| p.part).collect();
            // Verify contiguous 1..=N when caller didn't pass explicit list.
            for (idx, &p) in nums.iter().enumerate() {
                if p != (idx as u32) + 1 {
                    return Err(ApiError::bad_request(
                        "MISSING_PART",
                        format!("missing part {} before part {p}", idx + 1),
                    ));
                }
            }
            nums
        }
    };

    // Verify every required part file exists before assembling.
    for &p in &part_numbers {
        if !tokio::fs::try_exists(part_data_path(&dir, p)).await.unwrap_or(false) {
            return Err(ApiError::bad_request("MISSING_PART", format!("part {p} has not been uploaded")));
        }
    }

    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
    }

    let seq = UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!("{}{}mp-{}-{seq}", abs.display(), crate::TMP_MARKER, std::process::id()));
    let existed = tokio::fs::metadata(&abs).await.is_ok();

    let assembled: Result<(u64, String, String), ApiError> = async {
        let out_file = tokio::fs::File::create(&tmp).await.map_err(ApiError::internal)?;
        let mut writer = BufWriter::with_capacity(1 << 20, out_file);
        let mut md5_hasher = Md5::new();
        let mut sha_hasher = Sha256::new();
        let mut total_size = 0u64;
        let mut buf = vec![0u8; 512 * 1024];

        for &p in &part_numbers {
            let mut pf = tokio::fs::File::open(part_data_path(&dir, p))
                .await
                .map_err(ApiError::internal)?;
            loop {
                let n = pf.read(&mut buf).await.map_err(ApiError::internal)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n]).await.map_err(ApiError::internal)?;
                md5_hasher.update(&buf[..n]);
                sha_hasher.update(&buf[..n]);
                total_size += n as u64;
            }
        }
        writer.flush().await.map_err(ApiError::internal)?;
        writer.get_ref().sync_all().await.map_err(ApiError::internal)?;
        Ok((total_size, hex::encode(md5_hasher.finalize()), hex::encode(sha_hasher.finalize())))
    }
    .await;

    let (size, md5, sha256) = match assembled {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
    };

    if let Some(expected_size) = meta.size {
        if size != expected_size {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(ApiError::bad_request(
                "SIZE_MISMATCH",
                format!("assembled size {size} does not match expected {expected_size}"),
            ));
        }
    }

    let expected_sha = req
        .sha256
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .or(meta.sha256);
    if let Some(ref want) = expected_sha {
        if *want != sha256 {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(ApiError::bad_request(
                "CHECKSUM_MISMATCH",
                format!("assembled sha256 {sha256} does not match expected {want}"),
            ));
        }
    }

    if let Err(e) = st.dedup.commit_temp(&tmp, &abs, size, &sha256).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::internal(e));
    }

    st.metrics.objects_written.fetch_add(1, Ordering::Relaxed);
    if let Ok(m) = tokio::fs::metadata(&abs).await {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        st.checksum_cache
            .insert_both(&abs, size, mtime, md5.clone(), sha256.clone())
            .await;
    } else {
        st.checksum_cache.invalidate(&abs).await;
    }
    st.invalidate_caches(&abs).await;

    let kind = if existed { events::UPDATED } else { events::CREATED };
    st.publish(kind, &rel, false, Some(size), None);
    if let Some(cluster) = &st.cluster {
        cluster.clone().replicate_put_bg(rel.clone(), abs.clone());
    }

    // Clean up upload session directory on success.
    let _ = tokio::fs::remove_dir_all(&dir).await;

    tracing::info!(upload_id = %id, kind, path = %rel, size, parts = part_numbers.len(), "multipart upload completed");
    Ok(Json(json!({
        "path": rel,
        "size": size,
        "md5": md5,
        "sha256": sha256,
        "parts": part_numbers.len()
    })))
}

/// `DELETE /api/uploads/{id}` — abort an upload session and delete its temp parts.
pub async fn abort_upload(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let dir = session_dir(&st.root, &id)?;
    if !tokio::fs::try_exists(&dir).await.unwrap_or(false) {
        return Err(ApiError::not_found(format!("upload {id}")));
    }
    tokio::fs::remove_dir_all(&dir).await.map_err(ApiError::internal)?;
    tracing::info!(upload_id = %id, "multipart upload aborted");
    Ok(Json(json!({ "aborted": id })))
}

/// Sweep abandoned multipart upload sessions older than `max_age`.
/// Called once at startup.
pub fn sweep_stale_uploads(root: &Path, max_age: Duration) -> usize {
    let base = uploads_root(root);
    let Ok(rd) = std::fs::read_dir(&base) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    for de in rd.flatten() {
        let path = de.path();
        if !path.is_dir() {
            continue;
        }
        let mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        if now.duration_since(mtime).unwrap_or(Duration::ZERO) >= max_age
            && std::fs::remove_dir_all(&path).is_ok()
        {
            tracing::warn!(path = %path.display(), "swept stale multipart upload session");
            removed += 1;
        }
    }
    removed
}
