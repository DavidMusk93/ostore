//! ostore — a minimal agent-friendly object-storage daemon.
//!
//! Exposes object-storage semantics (upload/list/stat/download/delete/mkdir/
//! move) over HTTP for one bound server directory, plus an event system
//! (SSE + webhooks) so observers can watch object mutations, and Prometheus
//! metrics.

pub mod auth;
pub mod auth_otp;
pub mod backend;
pub mod chunks;
pub mod cluster;
pub mod config;
pub mod content_type;
pub mod dedup;
pub mod error;
pub mod events;
pub mod l3_cache;
pub mod metrics;
pub mod pack;
pub mod paths;
pub mod range;
pub mod resilience;
pub mod routes;
pub mod s3;
pub mod ui;
pub mod webhooks;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;
use tokio::sync::{RwLock, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::events::{EventBus, ObjectEvent};
use crate::metrics::Metrics;
use crate::s3::S3Auth;
use crate::webhooks::WebhookStore;

pub use routes::build_router;

/// Marker embedded in in-flight upload temp file names.
pub const TMP_MARKER: &str = ".ostore-tmp-";

const MAX_CHECKSUM_CACHE_ENTRIES: usize = 16_384;
const MAX_DIR_SIZE_CACHE_ENTRIES: usize = 4_096;

/// Fast in-memory cache of (size, mtime_nanos) -> (md5_hex, sha256_hex) to eliminate
/// disk re-reads on /api/list, diff scans, and cluster syncs.
#[derive(Default)]
pub struct ChecksumCache {
    cache: RwLock<HashMap<PathBuf, (u64, u128, String, String)>>,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
}

impl ChecksumCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get_or_compute(&self, abs: &Path, meta: &std::fs::Metadata) -> Result<String, crate::error::ApiError> {
        let (md5, _) = self.get_or_compute_both(abs, meta).await?;
        Ok(md5)
    }

    pub async fn get_or_compute_both(
        &self,
        abs: &Path,
        meta: &std::fs::Metadata,
    ) -> Result<(String, String), crate::error::ApiError> {
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        {
            let lock = self.cache.read().await;
            if let Some((c_size, c_mtime, md5, sha)) = lock.get(abs) {
                if *c_size == size && *c_mtime == mtime && !sha.is_empty() {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok((md5.clone(), sha.clone()));
                }
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        // Cache miss: compute both MD5 and SHA-256 in a single streaming disk read
        let (md5, sha) = crate::routes::files::md5_and_sha256_file(abs).await?;
        let mut lock = self.cache.write().await;
        if lock.len() >= MAX_CHECKSUM_CACHE_ENTRIES {
            let mut keep = true;
            lock.retain(|_, _| {
                keep = !keep;
                keep
            });
        }
        lock.insert(abs.to_path_buf(), (size, mtime, md5.clone(), sha.clone()));
        Ok((md5, sha))
    }

    pub async fn insert(&self, abs: &Path, size: u64, mtime: u128, md5: String) {
        let mut lock = self.cache.write().await;
        if lock.len() >= MAX_CHECKSUM_CACHE_ENTRIES {
            let mut keep = true;
            lock.retain(|_, _| {
                keep = !keep;
                keep
            });
        }
        lock.insert(abs.to_path_buf(), (size, mtime, md5, String::new()));
    }

    pub async fn insert_both(&self, abs: &Path, size: u64, mtime: u128, md5: String, sha: String) {
        let mut lock = self.cache.write().await;
        if lock.len() >= MAX_CHECKSUM_CACHE_ENTRIES {
            let mut keep = true;
            lock.retain(|_, _| {
                keep = !keep;
                keep
            });
        }
        lock.insert(abs.to_path_buf(), (size, mtime, md5, sha));
    }

    pub async fn get_cached_sha256(&self, abs: &Path) -> Option<String> {
        let lock = self.cache.read().await;
        lock.get(abs).and_then(|(_, _, _, sha)| {
            if sha.is_empty() { None } else { Some(sha.clone()) }
        })
    }

    /// Return cached `(md5, sha256)` only if `(size, mtime)` still match (zero disk I/O).
    pub async fn get_cached_both(&self, abs: &Path, size: u64, mtime: u128) -> Option<(String, String)> {
        let lock = self.cache.read().await;
        lock.get(abs).and_then(|(c_size, c_mtime, md5, sha)| {
            if *c_size == size && *c_mtime == mtime && !sha.is_empty() {
                Some((md5.clone(), sha.clone()))
            } else {
                None
            }
        })
    }

    pub async fn invalidate(&self, abs: &Path) {
        let mut lock = self.cache.write().await;
        lock.remove(abs);
    }

    pub async fn len(&self) -> usize {
        self.cache.read().await.len()
    }
}

/// Fast cache of dir_path -> (mtime_nanos, total_bytes, file_count)
#[derive(Default)]
pub struct DirSizeCache {
    cache: RwLock<HashMap<PathBuf, (u128, u64, usize)>>,
}

impl DirSizeCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get_or_compute(&self, abs: &Path) -> (u64, usize) {
        let Ok(meta) = tokio::fs::metadata(abs).await else {
            return (0, 0);
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        {
            let lock = self.cache.read().await;
            if let Some((c_mtime, bytes, count)) = lock.get(abs) {
                if *c_mtime == mtime {
                    return (*bytes, *count);
                }
            }
        }

        // Cache miss: compute total size of directory
        let (bytes, count) = scan_dir_recursive(abs).await;
        let mut lock = self.cache.write().await;
        if lock.len() >= MAX_DIR_SIZE_CACHE_ENTRIES {
            let mut keep = true;
            lock.retain(|_, _| {
                keep = !keep;
                keep
            });
        }
        lock.insert(abs.to_path_buf(), (mtime, bytes, count));
        (bytes, count)
    }

    pub async fn invalidate_ancestors(&self, abs: &Path, root: &Path) {
        let mut lock = self.cache.write().await;
        let mut cur = abs.parent();
        while let Some(p) = cur {
            lock.remove(p);
            if p == root {
                break;
            }
            cur = p.parent();
        }
    }
}

async fn scan_dir_recursive(abs: &Path) -> (u64, usize) {
    let mut total_bytes = 0u64;
    let mut file_count = 0usize;
    let mut stack = vec![abs.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else { continue };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == crate::paths::META_DIR || name.contains(crate::TMP_MARKER) {
                continue;
            }
            if let Ok(m) = entry.metadata().await {
                if m.is_dir() {
                    stack.push(entry.path());
                } else if m.is_file() {
                    total_bytes = total_bytes.saturating_add(m.len());
                    file_count += 1;
                }
            }
        }
    }
    (total_bytes, file_count)
}

/// Shared application state, cheap to clone.
#[derive(Clone)]
pub struct AppState {
    /// Bound root directory (absolute or as configured).
    pub root: PathBuf,
    /// Bearer token required for all /api requests.
    pub token: Arc<str>,
    /// In-memory event bus (broadcast + replay ring).
    pub events: Arc<EventBus>,
    /// Persistent webhook registrations + delivery.
    pub webhooks: Arc<WebhookStore>,
    pub metrics: Arc<Metrics>,
    /// Cancelled on SIGTERM/SIGINT so long-lived SSE streams end and the
    /// graceful shutdown can complete.
    pub shutdown: CancellationToken,
    /// Caps concurrent thumbnail decodes (CPU/memory heavy).
    pub thumb_permits: Arc<Semaphore>,
    /// Credentials for the S3 read surface; `None` disables it.
    pub s3: Option<Arc<S3Auth>>,
    /// Multi-node storage cluster manager (None in standalone mode).
    pub cluster: Option<Arc<crate::cluster::ClusterManager>>,
    /// Memory cache for file checksums.
    pub checksum_cache: Arc<ChecksumCache>,
    /// Cache for aggregated directory sizes.
    pub dir_size_cache: Arc<DirSizeCache>,
    /// RFC 6238 Authenticator TOTP verifier.
    pub totp: Arc<auth_otp::TotpAuth>,
    /// Active 14-day persistent sessions.
    pub sessions: Arc<auth_otp::SessionStore>,
    /// Content-addressed hardlink deduplication store (`.ostore/cas/`).
    pub dedup: Arc<dedup::DedupStore>,
    /// Chunked content-addressed store & manifests (`.ostore/cas/chunks/`, `.ostore/manifests/`).
    pub chunks: Arc<chunks::ChunkStore>,
    /// Persistent agent feedback store (`.ostore/feedback.json`).
    pub feedback: Arc<routes::feedback::FeedbackStore>,
    /// S2 `cachey`-inspired 4 MiB paged read-through cache for L3 (Google Drive) objects.
    pub l3_cache: Arc<l3_cache::L3PageCache>,
    /// Least-privilege scoped prefix tokens (`OSTORE_SCOPED_TOKENS` + `.ostore/tokens.json`).
    pub scoped_tokens: Arc<auth::ScopedTokenStore>,
    /// Serializes conditional write / no-overwrite move preconditions while
    /// the operation commits, so CAS/lease claims cannot race within one node.
    pub condition_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    /// Create state, ensuring `<root>` and `<root>/.ostore/` exist and
    /// loading persisted webhook registrations.
    pub fn new(root: PathBuf, token: String) -> io::Result<Self> {
        Self::with_s3(root, token, None)
    }

    /// [`AppState::new`], plus optional S3-surface credentials.
    pub fn with_s3(root: PathBuf, token: String, s3: Option<S3Auth>) -> io::Result<Self> {
        Self::with_cluster_and_s3(root, token, None, s3, Arc::new(ChecksumCache::new()))
    }

    /// [`AppState::new`], plus cluster manager, optional S3 credentials, and checksum cache.
    pub fn with_cluster_and_s3(
        root: PathBuf,
        token: String,
        cluster: Option<Arc<crate::cluster::ClusterManager>>,
        s3: Option<S3Auth>,
        checksum_cache: Arc<ChecksumCache>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(root.join(".ostore"))?;
        let metrics = Arc::new(Metrics::new());
        let totp = Arc::new(auth_otp::TotpAuth::load_or_generate(&root)?);
        let sessions = Arc::new(auth_otp::SessionStore::load_or_create(&root));
        let dedup = Arc::new(dedup::DedupStore::new(root.clone()));
        let chunks = Arc::new(chunks::ChunkStore::new(root.clone()));
        let feedback = Arc::new(routes::feedback::FeedbackStore::load(&root));
        let l3_cache = Arc::new(l3_cache::L3PageCache::new(&root));
        let scoped_tokens = Arc::new(auth::ScopedTokenStore::load(&root));
        Ok(Self {
            webhooks: Arc::new(WebhookStore::load(&root, metrics.clone())),
            root,
            token: token.into(),
            events: Arc::new(EventBus::new()),
            metrics,
            shutdown: CancellationToken::new(),
            thumb_permits: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map(|n| n.get().saturating_sub(1).max(1)).unwrap_or(1),
            )),
            s3: s3.map(Arc::new),
            cluster,
            checksum_cache,
            dir_size_cache: Arc::new(DirSizeCache::new()),
            totp,
            sessions,
            dedup,
            chunks,
            feedback,
            l3_cache,
            scoped_tokens,
            condition_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Publish an object event to SSE subscribers and webhook targets.
    /// `is_dir` describes the object the event is about.
    pub fn publish(&self, kind: &str, path: &str, is_dir: bool, size: Option<u64>, from: Option<String>) {
        let ev = self.events.publish(ObjectEvent {
            kind: kind.to_string(),
            id: 0,
            path: path.to_string(),
            entry_type: if is_dir { "dir" } else { "file" },
            size,
            from,
            ts: Utc::now(),
        });
        self.metrics.event_published(kind);
        self.webhooks.deliver(ev);
    }

    /// Invalidate directory size cache ancestors and cluster topology cache.
    pub async fn invalidate_caches(&self, abs: &Path) {
        self.dir_size_cache.invalidate_ancestors(abs, &self.root).await;
        if let Some(cluster) = &self.cluster {
            cluster.invalidate_topology_cache().await;
        }
    }
}

/// Remove temp files left behind by a crash mid-upload. Run once at startup,
/// before serving, so no live upload can be affected. Returns files removed.
pub fn sweep_stale_tmp(root: &Path) -> usize {
    let mut removed = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for de in rd.flatten() {
            let Ok(ft) = de.file_type() else { continue };
            let name = de.file_name();
            let name = name.to_string_lossy();
            if ft.is_dir() {
                if name != paths::META_DIR {
                    stack.push(de.path());
                }
            } else if ft.is_file() && name.contains(TMP_MARKER) && std::fs::remove_file(de.path()).is_ok() {
                tracing::warn!(path = %de.path().display(), "removed stale upload temp file");
                removed += 1;
            }
        }
    }
    removed
}
