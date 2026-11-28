//! OpenDAL-inspired unified `StorageBackend` (`Accessor` + `Capability`) abstraction
//! and O(1) range-seekable 64 KiB authenticated block encryption (`BlockCipher`).
//!
//! Decouples `ostore`'s gateway, caching, and tiering logic from concrete storage drivers
//! (local NVMe, VPS HTTP peers, Google Drive, S3/R2, OneDrive/WebDAV) and enables
//! zero-trust encrypted storage on untrusted cloud drives without sacrificing random
//! HTTP Range video seeking or ML dataset shard slicing.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::cluster::gdrive::GDriveClient;
use crate::resilience::OpError;

type HmacSha256 = Hmac<Sha256>;

/// Boxed future alias keeping `StorageBackend` object-safe across heterogeneous drivers.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Static capabilities declared by a storage backend (OpenDAL `Capability` pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCapability {
    pub native_range: bool,
    pub concurrent_multipart: bool,
    pub server_md5: bool,
    pub max_qps: u32,
}

/// Unified object metadata returned by [`StorageBackend::stat`].
#[derive(Debug, Clone)]
pub struct ObjectMeta {
    pub size: u64,
    pub etag: Option<String>,
    pub content_type: Option<String>,
    pub backend_id: String,
}

/// Unified low-level storage driver interface (OpenDAL `Accessor` pattern).
pub trait StorageBackend: Send + Sync {
    fn id(&self) -> &str;
    fn capability(&self) -> BackendCapability;
    fn stat<'a>(&'a self, rel_path: &'a str) -> BoxFuture<'a, Result<Option<ObjectMeta>, OpError>>;
    fn read_range<'a>(
        &'a self,
        rel_path: &'a str,
        start: u64,
        end_inclusive: u64,
    ) -> BoxFuture<'a, Result<Bytes, OpError>>;
    fn delete<'a>(&'a self, rel_path: &'a str) -> BoxFuture<'a, Result<(), OpError>>;
}

/// Local POSIX filesystem backend (L1 NVMe/SSD).
pub struct LocalFsBackend {
    id: String,
    root: PathBuf,
}

impl LocalFsBackend {
    pub fn new(id: impl Into<String>, root: PathBuf) -> Self {
        Self {
            id: id.into(),
            root,
        }
    }
}

impl StorageBackend for LocalFsBackend {
    fn id(&self) -> &str {
        &self.id
    }

    fn capability(&self) -> BackendCapability {
        BackendCapability {
            native_range: true,
            concurrent_multipart: true,
            server_md5: true,
            max_qps: 0,
        }
    }

    fn stat<'a>(&'a self, rel_path: &'a str) -> BoxFuture<'a, Result<Option<ObjectMeta>, OpError>> {
        Box::pin(async move {
            let (abs, _) = crate::paths::resolve_nonroot(&self.root, rel_path)
                .map_err(|e| OpError::permanent(e.message))?;
            match tokio::fs::metadata(&abs).await {
                Ok(m) if m.is_file() => Ok(Some(ObjectMeta {
                    size: m.len(),
                    etag: None,
                    content_type: Some(crate::content_type::detect_content_type_from_path(&abs)),
                    backend_id: self.id.clone(),
                })),
                Ok(_) => Ok(None),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(OpError::temporary(e.to_string())),
            }
        })
    }

    fn read_range<'a>(
        &'a self,
        rel_path: &'a str,
        start: u64,
        end_inclusive: u64,
    ) -> BoxFuture<'a, Result<Bytes, OpError>> {
        Box::pin(async move {
            if start > end_inclusive {
                return Err(OpError::permanent("invalid range"));
            }
            let (abs, _) = crate::paths::resolve_nonroot(&self.root, rel_path)
                .map_err(|e| OpError::permanent(e.message))?;
            let mut f = tokio::fs::File::open(&abs)
                .await
                .map_err(|e| OpError::permanent(e.to_string()))?;
            f.seek(std::io::SeekFrom::Start(start))
                .await
                .map_err(|e| OpError::temporary(e.to_string()))?;
            let len = usize::try_from(end_inclusive - start + 1)
                .map_err(|_| OpError::permanent("range too large"))?;
            let mut buf = vec![0u8; len];
            f.read_exact(&mut buf)
                .await
                .map_err(|e| OpError::temporary(e.to_string()))?;
            Ok(Bytes::from(buf))
        })
    }

    fn delete<'a>(&'a self, rel_path: &'a str) -> BoxFuture<'a, Result<(), OpError>> {
        Box::pin(async move {
            let (abs, _) = crate::paths::resolve_nonroot(&self.root, rel_path)
                .map_err(|e| OpError::permanent(e.message))?;
            match tokio::fs::remove_file(&abs).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(OpError::temporary(e.to_string())),
            }
        })
    }
}

/// Google Drive L3 backend adapter implementing [`StorageBackend`].
pub struct GDriveBackend {
    id: String,
    client: Arc<GDriveClient>,
}

impl GDriveBackend {
    pub fn new(id: impl Into<String>, client: Arc<GDriveClient>) -> Self {
        Self {
            id: id.into(),
            client,
        }
    }
}

impl StorageBackend for GDriveBackend {
    fn id(&self) -> &str {
        &self.id
    }

    fn capability(&self) -> BackendCapability {
        BackendCapability {
            native_range: true,
            concurrent_multipart: false,
            server_md5: true,
            max_qps: 8,
        }
    }

    fn stat<'a>(&'a self, rel_path: &'a str) -> BoxFuture<'a, Result<Option<ObjectMeta>, OpError>> {
        Box::pin(async move {
            let meta = self
                .client
                .get_file_metadata(rel_path)
                .await
                .map_err(OpError::temporary)?;
            Ok(meta.filter(|m| !m.is_dir).map(|m| ObjectMeta {
                size: m.size,
                etag: m.md5,
                content_type: Some(m.mime_type),
                backend_id: self.id.clone(),
            }))
        })
    }

    fn read_range<'a>(
        &'a self,
        rel_path: &'a str,
        start: u64,
        end_inclusive: u64,
    ) -> BoxFuture<'a, Result<Bytes, OpError>> {
        Box::pin(async move {
            let Some(meta) = self
                .client
                .get_file_metadata(rel_path)
                .await
                .map_err(OpError::temporary)?
            else {
                return Err(OpError::permanent("object not found on gdrive"));
            };
            self.client
                .download_range(&meta.id, start, end_inclusive)
                .await
                .map_err(OpError::temporary)
        })
    }

    fn delete<'a>(&'a self, rel_path: &'a str) -> BoxFuture<'a, Result<(), OpError>> {
        Box::pin(async move {
            self.client
                .delete_file(rel_path)
                .await
                .map_err(OpError::temporary)
        })
    }
}

/// Plaintext block size (64 KiB) for O(1) range-seekable authenticated block encryption.
pub const CIPHER_BLOCK_BYTES: usize = 64 * 1024;
/// Per-block HMAC-SHA256 authentication tag size (32 bytes).
pub const CIPHER_TAG_BYTES: usize = 32;
/// On-wire size of a full encrypted block (64 KiB + 32 B tag).
pub const CIPHER_FRAME_BYTES: usize = CIPHER_BLOCK_BYTES + CIPHER_TAG_BYTES;

/// Range-seekable encrypt-then-MAC block cipher (SHA-256 CTR + HMAC-SHA256 per 64 KiB block).
///
/// Each 64 KiB plaintext block is encrypted and authenticated independently using
/// `(enc_key, mac_key, object_salt, block_index)`, allowing random HTTP Range reads
/// to fetch, verify, and decrypt only the overlapping blocks in O(1).
#[derive(Clone)]
pub struct BlockCipher {
    enc_key: [u8; 32],
    mac_key: [u8; 32],
}

impl BlockCipher {
    /// Derive independent encryption and MAC subkeys from a master secret.
    pub fn from_secret(master_secret: &[u8]) -> Self {
        let enc_key: [u8; 32] = Sha256::new()
            .chain_update(b"ostore-block-enc-v1:")
            .chain_update(master_secret)
            .finalize()
            .into();
        let mac_key: [u8; 32] = Sha256::new()
            .chain_update(b"ostore-block-mac-v1:")
            .chain_update(master_secret)
            .finalize()
            .into();
        Self { enc_key, mac_key }
    }

    fn xor_keystream(&self, salt: &[u8; 16], block_idx: u64, data: &mut [u8]) {
        let mut ctr: u32 = 0;
        for chunk in data.chunks_mut(32) {
            let mask = Sha256::new()
                .chain_update(self.enc_key)
                .chain_update(salt)
                .chain_update(block_idx.to_be_bytes())
                .chain_update(ctr.to_be_bytes())
                .finalize();
            for (b, m) in chunk.iter_mut().zip(mask.iter()) {
                *b ^= *m;
            }
            ctr = ctr.wrapping_add(1);
        }
    }

    fn compute_tag(&self, salt: &[u8; 16], block_idx: u64, ciphertext: &[u8]) -> [u8; 32] {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.mac_key)
            .expect("HMAC-SHA256 accepts 32-byte key");
        mac.update(salt);
        mac.update(&block_idx.to_be_bytes());
        mac.update(ciphertext);
        mac.finalize().into_bytes().into()
    }

    /// Encrypt one plaintext block (`<= 64 KiB`) into `[ciphertext || 32-byte HMAC tag]`.
    pub fn encrypt_block(&self, salt: &[u8; 16], block_idx: u64, plaintext: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plaintext.len() + CIPHER_TAG_BYTES);
        out.extend_from_slice(plaintext);
        self.xor_keystream(salt, block_idx, &mut out);
        let tag = self.compute_tag(salt, block_idx, &out);
        out.extend_from_slice(&tag);
        out
    }

    /// Authenticate and decrypt one framed block `[ciphertext || 32-byte tag]`.
    pub fn decrypt_block(&self, salt: &[u8; 16], block_idx: u64, frame: &[u8]) -> Result<Vec<u8>, String> {
        if frame.len() < CIPHER_TAG_BYTES {
            return Err("truncated ciphertext block".to_string());
        }
        let ct_len = frame.len() - CIPHER_TAG_BYTES;
        let (ct, provided_tag) = frame.split_at(ct_len);
        let expected_tag = self.compute_tag(salt, block_idx, ct);
        let mut diff = 0u8;
        for (&a, &b) in provided_tag.iter().zip(expected_tag.iter()) {
            diff |= a ^ b;
        }
        if diff != 0 {
            return Err(format!("block {block_idx} authentication failed (corrupted or tampered)"));
        }
        let mut plain = ct.to_vec();
        self.xor_keystream(salt, block_idx, &mut plain);
        Ok(plain)
    }

    /// Map a plaintext byte range `[start, end_inclusive]` to the inclusive encrypted byte span
    /// required to decrypt it in O(1) without reading preceding blocks.
    pub fn encrypted_span_for_range(start: u64, end_inclusive: u64, total_encrypted_size: u64) -> (u64, u64, u64, u64) {
        let first_block = start / (CIPHER_BLOCK_BYTES as u64);
        let last_block = end_inclusive / (CIPHER_BLOCK_BYTES as u64);
        let enc_start = first_block * (CIPHER_FRAME_BYTES as u64);
        let enc_end = ((last_block + 1) * (CIPHER_FRAME_BYTES as u64) - 1)
            .min(total_encrypted_size.saturating_sub(1));
        (first_block, last_block, enc_start, enc_end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_cipher_supports_o1_random_range_decrypt_and_detects_tampering() {
        let cipher = BlockCipher::from_secret(b"super-secret-master-key");
        let salt = [7u8; 16];
        let plaintext: Vec<u8> = (0..(CIPHER_BLOCK_BYTES * 2 + 5000))
            .map(|i| (i % 251) as u8)
            .collect();

        // Encrypt whole object block-by-block.
        let mut encrypted = Vec::new();
        for (idx, chunk) in plaintext.chunks(CIPHER_BLOCK_BYTES).enumerate() {
            encrypted.extend_from_slice(&cipher.encrypt_block(&salt, idx as u64, chunk));
        }

        // Random Range spanning across block 0 -> block 1 boundary.
        let start = (CIPHER_BLOCK_BYTES - 100) as u64;
        let end = (CIPHER_BLOCK_BYTES + 250) as u64;
        let (first_b, last_b, enc_s, enc_e) =
            BlockCipher::encrypted_span_for_range(start, end, encrypted.len() as u64);
        assert_eq!((first_b, last_b), (0, 1));

        let fetched = &encrypted[enc_s as usize..=enc_e as usize];
        let mut recovered = Vec::new();
        for (i, frame) in fetched.chunks(CIPHER_FRAME_BYTES).enumerate() {
            let bidx = first_b + (i as u64);
            let plain_block = cipher.decrypt_block(&salt, bidx, frame).unwrap();
            let b_start = bidx * (CIPHER_BLOCK_BYTES as u64);
            let s = start.saturating_sub(b_start) as usize;
            let e = ((end - b_start + 1) as usize).min(plain_block.len());
            recovered.extend_from_slice(&plain_block[s..e]);
        }
        assert_eq!(recovered, plaintext[start as usize..=end as usize]);

        // Flipping 1 bit in block 1 must fail authentication.
        let mut tampered = encrypted[CIPHER_FRAME_BYTES..CIPHER_FRAME_BYTES * 2].to_vec();
        tampered[42] ^= 0x01;
        assert!(cipher.decrypt_block(&salt, 1, &tampered).is_err());
    }

    #[tokio::test]
    async fn local_fs_backend_stat_range_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("datasets/shard.bin");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, b"0123456789abcdef").unwrap();

        let backend = LocalFsBackend::new("local", dir.path().to_path_buf());
        let meta = backend.stat("datasets/shard.bin").await.unwrap().unwrap();
        assert_eq!(meta.size, 16);
        let slice = backend.read_range("datasets/shard.bin", 4, 9).await.unwrap();
        assert_eq!(&slice[..], b"456789");
        backend.delete("datasets/shard.bin").await.unwrap();
        assert!(backend.stat("datasets/shard.bin").await.unwrap().is_none());
    }
}
