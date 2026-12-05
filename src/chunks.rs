//! Chunked content-addressed storage and manifest persistence for large objects.
//!
//! Layout:
//! - Chunks: `<root>/.ostore/cas/chunks/<sha256[0..2]>/<sha256>`
//! - Manifests: `<root>/.ostore/manifests/<full_sha256>.json`
//!
//! Assembled objects are materialized as regular on-disk files (and hardlinked into
//! `.ostore/cas/` via `DedupStore`), so S3, HTTP Range, thumbnails, archives, and cluster
//! replication work transparently. Manifests are retained alongside the assembled blob so
//! clients can fetch `GET /api/files/{*path}?manifest=1` to diff locally and upload only
//! changed 1 MiB chunks.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;

use crate::dedup::DedupStore;
use crate::error::ApiError;
use crate::paths::META_DIR;

pub const DEFAULT_CHUNK_SIZE: u64 = 1024 * 1024; // 1 MiB
pub const MAX_CHUNK_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
pub const MAX_EXISTS_BATCH: usize = 4096;

static CHUNK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkRef {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkManifest {
    pub chunk_size: u64,
    pub total_size: u64,
    pub sha256: String,
    pub chunks: Vec<ChunkRef>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ChunkGcReport {
    pub manifests_removed: u64,
    pub chunks_removed: u64,
    pub chunk_bytes_freed: u64,
}

pub fn normalize_sha256(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(s)
}

pub struct ChunkStore {
    root: PathBuf,
    /// Shared read lock for chunk writes/manifest assembly; exclusive write lock for GC.
    lock: RwLock<()>,
}

impl ChunkStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            lock: RwLock::new(()),
        }
    }

    pub fn chunks_root(&self) -> PathBuf {
        self.root.join(META_DIR).join("cas").join("chunks")
    }

    pub fn manifests_root(&self) -> PathBuf {
        self.root.join(META_DIR).join("manifests")
    }

    pub fn chunk_path(&self, sha256: &str) -> Option<PathBuf> {
        let s = normalize_sha256(sha256)?;
        Some(self.chunks_root().join(&s[..2]).join(s))
    }

    pub fn manifest_path(&self, full_sha256: &str) -> Option<PathBuf> {
        let s = normalize_sha256(full_sha256)?;
        Some(self.manifests_root().join(format!("{s}.json")))
    }

    /// Store a verified chunk atomically. Returns `(size, existed)`.
    pub async fn put_chunk(&self, sha256: &str, data: &[u8]) -> Result<(u64, bool), ApiError> {
        let Some(norm) = normalize_sha256(sha256) else {
            return Err(ApiError::bad_request("INVALID_SHA256", "chunk digest must be 64 hex characters"));
        };
        if data.len() > MAX_CHUNK_BYTES {
            return Err(ApiError::bad_request(
                "CHUNK_TOO_LARGE",
                format!("chunk exceeds maximum size of {MAX_CHUNK_BYTES} bytes"),
            ));
        }
        let actual = hex::encode(Sha256::digest(data));
        if actual != norm {
            return Err(ApiError::bad_request(
                "CHECKSUM_MISMATCH",
                format!("chunk sha256 mismatch: expected {norm}, got {actual}"),
            ));
        }
        let dst = self.chunk_path(&norm).unwrap();
        let _guard = self.lock.read().await;
        if let Ok(m) = tokio::fs::symlink_metadata(&dst).await {
            if m.is_file() && m.len() == data.len() as u64 {
                return Ok((m.len(), true));
            }
        }
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
        }
        let seq = CHUNK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = PathBuf::from(format!(
            "{}{}chunk-{}-{seq}",
            dst.display(),
            crate::TMP_MARKER,
            std::process::id()
        ));
        let mut f = tokio::fs::File::create(&tmp).await.map_err(ApiError::internal)?;
        f.write_all(data).await.map_err(ApiError::internal)?;
        f.sync_all().await.map_err(ApiError::internal)?;
        drop(f);
        if let Err(e) = tokio::fs::rename(&tmp, &dst).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(ApiError::internal(e));
        }
        Ok((data.len() as u64, false))
    }

    /// Check if a chunk exists; returns `Some(size)`.
    pub async fn head_chunk(&self, sha256: &str) -> Option<u64> {
        let dst = self.chunk_path(sha256)?;
        let _guard = self.lock.read().await;
        let m = tokio::fs::symlink_metadata(&dst).await.ok()?;
        m.is_file().then_some(m.len())
    }

    /// Partition a list of digests into `(present, missing)`.
    pub async fn check_exists(&self, digests: &[String]) -> Result<(Vec<String>, Vec<String>), ApiError> {
        if digests.len() > MAX_EXISTS_BATCH {
            return Err(ApiError::bad_request(
                "TOO_MANY_DIGESTS",
                format!("at most {MAX_EXISTS_BATCH} digests per request"),
            ));
        }
        let _guard = self.lock.read().await;
        let mut present = Vec::new();
        let mut missing = Vec::new();
        for raw in digests {
            let Some(norm) = normalize_sha256(raw) else {
                return Err(ApiError::bad_request("INVALID_SHA256", format!("invalid digest: {raw}")));
            };
            let p = self.chunks_root().join(&norm[..2]).join(&norm);
            if tokio::fs::symlink_metadata(&p)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                present.push(norm);
            } else {
                missing.push(norm);
            }
        }
        Ok((present, missing))
    }

    /// Persist a manifest keyed by the assembled object's full SHA-256.
    pub async fn save_manifest(&self, manifest: &ChunkManifest) -> Result<(), ApiError> {
        let Some(dst) = self.manifest_path(&manifest.sha256) else {
            return Err(ApiError::bad_request("INVALID_SHA256", "invalid manifest sha256"));
        };
        let _guard = self.lock.read().await;
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(ApiError::internal)?;
        }
        let bytes = serde_json::to_vec(manifest).map_err(ApiError::internal)?;
        let seq = CHUNK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = PathBuf::from(format!(
            "{}{}manifest-{}-{seq}",
            dst.display(),
            crate::TMP_MARKER,
            std::process::id()
        ));
        tokio::fs::write(&tmp, &bytes).await.map_err(ApiError::internal)?;
        if let Err(e) = tokio::fs::rename(&tmp, &dst).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(ApiError::internal(e));
        }
        Ok(())
    }

    /// Load a stored manifest for `full_sha256`, if present.
    pub async fn get_manifest(&self, full_sha256: &str) -> Option<ChunkManifest> {
        let dst = self.manifest_path(full_sha256)?;
        let _guard = self.lock.read().await;
        let bytes = tokio::fs::read(&dst).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Compute a fixed-chunk manifest on the fly for an existing file (for `?manifest=1&compute=1`).
    pub async fn compute_manifest_for_file(
        abs: &Path,
        chunk_size: u64,
    ) -> Result<ChunkManifest, ApiError> {
        let abs = abs.to_path_buf();
        let cs = chunk_size.clamp(64 * 1024, MAX_CHUNK_BYTES as u64) as usize;
        tokio::task::spawn_blocking(move || -> std::io::Result<ChunkManifest> {
            use std::io::Read;
            let mut f = std::fs::File::open(&abs)?;
            let mut buf = vec![0u8; cs];
            let mut full_hasher = Sha256::new();
            let mut chunks = Vec::new();
            let mut total_size = 0u64;
            loop {
                let mut filled = 0usize;
                while filled < cs {
                    let n = f.read(&mut buf[filled..])?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                if filled == 0 {
                    break;
                }
                let slice = &buf[..filled];
                full_hasher.update(slice);
                let csha = hex::encode(Sha256::digest(slice));
                chunks.push(ChunkRef {
                    sha256: csha,
                    size: filled as u64,
                });
                total_size += filled as u64;
            }
            Ok(ChunkManifest {
                chunk_size: cs as u64,
                total_size,
                sha256: hex::encode(full_hasher.finalize()),
                chunks,
            })
        })
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)
    }

    /// Garbage-collect orphaned manifests (whose full_sha256 is no longer anchored in `dedup`
    /// with `nlink >= 2`) and unreferenced chunks older than `grace_secs`.
    pub async fn gc_chunks(&self, dedup: &DedupStore, grace_secs: u64) -> ChunkGcReport {
        let _guard = self.lock.write().await;
        let mut report = ChunkGcReport::default();
        let mut live_chunks: HashSet<String> = HashSet::new();

        // 1. Walk manifests; remove those whose full_sha256 is no longer live in CAS.
        let mroot = self.manifests_root();
        if let Ok(mut rd) = tokio::fs::read_dir(&mroot).await {
            while let Ok(Some(ent)) = rd.next_entry().await {
                let path = ent.path();
                let Ok(bytes) = tokio::fs::read(&path).await else {
                    continue;
                };
                let Ok(manifest) = serde_json::from_slice::<ChunkManifest>(&bytes) else {
                    continue;
                };
                let live = match dedup.stat_cas(&manifest.sha256).await {
                    Some((_, nlink)) if nlink >= 2 => true,
                    _ => false,
                };
                if live {
                    for c in &manifest.chunks {
                        live_chunks.insert(c.sha256.clone());
                    }
                } else if tokio::fs::remove_file(&path).await.is_ok() {
                    report.manifests_removed += 1;
                }
            }
        }

        // 2. Walk chunks; remove unreferenced chunks older than grace_secs.
        let croot = self.chunks_root();
        let now = SystemTime::now();
        let grace = Duration::from_secs(grace_secs);
        if let Ok(mut buckets) = tokio::fs::read_dir(&croot).await {
            while let Ok(Some(bucket)) = buckets.next_entry().await {
                let bpath = bucket.path();
                if !bucket.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let Ok(mut entries) = tokio::fs::read_dir(&bpath).await else {
                    continue;
                };
                let mut remaining = 0usize;
                while let Ok(Some(ent)) = entries.next_entry().await {
                    let epath = ent.path();
                    let name = ent.file_name().to_string_lossy().into_owned();
                    let Ok(meta) = tokio::fs::symlink_metadata(&epath).await else {
                        continue;
                    };
                    if !meta.is_file() {
                        remaining += 1;
                        continue;
                    }
                    let old_enough = if grace_secs == 0 {
                        true
                    } else {
                        meta.modified()
                            .ok()
                            .and_then(|m| now.duration_since(m).ok())
                            .is_some_and(|age| age >= grace)
                    };
                    if !live_chunks.contains(&name) && old_enough {
                        let sz = meta.len();
                        if tokio::fs::remove_file(&epath).await.is_ok() {
                            report.chunks_removed += 1;
                            report.chunk_bytes_freed += sz;
                            continue;
                        }
                    }
                    remaining += 1;
                }
                if remaining == 0 {
                    let _ = tokio::fs::remove_dir(&bpath).await;
                }
            }
        }

        report
    }
}
