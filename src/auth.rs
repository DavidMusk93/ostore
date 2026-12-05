//! Bearer-token auth middleware with hardened Prefix-Scoped Capability Tokens.
//!
//! Accepts `Authorization: Bearer <token>`, `?token=<token>` (for browser
//! `<video src>` / `EventSource`), or `ostore_sess=<session>` cookies.
//!
//! Least-privilege prefix tokens can be configured either via:
//! 1. Environment variable `OSTORE_SCOPED_TOKENS`:
//!    `tok_datasets:r:datasets,tok_ckpt:rw:checkpoints,tok_media:rw:xstream/media`
//! 2. Runtime CRUD (`POST/GET/DELETE /api/tokens`, root-token-only), persisted
//!    with SHA-256 hashed secrets in `<root>/.ostore/tokens.json`.
//!
//! All target paths are normalized through `paths::resolve` before prefix
//! matching to prevent `..` traversal bypasses.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::AppState;
use crate::error::ApiError;
use crate::paths;

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(0);

/// Permission level granted to a scoped token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScopePerm {
    #[serde(alias = "r", alias = "ro", alias = "read")]
    ReadOnly,
    #[serde(alias = "rw", alias = "write")]
    ReadWrite,
}

/// Authenticated principal injected into request extensions by `require_auth`.
#[derive(Debug, Clone)]
pub enum AuthPrincipal {
    Root,
    Scoped {
        perm: ScopePerm,
        prefixes: Vec<String>,
    },
}

impl AuthPrincipal {
    pub fn is_root(&self) -> bool {
        matches!(self, AuthPrincipal::Root)
    }

    pub fn require_root(&self) -> Result<(), ApiError> {
        if self.is_root() {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "SCOPE_DENIED",
                "endpoint requires root token",
            ))
        }
    }

    pub fn require_read(&self, rel: &str) -> Result<(), ApiError> {
        match self {
            AuthPrincipal::Root => Ok(()),
            AuthPrincipal::Scoped { prefixes, .. } => {
                if prefixes_match(prefixes, rel) {
                    Ok(())
                } else {
                    Err(ApiError::new(
                        StatusCode::FORBIDDEN,
                        "SCOPE_DENIED",
                        format!("token not authorized to read {rel:?}"),
                    ))
                }
            }
        }
    }

    pub fn require_write(&self, rel: &str) -> Result<(), ApiError> {
        match self {
            AuthPrincipal::Root => Ok(()),
            AuthPrincipal::Scoped { perm, prefixes } => {
                if *perm != ScopePerm::ReadWrite {
                    return Err(ApiError::new(
                        StatusCode::FORBIDDEN,
                        "SCOPE_DENIED",
                        "read-only token cannot write",
                    ));
                }
                if prefixes_match(prefixes, rel) {
                    Ok(())
                } else {
                    Err(ApiError::new(
                        StatusCode::FORBIDDEN,
                        "SCOPE_DENIED",
                        format!("token not authorized to write {rel:?}"),
                    ))
                }
            }
        }
    }
}

/// A least-privilege bearer token scoped to one or more path prefixes.
#[derive(Debug, Clone)]
pub struct ScopedToken {
    pub token: String,
    pub perm: ScopePerm,
    pub prefix: String,
}

/// Persisted runtime token record (only SHA-256 hash of secret is stored).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredToken {
    pub id: String,
    pub label: String,
    pub token_sha256: String,
    pub perm: ScopePerm,
    pub prefixes: Vec<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
}

/// Public metadata returned by `GET /api/tokens` (never contains raw token or hash).
#[derive(Debug, Clone, Serialize)]
pub struct TokenInfo {
    pub id: String,
    pub label: String,
    pub perm: ScopePerm,
    pub prefixes: Vec<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

impl From<&StoredToken> for TokenInfo {
    fn from(t: &StoredToken) -> Self {
        Self {
            id: t.id.clone(),
            label: t.label.clone(),
            perm: t.perm,
            prefixes: t.prefixes.clone(),
            created_at: t.created_at,
            expires_at: t.expires_at,
        }
    }
}

/// Collection of env-configured AND runtime-persisted scoped prefix tokens.
pub struct ScopedTokenStore {
    env_tokens: Vec<ScopedToken>,
    file_path: Option<PathBuf>,
    stored: RwLock<Vec<StoredToken>>,
}

impl Default for ScopedTokenStore {
    fn default() -> Self {
        Self {
            env_tokens: Vec::new(),
            file_path: None,
            stored: RwLock::new(Vec::new()),
        }
    }
}

impl ScopedTokenStore {
    /// Load env-configured `OSTORE_SCOPED_TOKENS` + persisted `<root>/.ostore/tokens.json`.
    pub fn load(root: &Path) -> Self {
        let env_raw = std::env::var("OSTORE_SCOPED_TOKENS").unwrap_or_default();
        let env_tokens = Self::parse(&env_raw).env_tokens;
        let file_path = root.join(paths::META_DIR).join("tokens.json");
        let stored_vec: Vec<StoredToken> = std::fs::read(&file_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            env_tokens,
            file_path: Some(file_path),
            stored: RwLock::new(stored_vec),
        }
    }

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
        Self {
            env_tokens: tokens,
            file_path: None,
            stored: RwLock::new(Vec::new()),
        }
    }

    /// Find a matching env-configured scoped token using constant-time byte comparison.
    pub fn find(&self, candidate: &str) -> Option<&ScopedToken> {
        self.env_tokens
            .iter()
            .find(|t| ct_eq(t.token.as_bytes(), candidate.as_bytes()))
    }

    /// Match either an env-configured or persisted runtime token.
    /// Returns `Some((perm, prefixes))` if valid and not expired.
    pub async fn authenticate(&self, candidate: &str) -> Option<(ScopePerm, Vec<String>)> {
        if let Some(t) = self.find(candidate) {
            return Some((t.perm, vec![t.prefix.clone()]));
        }
        let cand_hash = hex::encode(Sha256::digest(candidate.as_bytes()));
        let now = Utc::now();
        let guard = self.stored.read().await;
        for t in guard.iter() {
            if ct_eq(t.token_sha256.as_bytes(), cand_hash.as_bytes()) {
                if let Some(exp) = t.expires_at {
                    if now >= exp {
                        return None;
                    }
                }
                return Some((t.perm, t.prefixes.clone()));
            }
        }
        None
    }

    /// Mint a new runtime scoped token and persist it. Returns `(TokenInfo, plaintext_token)`.
    pub async fn create(
        &self,
        label: String,
        perm: ScopePerm,
        prefixes: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> Result<(TokenInfo, String), ApiError> {
        let mut clean_prefixes = Vec::with_capacity(prefixes.len());
        for p in prefixes {
            let trimmed = p.trim();
            if trimmed == "*" {
                clean_prefixes.push("*".to_string());
                continue;
            }
            let (_, norm) = paths::resolve(Path::new("/"), trimmed)?;
            if norm.is_empty() {
                return Err(ApiError::bad_path("scoped token prefix cannot be empty (use '*' for wildcard)"));
            }
            clean_prefixes.push(norm);
        }
        if clean_prefixes.is_empty() {
            return Err(ApiError::bad_request("INVALID_TOKEN", "at least one prefix is required"));
        }

        let now = Utc::now();
        let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("tok_{:x}_{seq}", now.timestamp_micros());
        // Generate cryptographically-mixed 256-bit secret using OS randomness (/dev/urandom) + timestamp fallback.
        let mut raw_bytes = [0u8; 32];
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            use std::io::Read;
            let _ = f.read_exact(&mut raw_bytes);
        } else {
            let mut h = Sha256::new();
            h.update(id.as_bytes());
            h.update(std::process::id().to_le_bytes());
            raw_bytes.copy_from_slice(&h.finalize());
        }
        let plaintext = format!("ost_{}", hex::encode(raw_bytes));
        let token_sha256 = hex::encode(Sha256::digest(plaintext.as_bytes()));
        let expires_at = expires_in_secs.map(|s| now + chrono::Duration::seconds(s as i64));

        let record = StoredToken {
            id,
            label,
            token_sha256,
            perm,
            prefixes: clean_prefixes,
            created_at: now,
            expires_at,
        };
        let info = TokenInfo::from(&record);

        let mut guard = self.stored.write().await;
        guard.push(record);
        self.persist_locked(&guard).await?;
        Ok((info, plaintext))
    }

    pub async fn list(&self) -> Vec<TokenInfo> {
        let guard = self.stored.read().await;
        guard.iter().map(TokenInfo::from).collect()
    }

    pub async fn revoke(&self, id: &str) -> Result<bool, ApiError> {
        let mut guard = self.stored.write().await;
        let before = guard.len();
        guard.retain(|t| t.id != id);
        if guard.len() == before {
            return Ok(false);
        }
        self.persist_locked(&guard).await?;
        Ok(true)
    }

    async fn persist_locked(&self, tokens: &[StoredToken]) -> Result<(), ApiError> {
        let Some(path) = &self.file_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
        }
        let data = serde_json::to_vec_pretty(tokens).map_err(ApiError::internal)?;
        let tmp = PathBuf::from(format!("{}{}tokens", path.display(), crate::TMP_MARKER));
        tokio::fs::write(&tmp, &data).await.map_err(ApiError::internal)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        tokio::fs::rename(&tmp, path).await.map_err(ApiError::internal)?;
        Ok(())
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

pub fn prefixes_match(prefixes: &[String], rel_path: &str) -> bool {
    prefixes.iter().any(|p| prefix_matches(p, rel_path))
}

/// Strip optional `/ostore/api` or `/api` mount prefix so path checks work identically
/// both inside axum's nested router (where mount prefix is stripped) and in unit tests.
fn strip_api_prefix(uri_path: &str) -> &str {
    uri_path
        .strip_prefix("/ostore/api")
        .or_else(|| uri_path.strip_prefix("/api"))
        .unwrap_or(uri_path)
}

fn query_param(query: Option<&str>, keys: &[&str]) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        for k in keys {
            if let Some(v) = pair.strip_prefix(k) {
                return urlencoding::decode(v).ok().map(|c| c.into_owned());
            }
        }
    }
    None
}

enum ScopedRoute {
    /// Route targets a single relative path that must be normalized & matched against prefixes.
    DataPath(String),
    /// Route takes paths in its JSON body; handler enforces `AuthPrincipal` per path.
    BodyChecked,
    /// Content-addressed blob/chunk probe or upload (read-only allowed for HEAD/POST-exists; write for PUT).
    Cas,
    /// Admin / control-plane route — never allowed for scoped tokens.
    Denied,
}

fn classify_route(uri_path: &str, query: Option<&str>, method: &Method) -> ScopedRoute {
    let p = strip_api_prefix(uri_path);
    for base in ["/files/", "/stat/", "/thumb/"] {
        if let Some(rest) = p.strip_prefix(base) {
            return match urlencoding::decode(rest) {
                Ok(decoded) => ScopedRoute::DataPath(decoded.into_owned()),
                Err(_) => ScopedRoute::Denied,
            };
        }
    }
    match p {
        "/list" | "/stat" | "/upload" | "/archive" | "/dir" | "/prune" => {
            let target = query_param(query, &["path=", "prefix="]).unwrap_or_default();
            ScopedRoute::DataPath(target)
        }
        "/events" | "/freshness" => {
            let target = query_param(query, &["prefix=", "path="]).unwrap_or_default();
            ScopedRoute::DataPath(target)
        }
        "/batch" | "/mkdir" | "/move" | "/commit" => ScopedRoute::BodyChecked,
        "/cas/chunks/exists" if *method == Method::POST => ScopedRoute::Cas,
        _ if p.starts_with("/cas/") => ScopedRoute::Cas,
        _ => ScopedRoute::Denied,
    }
}

/// Check whether `(perm, prefixes)` permits `method` against `(uri_path, query)`.
/// Normalizes any target path through `paths::resolve` to prevent `..` traversal bypasses.
pub fn is_scope_allowed(
    perm: ScopePerm,
    prefixes: &[String],
    method: &Method,
    uri_path: &str,
    query: Option<&str>,
) -> bool {
    let p = strip_api_prefix(uri_path);
    let is_read = matches!(*method, Method::GET | Method::HEAD)
        || (p == "/cas/chunks/exists" && *method == Method::POST);
    if !is_read && perm == ScopePerm::ReadOnly {
        return false;
    }
    match classify_route(uri_path, query, method) {
        ScopedRoute::DataPath(raw) => {
            let Ok((_, norm)) = paths::resolve(Path::new("/"), &raw) else {
                return false;
            };
            prefixes_match(prefixes, &norm)
        }
        ScopedRoute::BodyChecked => perm == ScopePerm::ReadWrite,
        ScopedRoute::Cas => true,
        ScopedRoute::Denied => false,
    }
}

/// Convenience wrapper for single-prefix `ScopedToken` (used by unit tests).
pub fn is_scoped_allowed(scope: &ScopedToken, method: &Method, uri_path: &str, query: Option<&str>) -> bool {
    is_scope_allowed(scope.perm, std::slice::from_ref(&scope.prefix), method, uri_path, query)
}

pub async fn require_auth(
    State(state): State<AppState>,
    mut req: Request,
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
            req.extensions_mut().insert(AuthPrincipal::Root);
            return Ok(next.run(req).await);
        }
        // 2. Scoped prefix token (env or persisted runtime) -> enforce method + normalized prefix boundary.
        if let Some((perm, prefixes)) = state.scoped_tokens.authenticate(tok).await {
            if is_scope_allowed(perm, &prefixes, req.method(), req.uri().path(), req.uri().query()) {
                req.extensions_mut().insert(AuthPrincipal::Scoped { perm, prefixes });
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
                    req.extensions_mut().insert(AuthPrincipal::Root);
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
        assert!(is_scoped_allowed(ds, &Method::GET, "/files/datasets/shard-00.parquet", None));
        assert!(is_scoped_allowed(ds, &Method::HEAD, "/api/files/datasets/shard-00.parquet", None));
        assert!(is_scoped_allowed(ds, &Method::GET, "/api/stat", Some("path=datasets/shard-00.parquet")));
        assert!(!is_scoped_allowed(ds, &Method::GET, "/api/list", Some("path=datasets/../secrets")));
        assert!(!is_scoped_allowed(ds, &Method::PUT, "/api/files/datasets/shard-00.parquet", None));
        assert!(!is_scoped_allowed(ds, &Method::GET, "/api/files/xstream/media/a.mp4", None));
        assert!(!is_scoped_allowed(ds, &Method::GET, "/api/cluster/status", None));
        assert!(!is_scoped_allowed(ds, &Method::GET, "/api/tokens", None));

        let ckpt = store.find("tok_ckpt").unwrap();
        assert!(is_scoped_allowed(ckpt, &Method::PUT, "/api/files/checkpoints/step-1000.pt", None));
        assert!(is_scoped_allowed(ckpt, &Method::GET, "/api/list", Some("path=checkpoints")));
        assert!(!is_scoped_allowed(ckpt, &Method::GET, "/api/list", Some("path=clipvault")));
        assert!(!is_scoped_allowed(ckpt, &Method::DELETE, "/api/files/datasets/shard-00.parquet", None));
    }
}
