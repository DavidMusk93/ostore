//! Google Drive Trash endpoints. No local disk is used; deleted files on
//! GDrive-replicated prefixes are moved to Google Drive's native Trash
//! (30-day Google Drive retention). Full-token only.
//!
//! - `GET    /api/trash`              list trashed items in Google Drive
//! - `POST   /api/trash/{id}/restore` untrash an item in Google Drive
//! - `DELETE /api/trash/{id}`         permanently delete an item from Google Drive Trash

use axum::Json;
use axum::extract::{Path, State};
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiError;

fn valid_drive_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn require_gdrive(st: &AppState) -> Result<std::sync::Arc<crate::cluster::gdrive::GDriveClient>, ApiError> {
    let cluster = st
        .cluster
        .as_ref()
        .ok_or_else(|| ApiError::conflict("GDRIVE_UNAVAILABLE", "cluster/Google Drive is not configured"))?;
    cluster
        .gdrive_client()
        .await
        .ok_or_else(|| ApiError::conflict("GDRIVE_UNAVAILABLE", "Google Drive is not connected"))
}

pub async fn list(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let Some(cluster) = &st.cluster else {
        return Ok(Json(json!({ "enabled": false, "backend": "none", "total_bytes": 0, "entries": [] })));
    };
    let Some(gdrive) = cluster.gdrive_client().await else {
        return Ok(Json(json!({ "enabled": false, "backend": "none", "total_bytes": 0, "entries": [] })));
    };
    let entries = gdrive.list_trashed().await.map_err(ApiError::internal)?;
    let total: u64 = entries.iter().map(|e| e.size).sum();
    Ok(Json(json!({
        "enabled": true,
        "backend": "gdrive",
        "retention_days": 30,
        "total_bytes": total,
        "entries": entries,
    })))
}

pub async fn restore(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    if !valid_drive_id(&id) {
        return Err(ApiError::bad_path("invalid Google Drive file id"));
    }
    let gdrive = require_gdrive(&st).await?;
    gdrive.restore_trashed(&id).await.map_err(|e| {
        if e.contains("not found") {
            ApiError::not_found(format!("gdrive trash item {id}"))
        } else {
            ApiError::internal(e)
        }
    })?;
    if let Some(cluster) = &st.cluster {
        cluster.invalidate_topology_cache().await;
    }
    tracing::info!(gdrive_id = %id, "restored item from Google Drive Trash");
    Ok(Json(json!({ "restored": id, "backend": "gdrive" })))
}

pub async fn purge(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    if !valid_drive_id(&id) {
        return Err(ApiError::bad_path("invalid Google Drive file id"));
    }
    let gdrive = require_gdrive(&st).await?;
    gdrive.purge_trashed(&id).await.map_err(|e| {
        if e.contains("not found") {
            ApiError::not_found(format!("gdrive trash item {id}"))
        } else {
            ApiError::internal(e)
        }
    })?;
    tracing::info!(gdrive_id = %id, "permanently purged item from Google Drive Trash");
    Ok(Json(json!({ "purged": id, "backend": "gdrive" })))
}
