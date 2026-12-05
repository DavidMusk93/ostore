//! POST /api/batch — write a burst of small objects in one round trip.
//!
//! Request (JSON; `Content-Type` is not required):
//!   {"atomic": false, "objects":[
//!     {"path":"a/b.json","data_b64":"eyJ2IjoxfQ==","content_type":"application/json"},
//!     {"path":"a/c.bin","link_sha256":"<64-hex>"}
//!   ]}
//! Query: optional `?atomic=1` (equivalent to `"atomic": true` in body).
//! Response 200:
//!   {"atomic": bool, "written":[{"path","size","md5","sha256","created","existed"}], "failed":[{"path","error"}]}
//!
//! When `atomic` is true:
//! - Duplicate paths are rejected (`400 DUPLICATE_PATH`).
//! - Existing directory targets are rejected (`409 IS_A_DIR`) before any write.
//! - Missing `link_sha256` blobs are rejected (`404 CAS_MISS`) before any write.
//! - Every `data_b64` object is written + fsync'd to a sibling temp file BEFORE any rename.
//! - If any staging step fails, all temp files are unlinked and ZERO live paths change.

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthPrincipal;
use crate::chunks::normalize_sha256;
use crate::error::ApiError;
use crate::events;
use crate::paths;
use crate::routes::files;

/// Maximum objects per batch.
pub const MAX_OBJECTS: usize = 256;

/// Maximum total decoded payload per batch (16 MiB).
pub const MAX_DECODED_BYTES: usize = 16 * 1024 * 1024;

/// Request body limit for this route (overrides axum's 2 MB default): the
/// base64 expansion of [`MAX_DECODED_BYTES`] plus 4 MiB of headroom for JSON
/// framing, paths and content types, so every legal batch is accepted.
pub const MAX_BODY_BYTES: usize = MAX_DECODED_BYTES.div_ceil(3) * 4 + 4 * 1024 * 1024;

fn truthy(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1") | Some("true") | Some("yes"))
}

#[derive(Deserialize, Default)]
pub struct BatchQuery {
    pub atomic: Option<String>,
}

#[derive(Deserialize)]
struct BatchReq {
    #[serde(default)]
    atomic: bool,
    objects: Vec<BatchObject>,
}

/// One requested object. Exactly one of `data_b64` or `link_sha256` must be set.
#[derive(Deserialize)]
struct BatchObject {
    path: String,
    #[serde(default)]
    data_b64: Option<String>,
    #[serde(default)]
    link_sha256: Option<String>,
}

#[derive(Debug)]
enum PlannedPayload {
    Bytes(Vec<u8>),
    LinkSha256(String),
}

/// A validated object, ready to commit.
#[derive(Debug)]
struct Planned {
    abs: PathBuf,
    rel: String,
    payload: PlannedPayload,
}

/// Parse and validate the whole request without touching the disk.
fn plan(root: &Path, body: &[u8]) -> Result<(bool, Vec<Planned>), ApiError> {
    let req: BatchReq =
        serde_json::from_slice(body).map_err(|e| ApiError::bad_request("BAD_JSON", format!("invalid batch body: {e}")))?;
    if req.objects.len() > MAX_OBJECTS {
        return Err(ApiError::bad_request(
            "TOO_MANY_OBJECTS",
            format!("{} objects in batch; the limit is {MAX_OBJECTS}", req.objects.len()),
        ));
    }
    let mut total = 0usize;
    let mut out = Vec::with_capacity(req.objects.len());
    for (i, obj) in req.objects.into_iter().enumerate() {
        let (abs, rel) = paths::resolve_nonroot(root, &obj.path)
            .map_err(|e| ApiError::bad_path(format!("objects[{i}] {:?}: {}", obj.path, e.message)))?;
        let payload = match (obj.data_b64, obj.link_sha256) {
            (Some(b64), None) => {
                let data = STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|e| ApiError::bad_request("BAD_BASE64", format!("objects[{i}] {rel:?}: invalid base64: {e}")))?;
                total += data.len();
                if total > MAX_DECODED_BYTES {
                    return Err(ApiError::bad_request(
                        "BODY_TOO_LARGE",
                        format!("decoded batch exceeds {MAX_DECODED_BYTES} bytes at objects[{i}] {rel:?}"),
                    ));
                }
                PlannedPayload::Bytes(data)
            }
            (None, Some(sha)) => {
                let norm = normalize_sha256(&sha).ok_or_else(|| {
                    ApiError::bad_request("INVALID_SHA256", format!("objects[{i}] {rel:?}: link_sha256 must be 64 hex chars"))
                })?;
                PlannedPayload::LinkSha256(norm)
            }
            (Some(_), Some(_)) => {
                return Err(ApiError::bad_request(
                    "BAD_JSON",
                    format!("objects[{i}] {rel:?}: specify either data_b64 or link_sha256, not both"),
                ));
            }
            (None, None) => {
                return Err(ApiError::bad_request(
                    "BAD_JSON",
                    format!("objects[{i}] {rel:?}: missing data_b64 or link_sha256"),
                ));
            }
        };
        out.push(Planned { abs, rel, payload });
    }
    Ok((req.atomic, out))
}

enum StagedItem {
    TempFile {
        abs: PathBuf,
        rel: String,
        tmp: PathBuf,
        size: u64,
        md5: String,
        sha256: String,
    },
    CasLink {
        abs: PathBuf,
        rel: String,
        sha256: String,
    },
}

/// POST /api/batch — see module docs.
pub async fn batch_put(
    State(st): State<AppState>,
    Query(q): Query<BatchQuery>,
    principal: Option<axum::Extension<AuthPrincipal>>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, ApiError> {
    let parsed = body
        .map_err(|e| {
            if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::bad_request("BODY_TOO_LARGE", format!("request body exceeds {MAX_BODY_BYTES} bytes"))
            } else {
                ApiError::bad_request("BODY_ERROR", e.body_text())
            }
        })
        .and_then(|b| plan(&st.root, &b));
    let (body_atomic, planned) = match parsed {
        Ok(p) => p,
        Err(e) => {
            st.metrics.batch_rejected.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(code = e.code, error = %e.message, "batch rejected");
            return Err(e);
        }
    };

    // Enforce scoped token prefix boundaries for every object in the batch before writing anything.
    if let Some(axum::Extension(p)) = principal {
        for item in &planned {
            p.require_write(&item.rel)?;
        }
    }

    let atomic = body_atomic || truthy(&q.atomic);
    if atomic {
        return commit_atomic(&st, planned).await;
    }

    st.metrics.batch_ok.fetch_add(1, Ordering::Relaxed);
    let mut written = Vec::with_capacity(planned.len());
    let mut failed = Vec::new();
    let mut bytes = 0u64;
    for Planned { abs, rel, payload } in planned {
        let res = match payload {
            PlannedPayload::Bytes(data) => {
                let stream = futures::stream::iter([Ok::<Bytes, Infallible>(Bytes::from(data))]);
                files::write_object(&st, &abs, &rel, stream).await
            }
            PlannedPayload::LinkSha256(sha) => files::link_object_from_cas(&st, &abs, &rel, &sha).await,
        };
        match res {
            Ok((size, md5, sha256, existed)) => {
                bytes += size;
                written.push(json!({
                    "path": rel,
                    "size": size,
                    "md5": md5,
                    "sha256": sha256,
                    "created": !existed,
                    "existed": existed
                }));
            }
            Err(e) => {
                tracing::warn!(path = %rel, code = e.code, error = %e.message, "batch object failed");
                failed.push(json!({ "path": rel, "error": format!("{}: {}", e.code, e.message) }));
            }
        }
    }
    st.metrics.batch_objects_written.fetch_add(written.len() as u64, Ordering::Relaxed);
    st.metrics.batch_objects_failed.fetch_add(failed.len() as u64, Ordering::Relaxed);
    tracing::info!(written = written.len(), failed = failed.len(), bytes, "batch committed");
    Ok(Json(json!({ "atomic": false, "written": written, "failed": failed })))
}

async fn cleanup_staged(staged: &[StagedItem]) {
    for item in staged {
        if let StagedItem::TempFile { tmp, .. } = item {
            let _ = tokio::fs::remove_file(tmp).await;
        }
    }
}

async fn commit_atomic(st: &AppState, planned: Vec<Planned>) -> Result<Json<Value>, ApiError> {
    // Pre-flight checks: no duplicate paths, no directory targets, all link_sha256 exist in CAS.
    let mut seen = HashSet::with_capacity(planned.len());
    for item in &planned {
        if !seen.insert(item.rel.clone()) {
            st.metrics.batch_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(ApiError::bad_request(
                "DUPLICATE_PATH",
                format!("duplicate path in atomic batch: {}", item.rel),
            ));
        }
        if tokio::fs::metadata(&item.abs).await.map(|m| m.is_dir()).unwrap_or(false) {
            st.metrics.batch_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(ApiError::conflict("IS_A_DIR", format!("{} is a directory", item.rel)));
        }
        if let PlannedPayload::LinkSha256(sha) = &item.payload {
            if st.dedup.stat_cas(sha).await.is_none() {
                st.metrics.batch_rejected.fetch_add(1, Ordering::Relaxed);
                return Err(ApiError::new(
                    StatusCode::NOT_FOUND,
                    "CAS_MISS",
                    format!("CAS blob {sha} not found for {}", item.rel),
                ));
            }
        }
    }

    // Phase 1: stage & fsync all byte payloads into sibling temp files.
    let mut staged = Vec::with_capacity(planned.len());
    for Planned { abs, rel, payload } in planned {
        match payload {
            PlannedPayload::Bytes(data) => match files::stage_temp_bytes(&abs, &data).await {
                Ok((tmp, size, md5, sha256)) => {
                    staged.push(StagedItem::TempFile {
                        abs,
                        rel,
                        tmp,
                        size,
                        md5,
                        sha256,
                    });
                }
                Err(e) => {
                    cleanup_staged(&staged).await;
                    st.metrics.batch_rejected.fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
            },
            PlannedPayload::LinkSha256(sha256) => {
                staged.push(StagedItem::CasLink { abs, rel, sha256 });
            }
        }
    }

    // Phase 2: commit in request order.
    st.metrics.batch_ok.fetch_add(1, Ordering::Relaxed);
    let mut written = Vec::with_capacity(staged.len());
    let mut total_bytes = 0u64;

    for (idx, item) in staged.iter().enumerate() {
        match item {
            StagedItem::TempFile {
                abs,
                rel,
                tmp,
                size,
                md5,
                sha256,
            } => {
                let existed = tokio::fs::metadata(abs).await.is_ok();
                if let Err(e) = st.dedup.commit_temp(tmp, abs, *size, sha256).await {
                    cleanup_staged(&staged[idx..]).await;
                    return Err(ApiError::internal(format!("atomic batch commit failed at {rel}: {e}")));
                }
                if let Ok(m) = tokio::fs::metadata(abs).await {
                    let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
                    st.checksum_cache.insert_both(abs, *size, mtime, md5.clone(), sha256.clone()).await;
                } else {
                    st.checksum_cache.invalidate(abs).await;
                }
                st.invalidate_caches(abs).await;
                st.metrics.objects_written.fetch_add(1, Ordering::Relaxed);
                let kind = if existed { events::UPDATED } else { events::CREATED };
                st.publish(kind, rel, false, Some(*size), None);
                if let Some(cluster) = &st.cluster {
                    cluster.clone().replicate_put_bg(rel.clone(), abs.clone());
                }
                total_bytes += *size;
                written.push(json!({
                    "path": rel,
                    "size": size,
                    "md5": md5,
                    "sha256": sha256,
                    "created": !existed,
                    "existed": existed
                }));
            }
            StagedItem::CasLink { abs, rel, sha256 } => {
                match files::link_object_from_cas(st, abs, rel, sha256).await {
                    Ok((size, md5, sha, existed)) => {
                        total_bytes += size;
                        written.push(json!({
                            "path": rel,
                            "size": size,
                            "md5": md5,
                            "sha256": sha,
                            "created": !existed,
                            "existed": existed
                        }));
                    }
                    Err(e) => {
                        cleanup_staged(&staged[idx + 1..]).await;
                        return Err(e);
                    }
                }
            }
        }
    }

    st.metrics.batch_objects_written.fetch_add(written.len() as u64, Ordering::Relaxed);
    tracing::info!(written = written.len(), bytes = total_bytes, "atomic batch committed");
    Ok(Json(json!({ "atomic": true, "written": written, "failed": [] })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from("/srv/data")
    }

    fn body(objects: Value) -> Vec<u8> {
        json!({ "objects": objects }).to_string().into_bytes()
    }

    fn obj(path: &str, data: &[u8]) -> Value {
        json!({ "path": path, "data_b64": STANDARD.encode(data), "content_type": "application/json" })
    }

    fn code(r: Result<(bool, Vec<Planned>), ApiError>) -> &'static str {
        r.expect_err("expected a validation error").code
    }

    #[test]
    fn body_limit_admits_a_full_legal_batch() {
        let b64_len = STANDARD.encode(vec![0u8; MAX_DECODED_BYTES]).len();
        assert!(MAX_BODY_BYTES >= b64_len + 256 * 1024, "limit {MAX_BODY_BYTES} vs payload {b64_len}");
    }

    #[test]
    fn plans_valid_objects_in_order() {
        let (_, p) = plan(&root(), &body(json!([obj("a/x.json", b"{}"), obj("./a//y.json", b""), obj("z", b"zz")]))).unwrap();
        let rels: Vec<&str> = p.iter().map(|o| o.rel.as_str()).collect();
        assert_eq!(rels, ["a/x.json", "a/y.json", "z"]);
        assert_eq!(p[0].abs, PathBuf::from("/srv/data/a/x.json"));
        // Empty batch is a valid no-op.
        assert!(plan(&root(), &body(json!([]))).unwrap().1.is_empty());
    }

    #[test]
    fn rejects_bad_paths_like_put() {
        for bad in ["", "/", ".", "/abs", "../x", "a/../../b", ".ostore/x", "a\u{0}b"] {
            assert_eq!(code(plan(&root(), &body(json!([obj("ok", b"1"), obj(bad, b"1")])))), "BAD_PATH", "{bad:?}");
        }
    }

    #[test]
    fn rejects_invalid_base64() {
        let b = body(json!([{ "path": "a", "data_b64": "not base64!" }]));
        assert_eq!(code(plan(&root(), &b)), "BAD_BASE64");
        // Unpadded input is not canonical standard base64.
        let b = body(json!([{ "path": "a", "data_b64": "eyJ2IjoxfQ" }]));
        assert_eq!(code(plan(&root(), &b)), "BAD_BASE64");
    }

    #[test]
    fn enforces_object_count_and_decoded_size() {
        let at_cap: Vec<Value> = (0..MAX_OBJECTS).map(|i| obj(&format!("o/{i}"), b"x")).collect();
        assert_eq!(plan(&root(), &body(json!(at_cap))).unwrap().1.len(), MAX_OBJECTS);
        let over: Vec<Value> = (0..=MAX_OBJECTS).map(|i| obj(&format!("o/{i}"), b"x")).collect();
        assert_eq!(code(plan(&root(), &body(json!(over)))), "TOO_MANY_OBJECTS");

        let half = vec![7u8; MAX_DECODED_BYTES / 2];
        assert_eq!(plan(&root(), &body(json!([obj("a", &half), obj("b", &half)]))).unwrap().1.len(), 2);
        assert_eq!(code(plan(&root(), &body(json!([obj("a", &half), obj("b", &half), obj("c", b"!")])))), "BODY_TOO_LARGE");
    }

    #[test]
    fn rejects_malformed_json() {
        assert_eq!(code(plan(&root(), b"{")), "BAD_JSON");
        assert_eq!(code(plan(&root(), br#"{"objects":[{"path":"a"}]}"#)), "BAD_JSON");
        assert_eq!(code(plan(&root(), br#"{}"#)), "BAD_JSON");
    }
}
