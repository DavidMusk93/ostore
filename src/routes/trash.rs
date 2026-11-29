//! Trash (soft-delete) endpoints. Full-token only: scoped tokens are refused
//! for any route they are not explicitly allowed on.
//!
//! - `GET    /api/trash`              list entries, newest first
//! - `POST   /api/trash/{id}/restore` move an entry back to its original path
//! - `DELETE /api/trash/{id}`         remove an entry permanently

use std::io::ErrorKind;

use axum::Json;
use axum::extract::{Path, State};
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::{AppState, events, paths, trash};

fn trash_err(e: std::io::Error, id: &str) -> ApiError {
    match e.kind() {
        ErrorKind::NotFound => ApiError::not_found(format!("trash entry {id}")),
        ErrorKind::AlreadyExists => {
            ApiError::conflict("RESTORE_CONFLICT", "something already exists at the original path; move it away first")
        }
        _ => ApiError::internal(e),
    }
}

pub async fn list(State(st): State<AppState>) -> Json<Value> {
    let entries = st.trash.list().await;
    let total: u64 = entries.iter().map(|e| e.size).sum();
    Json(json!({
        "enabled": st.trash.enabled(),
        "retention_days": st.trash.retention_days(),
        "total_bytes": total,
        "entries": entries,
    }))
}

pub async fn restore(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let entry = st.trash.get(&id).await.ok_or_else(|| ApiError::not_found(format!("trash entry {id}")))?;
    let (abs, rel) = paths::resolve_nonroot(&st.root, &entry.path)?;
    let entry = st.trash.restore(&id, &abs).await.map_err(|e| trash_err(e, &id))?;
    st.invalidate_caches(&abs).await;
    st.publish(if entry.is_dir { events::MKDIR } else { events::CREATED }, &rel, entry.is_dir, Some(entry.size), None);
    // Peers trashed their own copies when the delete replicated, so push the
    // restored files back out.
    if let Some(cluster) = &st.cluster {
        let files = tokio::task::spawn_blocking({
            let abs = abs.clone();
            let rel = rel.clone();
            move || trash::list_files(&abs, &rel)
        })
        .await
        .unwrap_or_default();
        for (file_abs, file_rel) in files {
            cluster.clone().replicate_put_bg(file_rel, file_abs);
        }
    }
    tracing::info!(path = %rel, trash_id = %id, "object restored from trash");
    Ok(Json(json!({ "restored": rel, "is_dir": entry.is_dir })))
}

pub async fn purge(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let entry = st.trash.purge(&id).await.map_err(|e| trash_err(e, &id))?;
    let gc = st.dedup.gc().await;
    tracing::info!(path = %entry.path, trash_id = %id, cas_freed = gc.removed, "trash entry purged");
    Ok(Json(json!({ "purged": entry.path, "id": id })))
}
