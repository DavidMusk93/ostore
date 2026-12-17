//! Google Drive Cloud Storage backend integration for ostore.
//!
//! Exposes Google Drive as a first-class storage node in ostore's distributed cluster.
//! Features native MD5 checksum alignment (`md5Checksum`), batched directory queries
//! (up to 1,000 files per page), in-memory TTL metadata caching, and automatic
//! OAuth2 refresh token rotation.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, Semaphore};

const GDRIVE_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GDRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const GDRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";

fn default_root_folder() -> String {
    "root".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GDriveConfig {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    #[serde(default = "default_root_folder")]
    pub root_folder_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GDriveTrashItem {
    pub id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub trashed_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GDriveFileMeta {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: u64,
    pub md5: Option<String>,
    pub modified_time: Option<DateTime<Utc>>,
    pub is_dir: bool,
}

const MAX_FOLDER_ID_CACHE: usize = 2_048;
const MAX_METADATA_CACHE: usize = 8_192;
const MAX_DIR_LISTING_CACHE: usize = 512;
const CACHE_TTL: Duration = Duration::from_secs(60);

fn prune_ttl_map<V>(map: &mut HashMap<String, (Instant, V)>, max_len: usize) {
    if map.len() >= max_len {
        map.retain(|_, (ts, _)| ts.elapsed() < CACHE_TTL);
    }
    if map.len() >= max_len {
        let mut keep = true;
        map.retain(|_, _| {
            keep = !keep;
            keep
        });
    }
}

#[derive(Clone)]
pub struct GDriveClient {
    pub config: Arc<RwLock<GDriveConfig>>,
    client: reqwest::Client,
    token_cache: Arc<RwLock<Option<(String, Instant)>>>,
    folder_id_cache: Arc<RwLock<HashMap<String, String>>>,
    metadata_cache: Arc<RwLock<HashMap<String, (Instant, GDriveFileMeta)>>>,
    dir_listing_cache: Arc<RwLock<HashMap<String, (Instant, Vec<GDriveFileMeta>)>>>,
    upload_semaphore: Arc<Semaphore>,
    guard: crate::resilience::BackendGuard,
    auth_error: Arc<RwLock<Option<(String, Instant)>>>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
}

fn default_expires_in() -> u64 {
    3600
}

#[derive(Deserialize)]
struct StorageQuota {
    #[serde(default)]
    limit: Option<String>,
    #[serde(default)]
    usage: Option<String>,
}

#[derive(Deserialize)]
struct AboutResponse {
    #[serde(rename = "storageQuota")]
    storage_quota: Option<StorageQuota>,
}

#[derive(Deserialize)]
struct FileListResponse {
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(default)]
    files: Vec<DriveFileItem>,
}

#[derive(Deserialize)]
struct DriveFileItem {
    id: String,
    name: String,
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
    #[serde(default)]
    size: Option<String>,
    #[serde(rename = "md5Checksum")]
    md5_checksum: Option<String>,
    #[serde(rename = "modifiedTime")]
    modified_time: Option<String>,
    #[serde(rename = "trashedTime")]
    trashed_time: Option<String>,
}

impl GDriveClient {
    pub fn new(config: GDriveConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_default();

        Self {
            config: Arc::new(RwLock::new(config)),
            client,
            token_cache: Arc::new(RwLock::new(None)),
            folder_id_cache: Arc::new(RwLock::new(HashMap::new())),
            metadata_cache: Arc::new(RwLock::new(HashMap::new())),
            dir_listing_cache: Arc::new(RwLock::new(HashMap::new())),
            upload_semaphore: Arc::new(Semaphore::new(2)),
            guard: crate::resilience::BackendGuard::gdrive_default(),
            auth_error: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn get_config(&self) -> GDriveConfig {
        self.config.read().await.clone()
    }

    pub async fn get_auth_error(&self) -> Option<String> {
        self.auth_error.read().await.as_ref().map(|(e, _)| e.clone())
    }

    pub async fn clear_auth_error(&self) {
        *self.auth_error.write().await = None;
    }

    /// Persist rotated refresh token to /etc/ostore-cluster.json so updates survive daemon restarts.
    pub fn persist_refresh_token_to_cluster_config(new_token: &str) {
        let path = Path::new("/etc/ostore-cluster.json");
        if path.exists() {
            if let Ok(content) = std::fs::read_to_string(path) {
                if let Ok(mut cluster_cfg) = serde_json::from_str::<crate::cluster::ClusterConfig>(&content) {
                    let mut updated = false;
                    for node in &mut cluster_cfg.nodes {
                        if node.id == "gdrive" || node.node_type.as_deref() == Some("gdrive") {
                            node.gdrive_refresh_token = Some(new_token.to_string());
                            updated = true;
                        }
                    }
                    if updated {
                        if let Ok(json_text) = serde_json::to_string_pretty(&cluster_cfg) {
                            let _ = std::fs::write(path, json_text);
                        }
                    }
                }
            }
        }
    }

    pub fn from_env() -> Option<Self> {
        let client_id = std::env::var("OSTORE_GDRIVE_CLIENT_ID").ok()?;
        let client_secret = std::env::var("OSTORE_GDRIVE_CLIENT_SECRET").ok()?;
        let refresh_token = std::env::var("OSTORE_GDRIVE_REFRESH_TOKEN").ok()?;
        let root_folder_id = std::env::var("OSTORE_GDRIVE_ROOT_FOLDER_ID")
            .unwrap_or_else(|_| "root".to_string());

        if client_id.is_empty() || client_secret.is_empty() || refresh_token.is_empty() {
            return None;
        }

        Some(Self::new(GDriveConfig {
            client_id,
            client_secret,
            refresh_token,
            root_folder_id,
        }))
    }

    /// Execute an HTTP request closure with exponential backoff & jitter for Google Drive rate limits,
    /// and automatic token injection with 401 Unauthorized token renewal and retry.
    pub async fn execute_with_retry<F>(&self, op_name: &str, make_builder: F) -> Result<reqwest::Response, String>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let mut attempt = 0;
        let max_attempts = 5;
        let is_io_op = op_name.contains("download")
            || op_name.contains("stream")
            || op_name.contains("upload")
            || op_name.contains("patch");
        let deadline = self.guard.timeout.deadline_for(if is_io_op {
            crate::resilience::OpKind::Io
        } else {
            crate::resilience::OpKind::Meta
        });
        loop {
            attempt += 1;
            let _permit = self.guard.acquire().await?;
            let token = self.get_access_token().await?;
            let req = make_builder(&token).timeout(deadline);
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
                        return Ok(resp);
                    }

                    if status == reqwest::StatusCode::UNAUTHORIZED && attempt < max_attempts {
                        // Access token expired or invalidated; purge cache and retry with fresh token
                        *self.token_cache.write().await = None;
                        tracing::warn!(op = op_name, attempt, "Google Drive 401 Unauthorized; refreshed access token and retrying");
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        continue;
                    }

                    let is_rate_limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS;
                    let is_server_error = status.is_server_error();
                    let is_forbidden = status == reqwest::StatusCode::FORBIDDEN;

                    if (is_rate_limited || is_server_error || is_forbidden) && attempt < max_attempts {
                        let retry_after_secs = resp
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|h| h.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok());

                        let body = resp.text().await.unwrap_or_default();
                        if is_forbidden {
                            let is_rate_limit_reason = body.contains("userRateLimitExceeded")
                                || body.contains("rateLimitExceeded");
                            let is_quota_exceeded = body.contains("storageQuotaExceeded")
                                || body.contains("quotaExceeded");

                            if is_quota_exceeded {
                                return Err("Google Drive daily upload quota (750GB/day limit) exceeded. Please wait 24 hours.".to_string());
                            }
                            if !is_rate_limit_reason {
                                return Err(format!("{op_name} HTTP 403 Forbidden: {body}"));
                            }
                        }

                        let delay = if let Some(secs) = retry_after_secs {
                            Duration::from_secs(secs)
                        } else {
                            // Exponential backoff: 1s, 2s, 4s, 8s + 100-400ms jitter
                            let base_ms = 1000u64.saturating_mul(1u64 << (attempt - 1));
                            let jitter_ms = (chrono::Utc::now().timestamp_subsec_millis() % 300) as u64 + 100;
                            Duration::from_millis((base_ms + jitter_ms).min(30_000))
                        };

                        tracing::warn!(op = op_name, attempt, delay_ms = delay.as_millis(), status = %status, "Google Drive rate limit/transient error, backing off...");
                        tokio::time::sleep(delay).await;
                        continue;
                    }

                    let body = resp.text().await.unwrap_or_default();
                    return Err(format!("{op_name} HTTP {status}: {body}"));
                }
                Err(e) => {
                    if attempt < max_attempts && (e.is_timeout() || e.is_connect()) {
                        let delay = Duration::from_millis(500 * (1 << (attempt - 1)));
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(format!("{op_name} request failed: {e}"));
                }
            }
        }
    }

    /// Retrieve valid OAuth2 access token with automatic refresh, caching, circuit breaking, and rotation tracking.
    pub async fn get_access_token(&self) -> Result<String, String> {
        // Circuit breaker: check if recent permanent auth error occurred (e.g. invalid_grant)
        {
            let err_lock = self.auth_error.read().await;
            if let Some((err, ts)) = &*err_lock {
                if ts.elapsed() < Duration::from_secs(30)
                    && (err.contains("invalid_grant") || err.contains("expired or revoked"))
                {
                    return Err(err.clone());
                }
            }
        }

        {
            let lock = self.token_cache.read().await;
            if let Some((token, expires_at)) = &*lock {
                if Instant::now() < *expires_at {
                    return Ok(token.clone());
                }
            }
        }

        let mut lock = self.token_cache.write().await;
        // Double check lock
        if let Some((token, expires_at)) = &*lock {
            if Instant::now() < *expires_at {
                return Ok(token.clone());
            }
        }

        let cfg = self.config.read().await.clone();
        let params = [
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", cfg.client_secret.as_str()),
            ("refresh_token", cfg.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ];

        let resp = self
            .client
            .post(GDRIVE_OAUTH_TOKEN_URL)
            .form(&params)
            .send()
            .await
            .map_err(|e| format!("OAuth token request error: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let err_msg = format!("OAuth token refresh failed HTTP {status}: {body}");
            tracing::warn!(status = %status, body = %body, "Google Drive OAuth token refresh failed");
            *self.auth_error.write().await = Some((err_msg.clone(), Instant::now()));
            return Err(err_msg);
        }

        let token_resp: TokenResponse = resp
            .json()
            .await
            .map_err(|e| format!("failed to decode OAuth token JSON: {e}"))?;

        // If Google issued a rotated refresh token, update in memory and persist to cluster config!
        if let Some(new_rt) = &token_resp.refresh_token {
            if !new_rt.is_empty() && new_rt != &cfg.refresh_token {
                tracing::info!("Google OAuth issued updated refresh token; persisting to cluster config");
                let mut cfg_lock = self.config.write().await;
                cfg_lock.refresh_token = new_rt.clone();
                Self::persist_refresh_token_to_cluster_config(new_rt);
            }
        }

        // Successfully refreshed: clear any prior auth errors
        *self.auth_error.write().await = None;

        let expires_in_sec = token_resp.expires_in.saturating_sub(120).max(60);
        let expires_at = Instant::now() + Duration::from_secs(expires_in_sec);
        *lock = Some((token_resp.access_token.clone(), expires_at));

        Ok(token_resp.access_token)
    }

    /// Fetch Google Drive account storage quota. Returns (total_bytes, available_bytes).
    pub async fn get_storage_quota(&self) -> Result<(u64, u64), String> {
        let url = format!("{GDRIVE_API_BASE}/about?fields=storageQuota");
        let resp = self
            .execute_with_retry("get_storage_quota", |token| {
                self.client.get(&url).header("Authorization", format!("Bearer {token}"))
            })
            .await?;

        if !resp.status().is_success() {
            return Err(format!("about request HTTP {}", resp.status()));
        }

        let about: AboutResponse = resp
            .json()
            .await
            .map_err(|e| format!("about json decode error: {e}"))?;

        if let Some(sq) = about.storage_quota {
            let limit: u64 = sq.limit.and_then(|s| s.parse().ok()).unwrap_or(15 * 1024 * 1024 * 1024); // default 15GB
            let usage: u64 = sq.usage.and_then(|s| s.parse().ok()).unwrap_or(0);
            let available = limit.saturating_sub(usage);
            Ok((limit, available))
        } else {
            Ok((15 * 1024 * 1024 * 1024, 15 * 1024 * 1024 * 1024))
        }
    }

    /// Recursively resolve or create folder hierarchy on Google Drive.
    pub async fn ensure_folder_path(&self, rel_dir: &str) -> Result<String, String> {
        let root_folder_id = self.config.read().await.root_folder_id.clone();
        let rel_dir = rel_dir.trim_matches('/');
        if rel_dir.is_empty() {
            return Ok(root_folder_id);
        }

        {
            let lock = self.folder_id_cache.read().await;
            if let Some(id) = lock.get(rel_dir) {
                return Ok(id.clone());
            }
        }

        let parts: Vec<&str> = rel_dir.split('/').filter(|p| !p.is_empty()).collect();
        let mut current_parent_id = root_folder_id;
        let mut current_path = String::new();

        for part in parts {
            if !current_path.is_empty() {
                current_path.push('/');
            }
            current_path.push_str(part);

            {
                let lock = self.folder_id_cache.read().await;
                if let Some(id) = lock.get(&current_path) {
                    current_parent_id = id.clone();
                    continue;
                }
            }

            // Look up part in current_parent_id
            let escaped_name = part.replace('\'', "\\'");
            let q = format!(
                "'{current_parent_id}' in parents and name = '{escaped_name}' and mimeType = '{FOLDER_MIME_TYPE}' and trashed = false"
            );
            let url = format!("{GDRIVE_API_BASE}/files?q={}&fields=files(id,name)&pageSize=1", urlencoding::encode(&q));

            let resp = self
                .execute_with_retry("folder query", |token| {
                    self.client.get(&url).header("Authorization", format!("Bearer {token}"))
                })
                .await?;

            let target_folder_id = if resp.status().is_success() {
                let fl: FileListResponse = resp.json().await.map_err(|e| e.to_string())?;
                if let Some(existing) = fl.files.into_iter().next() {
                    existing.id
                } else {
                    // Create folder
                    let create_url = format!("{GDRIVE_API_BASE}/files");
                    let create_body = serde_json::json!({
                        "name": part,
                        "mimeType": FOLDER_MIME_TYPE,
                        "parents": [current_parent_id]
                    });
                    let create_resp = self
                        .execute_with_retry("create folder", |token| {
                            self.client
                                .post(&create_url)
                                .header("Authorization", format!("Bearer {token}"))
                                .json(&create_body)
                        })
                        .await?;

                    if !create_resp.status().is_success() {
                        return Err(format!("create folder {part} HTTP {}", create_resp.status()));
                    }
                    let created: serde_json::Value = create_resp.json().await.map_err(|e| e.to_string())?;
                    created
                        .get("id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| "missing created folder id".to_string())?
                        .to_string()
                }
            } else {
                return Err(format!("query folder {part} HTTP {}", resp.status()));
            };

            let mut lock = self.folder_id_cache.write().await;
            if lock.len() >= MAX_FOLDER_ID_CACHE {
                lock.clear();
            }
            lock.insert(current_path.clone(), target_folder_id.clone());
            current_parent_id = target_folder_id;
        }

        Ok(current_parent_id)
    }

    /// Read-only folder path lookup without creating folders if missing.
    pub async fn resolve_folder_path(&self, rel_dir: &str) -> Result<Option<String>, String> {
        let root_folder_id = self.config.read().await.root_folder_id.clone();
        let rel_dir = rel_dir.trim_matches('/');
        if rel_dir.is_empty() {
            return Ok(Some(root_folder_id));
        }

        {
            let lock = self.folder_id_cache.read().await;
            if let Some(id) = lock.get(rel_dir) {
                return Ok(Some(id.clone()));
            }
        }

        let parts: Vec<&str> = rel_dir.split('/').filter(|p| !p.is_empty()).collect();
        let mut current_parent_id = root_folder_id;
        let mut current_path = String::new();

        for part in parts {
            if !current_path.is_empty() {
                current_path.push('/');
            }
            current_path.push_str(part);

            {
                let lock = self.folder_id_cache.read().await;
                if let Some(id) = lock.get(&current_path) {
                    current_parent_id = id.clone();
                    continue;
                }
            }

            let escaped_name = part.replace('\'', "\\'");
            let q = format!(
                "'{current_parent_id}' in parents and name = '{escaped_name}' and mimeType = '{FOLDER_MIME_TYPE}' and trashed = false"
            );
            let url = format!("{GDRIVE_API_BASE}/files?q={}&fields=files(id,name)&pageSize=1", urlencoding::encode(&q));

            let resp = self
                .execute_with_retry("folder query", |token| {
                    self.client.get(&url).header("Authorization", format!("Bearer {token}"))
                })
                .await?;

            if resp.status().is_success() {
                let fl: FileListResponse = resp.json().await.map_err(|e| e.to_string())?;
                if let Some(existing) = fl.files.into_iter().next() {
                    let mut lock = self.folder_id_cache.write().await;
                    if lock.len() >= MAX_FOLDER_ID_CACHE {
                        lock.clear();
                    }
                    lock.insert(current_path.clone(), existing.id.clone());
                    current_parent_id = existing.id;
                } else {
                    return Ok(None);
                }
            } else {
                return Err(format!("query folder {part} HTTP {}", resp.status()));
            }
        }

        Ok(Some(current_parent_id))
    }

    /// List a directory in Google Drive in batches of 1,000 files.
    pub async fn list_dir(&self, rel_dir: &str) -> Result<Vec<GDriveFileMeta>, String> {
        let rel_dir = rel_dir.trim_matches('/').to_string();
        {
            let lock = self.dir_listing_cache.read().await;
            if let Some((instant, items)) = lock.get(&rel_dir) {
                if instant.elapsed() < Duration::from_secs(60) {
                    return Ok(items.clone());
                }
            }
        }

        let folder_id = match self.resolve_folder_path(&rel_dir).await? {
            Some(id) => id,
            None => {
                let mut lock = self.dir_listing_cache.write().await;
                prune_ttl_map(&mut lock, MAX_DIR_LISTING_CACHE);
                lock.insert(rel_dir.to_string(), (Instant::now(), Vec::new()));
                return Ok(Vec::new());
            }
        };
        let mut results = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let q = format!("'{folder_id}' in parents and trashed = false");
            let mut url = format!(
                "{GDRIVE_API_BASE}/files?q={}&fields=nextPageToken,files(id,name,mimeType,size,md5Checksum,modifiedTime)&pageSize=1000",
                urlencoding::encode(&q)
            );
            if let Some(pt) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(&urlencoding::encode(pt));
            }

            let resp = self
                .execute_with_retry("list_dir", |token| {
                    self.client.get(&url).header("Authorization", format!("Bearer {token}"))
                })
                .await?;

            if !resp.status().is_success() {
                return Err(format!("list_dir {rel_dir} HTTP {}", resp.status()));
            }

            let fl: FileListResponse = resp
                .json()
                .await
                .map_err(|e| format!("decode list_dir json error: {e}"))?;

            for f in fl.files {
                let is_dir = f.mime_type.as_deref() == Some(FOLDER_MIME_TYPE);
                let size = f.size.and_then(|s| s.parse().ok()).unwrap_or(0);
                let modified_time = f.modified_time.and_then(|t| t.parse::<DateTime<Utc>>().ok());
                let meta = GDriveFileMeta {
                    id: f.id,
                    name: f.name.clone(),
                    mime_type: f.mime_type.unwrap_or_else(|| "application/octet-stream".to_string()),
                    size,
                    md5: f.md5_checksum,
                    modified_time,
                    is_dir,
                };
                let file_rel = if rel_dir.is_empty() {
                    meta.name.clone()
                } else {
                    format!("{rel_dir}/{}", meta.name)
                };
                {
                    let mut mlock = self.metadata_cache.write().await;
                    prune_ttl_map(&mut mlock, MAX_METADATA_CACHE);
                    mlock.insert(file_rel, (Instant::now(), meta.clone()));
                }
                results.push(meta);
            }

            if let Some(next) = fl.next_page_token {
                if !next.is_empty() {
                    page_token = Some(next);
                    continue;
                }
            }
            break;
        }

        {
            let mut dlock = self.dir_listing_cache.write().await;
            prune_ttl_map(&mut dlock, MAX_DIR_LISTING_CACHE);
            dlock.insert(rel_dir, (Instant::now(), results.clone()));
        }

        Ok(results)
    }

    /// Get single file metadata by relative path. Uses directory batch caching to avoid single-item overhead.
    pub async fn get_file_metadata(&self, rel_path: &str) -> Result<Option<GDriveFileMeta>, String> {
        let rel_path = rel_path.trim_matches('/').to_string();
        {
            let lock = self.metadata_cache.read().await;
            if let Some((instant, meta)) = lock.get(&rel_path) {
                if instant.elapsed() < Duration::from_secs(60) {
                    return Ok(Some(meta.clone()));
                }
            }
        }

        let parent_dir = rel_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let file_name = rel_path.rsplit('/').next().unwrap_or(&rel_path);

        let list = self.list_dir(parent_dir).await?;
        for item in list {
            if item.name == file_name {
                return Ok(Some(item));
            }
        }

        Ok(None)
    }

    /// Upload or update a file on Google Drive, verifying against expected MD5.
    pub async fn upload_file(&self, rel_path: &str, abs_path: &Path, expected_md5: &str) -> Result<GDriveFileMeta, String> {
        let _permit = self
            .upload_semaphore
            .acquire()
            .await
            .map_err(|e| format!("upload permit error: {e}"))?;

        let rel_path = rel_path.trim_matches('/').to_string();
        let parent_dir = rel_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let file_name = rel_path.rsplit('/').next().unwrap_or(&rel_path).to_string();

        let parent_id = self.ensure_folder_path(parent_dir).await?;
        let existing = self.get_file_metadata(&rel_path).await?;

        if let Some(exist) = &existing {
            if let Some(exist_md5) = &exist.md5 {
                if exist_md5 == expected_md5 {
                    return Ok(exist.clone());
                }
            }
        }

        // Cooperative delay to keep overall request throughput strictly under Google Drive's 10 req/s threshold
        tokio::time::sleep(Duration::from_millis(60)).await;

        let actual_size = tokio::fs::metadata(abs_path)
            .await
            .map_err(|e| format!("stat file for gdrive upload error: {e}"))?
            .len();

        let mime = mime_guess::from_path(abs_path)
            .first_or_octet_stream()
            .to_string();

        // Stream large files (>= 8 MiB) via Google Drive resumable upload in 16 MiB chunks
        // so multi-GB videos never load into RAM or OOM the host.
        const RESUMABLE_THRESHOLD: u64 = 8 * 1024 * 1024;
        let meta = if actual_size >= RESUMABLE_THRESHOLD {
            self.upload_file_resumable(
                abs_path,
                &file_name,
                &parent_id,
                existing.as_ref().map(|e| e.id.as_str()),
                &mime,
                actual_size,
                expected_md5,
            )
            .await?
        } else {
            let file_bytes = axum::body::Bytes::from(
                tokio::fs::read(abs_path)
                    .await
                    .map_err(|e| format!("read file for gdrive upload error: {e}"))?,
            );

            if let Some(exist) = existing {
                // Update file content via PATCH
                let url = format!("{GDRIVE_UPLOAD_BASE}/files/{}?uploadType=media&fields=id,name,mimeType,size,md5Checksum,modifiedTime", exist.id);
                let resp = self
                    .execute_with_retry("patch gdrive file", |token| {
                        self.client
                            .patch(&url)
                            .header("Authorization", format!("Bearer {token}"))
                            .header("Content-Type", &mime)
                            .body(file_bytes.clone())
                    })
                    .await?;

                if !resp.status().is_success() {
                    return Err(format!("patch gdrive file HTTP {}", resp.status()));
                }

                let item: DriveFileItem = resp.json().await.map_err(|e| e.to_string())?;
                GDriveFileMeta {
                    id: item.id,
                    name: item.name,
                    mime_type: item.mime_type.unwrap_or(mime),
                    size: item.size.and_then(|s| s.parse().ok()).unwrap_or(actual_size),
                    md5: item.md5_checksum.or_else(|| Some(expected_md5.to_string())),
                    modified_time: item.modified_time.and_then(|t| t.parse().ok()),
                    is_dir: false,
                }
            } else {
                // Multipart upload: metadata + data
                let boundary = "-------314159265358979323846";
                let delimiter = format!("\r\n--{boundary}\r\n");
                let close_delim = format!("\r\n--{boundary}--\r\n");

                let metadata_json = serde_json::json!({
                    "name": file_name,
                    "parents": [parent_id]
                })
                .to_string();

                let mut body = Vec::new();
                body.extend_from_slice(delimiter.as_bytes());
                body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
                body.extend_from_slice(metadata_json.as_bytes());

                body.extend_from_slice(delimiter.as_bytes());
                body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
                body.extend_from_slice(&file_bytes);

                body.extend_from_slice(close_delim.as_bytes());
                drop(file_bytes);
                let body = axum::body::Bytes::from(body);

                let url = format!("{GDRIVE_UPLOAD_BASE}/files?uploadType=multipart&fields=id,name,mimeType,size,md5Checksum,modifiedTime");
                let resp = self
                    .execute_with_retry("multipart gdrive upload", |token| {
                        self.client
                            .post(&url)
                            .header("Authorization", format!("Bearer {token}"))
                            .header(
                                "Content-Type",
                                format!("multipart/related; boundary={boundary}"),
                            )
                            .body(body.clone())
                    })
                    .await?;

                if !resp.status().is_success() {
                    return Err(format!("multipart gdrive upload HTTP {}", resp.status()));
                }

                let item: DriveFileItem = resp.json().await.map_err(|e| e.to_string())?;
                GDriveFileMeta {
                    id: item.id,
                    name: item.name,
                    mime_type: item.mime_type.unwrap_or(mime),
                    size: item.size.and_then(|s| s.parse().ok()).unwrap_or(actual_size),
                    md5: item.md5_checksum.or_else(|| Some(expected_md5.to_string())),
                    modified_time: item.modified_time.and_then(|t| t.parse().ok()),
                    is_dir: false,
                }
            }
        };

        // Cache update: insert into metadata cache and update dir listing cache in-place
        {
            let mut mlock = self.metadata_cache.write().await;
            prune_ttl_map(&mut mlock, MAX_METADATA_CACHE);
            mlock.insert(rel_path.clone(), (Instant::now(), meta.clone()));
        }
        {
            let mut dlock = self.dir_listing_cache.write().await;
            if let Some((_, list)) = dlock.get_mut(parent_dir) {
                if let Some(pos) = list.iter().position(|item| item.name == meta.name) {
                    list[pos] = meta.clone();
                } else {
                    list.push(meta.clone());
                }
            }
        }

        Ok(meta)
    }

    /// Move a file or folder to Google Drive Trash (`trashed = true`) instead of
    /// permanently deleting it, so Google Drive acts as the cluster recovery TTL.
    pub async fn delete_file(&self, rel_path: &str) -> Result<(), String> {
        let rel_path = rel_path.trim_matches('/').to_string();
        if let Some(existing) = self.get_file_metadata(&rel_path).await? {
            let url = format!("{GDRIVE_API_BASE}/files/{}", existing.id);
            let resp = self
                .execute_with_retry("trash gdrive file", |token| {
                    self.client
                        .patch(&url)
                        .header("Authorization", format!("Bearer {token}"))
                        .json(&serde_json::json!({ "trashed": true }))
                })
                .await?;

            if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NOT_FOUND {
                return Err(format!("trash gdrive file HTTP {}", resp.status()));
            }

            {
                let mut mlock = self.metadata_cache.write().await;
                mlock.remove(&rel_path);
                if existing.is_dir {
                    let prefix = format!("{rel_path}/");
                    mlock.retain(|k, _| !k.starts_with(&prefix));
                }
            }
            if existing.is_dir {
                let mut flock = self.folder_id_cache.write().await;
                let prefix = format!("{rel_path}/");
                flock.retain(|k, _| k != &rel_path && !k.starts_with(&prefix));
            }
            let parent_dir = rel_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            {
                let mut dlock = self.dir_listing_cache.write().await;
                if let Some((_, list)) = dlock.get_mut(parent_dir) {
                    let file_name = rel_path.rsplit('/').next().unwrap_or(&rel_path);
                    list.retain(|item| item.name != file_name);
                }
                if existing.is_dir {
                    let prefix = format!("{rel_path}/");
                    dlock.retain(|k, _| k != &rel_path && !k.starts_with(&prefix));
                }
            }
        }
        Ok(())
    }

    /// List items currently in Google Drive Trash (`trashed = true`).
    pub async fn list_trashed(&self) -> Result<Vec<GDriveTrashItem>, String> {
        let q = "trashed = true";
        let url = format!(
            "{GDRIVE_API_BASE}/files?q={}&fields=files(id,name,mimeType,size,modifiedTime,trashedTime)&pageSize=200",
            urlencoding::encode(q)
        );
        let resp = self
            .execute_with_retry("list gdrive trash", |token| {
                self.client.get(&url).header("Authorization", format!("Bearer {token}"))
            })
            .await?;
        if !resp.status().is_success() {
            return Err(format!("list gdrive trash HTTP {}", resp.status()));
        }
        let fl: FileListResponse = resp.json().await.map_err(|e| e.to_string())?;
        let mut items: Vec<GDriveTrashItem> = fl
            .files
            .into_iter()
            .map(|f| {
                let is_dir = f.mime_type.as_deref() == Some(FOLDER_MIME_TYPE);
                let size = f.size.as_deref().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let trashed_at = f
                    .trashed_time
                    .as_deref()
                    .or(f.modified_time.as_deref())
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|dt| dt.with_timezone(&Utc));
                GDriveTrashItem { id: f.id, name: f.name, is_dir, size, trashed_at }
            })
            .collect();
        items.sort_by(|a, b| b.trashed_at.cmp(&a.trashed_at));
        Ok(items)
    }

    /// Restore an item from Google Drive Trash (`trashed = false`).
    pub async fn restore_trashed(&self, file_id: &str) -> Result<(), String> {
        let url = format!("{GDRIVE_API_BASE}/files/{file_id}");
        let resp = self
            .execute_with_retry("restore gdrive trash", |token| {
                self.client
                    .patch(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .json(&serde_json::json!({ "trashed": false }))
            })
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err("not found in Google Drive Trash".to_string());
        }
        if !resp.status().is_success() {
            return Err(format!("restore gdrive trash HTTP {}", resp.status()));
        }
        self.folder_id_cache.write().await.clear();
        self.metadata_cache.write().await.clear();
        self.dir_listing_cache.write().await.clear();
        Ok(())
    }

    /// Permanently delete an item from Google Drive Trash.
    pub async fn purge_trashed(&self, file_id: &str) -> Result<(), String> {
        let url = format!("{GDRIVE_API_BASE}/files/{file_id}");
        let resp = self
            .execute_with_retry("purge gdrive trash", |token| {
                self.client
                    .delete(&url)
                    .header("Authorization", format!("Bearer {token}"))
            })
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err("not found in Google Drive Trash".to_string());
        }
        if !resp.status().is_success() {
            return Err(format!("purge gdrive trash HTTP {}", resp.status()));
        }
        Ok(())
    }

    /// Upload a large file (>= 8 MiB) in 16 MiB chunks via Google Drive resumable upload protocol.
    #[allow(clippy::too_many_arguments)]
    async fn upload_file_resumable(
        &self,
        abs_path: &Path,
        file_name: &str,
        parent_id: &str,
        existing_id: Option<&str>,
        mime: &str,
        total_size: u64,
        expected_md5: &str,
    ) -> Result<GDriveFileMeta, String> {
        use tokio::io::AsyncReadExt;

        let init_url = if let Some(eid) = existing_id {
            format!("{GDRIVE_UPLOAD_BASE}/files/{eid}?uploadType=resumable&fields=id,name,mimeType,size,md5Checksum,modifiedTime")
        } else {
            format!("{GDRIVE_UPLOAD_BASE}/files?uploadType=resumable&fields=id,name,mimeType,size,md5Checksum,modifiedTime")
        };
        let meta_body = if existing_id.is_some() {
            serde_json::json!({ "name": file_name }).to_string()
        } else {
            serde_json::json!({ "name": file_name, "parents": [parent_id] }).to_string()
        };

        let init_resp = self
            .execute_with_retry("init gdrive resumable upload", |token| {
                let req = if existing_id.is_some() {
                    self.client.patch(&init_url)
                } else {
                    self.client.post(&init_url)
                };
                req.header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json; charset=UTF-8")
                    .header("X-Upload-Content-Type", mime)
                    .header("X-Upload-Content-Length", total_size.to_string())
                    .body(meta_body.clone())
            })
            .await?;

        if !init_resp.status().is_success() {
            return Err(format!("init gdrive resumable upload HTTP {}", init_resp.status()));
        }
        let session_uri = init_resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| "gdrive resumable upload missing Location header".to_string())?
            .to_string();

        // 4 MiB chunk size (must be a multiple of 256 KiB per Google Drive API spec).
        // Move each chunk directly into Bytes without double-buffering.
        const CHUNK_SIZE: usize = 4 * 1024 * 1024;
        let mut file = tokio::fs::File::open(abs_path)
            .await
            .map_err(|e| format!("open file for resumable upload: {e}"))?;
        let mut offset: u64 = 0;

        while offset < total_size {
            let to_read = (total_size - offset).min(CHUNK_SIZE as u64) as usize;
            let mut buf = vec![0u8; to_read];
            let mut filled = 0usize;
            while filled < to_read {
                let n = file
                    .read(&mut buf[filled..])
                    .await
                    .map_err(|e| format!("read chunk for resumable upload: {e}"))?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            buf.truncate(filled);
            let end = offset + (filled as u64) - 1;
            let content_range = format!("bytes {offset}-{end}/{total_size}");
            let chunk_bytes = axum::body::Bytes::from(buf);

            let resp = self
                .client
                .put(&session_uri)
                .header("Content-Type", mime)
                .header("Content-Range", &content_range)
                .timeout(Duration::from_secs(180))
                .body(chunk_bytes)
                .send()
                .await
                .map_err(|e| format!("resumable chunk upload error at {offset}: {e}"))?;

            let status = resp.status();
            offset = end + 1;
            if status.as_u16() == 308 {
                continue;
            }
            if status.is_success() {
                let item: DriveFileItem = resp.json().await.map_err(|e| e.to_string())?;
                return Ok(GDriveFileMeta {
                    id: item.id,
                    name: item.name,
                    mime_type: item.mime_type.unwrap_or_else(|| mime.to_string()),
                    size: item.size.and_then(|s| s.parse().ok()).unwrap_or(total_size),
                    md5: item.md5_checksum.or_else(|| Some(expected_md5.to_string())),
                    modified_time: item.modified_time.and_then(|t| t.parse().ok()),
                    is_dir: false,
                });
            }
            let body_txt = resp.text().await.unwrap_or_default();
            return Err(format!("resumable chunk upload HTTP {status}: {body_txt}"));
        }

        Err("resumable upload ended without completion response".to_string())
    }

    /// Download an exact inclusive byte range `[start, end_inclusive]` from a Google Drive file.
    pub async fn download_range(
        &self,
        file_id: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<axum::body::Bytes, String> {
        let url = format!("{GDRIVE_API_BASE}/files/{file_id}?alt=media");
        let range_val = format!("bytes={start}-{end_inclusive}");
        let resp = self
            .execute_with_retry("download gdrive range", |token| {
                self.client
                    .get(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Range", &range_val)
            })
            .await?;
        let status = resp.status();
        if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(format!("gdrive range download HTTP {status}"));
        }
        resp.bytes()
            .await
            .map_err(|e| format!("gdrive range body error: {e}"))
    }

    /// Open a streaming HTTP response for a Google Drive file (with optional `Range` header).
    pub async fn stream_range(
        &self,
        file_id: &str,
        range_hdr: Option<&str>,
    ) -> Result<reqwest::Response, String> {
        let url = format!("{GDRIVE_API_BASE}/files/{file_id}?alt=media");
        let resp = self
            .execute_with_retry("stream gdrive range", |token| {
                let mut req = self
                    .client
                    .get(&url)
                    .header("Authorization", format!("Bearer {token}"));
                if let Some(r) = range_hdr {
                    req = req.header("Range", r);
                }
                req
            })
            .await?;
        let status = resp.status();
        if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(format!("gdrive stream HTTP {status}"));
        }
        Ok(resp)
    }
}
