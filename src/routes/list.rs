//! Read routes: /api/list and /api/stat.

use axum::Json;
use axum::extract::{Query, State};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AppState;
use crate::error::ApiError;
use crate::paths;

fn truthy(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1") | Some("true") | Some("yes"))
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub path: String,
    pub recursive: Option<String>,
    pub checksums: Option<String>,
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

async fn entry(
    st: &AppState,
    rel: String,
    name: String,
    abs: &std::path::Path,
    meta: &std::fs::Metadata,
    checksums: bool,
    compute_dir_size: bool,
) -> Result<Entry, ApiError> {
    let is_dir = meta.is_dir();
    let mtime: DateTime<Utc> = meta.modified().map(DateTime::<Utc>::from).unwrap_or_else(|_| Utc::now());
    let (size, item_count) = if is_dir {
        if compute_dir_size {
            let (bytes, count) = st.dir_size_cache.get_or_compute(abs).await;
            (bytes, Some(count))
        } else {
            (0, Some(0))
        }
    } else {
        (meta.len(), None)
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

/// GET /api/list?path=<rel>&recursive=<bool>&checksums=<bool>
pub async fn list(
    State(st): State<AppState>,
    Query(q): Query<ListQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, &q.path)?;
    let meta = tokio::fs::metadata(&abs).await.map_err(|e| not_found_or_internal(e, &rel))?;
    if !meta.is_dir() {
        return Err(ApiError::bad_request("NOT_A_DIR", format!("{rel} is not a directory")));
    }
    let recursive = truthy(&q.recursive);
    let checksums = truthy(&q.checksums);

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
        entries.push(entry(&st, child_rel, name, &child_abs, &m, checksums, is_dir && !recursive).await?);
    }

    // For recursive listings, aggregate directory sizes & item counts in a single
    // in-memory pass over the already-visited files instead of re-walking the
    // filesystem once per subdirectory.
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
                    e.size = bytes;
                    e.item_count = Some(count);
                }
            }
        }
    }

    let total_count = entries.len();
    let total_bytes: u64 = entries.iter().map(|e| e.size).sum();
    let offset = q.offset.unwrap_or(0);
    let paged: Vec<Entry> = if let Some(limit) = q.limit {
        entries.into_iter().skip(offset).take(limit).collect()
    } else {
        entries.into_iter().skip(offset).collect()
    };
    let has_more = offset + paged.len() < total_count;

    Ok(Json(json!({
        "path": rel,
        "total_count": total_count,
        "total_bytes": total_bytes,
        "offset": offset,
        "has_more": has_more,
        "entries": paged
    })))
}

/// GET /api/stat?path=<rel>&checksums=<bool>
pub async fn stat(
    State(st): State<AppState>,
    Query(q): Query<StatQuery>,
) -> Result<Json<Entry>, ApiError> {
    let (abs, rel) = paths::resolve(&st.root, &q.path)?;
    let meta = tokio::fs::metadata(&abs).await.map_err(|e| not_found_or_internal(e, &rel))?;
    let name = rel.rsplit('/').next().unwrap_or("").to_string();
    entry(&st, rel, name, &abs, &meta, truthy(&q.checksums), true).await.map(Json)
}
