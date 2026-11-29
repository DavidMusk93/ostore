//! Soft-delete trash under `<root>/.ostore/trash/`.
//!
//! A user-facing delete (`DELETE /api/files/...`, S3 `DeleteObject`) does not
//! unlink data. It renames the object or directory into the trash, so the
//! delete is atomic and costs nothing even for large trees:
//!
//! ```text
//! <root>/.ostore/trash/<id>/meta.json   {"id","path","is_dir","size","deleted_at"}
//! <root>/.ostore/trash/<id>/data        the original file or directory tree
//! ```
//!
//! Entries are restorable until the retention window passes
//! (`OSTORE_TRASH_DAYS`, default 7). After that, a background sweep removes
//! them and runs CAS dedup GC so the space is reclaimed. Set
//! `OSTORE_TRASH_DAYS=0` to turn the trash off and go back to permanent deletes.
//!
//! The trash sits inside `.ostore/`, so it is already excluded from listings,
//! dedup scans, cluster sync, and path resolution.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::paths::META_DIR;

const TRASH_DIR: &str = "trash";
const META_FILE: &str = "meta.json";
const DATA_NAME: &str = "data";
const DEFAULT_DAYS: u64 = 7;

static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashEntry {
    pub id: String,
    /// Original object path, relative to the root.
    pub path: String,
    pub is_dir: bool,
    /// File size in bytes, or total bytes of the tree for directories.
    pub size: u64,
    pub deleted_at: DateTime<Utc>,
    /// When the retention sweep will permanently remove this entry.
    #[serde(default, skip_deserializing)]
    pub expires_at: Option<DateTime<Utc>>,
}

pub struct Trash {
    dir: PathBuf,
    /// `None` means the trash is off and deletes are permanent.
    retention: Option<Duration>,
}

impl Trash {
    pub fn new(root: &Path, retention: Option<Duration>) -> Self {
        Self { dir: root.join(META_DIR).join(TRASH_DIR), retention }
    }

    /// Read retention from `OSTORE_TRASH_DAYS` (default 7; `0` turns the trash off).
    pub fn from_env(root: &Path) -> Self {
        let days = std::env::var("OSTORE_TRASH_DAYS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_DAYS);
        let retention = (days > 0).then(|| Duration::from_secs(days * 86400));
        Self::new(root, retention)
    }

    pub fn enabled(&self) -> bool {
        self.retention.is_some()
    }

    pub fn retention_days(&self) -> u64 {
        self.retention.map(|d| d.as_secs() / 86400).unwrap_or(0)
    }

    fn valid_id(id: &str) -> bool {
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }

    fn entry_dir(&self, id: &str) -> Option<PathBuf> {
        Self::valid_id(id).then(|| self.dir.join(id))
    }

    fn with_expiry(&self, mut e: TrashEntry) -> TrashEntry {
        e.expires_at = self
            .retention
            .and_then(|r| chrono::Duration::from_std(r).ok())
            .map(|r| e.deleted_at + r);
        e
    }

    /// Move `abs` (the object at `rel`) into the trash. Returns the new entry.
    ///
    /// If the trash dir is on a different filesystem than `abs` (rename fails
    /// with `EXDEV`), the error is returned and nothing is deleted.
    pub async fn move_in(&self, abs: &Path, rel: &str, is_dir: bool) -> io::Result<TrashEntry> {
        let size = if is_dir {
            let p = abs.to_path_buf();
            tokio::task::spawn_blocking(move || tree_size(&p)).await.unwrap_or(0)
        } else {
            tokio::fs::metadata(abs).await.map(|m| m.len()).unwrap_or(0)
        };
        let now = Utc::now();
        let id = format!(
            "{}-{}-{}",
            now.timestamp_millis(),
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let entry_dir = self.dir.join(&id);
        tokio::fs::create_dir_all(&entry_dir).await?;
        let entry = TrashEntry { id, path: rel.to_string(), is_dir, size, deleted_at: now, expires_at: None };
        let meta = serde_json::to_vec_pretty(&entry).map_err(io::Error::other)?;
        tokio::fs::write(entry_dir.join(META_FILE), meta).await?;
        if let Err(e) = tokio::fs::rename(abs, entry_dir.join(DATA_NAME)).await {
            let _ = tokio::fs::remove_dir_all(&entry_dir).await;
            return Err(e);
        }
        Ok(self.with_expiry(entry))
    }

    async fn read_entry(&self, entry_dir: &Path) -> Option<TrashEntry> {
        let raw = tokio::fs::read(entry_dir.join(META_FILE)).await.ok()?;
        let e: TrashEntry = serde_json::from_slice(&raw).ok()?;
        Some(self.with_expiry(e))
    }

    /// All trash entries, newest first.
    pub async fn list(&self) -> Vec<TrashEntry> {
        let mut out = Vec::new();
        let Ok(mut rd) = tokio::fs::read_dir(&self.dir).await else {
            return out;
        };
        while let Ok(Some(de)) = rd.next_entry().await {
            if let Some(e) = self.read_entry(&de.path()).await {
                out.push(e);
            }
        }
        out.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
        out
    }

    pub async fn get(&self, id: &str) -> Option<TrashEntry> {
        let dir = self.entry_dir(id)?;
        self.read_entry(&dir).await
    }

    /// Move entry `id` back to `dest_abs` (its original location). Fails with
    /// `AlreadyExists` if something now occupies that path.
    pub async fn restore(&self, id: &str, dest_abs: &Path) -> io::Result<TrashEntry> {
        let dir = self.entry_dir(id).ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no such trash entry"))?;
        let entry = self
            .read_entry(&dir)
            .await
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no such trash entry"))?;
        if tokio::fs::symlink_metadata(dest_abs).await.is_ok() {
            return Err(io::Error::new(ErrorKind::AlreadyExists, "destination already exists"));
        }
        if let Some(parent) = dest_abs.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(dir.join(DATA_NAME), dest_abs).await?;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(entry)
    }

    /// Permanently remove entry `id`. Returns the removed entry.
    pub async fn purge(&self, id: &str) -> io::Result<TrashEntry> {
        let dir = self.entry_dir(id).ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no such trash entry"))?;
        let entry = self
            .read_entry(&dir)
            .await
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no such trash entry"))?;
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(entry)
    }

    /// Permanently remove entries past retention, plus broken entries (no
    /// readable meta) older than retention by mtime. Returns the number removed.
    pub async fn sweep_expired(&self) -> usize {
        let Some(retention) = self.retention else {
            return 0;
        };
        let Ok(cutoff) = chrono::Duration::from_std(retention).map(|r| Utc::now() - r) else {
            return 0;
        };
        let mut removed = 0;
        let Ok(mut rd) = tokio::fs::read_dir(&self.dir).await else {
            return 0;
        };
        while let Ok(Some(de)) = rd.next_entry().await {
            let path = de.path();
            let expired = match self.read_entry(&path).await {
                Some(e) => e.deleted_at < cutoff,
                None => de
                    .metadata()
                    .await
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| DateTime::<Utc>::from(t) < cutoff)
                    .unwrap_or(false),
            };
            if expired && tokio::fs::remove_dir_all(&path).await.is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

/// Total bytes of regular files under `p` (no symlink following).
fn tree_size(p: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for de in rd.flatten() {
            let Ok(ft) = de.file_type() else { continue };
            if ft.is_dir() {
                stack.push(de.path());
            } else if ft.is_file() {
                total += de.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// Regular files under `abs` (or `abs` itself if it is a file), paired with their object path rooted at `rel`.
pub fn list_files(abs: &Path, rel: &str) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    if abs.is_file() {
        out.push((abs.to_path_buf(), rel.to_string()));
        return out;
    }
    let mut stack = vec![(abs.to_path_buf(), rel.to_string())];
    while let Some((d, r)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for de in rd.flatten() {
            let Ok(ft) = de.file_type() else { continue };
            let name = de.file_name().to_string_lossy().into_owned();
            let child_rel = format!("{r}/{name}");
            if ft.is_dir() {
                stack.push((de.path(), child_rel));
            } else if ft.is_file() {
                out.push((de.path(), child_rel));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn move_list_restore_purge_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let t = Trash::new(root, Some(Duration::from_secs(86400)));
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f.txt"), b"hello").unwrap();

        let e = t.move_in(&root.join("a"), "a", true).await.unwrap();
        assert!(!root.join("a").exists());
        assert_eq!(e.size, 5);
        assert_eq!(t.list().await.len(), 1);

        // Restore refuses to clobber.
        std::fs::create_dir_all(root.join("a")).unwrap();
        assert_eq!(t.restore(&e.id, &root.join("a")).await.unwrap_err().kind(), ErrorKind::AlreadyExists);
        std::fs::remove_dir(root.join("a")).unwrap();
        t.restore(&e.id, &root.join("a")).await.unwrap();
        assert_eq!(std::fs::read(root.join("a/b/f.txt")).unwrap(), b"hello");
        assert!(t.list().await.is_empty());

        let e2 = t.move_in(&root.join("a/b/f.txt"), "a/b/f.txt", false).await.unwrap();
        assert_eq!(t.sweep_expired().await, 0);
        t.purge(&e2.id).await.unwrap();
        assert!(t.list().await.is_empty());
        assert!(t.purge("../../etc").await.is_err());
    }
}
