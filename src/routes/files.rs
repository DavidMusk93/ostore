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

/// PUT /api/files/{*path} — raw-body streaming upload to an exact path.
/// Enforces `Content-Length` (if present) and optional `X-Content-Sha256`
/// before committing, so interrupted connections never commit 0-byte/truncated files.
pub async fn put_file(
    State(st): State<AppState>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    let (abs, rel) = paths::resolve_nonroot(&st.root, &path)?;
    let expected_len = parse_content_length(&headers)?;
    let expected_sha256 = parse_expected_sha256(&headers)?;
    let (size, md5, sha256, _) = write_object_checked(
        &st,
        &abs,
        &rel,
        body.into_data_stream(),
        expected_len,
        expected_sha256.as_deref(),
    )
    .await?;
    Ok(Json(json!({ "path": rel, "size": size, "md5": md5, "sha256": sha256 })))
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
        uploaded.push(json!({ "path": rel, "size": size, "md5": md5, "sha256": sha256 }));
    }
    Ok(Json(json!({ "uploaded": uploaded })))
}

#[derive(Deserialize, Default)]
pub struct FileGetQuery {
    download: Option<String>,
    attachment: Option<String>,
}

/// GET|HEAD /api/files/{*path} — download or metadata probe, with Range + If-Range support.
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
    let Some(gdrive) = cluster.gdrive_client().await else {
        return Err(ApiError::not_found(rel));
    };
    let gmeta = gdrive
        .get_file_metadata(rel)
        .await
        .map_err(|e| ApiError::internal(format!("l3 gdrive stat error: {e}")))?
        .filter(|m| !m.is_dir)
        .ok_or_else(|| ApiError::not_found(rel))?;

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
}

/// DELETE /api/files/{*path}?recursive=<bool> — delete a file, or a dir only
/// if empty unless recursive=1.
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
                            return Ok(Json(json!({ "deleted": rel, "tier": "l3-gdrive" })));
                        }
                        Ok(None) => return Err(ApiError::not_found(&rel)),
                        Err(ge) => {
                            return Err(ApiError::internal(format!("l3 gdrive stat error: {ge}")));
                        }
                    }
                }
            }
            return Err(ApiError::not_found(&rel));
        }
        Err(e) => return Err(ApiError::internal(e)),
    };
    if meta.is_dir() {
        if truthy(&q.recursive) {
            tokio::fs::remove_dir_all(&abs).await.map_err(|e| io_err(e, &rel))?;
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
    } else {
        let cached_sha = st.checksum_cache.get_cached_sha256(&abs).await;
        st.checksum_cache.invalidate(&abs).await;
        st.invalidate_caches(&abs).await;
        tokio::fs::remove_file(&abs).await.map_err(|e| io_err(e, &rel))?;
        if let Some(sha) = cached_sha {
            st.dedup.maybe_gc_hash(&sha).await;
        }
    }
    st.publish(events::DELETED, &rel, meta.is_dir(), None, None);
    if let Some(cluster) = &st.cluster {
        cluster.clone().replicate_delete_bg(rel.clone(), truthy(&q.recursive));
    }
    tracing::info!(path = %rel, "object deleted");
    Ok(Json(json!({ "deleted": rel })))
}

#[derive(Deserialize)]
pub struct MkdirReq {
    path: String,
}

/// POST /api/mkdir {"path"} — mkdir -p semantics (idempotent).
pub async fn mkdir(
    State(st): State<AppState>,
    Json(req): Json<MkdirReq>,
) -> Result<Json<Value>, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, &req.path)?;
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
}

/// POST /api/move {"from","to"} — rename/move; destination parents are
/// auto-created; overwriting a file is fine, overwriting a non-empty
/// directory is refused.
pub async fn mv(
    State(st): State<AppState>,
    Json(req): Json<MoveReq>,
) -> Result<Json<Value>, ApiError> {
    let (from_abs, from_rel) = paths::resolve_nonroot(&st.root, &req.from)?;
    let (to_abs, to_rel) = paths::resolve_nonroot(&st.root, &req.to)?;
    if from_rel == to_rel {
        return Err(ApiError::bad_path("from and to are the same"));
    }
    if to_rel.starts_with(&format!("{from_rel}/")) {
        return Err(ApiError::bad_path("cannot move a directory into itself"));
    }
    let from_meta = tokio::fs::metadata(&from_abs).await.map_err(|e| io_err(e, &from_rel))?;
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
