//! Read routes: /api/list, /api/stat, and /api/freshness.

use std::collections::HashSet;

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::error::ApiError;
use crate::paths;

fn truthy(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1") | Some("true") | Some("yes"))
}

fn falsy(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("0") | Some("false") | Some("no"))
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub path: String,
    pub recursive: Option<String>,
    pub checksums: Option<String>,
    pub dir_sizes: Option<String>,
    pub format: Option<String>,
    pub fields: Option<String>,
    pub since: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub missing_ok: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Deserialize, Default)]
pub struct StatQuery {
    #[serde(default)]
    path: String,
    checksums: Option<String>,
}

#[derive(Serialize)]
pub struct Entry {
    name: String,
    path: String,
    #[serde(rename = "type")]
    kind: &'static str,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    item_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    empty: Option<bool>,
    mtime: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Names never exposed through listings: the meta dir itself (exactly
/// `.ostore` at any depth) and in-flight atomic-upload temp files.
pub(crate) fn hidden(name: &str) -> bool {
    name == paths::META_DIR || name.contains(".ostore-tmp-")
}

/// Cheap single-entry peek to determine whether a directory has zero visible children.
fn dir_is_empty_sync(abs: &std::path::Path) -> bool {
    let Ok(rd) = std::fs::read_dir(abs) else {
        return true;
    };
    for de in rd.flatten() {
        let name = de.file_name().to_string_lossy().into_owned();
        if !hidden(&name) {
            return false;
        }
    }
    true
}

fn parse_since(raw: &str) -> Result<DateTime<Utc>, ApiError> {
    let s = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(secs) = s.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            let whole = secs.trunc() as i64;
            let nanos = ((secs.fract()) * 1_000_000_000.0).round() as u32;
            if let Some(dt) = DateTime::from_timestamp(whole, nanos.min(999_999_999)) {
                return Ok(dt);
            }
        }
    }
    Err(ApiError::bad_request(
        "INVALID_SINCE",
        format!("invalid since timestamp: {s} (expected RFC 3339 or Unix seconds)"),
    ))
}

const ALLOWED_FIELDS: [&str; 9] = [
    "name",
    "path",
    "type",
    "size",
    "item_count",
    "empty",
    "mtime",
    "md5",
    "sha256",
];

fn parse_fields(raw: &str) -> Result<HashSet<String>, ApiError> {
    let mut set = HashSet::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !ALLOWED_FIELDS.contains(&part) {
            return Err(ApiError::bad_request(
                "INVALID_FIELDS",
                format!("unknown field {part:?}; allowed: {}", ALLOWED_FIELDS.join(",")),
            ));
        }
        set.insert(part.to_string());
    }
    if set.is_empty() {
        return Err(ApiError::bad_request("INVALID_FIELDS", "fields parameter cannot be empty"));
    }
    Ok(set)
}

fn project_entry(e: &Entry, fields: Option<&HashSet<String>>) -> Value {
    let Some(mask) = fields else {
        return serde_json::to_value(e).unwrap_or(Value::Null);
    };
    let mut m = Map::with_capacity(mask.len());
    if mask.contains("name") {
        m.insert("name".into(), json!(e.name));
    }
    if mask.contains("path") {
        m.insert("path".into(), json!(e.path));
    }
    if mask.contains("type") {
        m.insert("type".into(), json!(e.kind));
    }
    if mask.contains("size") {
        m.insert("size".into(), json!(e.size));
    }
    if mask.contains("item_count") {
        if let Some(c) = e.item_count {
            m.insert("item_count".into(), json!(c));
        }
    }
    if mask.contains("empty") {
        if let Some(em) = e.empty {
            m.insert("empty".into(), json!(em));
        }
    }
    if mask.contains("mtime") {
        m.insert("mtime".into(), json!(e.mtime));
    }
    if mask.contains("md5") {
        if let Some(v) = &e.md5 {
            m.insert("md5".into(), json!(v));
        }
    }
    if mask.contains("sha256") {
        if let Some(v) = &e.sha256 {
            m.insert("sha256".into(), json!(v));
        }
    }
    Value::Object(m)
}

async fn entry(
    st: &AppState,
    rel: String,
    name: String,
    abs: &std::path::Path,
    meta: &std::fs::Metadata,
    checksums: bool,
    compute_dir_size: bool,
    empty_hint: Option<bool>,
) -> Result<Entry, ApiError> {
    let is_dir = meta.is_dir();
    let mtime: DateTime<Utc> = meta.modified().map(DateTime::<Utc>::from).unwrap_or_else(|_| Utc::now());
    let (size, item_count, empty) = if is_dir {
        if compute_dir_size {
            let (bytes, count) = st.dir_size_cache.get_or_compute(abs).await;
            (bytes, Some(count), Some(count == 0))
        } else {
            let is_empty = match empty_hint {
                Some(b) => b,
                None => {
                    let p = abs.to_path_buf();
                    tokio::task::spawn_blocking(move || dir_is_empty_sync(&p))
                        .await
                        .unwrap_or(true)
                }
            };
            (0, Some(0), Some(is_empty))
        }
    } else {
        (meta.len(), None, None)
    };
    let (md5, sha256) = if checksums && !is_dir {
        let (m, s) = st.checksum_cache.get_or_compute_both(abs, meta).await?;
        (Some(m), Some(s))
    } else {
        (None, None)
    };
    Ok(Entry {
        name,
        path: rel,
        kind: if is_dir { "dir" } else { "file" },
        size,
        item_count,
        empty,
        mtime,
        md5,
        sha256,
    })
}

fn not_found_or_internal(e: std::io::Error, rel: &str) -> ApiError {
    match e.kind() {
        std::io::ErrorKind::NotFound => {
            ApiError::not_found(if rel.is_empty() { "/" } else { rel })
        }
        _ => ApiError::internal(e),
    }
}

/// GET /api/list?path=<rel>&recursive=<bool>&checksums=<bool>&dir_sizes=<bool>&format=json|ndjson&fields=...&since=...&type=file|dir|all&missing_ok=<bool>
pub async fn list(
    State(st): State<AppState>,
    Query(q): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, &q.path)?;
    let fields = match q.fields.as_deref() {
        Some(f) => Some(parse_fields(f)?),
        None => None,
    };
    let since_dt = match q.since.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(parse_since(s)?),
        _ => None,
    };
    let kind_filter = match q.kind.as_deref() {
        None | Some("") | Some("all") => None,
        Some("file") => Some("file"),
        Some("dir") => Some("dir"),
        Some(other) => {
            return Err(ApiError::bad_request(
                "INVALID_TYPE",
                format!("invalid type {other:?}; expected file, dir, or all"),
            ));
        }
    };
    let ndjson = match q.format.as_deref() {
        None | Some("") | Some("json") => false,
        Some("ndjson") => true,
        Some(other) => {
            return Err(ApiError::bad_request(
                "INVALID_FORMAT",
                format!("invalid format {other:?}; expected json or ndjson"),
            ));
        }
    };

    let meta = match tokio::fs::metadata(&abs).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && truthy(&q.missing_ok) => {
            if ndjson {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson; charset=utf-8"))
                    .header("X-Ostore-Total-Count", "0")
                    .header("X-Ostore-Total-Bytes", "0")
                    .header("X-Ostore-Has-More", "false")
                    .body(Body::empty())
                    .map_err(ApiError::internal);
            }
            return Ok(Json(json!({
                "path": rel,
                "exists": false,
                "total_count": 0,
                "total_bytes": 0,
                "offset": q.offset.unwrap_or(0),
                "has_more": false,
                "entries": []
            }))
            .into_response());
        }
        Err(e) => return Err(not_found_or_internal(e, &rel)),
    };
    if !meta.is_dir() {
        return Err(ApiError::bad_request("NOT_A_DIR", format!("{rel} is not a directory")));
    }

    let recursive = truthy(&q.recursive);
    // On recursive=1, dir sizes default to false (behind dir_sizes=1);
    // on recursive=0 (flat listing), dir sizes default to true unless dir_sizes=0 is passed.
    let dir_sizes = if recursive {
        truthy(&q.dir_sizes)
    } else {
        !falsy(&q.dir_sizes)
    };
    let need_checksums = truthy(&q.checksums)
        || fields
            .as_ref()
            .is_some_and(|f| f.contains("md5") || f.contains("sha256"));

    // Run directory traversal + stat inside a single blocking task instead of
    // two `tokio::fs` spawn_blocking hops per entry (huge speedup for 10k+ dirs).
    let walk_abs = abs.clone();
    let walk_rel = rel.clone();
    let raw_items = tokio::task::spawn_blocking(move || -> Result<Vec<(bool, String, std::path::PathBuf, String, std::fs::Metadata)>, std::io::Error> {
        let mut out = Vec::new();
        let mut stack: Vec<(std::path::PathBuf, String)> = vec![(walk_abs, walk_rel)];
        while let Some((dir_abs, dir_rel)) = stack.pop() {
            let rd = std::fs::read_dir(&dir_abs)?;
            let mut dirs: Vec<(String, std::path::PathBuf, String, std::fs::Metadata)> = Vec::new();
            let mut files: Vec<(String, std::path::PathBuf, String, std::fs::Metadata)> = Vec::new();
            for de in rd {
                let de = de?;
                let name = de.file_name().to_string_lossy().into_owned();
                if hidden(&name) {
                    continue;
                }
                let child_abs = de.path();
                let child_rel = if dir_rel.is_empty() { name.clone() } else { format!("{dir_rel}/{name}") };
                let m = de.metadata()?;
                if m.is_dir() {
                    dirs.push((name, child_abs, child_rel, m));
                } else {
                    files.push((name, child_abs, child_rel, m));
                }
            }
            // Directories first, then files, each sorted by name.
            dirs.sort_by(|a, b| a.0.cmp(&b.0));
            files.sort_by(|a, b| a.0.cmp(&b.0));
            let next_dirs: Vec<(std::path::PathBuf, String)> = if recursive {
                dirs.iter().rev().map(|(_, p, r, _)| (p.clone(), r.clone())).collect()
            } else {
                Vec::new()
            };
            for (name, child_abs, child_rel, m) in dirs {
                out.push((true, name, child_abs, child_rel, m));
            }
            for (name, child_abs, child_rel, m) in files {
                out.push((false, name, child_abs, child_rel, m));
            }
            stack.extend(next_dirs);
        }
        Ok(out)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;

    let mut entries: Vec<Entry> = Vec::with_capacity(raw_items.len());
    for (is_dir, name, child_abs, child_rel, m) in raw_items {
        // Defer recursive dir aggregation when `recursive=1` so we don't re-walk per dir.
        let compute_dir_size = is_dir && !recursive && dir_sizes;
        let empty_hint = if is_dir && recursive { Some(true) } else { None };
        entries.push(
            entry(
                &st,
                child_rel,
                name,
                &child_abs,
                &m,
                need_checksums,
                compute_dir_size,
                empty_hint,
            )
            .await?,
        );
    }

    // For recursive listings, aggregate directory item counts & (when dir_sizes=1) sizes
    // in a single in-memory pass over the already-visited files.
    if recursive {
        let mut dir_totals: std::collections::HashMap<String, (u64, usize)> = std::collections::HashMap::new();
        for e in &entries {
            if e.kind == "file" {
                let mut p = e.path.as_str();
                while let Some((parent, _)) = p.rsplit_once('/') {
                    let agg = dir_totals.entry(parent.to_string()).or_insert((0, 0));
                    agg.0 = agg.0.saturating_add(e.size);
                    agg.1 += 1;
                    p = parent;
                }
            }
        }
        for e in &mut entries {
            if e.kind == "dir" {
                if let Some(&(bytes, count)) = dir_totals.get(&e.path) {
                    if dir_sizes {
                        e.size = bytes;
                    }
                    e.item_count = Some(count);
                    e.empty = Some(count == 0);
                } else {
                    e.item_count = Some(0);
                    e.empty = Some(true);
                }
            }
        }
    }

    // Apply type and since filters.
    if kind_filter.is_some() || since_dt.is_some() {
        entries.retain(|e| {
            if let Some(k) = kind_filter {
                if e.kind != k {
                    return false;
                }
            }
            if let Some(since) = since_dt {
                if e.mtime <= since {
                    return false;
                }
            }
            true
        });
    }

    let total_count = entries.len();
    // Fix double-counting: in recursive mode, sum ONLY file sizes (never ancestor dir sizes).
    // In flat mode, summing entries is exact (each child dir/file is disjoint).
    let total_bytes: u64 = if recursive {
        entries.iter().filter(|e| e.kind == "file").map(|e| e.size).sum()
    } else {
        entries.iter().map(|e| e.size).sum()
    };

    let offset = q.offset.unwrap_or(0);
    let paged: Vec<Entry> = if let Some(limit) = q.limit {
        entries.into_iter().skip(offset).take(limit).collect()
    } else {
        entries.into_iter().skip(offset).collect()
    };
    let has_more = offset + paged.len() < total_count;

    if ndjson {
        let mut buf = String::new();
        for e in &paged {
            let v = project_entry(e, fields.as_ref());
            if let Ok(line) = serde_json::to_string(&v) {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson; charset=utf-8"))
            .header("X-Ostore-Total-Count", total_count.to_string())
            .header("X-Ostore-Total-Bytes", total_bytes.to_string())
            .header("X-Ostore-Has-More", has_more.to_string())
            .body(Body::from(buf))
            .map_err(ApiError::internal);
    }

    let projected: Vec<Value> = paged
        .iter()
        .map(|e| project_entry(e, fields.as_ref()))
        .collect();

    Ok(Json(json!({
        "path": rel,
        "total_count": total_count,
        "total_bytes": total_bytes,
        "offset": offset,
        "has_more": has_more,
        "entries": projected
    }))
    .into_response())
}

/// GET /api/stat?path=<rel>&checksums=<bool>
pub async fn stat(
    State(st): State<AppState>,
    Query(q): Query<StatQuery>,
) -> Result<Json<Entry>, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, &q.path)?;
    let meta = tokio::fs::metadata(&abs).await.map_err(|e| not_found_or_internal(e, &rel))?;
    let name = rel.rsplit('/').next().unwrap_or("").to_string();
    entry(&st, rel, name, &abs, &meta, truthy(&q.checksums), true, None).await.map(Json)
}

#[derive(Deserialize, Default)]
pub struct FreshnessQuery {
    pub prefix: Option<String>,
    pub prefixes: Option<String>,
    pub max_age_sec: Option<u64>,
    pub fail_on_stale: Option<String>,
    pub suffix: Option<String>,
}

#[derive(Serialize)]
struct PrefixFreshness {
    prefix: String,
    exists: bool,
    file_count: u64,
    newest_mtime: Option<DateTime<Utc>>,
    newest_path: Option<String>,
    age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_age_sec: Option<u64>,
    stale: bool,
}

async fn compute_prefix_freshness(
    st: &AppState,
    raw_prefix: &str,
    max_age_sec: Option<u64>,
    suffix: Option<String>,
) -> Result<PrefixFreshness, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, raw_prefix)?;
    let now = Utc::now();
    let meta = match tokio::fs::metadata(&abs).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let stale = max_age_sec.is_some();
            st.metrics.record_freshness(&rel, None, None);
            return Ok(PrefixFreshness {
                prefix: rel,
                exists: false,
                file_count: 0,
                newest_mtime: None,
                newest_path: None,
                age_seconds: None,
                max_age_sec,
                stale,
            });
        }
        Err(e) => return Err(ApiError::internal(e)),
    };

    let walk_abs = abs.clone();
    let walk_rel = rel.clone();
    let (file_count, newest) = tokio::task::spawn_blocking(move || -> std::io::Result<(u64, Option<(DateTime<Utc>, String)>)> {
        let mut count = 0u64;
        let mut newest: Option<(DateTime<Utc>, String)> = None;
        if meta.is_file() {
            let ok_suffix = suffix.as_deref().is_none_or(|suf| walk_rel.ends_with(suf));
            if ok_suffix {
                let dt: DateTime<Utc> = meta.modified().map(DateTime::<Utc>::from).unwrap_or(now);
                count = 1;
                newest = Some((dt, walk_rel));
            }
            return Ok((count, newest));
        }
        let mut stack = vec![(walk_abs, walk_rel)];
        while let Some((d_abs, d_rel)) = stack.pop() {
            let rd = match std::fs::read_dir(&d_abs) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for de in rd {
                let de = de?;
                let name = de.file_name().to_string_lossy().into_owned();
                if hidden(&name) {
                    continue;
                }
                let child_abs = de.path();
                let child_rel = if d_rel.is_empty() { name } else { format!("{d_rel}/{name}") };
                let m = de.metadata()?;
                if m.is_dir() {
                    stack.push((child_abs, child_rel));
                } else if m.is_file() {
                    if let Some(suf) = suffix.as_deref() {
                        if !child_rel.ends_with(suf) {
                            continue;
                        }
                    }
                    count += 1;
                    let dt: DateTime<Utc> = m.modified().map(DateTime::<Utc>::from).unwrap_or(now);
                    if newest.as_ref().is_none_or(|(prev, _)| dt > *prev) {
                        newest = Some((dt, child_rel));
                    }
                }
            }
        }
        Ok((count, newest))
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;

    let (newest_mtime, newest_path, age_seconds) = match newest {
        Some((dt, p)) => {
            let age = now.signed_duration_since(dt).num_seconds().max(0) as u64;
            st.metrics.record_freshness(&rel, Some(dt.timestamp() as f64), Some(age as f64));
            (Some(dt), Some(p), Some(age))
        }
        None => {
            st.metrics.record_freshness(&rel, None, None);
            (None, None, None)
        }
    };
    let stale = match (max_age_sec, age_seconds) {
        (Some(max), Some(age)) => age > max,
        (Some(_), None) => true,
        (None, _) => false,
    };

    Ok(PrefixFreshness {
        prefix: rel,
        exists: true,
        file_count,
        newest_mtime,
        newest_path,
        age_seconds,
        max_age_sec,
        stale,
    })
}

/// GET /api/freshness?prefix=<rel>&max_age_sec=<u64>&fail_on_stale=<0|1>&suffix=<opt>
/// Also supports `prefixes=a,b,c`.
pub async fn freshness(
    State(st): State<AppState>,
    Query(q): Query<FreshnessQuery>,
) -> Result<Response, ApiError> {
    let fail_on_stale = truthy(&q.fail_on_stale);
    if let Some(multi) = q.prefixes.as_deref().filter(|s| !s.trim().is_empty()) {
        let mut results = Vec::new();
        for p in multi.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            results.push(compute_prefix_freshness(&st, p, q.max_age_sec, q.suffix.clone()).await?);
        }
        let any_stale = results.iter().any(|r| r.stale);
        let status = if fail_on_stale && any_stale {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        return Ok((status, Json(json!({ "prefixes": results, "any_stale": any_stale }))).into_response());
    }

    let prefix = q.prefix.as_deref().unwrap_or("");
    let res = compute_prefix_freshness(&st, prefix, q.max_age_sec, q.suffix).await?;
    let status = if fail_on_stale && res.stale {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    Ok((status, Json(json!(res))).into_response())
}
