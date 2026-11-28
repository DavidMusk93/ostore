//! S2 `segment-packing`-inspired small-object packfile store and LSM-style compactor.
//!
//! Coalesces many small objects (`< 256 KiB`, e.g. metadata, thumbnails, sync blobs) into
//! immutable 16 MiB packfiles under `<root>/.ostore/packs/` so remote object storage (e.g.
//! Google Drive) receives 1 PUT per 16 MiB pack instead of 100+ tiny PUTs.
//!
//! Reads perform an indexed exact-range `seek + read_exact` and verify SHA-256 on every hit.
//! Compaction rewrites packs whose live-byte ratio drops below a threshold (default 50%),
//! reclaiming space amplification from deleted or overwritten small objects.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths::META_DIR;

/// Maximum single-object size eligible for small-object packing (256 KiB).
pub const PACK_MAX_OBJECT_BYTES: usize = 256 * 1024;

/// Target packfile cut size (16 MiB, matching S2's segment-packing batch target).
pub const PACK_TARGET_BYTES: u64 = 16 * 1024 * 1024;

const PACKS_DIR: &str = "packs";
const MANIFEST_FILE: &str = "manifest.json";

/// Index entry pointing a logical object path to an exact byte range inside a packfile.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackEntry {
    pub pack_id: u64,
    pub offset: u64,
    pub len: u64,
    pub sha256: String,
    pub mtime_nanos: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PackManifest {
    next_pack_id: u64,
    active_pack_id: Option<u64>,
    active_pack_len: u64,
    entries: HashMap<String, PackEntry>,
    pack_sizes: HashMap<u64, u64>,
}

/// Summary statistics for the small-object pack store.
#[derive(Debug, Clone, Serialize)]
pub struct PackStats {
    pub pack_count: usize,
    pub live_entries: usize,
    pub live_bytes: u64,
    pub total_pack_bytes: u64,
    pub space_amplification: f64,
}

/// Result of a compaction pass.
#[derive(Debug, Clone, Serialize)]
pub struct CompactStats {
    pub packs_compacted: usize,
    pub entries_moved: usize,
    pub bytes_reclaimed: u64,
}

/// Thread-safe small-object packfile store with indexed ranged reads and compaction.
pub struct PackStore {
    packs_root: PathBuf,
    target_pack_bytes: u64,
    state: Mutex<PackManifest>,
}

impl PackStore {
    /// Load or initialize the pack store under `<ostore_root>/.ostore/packs`.
    pub fn load(ostore_root: &Path) -> Self {
        Self::with_target_bytes(ostore_root.join(META_DIR).join(PACKS_DIR), PACK_TARGET_BYTES)
    }

    /// Create a pack store with an explicit directory and cut threshold (useful for tests).
    pub fn with_target_bytes(packs_root: PathBuf, target_pack_bytes: u64) -> Self {
        let _ = std::fs::create_dir_all(&packs_root);
        let manifest_path = packs_root.join(MANIFEST_FILE);
        let manifest = std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|s| serde_json::from_str::<PackManifest>(&s).ok())
            .unwrap_or(PackManifest {
                next_pack_id: 1,
                ..PackManifest::default()
            });
        Self {
            packs_root,
            target_pack_bytes: target_pack_bytes.max(1024),
            state: Mutex::new(manifest),
        }
    }

    fn pack_path(&self, pack_id: u64) -> PathBuf {
        self.packs_root.join(format!("pack-{pack_id:08}.pack"))
    }

    fn save_manifest(&self, manifest: &PackManifest) -> Result<(), String> {
        let path = self.packs_root.join(MANIFEST_FILE);
        let tmp = self.packs_root.join(format!("{MANIFEST_FILE}.tmp"));
        let json = serde_json::to_vec_pretty(manifest).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, &json).map_err(|e| format!("write manifest tmp: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("rename manifest: {e}"))?;
        Ok(())
    }

    /// Append a small object into the active packfile (cutting a new pack at `target_pack_bytes`).
    pub fn append_small(&self, rel_path: &str, data: &[u8]) -> Result<PackEntry, String> {
        let len = data.len() as u64;
        let sha256 = hex::encode(Sha256::digest(data));
        let mtime_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        let mut guard = self.state.lock().map_err(|_| "pack lock poisoned".to_string())?;
        let pack_id = match guard.active_pack_id {
            Some(id) if guard.active_pack_len.saturating_add(len) <= self.target_pack_bytes => id,
            _ => {
                let id = guard.next_pack_id.max(1);
                guard.next_pack_id = id + 1;
                guard.active_pack_id = Some(id);
                guard.active_pack_len = 0;
                id
            }
        };

        let offset = guard.active_pack_len;
        let path = self.pack_path(pack_id);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("open packfile: {e}"))?;
        file.write_all(data)
            .map_err(|e| format!("write packfile: {e}"))?;
        file.sync_data()
            .map_err(|e| format!("sync packfile: {e}"))?;

        let new_len = offset.saturating_add(len);
        guard.active_pack_len = new_len;
        guard.pack_sizes.insert(pack_id, new_len);

        let entry = PackEntry {
            pack_id,
            offset,
            len,
            sha256,
            mtime_nanos,
        };
        guard.entries.insert(rel_path.to_string(), entry.clone());
        self.save_manifest(&guard)?;
        Ok(entry)
    }

    /// Read a packed object by its exact byte range and verify its SHA-256 checksum.
    pub fn read_exact(&self, rel_path: &str) -> Result<Option<Bytes>, String> {
        let entry = {
            let guard = self.state.lock().map_err(|_| "pack lock poisoned".to_string())?;
            guard.entries.get(rel_path).cloned()
        };
        let Some(entry) = entry else {
            return Ok(None);
        };

        let path = self.pack_path(entry.pack_id);
        let mut file = std::fs::File::open(&path).map_err(|e| format!("open pack: {e}"))?;
        file.seek(SeekFrom::Start(entry.offset))
            .map_err(|e| format!("seek pack: {e}"))?;
        let mut buf = vec![0u8; entry.len as usize];
        file.read_exact(&mut buf)
            .map_err(|e| format!("read pack slice: {e}"))?;

        let actual_sha = hex::encode(Sha256::digest(&buf));
        if actual_sha != entry.sha256 {
            return Err(format!(
                "pack checksum mismatch for {rel_path}: expected {}, got {actual_sha}",
                entry.sha256
            ));
        }
        Ok(Some(Bytes::from(buf)))
    }

    /// Remove a logical key from the pack manifest (physical bytes reclaimed by [`Self::compact`]).
    pub fn delete(&self, rel_path: &str) -> Result<bool, String> {
        let mut guard = self.state.lock().map_err(|_| "pack lock poisoned".to_string())?;
        let removed = guard.entries.remove(rel_path).is_some();
        if removed {
            self.save_manifest(&guard)?;
        }
        Ok(removed)
    }

    /// Compute current live bytes, total pack bytes, and space amplification.
    pub fn stats(&self) -> PackStats {
        let Ok(guard) = self.state.lock() else {
            return PackStats {
                pack_count: 0,
                live_entries: 0,
                live_bytes: 0,
                total_pack_bytes: 0,
                space_amplification: 1.0,
            };
        };
        let live_bytes: u64 = guard.entries.values().map(|e| e.len).sum();
        let total_pack_bytes: u64 = guard.pack_sizes.values().sum();
        let space_amplification = if live_bytes == 0 {
            if total_pack_bytes == 0 { 1.0 } else { f64::INFINITY }
        } else {
            (total_pack_bytes as f64) / (live_bytes as f64)
        };
        PackStats {
            pack_count: guard.pack_sizes.len(),
            live_entries: guard.entries.len(),
            live_bytes,
            total_pack_bytes,
            space_amplification,
        }
    }

    /// Compact sealed packfiles whose live-byte ratio is below `live_ratio_threshold` (e.g. `0.5`).
    pub fn compact(&self, live_ratio_threshold: f64) -> Result<CompactStats, String> {
        let mut guard = self.state.lock().map_err(|_| "pack lock poisoned".to_string())?;

        // Aggregate live bytes per packfile.
        let mut live_per_pack: HashMap<u64, u64> = HashMap::new();
        for entry in guard.entries.values() {
            *live_per_pack.entry(entry.pack_id).or_insert(0) += entry.len;
        }

        let candidates: Vec<u64> = guard
            .pack_sizes
            .iter()
            .filter_map(|(&pid, &total)| {
                if total == 0 {
                    return Some(pid);
                }
                let live = live_per_pack.get(&pid).copied().unwrap_or(0);
                let ratio = (live as f64) / (total as f64);
                (ratio < live_ratio_threshold).then_some(pid)
            })
            .collect();

        if candidates.is_empty() {
            return Ok(CompactStats {
                packs_compacted: 0,
                entries_moved: 0,
                bytes_reclaimed: 0,
            });
        }

        let candidate_set: std::collections::HashSet<u64> = candidates.iter().copied().collect();
        let mut surviving: Vec<(String, PackEntry)> = guard
            .entries
            .iter()
            .filter(|(_, e)| candidate_set.contains(&e.pack_id))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // Group surviving entries by key prefix for better read locality after compaction.
        surviving.sort_by(|a, b| a.0.cmp(&b.0));

        let mut bytes_before: u64 = 0;
        for &pid in &candidates {
            bytes_before = bytes_before.saturating_add(guard.pack_sizes.get(&pid).copied().unwrap_or(0));
        }

        let mut bytes_written: u64 = 0;
        let mut entries_moved: usize = 0;
        if !surviving.is_empty() {
            let new_pack_id = guard.next_pack_id.max(1);
            guard.next_pack_id = new_pack_id + 1;
            let new_path = self.pack_path(new_pack_id);
            let mut out = std::fs::File::create(&new_path)
                .map_err(|e| format!("create compacted pack: {e}"))?;

            let mut offset: u64 = 0;
            for (key, old_entry) in surviving {
                let old_path = self.pack_path(old_entry.pack_id);
                let mut src = std::fs::File::open(&old_path)
                    .map_err(|e| format!("open old pack {}: {e}", old_entry.pack_id))?;
                src.seek(SeekFrom::Start(old_entry.offset))
                    .map_err(|e| format!("seek old pack: {e}"))?;
                let mut buf = vec![0u8; old_entry.len as usize];
                src.read_exact(&mut buf)
                    .map_err(|e| format!("read old pack: {e}"))?;
                out.write_all(&buf)
                    .map_err(|e| format!("write compacted pack: {e}"))?;

                guard.entries.insert(
                    key,
                    PackEntry {
                        pack_id: new_pack_id,
                        offset,
                        len: old_entry.len,
                        sha256: old_entry.sha256,
                        mtime_nanos: old_entry.mtime_nanos,
                    },
                );
                offset = offset.saturating_add(old_entry.len);
                entries_moved += 1;
            }
            out.sync_all().map_err(|e| format!("sync compacted pack: {e}"))?;
            guard.pack_sizes.insert(new_pack_id, offset);
            bytes_written = offset;
        }

        for &pid in &candidates {
            guard.pack_sizes.remove(&pid);
            if guard.active_pack_id == Some(pid) {
                guard.active_pack_id = None;
                guard.active_pack_len = 0;
            }
            let _ = std::fs::remove_file(self.pack_path(pid));
        }

        self.save_manifest(&guard)?;
        Ok(CompactStats {
            packs_compacted: candidates.len(),
            entries_moved,
            bytes_reclaimed: bytes_before.saturating_sub(bytes_written),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_small_objects_reads_exact_and_compacts_dead_space() {
        let dir = std::env::temp_dir().join(format!(
            "ostore-pack-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = PackStore::with_target_bytes(dir.clone(), 4096);

        for i in 0..20 {
            let key = format!("clipvault/sync/item-{i:02}.json");
            let payload = format!("{{\"id\":{i},\"data\":\"{}\"}}", "x".repeat(120));
            store.append_small(&key, payload.as_bytes()).unwrap();
        }
        let st_before = store.stats();
        assert_eq!(st_before.live_entries, 20);
        assert_eq!(st_before.pack_count, 1, "all 20 tiny objects coalesce into 1 packfile");

        // Verify exact ranged read + checksum verification.
        let got = store.read_exact("clipvault/sync/item-07.json").unwrap().unwrap();
        assert!(std::str::from_utf8(&got).unwrap().contains("\"id\":7"));

        // Delete 15 of 20 entries -> live ratio drops to 25% (< 50% threshold).
        for i in 0..15 {
            assert!(store.delete(&format!("clipvault/sync/item-{i:02}.json")).unwrap());
        }
        let cmp = store.compact(0.5).unwrap();
        assert_eq!(cmp.packs_compacted, 1);
        assert_eq!(cmp.entries_moved, 5);
        assert!(cmp.bytes_reclaimed > 0);

        // Surviving entries still read identically with verified SHA-256.
        for i in 15..20 {
            let key = format!("clipvault/sync/item-{i:02}.json");
            let got = store.read_exact(&key).unwrap().unwrap();
            assert!(std::str::from_utf8(&got).unwrap().contains(&format!("\"id\":{i}")));
        }
        assert!(store.read_exact("clipvault/sync/item-00.json").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
