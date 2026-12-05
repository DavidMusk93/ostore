//! Runtime prefix-scoped token management routes (root-token-only):
//! - `POST   /api/tokens`      — mint a new scoped capability token
//! - `GET    /api/tokens`      — list token metadata (never exposes secrets)
//! - `DELETE /api/tokens/{id}` — immediately revoke a token

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::{AuthPrincipal, ScopePerm};
use crate::error::ApiError;

#[derive(Deserialize)]
pub struct CreateTokenReq {
    #[serde(default)]
    pub label: String,
    pub perm: ScopePerm,
    pub prefixes: Vec<String>,
    #[serde(default)]
    pub expires_in_secs: Option<u64>,
}

/// `POST /api/tokens` — mint a new prefix-scoped token (root-only).
pub async fn create(
    State(st): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateTokenReq>,
) -> Result<Response, ApiError> {
    principal.require_root()?;
    let (info, plaintext) = st
        .scoped_tokens
        .create(req.label, req.perm, req.prefixes, req.expires_in_secs)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": info.id,
            "token": plaintext,
            "label": info.label,
            "perm": info.perm,
            "prefixes": info.prefixes,
            "created_at": info.created_at,
            "expires_at": info.expires_at,
        })),
    )
        .into_response())
}

/// `GET /api/tokens` — list minted tokens (metadata only, root-only).
pub async fn list(
    State(st): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Result<Json<Value>, ApiError> {
    principal.require_root()?;
    let tokens = st.scoped_tokens.list().await;
    Ok(Json(json!({ "tokens": tokens })))
}

/// `DELETE /api/tokens/{id}` — revoke a runtime scoped token (root-only).
pub async fn revoke(
    State(st): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    principal.require_root()?;
    if !st.scoped_tokens.revoke(&id).await? {
        return Err(ApiError::not_found(format!("token {id}")));
    }
    Ok(Json(json!({ "revoked": id })))
}
