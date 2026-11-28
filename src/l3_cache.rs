//! S2 `cachey` + OpenDAL `ConcurrentReader`-inspired 4 MiB aligned paged read-through cache
//! for L3 (Google Drive) objects.
//!
//! Features:
//! - Fixed 4 MiB aligned pages under `<root>/.ostore/l3-cache/<file_id>/<page_idx>.page`
//! - Per-page single-flight deduplication (concurrent readers never double-fetch a page)
//! - Zero-copy `Bytes::slice` chunk list output (`Vec<Bytes>`) with concurrent multi-page fetch
//! - Adaptive sequential prefetch: 1 page (4 MiB) on random seek, ramping up to 4 concurrent
//!   pages (16 MiB) during sustained sequential playback or ML dataset scans
//! - Bounded LRU disk quota (default 10 GiB via `OSTORE_L3_CACHE_GB`)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use futures::future::try_join_all;
use tokio::sync::Mutex;

use crate::cluster::gdrive::GDriveClient;
use crate::paths::META_DIR;

/// Fixed page size (4 MiB) for L3 read-through caching.
pub const L3_PAGE_SIZE: u64 = 4 * 1024 * 1024;

/// Maximum Range read length served through the page cache (16 MiB = 4 pages).
/// Larger downloads stream directly from Google Drive without polluting the page cache.
pub const L3_CACHE_MAX_RANGE_BYTES: u64 = 16 * 1024 * 1024;

/// Default L3 disk cache quota (10 GiB).
const DEFAULT_L3_CACHE_GB: u64 = 10;

const L3_CACHE_DIR: &str = "l3-cache";

/// Compute adaptive prefetch depth (in 4 MiB pages) from sequential streak length.
pub fn prefetch_depth_for_streak(streak: u32) -> u64 {
    match streak {
        0 => 1,
        1 => 2,
        _ => 4,
    }
}

/// Bounded LRU 4 MiB paged read-through cache for L3 remote objects.
pub struct L3PageCache {
    cache_root: PathBuf,
    max_bytes: u64,
    inflight: Mutex<HashMap<(String, u64), Arc<Mutex<()>>>>,
    seq_tracker: Mutex<HashMap<String, (u64, u32)>>,
    evict_lock: Mutex<()>,
}

impl L3PageCache {
    /// Create an `L3PageCache` rooted at `<ostore_root>/.ostore/l3-cache`.
    pub fn new(ostore_root: &Path) -> Self {
        let max_gb = std::env::var("OSTORE_L3_CACHE_GB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_L3_CACHE_GB);
        Self::with_max_bytes(
            ostore_root.join(META_DIR).join(L3_CACHE_DIR),
            max_gb.saturating_mul(1024 * 1024 * 1024),
        )
    }

    /// Create an `L3PageCache` with an explicit directory and byte budget (useful for tests).
    pub fn with_max_bytes(cache_root: PathBuf, max_bytes: u64) -> Self {
        Self {
            cache_root,
            max_bytes,
            inflight: Mutex::new(HashMap::new()),
            seq_tracker: Mutex::new(HashMap::new()),
            evict_lock: Mutex::new(()),
        }
    }

    fn page_path(&self, file_id: &str, page_idx: u64) -> PathBuf {
        let safe_id: String = file_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        self.cache_root.join(safe_id).join(format!("{page_idx}.page"))
    }

    async fn page_lock(&self, file_id: &str, page_idx: u64) -> Arc<Mutex<()>> {
        let mut map = self.inflight.lock().await;
        if map.len() > 4096 {
            map.retain(|_, v| Arc::strong_count(v) > 1);
        }
        Arc::clone(
            map.entry((file_id.to_string(), page_idx))
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn record_access_streak(&self, file_id: &str, first_page: u64, last_page: u64) -> u32 {
        let mut map = self.seq_tracker.lock().await;
        if map.len() > 1024 {
            map.clear();
        }
        let streak = match map.get(file_id).copied() {
            Some((prev_last, prev_streak))
                if first_page == prev_last || first_page == prev_last.saturating_add(1) =>
            {
                prev_streak.saturating_add(1).min(4)
            }
            _ => 0,
        };
        map.insert(file_id.to_string(), (last_page, streak));
        streak
    }

    /// Read exact byte range `[start, end_inclusive]` as a zero-copy list of `Bytes` chunks.
    ///
    /// Multi-page ranges are fetched concurrently, and adaptive sequential prefetch warms
    /// 1..=4 pages ahead in the background. Returns `(chunks, total_bytes, all_pages_hit_cache)`.
    pub async fn read_range_chunks(
        self: &Arc<Self>,
        gdrive: &Arc<GDriveClient>,
        file_id: &str,
        total_size: u64,
        start: u64,
        end_inclusive: u64,
    ) -> Result<(Vec<Bytes>, u64, bool), String> {
        if total_size == 0 || start > end_inclusive || end_inclusive >= total_size {
            return Err(format!("invalid range {start}-{end_inclusive} for size {total_size}"));
        }

        let first_page = start / L3_PAGE_SIZE;
        let last_page = end_inclusive / L3_PAGE_SIZE;

        // Fetch all spanning pages concurrently (OpenDAL ConcurrentReader style).
        let page_futs = (first_page..=last_page).map(|page_idx| async move {
            let (page_bytes, hit) = self
                .fetch_or_load_page(gdrive, file_id, total_size, page_idx)
                .await?;
            Ok::<(u64, Bytes, bool), String>((page_idx, page_bytes, hit))
        });
        let pages = try_join_all(page_futs).await?;

        let mut chunks = Vec::with_capacity(pages.len());
        let mut total_bytes = 0u64;
        let mut all_hits = true;
        for (page_idx, page_bytes, hit) in pages {
            if !hit {
                all_hits = false;
            }
            let page_start = page_idx * L3_PAGE_SIZE;
            let slice_start = usize::try_from(start.saturating_sub(page_start)).unwrap_or(0);
            let slice_end = usize::try_from(
                (end_inclusive - page_start + 1).min(page_bytes.len() as u64),
            )
            .unwrap_or(page_bytes.len());
            if slice_start < slice_end && slice_end <= page_bytes.len() {
                let slice = page_bytes.slice(slice_start..slice_end);
                total_bytes = total_bytes.saturating_add(slice.len() as u64);
                chunks.push(slice);
            }
        }

        // Adaptive concurrent prefetch: 1 page on random seek, up to 4 pages on sequential scans.
        let streak = self.record_access_streak(file_id, first_page, last_page).await;
        let depth = prefetch_depth_for_streak(streak);
        for offset in 1..=depth {
            let next_page = last_page.saturating_add(offset);
            if next_page.saturating_mul(L3_PAGE_SIZE) >= total_size {
                break;
            }
            let next_path = self.page_path(file_id, next_page);
            if !next_path.exists() {
                let cache = Arc::clone(self);
                let gd = Arc::clone(gdrive);
                let fid = file_id.to_string();
                tokio::spawn(async move {
                    let _ = cache.fetch_or_load_page(&gd, &fid, total_size, next_page).await;
                });
            }
        }

        Ok((chunks, total_bytes, all_hits))
    }

    /// Fetch a single 4 MiB aligned page from disk cache or Google Drive (single-flight per page).
    async fn fetch_or_load_page(
        &self,
        gdrive: &GDriveClient,
        file_id: &str,
        total_size: u64,
        page_idx: u64,
    ) -> Result<(Bytes, bool), String> {
        let page_start = page_idx * L3_PAGE_SIZE;
        if page_start >= total_size {
            return Err("page index past EOF".to_string());
        }
        let page_end = (page_start + L3_PAGE_SIZE - 1).min(total_size - 1);
        let expected_len = (page_end - page_start + 1) as usize;
        let path = self.page_path(file_id, page_idx);

        // Fast path: already on disk with exact expected size.
        if let Ok(data) = tokio::fs::read(&path).await {
            if data.len() == expected_len {
                touch_mtime_best_effort(&path);
                return Ok((Bytes::from(data), true));
            }
        }

        // Single-flight lock so concurrent requests for the same page only hit GDrive once.
        let lock = self.page_lock(file_id, page_idx).await;
        let _guard = lock.lock().await;

        if let Ok(data) = tokio::fs::read(&path).await {
            if data.len() == expected_len {
                return Ok((Bytes::from(data), true));
            }
        }

        let data = gdrive.download_range(file_id, page_start, page_end).await?;
        if data.len() != expected_len {
            return Err(format!(
                "gdrive short read for page {page_idx}: got {}, expected {expected_len}",
                data.len()
            ));
        }

        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let tmp = path.with_extension(format!("tmp-{}", unix_nanos()));
        if tokio::fs::write(&tmp, &data).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, &path).await;
        }

        if self.max_bytes > 0 {
            self.evict_if_needed().await;
        }

        Ok((data, false))
    }

    /// Evict oldest cached pages when total L3 cache size exceeds `max_bytes`.
    pub async fn evict_if_needed(&self) {
        let Ok(_guard) = self.evict_lock.try_lock() else {
            return;
        };
        let root = self.cache_root.clone();
        let max_bytes = self.max_bytes;
        let _ = tokio::task::spawn_blocking(move || {
            let mut files: Vec<(PathBuf, u64, u128)> = Vec::new();
            let mut total: u64 = 0;
            let Ok(dirs) = std::fs::read_dir(&root) else {
                return;
            };
            for dir_entry in dirs.flatten() {
                let p = dir_entry.path();
                if !p.is_dir() {
                    continue;
                }
                let Ok(pages) = std::fs::read_dir(&p) else {
                    continue;
                };
                for page_entry in pages.flatten() {
                    let pp = page_entry.path();
                    if pp.extension().and_then(|e| e.to_str()) != Some("page") {
                        continue;
                    }
                    if let Ok(meta) = page_entry.metadata() {
                        let sz = meta.len();
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        total = total.saturating_add(sz);
                        files.push((pp, sz, mtime));
                    }
                }
            }
            if total <= max_bytes {
                return;
            }
            let target = max_bytes.saturating_mul(85) / 100;
            files.sort_by_key(|(_, _, mtime)| *mtime);
            for (pp, sz, _) in files {
                if total <= target {
                    break;
                }
                if std::fs::remove_file(&pp).is_ok() {
                    total = total.saturating_sub(sz);
                }
            }
        })
        .await;
    }
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn touch_mtime_best_effort(path: &Path) {
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = f.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_path_sanitizes_file_id() {
        let cache = L3PageCache::with_max_bytes(PathBuf::from("/tmp/l3test"), 1024);
        let p = cache.page_path("../evil/id:1", 3);
        assert_eq!(p, PathBuf::from("/tmp/l3test/___evil_id_1/3.page"));
    }

    #[tokio::test]
    async fn sequential_reads_ramp_prefetch_depth_and_random_seek_resets() {
        let cache = L3PageCache::with_max_bytes(PathBuf::from("/tmp/l3test-seq"), 1024);
        assert_eq!(prefetch_depth_for_streak(cache.record_access_streak("f1", 0, 0).await), 1);
        assert_eq!(prefetch_depth_for_streak(cache.record_access_streak("f1", 1, 1).await), 2);
        assert_eq!(prefetch_depth_for_streak(cache.record_access_streak("f1", 2, 2).await), 4);
        // Random seek far away resets streak back to 1 page (4 MiB) for low TTFB.
        assert_eq!(prefetch_depth_for_streak(cache.record_access_streak("f1", 20, 20).await), 1);
    }
}
