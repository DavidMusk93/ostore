//! Server-side retention / snapshot pruning (`POST /api/retention/apply`).
//!
//! Replaces dozens of client-side tunnelled `DELETE` calls with a single
//! server-side policy evaluation + recursive deletion (with CAS GC and events).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use axum::Json;
use axum::extract::State;
use chrono::{DateTime, Datelike, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiError;
use crate::events;
use crate::paths;
use crate::routes::files;
use crate::routes::list;

#[derive(Debug, Clone, Deserialize)]
pub struct RetentionApplyReq {
    pub prefix: String,
    #[serde(default = "default_unit")]
    pub unit: String, // "dirs" | "files"
    #[serde(default)]
    pub match_glob: Option<String>,
    #[serde(default = "default_sort")]
    pub sort_by: String, // "name" | "mtime"
    #[serde(default)]
    pub keep_last: Option<usize>,
    #[serde(default)]
    pub max_age_days: Option<u64>,
    #[serde(default)]
    pub keep_daily: Option<usize>,
    #[serde(default)]
    pub keep_weekly: Option<usize>,
    #[serde(default = "default_dry_run")]
    pub dry_run: bool,
}

fn default_unit() -> String {
    "dirs".to_string()
}

fn default_sort() -> String {
    "name".to_string()
}

fn default_dry_run() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct RetentionCandidate {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub mtime: DateTime<Utc>,
    #[serde(skip)]
    pub abs: PathBuf,
}

/// Simple `*` wildcard glob match (supports multiple `*` segments).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rem = text;
    if !parts[0].is_empty() {
        if let Some(rest) = rem.strip_prefix(parts[0]) {
            rem = rest;
        } else {
            return false;
        }
    }
    let last = *parts.last().unwrap();
    if !last.is_empty() {
        if let Some(rest) = rem.strip_suffix(last) {
            rem = rest;
        } else {
            return false;
        }
    }
    for mid in &parts[1..parts.len() - 1] {
        if mid.is_empty() {
            continue;
        }
        if let Some(idx) = rem.find(mid) {
            rem = &rem[idx + mid.len()..];
        } else {
            return false;
        }
    }
    true
}

/// Pure retention planner: partitions `candidates` into `(kept, to_delete)`.
///
/// An item is kept if ANY configured `keep_*` rule (`keep_last`, `keep_daily`,
/// `keep_weekly`) selects it. Among remaining items, if `max_age_days` is set,
/// only items older than `now - max_age_days` are deleted; otherwise all
/// non-kept items are deleted.
pub fn plan_retention(
    mut candidates: Vec<RetentionCandidate>,
    req: &RetentionApplyReq,
    now: DateTime<Utc>,
) -> Result<(Vec<RetentionCandidate>, Vec<RetentionCandidate>), ApiError> {
    if req.keep_last.is_none()
        && req.max_age_days.is_none()
        && req.keep_daily.is_none()
        && req.keep_weekly.is_none()
    {
        return Err(ApiError::bad_request(
            "INVALID_POLICY",
            "at least one of keep_last, max_age_days, keep_daily, or keep_weekly must be set",
        ));
    }

    // Sort newest-first so index 0 is the most recent item.
    match req.sort_by.as_str() {
        "name" => candidates.sort_by(|a, b| b.name.cmp(&a.name)),
        "mtime" => candidates.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.name.cmp(&a.name))),
        other => {
            return Err(ApiError::bad_request(
                "INVALID_POLICY",
                format!("invalid sort_by {other:?}; expected 'name' or 'mtime'"),
            ));
        }
    }

    let mut keep_indices: HashSet<usize> = HashSet::new();

    if let Some(n) = req.keep_last {
        for i in 0..n.min(candidates.len()) {
            keep_indices.insert(i);
        }
    }

    if let Some(days) = req.keep_daily {
        let mut seen_days: HashMap<(i32, u32, u32), usize> = HashMap::new();
        for (i, c) in candidates.iter().enumerate() {
            let key = (c.mtime.year(), c.mtime.month(), c.mtime.day());
            if !seen_days.contains_key(&key) && seen_days.len() < days {
                seen_days.insert(key, i);
                keep_indices.insert(i);
            }
        }
    }

    if let Some(weeks) = req.keep_weekly {
        let mut seen_weeks: HashMap<(i32, u32), usize> = HashMap::new();
        for (i, c) in candidates.iter().enumerate() {
            let iso = c.mtime.iso_week();
            let key = (iso.year(), iso.week());
            if !seen_weeks.contains_key(&key) && seen_weeks.len() < weeks {
                seen_weeks.insert(key, i);
                keep_indices.insert(i);
            }
        }
    }

    let age_cutoff = req
        .max_age_days
        .map(|d| now - Duration::days(d as i64));

    let mut kept = Vec::new();
    let mut to_delete = Vec::new();
    for (i, c) in candidates.into_iter().enumerate() {
        if keep_indices.contains(&i) {
            kept.push(c);
        } else if let Some(cutoff) = age_cutoff {
            if c.mtime < cutoff {
                to_delete.push(c);
            } else {
                kept.push(c);
            }
        } else {
            to_delete.push(c);
        }
    }

    Ok((kept, to_delete))
}

/// `POST /api/retention/apply` — evaluate and optionally execute a retention policy under `prefix`.
pub async fn apply(
    State(st): State<AppState>,
    Json(req): Json<RetentionApplyReq>,
) -> Result<Json<Value>, ApiError> {
    let want_dirs = match req.unit.as_str() {
        "dirs" => true,
        "files" => false,
        other => {
            return Err(ApiError::bad_request(
                "INVALID_POLICY",
                format!("invalid unit {other:?}; expected 'dirs' or 'files'"),
            ));
        }
    };
    let (abs, rel) = paths::resolve(&st.root, &req.prefix)?;
    let meta = tokio::fs::metadata(&abs).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ApiError::not_found(if rel.is_empty() { "/" } else { &rel }),
        _ => ApiError::internal(e),
    })?;
    if !meta.is_dir() {
        return Err(ApiError::bad_request("NOT_A_DIR", format!("{rel} is not a directory")));
    }

    let walk_abs = abs.clone();
    let walk_rel = rel.clone();
    let glob = req.match_glob.clone();
    let candidates = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<RetentionCandidate>> {
        let mut out = Vec::new();
        for de in std::fs::read_dir(&walk_abs)? {
            let de = de?;
            let name = de.file_name().to_string_lossy().into_owned();
            if list::hidden(&name) {
                continue;
            }
            if let Some(pat) = glob.as_deref() {
                if !glob_match(pat, &name) {
                    continue;
                }
            }
            let m = de.metadata()?;
            if m.is_dir() != want_dirs {
                continue;
            }
            let mtime: DateTime<Utc> = m.modified().map(DateTime::<Utc>::from).unwrap_or_else(|_| Utc::now());
            let child_rel = if walk_rel.is_empty() {
                name.clone()
            } else {
                format!("{walk_rel}/{name}")
            };
            out.push(RetentionCandidate {
                name,
                path: child_rel,
                is_dir: m.is_dir(),
                mtime,
                abs: de.path(),
            });
        }
        Ok(out)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;

    let (kept, to_delete) = plan_retention(candidates, &req, Utc::now())?;

    let mut files_removed = 0u64;
    let mut dirs_removed = 0u64;
    let mut bytes_freed = 0u64;

    if !req.dry_run {
        for item in &to_delete {
            if item.is_dir {
                let (f, d, b) = files::delete_dir_subtree(&st, &item.abs, &item.path, false).await?;
                files_removed += f;
                dirs_removed += d;
                bytes_freed += b;
            } else {
                let sz = tokio::fs::metadata(&item.abs).await.map(|m| m.len()).unwrap_or(0);
                let cached_sha = st.checksum_cache.get_cached_sha256(&item.abs).await;
                st.checksum_cache.invalidate(&item.abs).await;
                st.invalidate_caches(&item.abs).await;
                if tokio::fs::remove_file(&item.abs).await.is_ok() {
                    files_removed += 1;
                    bytes_freed += sz;
                    if let Some(sha) = cached_sha {
                        st.dedup.maybe_gc_hash(&sha).await;
                    }
                    st.publish(events::DELETED, &item.path, false, None, None);
                    if let Some(cluster) = &st.cluster {
                        cluster.clone().replicate_delete_bg(item.path.clone(), false);
                    }
                }
            }
        }
    }

    let kept_paths: Vec<&str> = kept.iter().map(|c| c.path.as_str()).collect();
    let deleted_paths: Vec<&str> = to_delete.iter().map(|c| c.path.as_str()).collect();

    Ok(Json(json!({
        "prefix": rel,
        "dry_run": req.dry_run,
        "kept": kept_paths,
        "deleted": deleted_paths,
        "files_removed": files_removed,
        "dirs_removed": dirs_removed,
        "bytes_freed": bytes_freed
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(name: &str, days_ago: i64, now: DateTime<Utc>) -> RetentionCandidate {
        RetentionCandidate {
            name: name.to_string(),
            path: format!("snaps/{name}"),
            is_dir: true,
            mtime: now - Duration::days(days_ago),
            abs: PathBuf::from(format!("/tmp/{name}")),
        }
    }

    #[test]
    fn glob_matches_prefix_suffix_and_middle() {
        assert!(glob_match("2026-*", "2026-12-05"));
        assert!(!glob_match("2026-*", "2025-12-05"));
        assert!(glob_match("*.tar.zst", "backup.tar.zst"));
        assert!(glob_match("snap-*-ok", "snap-2026-ok"));
        assert!(!glob_match("snap-*-ok", "snap-2026-bad"));
    }

    #[test]
    fn plan_retention_keep_last_and_age() {
        let now = Utc::now();
        let items = vec![
            cand("2026-01-01", 20, now),
            cand("2026-01-02", 15, now),
            cand("2026-01-03", 5, now),
            cand("2026-01-04", 2, now),
            cand("2026-01-05", 1, now),
        ];
        let req = RetentionApplyReq {
            prefix: "snaps".into(),
            unit: "dirs".into(),
            match_glob: None,
            sort_by: "name".into(),
            keep_last: Some(2),
            max_age_days: Some(10),
            keep_daily: None,
            keep_weekly: None,
            dry_run: true,
        };
        let (kept, del) = plan_retention(items, &req, now).unwrap();
        let kept_names: Vec<&str> = kept.iter().map(|c| c.name.as_str()).collect();
        let del_names: Vec<&str> = del.iter().map(|c| c.name.as_str()).collect();
        // 05, 04 kept by keep_last; 03 kept because 5d < 10d; 02 & 01 deleted.
        assert_eq!(kept_names, vec!["2026-01-05", "2026-01-04", "2026-01-03"]);
        assert_eq!(del_names, vec!["2026-01-02", "2026-01-01"]);
    }
}
