//! Agent feedback loop routes:
//!
//! - `POST   /api/feedback`       — submit friction, bug, perf issue, or feature gap
//! - `GET    /api/feedback`       — list feedback items (filterable by `?status=`, `?kind=`, `?limit=`)
//! - `PATCH  /api/feedback/{id}`  — update status (`open`|`acknowledged`|`resolved`|`wontfix`) & resolution
//! - `DELETE /api/feedback/{id}`  — remove a feedback entry
//!
//! Persisted atomically under `<root>/.ostore/feedback.json` so feedback
//! survives restarts and enables a closed-loop self-iterating service where
//! agents report gaps instead of silently reinventing workarounds.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::RwLock;

use crate::AppState;
use crate::error::ApiError;
use crate::paths::META_DIR;

const FEEDBACK_FILE: &str = "feedback.json";
const MAX_ITEMS: usize = 500;
const MAX_TITLE_LEN: usize = 200;
const MAX_TEXT_LEN: usize = 8192;

static FB_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackItem {
    pub id: String,
    #[serde(default)]
    pub agent: Option<String>,
    pub kind: String,
    pub severity: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    pub title: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub workaround: Option<String>,
    pub status: String,
    #[serde(default)]
    pub resolution: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct FeedbackStore {
    file: PathBuf,
    items: RwLock<Vec<FeedbackItem>>,
}

impl FeedbackStore {
    pub fn load(root: &Path) -> Self {
        let file = root.join(META_DIR).join(FEEDBACK_FILE);
        let items = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<FeedbackItem>>(&b).ok())
            .unwrap_or_default();
        Self { file, items: RwLock::new(items) }
    }

    fn persist_sync(file: &Path, items: &[FeedbackItem]) -> std::io::Result<()> {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let seq = FB_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = PathBuf::from(format!("{}.tmp-{}-{seq}", file.display(), std::process::id()));
        let bytes = serde_json::to_vec_pretty(items)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, file)?;
        Ok(())
    }
}

fn normalize_kind(v: Option<&str>) -> Result<String, ApiError> {
    let k = v.unwrap_or("bug").trim().to_ascii_lowercase();
    match k.as_str() {
        "bug" | "perf" | "feature" | "dx" | "question" => Ok(k),
        _ => Err(ApiError::bad_request(
            "INVALID_KIND",
            "kind must be one of: bug, perf, feature, dx, question",
        )),
    }
}

fn normalize_severity(v: Option<&str>) -> Result<String, ApiError> {
    let s = v.unwrap_or("medium").trim().to_ascii_lowercase();
    match s.as_str() {
        "low" | "medium" | "high" | "critical" => Ok(s),
        _ => Err(ApiError::bad_request(
            "INVALID_SEVERITY",
            "severity must be one of: low, medium, high, critical",
        )),
    }
}

fn normalize_status(v: &str) -> Result<String, ApiError> {
    let s = v.trim().to_ascii_lowercase();
    match s.as_str() {
        "open" | "acknowledged" | "resolved" | "wontfix" => Ok(s),
        _ => Err(ApiError::bad_request(
            "INVALID_STATUS",
            "status must be one of: open, acknowledged, resolved, wontfix",
        )),
    }
}

fn clean_opt(v: Option<String>, max_len: usize) -> Option<String> {
    v.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(max_len).collect())
}

#[derive(Debug, Deserialize)]
pub struct CreateFeedbackReq {
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    title: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    workaround: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListFeedbackQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateFeedbackReq {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    resolution: Option<String>,
}

/// `POST /api/feedback` — submit agent friction, bug, perf issue, or feature gap.
pub async fn create(
    State(st): State<AppState>,
    Json(req): Json<CreateFeedbackReq>,
) -> Result<Json<FeedbackItem>, ApiError> {
    let title = req.title.trim().to_string();
    if title.is_empty() {
        return Err(ApiError::bad_request("EMPTY_TITLE", "title must not be empty"));
    }
    if title.chars().count() > MAX_TITLE_LEN {
        return Err(ApiError::bad_request(
            "TITLE_TOO_LONG",
            format!("title must be at most {MAX_TITLE_LEN} characters"),
        ));
    }
    let kind = normalize_kind(req.kind.as_deref())?;
    let severity = normalize_severity(req.severity.as_deref())?;
    let now = Utc::now();
    let seq = FB_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("fb-{}-{seq}", now.timestamp_micros());

    let item = FeedbackItem {
        id: id.clone(),
        agent: clean_opt(req.agent, 128),
        kind: kind.clone(),
        severity: severity.clone(),
        endpoint: clean_opt(req.endpoint, 256),
        title: title.clone(),
        detail: clean_opt(req.detail, MAX_TEXT_LEN),
        workaround: clean_opt(req.workaround, MAX_TEXT_LEN),
        status: "open".to_string(),
        resolution: None,
        created_at: now,
        updated_at: now,
    };

    let mut lock = st.feedback.items.write().await;
    lock.push(item.clone());
    if lock.len() > MAX_ITEMS {
        let excess = lock.len() - MAX_ITEMS;
        lock.drain(0..excess);
    }
    let snapshot = lock.clone();
    let file = st.feedback.file.clone();
    drop(lock);

    tokio::task::spawn_blocking(move || FeedbackStore::persist_sync(&file, &snapshot))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;

    tracing::warn!(
        feedback_id = %id,
        kind = %kind,
        severity = %severity,
        agent = ?item.agent,
        endpoint = ?item.endpoint,
        title = %title,
        "agent feedback submitted"
    );
    Ok(Json(item))
}

/// `GET /api/feedback?status=open|resolved|all&kind=&limit=` — list feedback items (newest first).
pub async fn list(
    State(st): State<AppState>,
    Query(q): Query<ListFeedbackQuery>,
) -> Result<Json<Value>, ApiError> {
    let status_filter = q.status.as_deref().map(|s| s.trim().to_ascii_lowercase());
    let kind_filter = q.kind.as_deref().map(|s| s.trim().to_ascii_lowercase());
    let limit = q.limit.unwrap_or(100).clamp(1, MAX_ITEMS);

    let lock = st.feedback.items.read().await;
    let total = lock.len();
    let open_count = lock.iter().filter(|i| i.status == "open").count();

    let filtered: Vec<FeedbackItem> = lock
        .iter()
        .rev()
        .filter(|i| match status_filter.as_deref() {
            None | Some("") | Some("all") => true,
            Some(s) => i.status == s,
        })
        .filter(|i| match kind_filter.as_deref() {
            None | Some("") | Some("all") => true,
            Some(k) => i.kind == k,
        })
        .take(limit)
        .cloned()
        .collect();

    Ok(Json(json!({
        "total": total,
        "open": open_count,
        "items": filtered
    })))
}

/// `PATCH /api/feedback/{id}` — update status and/or resolution note.
pub async fn update(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<UpdateFeedbackReq>,
) -> Result<Json<FeedbackItem>, ApiError> {
    let new_status = match req.status.as_deref() {
        Some(s) => Some(normalize_status(s)?),
        None => None,
    };
    let new_resolution = clean_opt(req.resolution, MAX_TEXT_LEN);

    let mut lock = st.feedback.items.write().await;
    let Some(item) = lock.iter_mut().find(|i| i.id == id) else {
        return Err(ApiError::not_found(format!("feedback {id}")));
    };
    if let Some(s) = new_status {
        item.status = s;
    }
    if let Some(r) = new_resolution {
        item.resolution = Some(r);
    }
    item.updated_at = Utc::now();
    let updated = item.clone();
    let snapshot = lock.clone();
    let file = st.feedback.file.clone();
    drop(lock);

    tokio::task::spawn_blocking(move || FeedbackStore::persist_sync(&file, &snapshot))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;

    tracing::info!(feedback_id = %id, status = %updated.status, "agent feedback updated");
    Ok(Json(updated))
}

/// `DELETE /api/feedback/{id}` — remove a feedback entry.
pub async fn delete(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let mut lock = st.feedback.items.write().await;
    let before = lock.len();
    lock.retain(|i| i.id != id);
    if lock.len() == before {
        return Err(ApiError::not_found(format!("feedback {id}")));
    }
    let snapshot = lock.clone();
    let file = st.feedback.file.clone();
    drop(lock);

    tokio::task::spawn_blocking(move || FeedbackStore::persist_sync(&file, &snapshot))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;

    Ok(Json(json!({ "deleted": id })))
}
