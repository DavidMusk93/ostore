//! Bearer-token auth middleware with optional Scoped Prefix Capability Tokens.
//!
//! Accepts `Authorization: Bearer <token>`, `?token=<token>` (for browser
//! `<video src>` / `EventSource`), or `ostore_sess=<session>` cookies.
//!
//! In addition to the primary root token (`OSTORE_TOKEN`), operators may
//! configure least-privilege prefix tokens via `OSTORE_SCOPED_TOKENS`:
//!   `tok_datasets:r:datasets,tok_ckpt:rw:checkpoints,tok_media:rw:xstream/media`
//! Scoped tokens are restricted to object paths under their configured prefix
//! and cannot access cluster/admin endpoints.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::AppState;
use crate::error::ApiError;

/// Permission level granted to a scoped token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopePerm {
    ReadOnly,
    ReadWrite,
}

/// A least-privilege bearer token scoped to one path prefix.
#[derive(Debug, Clone)]
pub struct ScopedToken {
    pub token: String,
    pub perm: ScopePerm,
    pub prefix: String,
}

/// Collection of configured scoped prefix tokens.
#[derive(Debug, Clone, Default)]
pub struct ScopedTokenStore {
    tokens: Vec<ScopedToken>,
}

impl ScopedTokenStore {
    /// Parse `OSTORE_SCOPED_TOKENS` (`token:r|rw:prefix,token2:rw:prefix2`).
    pub fn from_env() -> Self {
        let raw = std::env::var("OSTORE_SCOPED_TOKENS").unwrap_or_default();
        Self::parse(&raw)
    }

    /// Parse comma-separated `token:perm:prefix` entries.
    pub fn parse(raw: &str) -> Self {
        let mut tokens = Vec::new();
        for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let mut parts = item.splitn(3, ':');
            let Some(tok) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(perm_str) = parts.next().map(str::trim) else {
                continue;
            };
            let Some(prefix_raw) = parts.next().map(str::trim) else {
                continue;
            };
            let perm = match perm_str {
                "r" | "ro" | "read" => ScopePerm::ReadOnly,
                "rw" | "write" => ScopePerm::ReadWrite,
                _ => continue,
            };
            let prefix = prefix_raw.trim_matches('/').to_string();
            if prefix.is_empty() {
                continue;
            }
            tokens.push(ScopedToken {
                token: tok.to_string(),
                perm,
                prefix,
            });
        }
        Self { tokens }
    }

    /// Find a matching scoped token using constant-time byte comparison.
    pub fn find(&self, candidate: &str) -> Option<&ScopedToken> {
        self.tokens.iter().find(|t| ct_eq(t.token.as_bytes(), candidate.as_bytes()))
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn prefix_matches(prefix: &str, rel_path: &str) -> bool {
    if prefix == "*" {
        return true;
    }
    let clean = rel_path.trim_matches('/');
    clean == prefix || clean.starts_with(&format!("{prefix}/"))
}

/// Extract the target object path from an `/api/*` request URI if it is a data-plane route.
/// Returns `None` for control/admin routes (which scoped tokens are never allowed to call).
fn extract_data_path(uri_path: &str, query: Option<&str>) -> Option<String> {
    for base in ["/api/files/", "/api/stat/", "/api/thumb/"] {
        if let Some(rest) = uri_path.strip_prefix(base) {
            let decoded = urlencoding::decode(rest).ok()?.into_owned();
            return Some(decoded);
        }
    }
    if uri_path == "/api/list" || uri_path == "/api/upload" || uri_path == "/api/mkdir" {
        let q = query.unwrap_or("");
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("path=").or_else(|| pair.strip_prefix("prefix=")) {
                let decoded = urlencoding::decode(v).ok()?.into_owned();
                return Some(decoded);
            }
        }
        return Some(String::new());
    }
    None
}

/// Check whether `scope` permits `method` against `(uri_path, query)`.
pub fn is_scoped_allowed(scope: &ScopedToken, method: &Method, uri_path: &str, query: Option<&str>) -> bool {
    let is_read = matches!(*method, Method::GET | Method::HEAD);
    if !is_read && scope.perm == ScopePerm::ReadOnly {
        return false;
    }
    let Some(target_path) = extract_data_path(uri_path, query) else {
        return false;
    };
    prefix_matches(&scope.prefix, &target_path)
}

pub async fn require_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let candidate = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
        .or_else(|| req.uri().query().and_then(query_token));

    if let Some(tok) = candidate.as_deref() {
        // 1. Primary root token or verified TOTP session -> full access.
        if ct_eq(tok.as_bytes(), state.token.as_bytes()) || state.sessions.verify_session(tok).await {
            return Ok(next.run(req).await);
        }
        // 2. Scoped prefix token -> enforce method + prefix boundary.
        if let Some(scope) = state.scoped_tokens.find(tok) {
            if is_scoped_allowed(scope, req.method(), req.uri().path(), req.uri().query()) {
                return Ok(next.run(req).await);
            }
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "SCOPE_DENIED",
                format!("token not authorized for {} {}", req.method(), req.uri().path()),
            ));
        }
    }

    // 3. Check Cookie (ostore_sess=...)
    if let Some(cookie_hdr) = req.headers().get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for cookie in cookie_hdr.split(';') {
            let trimmed = cookie.trim();
            if let Some(sess) = trimmed.strip_prefix("ostore_sess=") {
                if state.sessions.verify_session(sess).await {
                    return Ok(next.run(req).await);
                }
            }
        }
    }

    Err(ApiError::unauthorized())
}

/// Extract and percent-decode the `token` query parameter, if present.
fn query_token(query: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some(v) = pair.strip_prefix("token=") {
            return urlencoding::decode(v).ok().map(|c| c.into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_tokens_enforce_prefix_and_method() {
        let store = ScopedTokenStore::parse(
            "tok_ds:r:datasets,tok_ckpt:rw:checkpoints,tok_media:rw:xstream/media",
        );

        let ds = store.find("tok_ds").unwrap();
        assert!(is_scoped_allowed(ds, &Method::GET, "/api/files/datasets/shard-00.parquet", None));
        assert!(is_scoped_allowed(ds, &Method::HEAD, "/api/files/datasets/shard-00.parquet", None));
        assert!(!is_scoped_allowed(ds, &Method::PUT, "/api/files/datasets/shard-00.parquet", None));
        assert!(!is_scoped_allowed(ds, &Method::GET, "/api/files/xstream/media/a.mp4", None));
        assert!(!is_scoped_allowed(ds, &Method::GET, "/api/cluster/status", None));

        let ckpt = store.find("tok_ckpt").unwrap();
        assert!(is_scoped_allowed(ckpt, &Method::PUT, "/api/files/checkpoints/step-1000.pt", None));
        assert!(is_scoped_allowed(ckpt, &Method::GET, "/api/list", Some("path=checkpoints")));
        assert!(!is_scoped_allowed(ckpt, &Method::GET, "/api/list", Some("path=clipvault")));
        assert!(!is_scoped_allowed(ckpt, &Method::DELETE, "/api/files/datasets/shard-00.parquet", None));
    }
}
