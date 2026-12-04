//! P1-5: the filesystem implementation of the Core's artifact store contract.
//!
//! This lives in `aether-host` because that crate is the composition root: it is
//! the only one granted filesystem authority by TD-02. `aether-core` keeps the
//! trait ([`aether_core::artifact_api::ArtifactStore`]) and the metadata; it never
//! opens a file.
//!
//! # Root
//!
//! The directory comes from `AETHER_ARTIFACT_DIR` when set, and otherwise from
//! `%LOCALAPPDATA%\AetherOS\Core\artifacts`. Making it configurable is what lets
//! an isolated test point the whole pipeline at a temporary directory and never
//! touch a real user's data.
//!
//! # Traversal
//!
//! A storage key is generated here, never supplied by a client, a filename or a
//! model: it is `{first 16 hex of digest}-{serial:08x}`. [`FileArtifactStore::path_for`]
//! still re-validates the key before touching the filesystem, and refuses any key
//! that could name a location outside the root -- so a corrupted row cannot
//! escape even if a writer were wrong.
//!
//! # Integrity
//!
//! Every read re-hashes the bytes and compares them with the digest recorded at
//! write time. A truncated or replaced file is reported as
//! [`ArtifactStoreError::Corrupted`] rather than served as if it were the
//! original.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use aether_core::{
    is_valid_storage_key, ArtifactStore, ArtifactStoreError, StoredArtifact, MAX_ARTIFACT_BYTES,
};

/// Suffix source for storage keys, unique within one process.
static KEY_SERIAL: AtomicU64 = AtomicU64::new(0);

/// Delivered files stored under one directory.
#[derive(Debug, Clone)]
pub struct FileArtifactStore {
    root: PathBuf,
}

impl FileArtifactStore {
    /// Use `root` as the artifact directory, creating it if necessary.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, ArtifactStoreError> {
        // The directory is NOT created here. A Host that is started but never
        // delivers must not leave an artifacts directory behind, and that is
        // exactly what a read-only or short-lived Host does -- including every
        // test that only exercises the conversation surface.
        Ok(Self { root: root.into() })
    }

    /// The directory files are written into.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a key to a path inside the root.
    ///
    /// Refuses anything that could name a location outside it: an empty key, an
    /// over-long key, a key with a separator or `..`, and a key whose resolved
    /// parent is not the root.
    pub fn path_for(&self, storage_key: &str) -> Result<PathBuf, ArtifactStoreError> {
        if !is_valid_storage_key(storage_key) {
            return Err(ArtifactStoreError::InvalidKey);
        }
        let path = self.root.join(storage_key);
        match path.parent() {
            Some(parent) if parent == self.root => Ok(path),
            _ => Err(ArtifactStoreError::InvalidKey),
        }
    }

    fn mint_key(&self, digest: &str) -> String {
        let prefix = digest
            .strip_prefix("sha256:")
            .unwrap_or(digest)
            .chars()
            .take(16)
            .collect::<String>();
        let serial = KEY_SERIAL.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{:08x}", serial as u32)
    }
}

impl ArtifactStore for FileArtifactStore {
    fn store(&self, bytes: &[u8]) -> Result<StoredArtifact, ArtifactStoreError> {
        if bytes.len() > MAX_ARTIFACT_BYTES {
            return Err(ArtifactStoreError::TooLarge {
                size: bytes.len(),
                limit: MAX_ARTIFACT_BYTES,
            });
        }
        let digest = sha256_digest(bytes);
        let key = self.mint_key(&digest);
        let path = self.path_for(&key)?;
        // Create on first write: the directory exists only once something has
        // actually been delivered into it.
        std::fs::create_dir_all(&self.root).map_err(|error| {
            ArtifactStoreError::Io(format!("create {}: {error}", self.root.display()))
        })?;

        // Write to a sibling, then rename. A crash mid-write cannot then leave a
        // half-file under the final key.
        let temporary = self.root.join(format!("{key}.tmp"));
        {
            use std::io::Write as _;
            let mut file = std::fs::File::create(&temporary).map_err(|error| {
                ArtifactStoreError::Io(format!("create {}: {error}", temporary.display()))
            })?;
            file.write_all(bytes).map_err(|error| {
                ArtifactStoreError::Io(format!("write {}: {error}", temporary.display()))
            })?;
            file.sync_all().map_err(|error| {
                ArtifactStoreError::Io(format!("sync {}: {error}", temporary.display()))
            })?;
        }
        std::fs::rename(&temporary, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            ArtifactStoreError::Io(format!("rename into {}: {error}", path.display()))
        })?;

        Ok(StoredArtifact {
            storage_key: key,
            digest,
            size_bytes: bytes.len() as u64,
        })
    }

    fn read_verified(
        &self,
        storage_key: &str,
        expected_digest: &str,
    ) -> Result<Vec<u8>, ArtifactStoreError> {
        let path = self.path_for(storage_key)?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ArtifactStoreError::NotFound);
            }
            Err(error) => {
                return Err(ArtifactStoreError::Io(format!(
                    "read {}: {error}",
                    path.display()
                )));
            }
        };
        let found = sha256_digest(&bytes);
        if found != expected_digest {
            return Err(ArtifactStoreError::Corrupted {
                expected: expected_digest.to_owned(),
                found,
            });
        }
        Ok(bytes)
    }

    fn remove(&self, storage_key: &str) -> Result<(), ArtifactStoreError> {
        let path = self.path_for(storage_key)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // Removing something already absent is the state the caller wanted.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(ArtifactStoreError::Io(format!(
                "remove {}: {error}",
                path.display()
            ))),
        }
    }
}

/// The artifact root for this installation.
///
/// `AETHER_ARTIFACT_DIR` wins, so an isolated test (or an operator with a
/// relocated data directory) can redirect every artifact without touching a real
/// user's files. Without it, artifacts sit beside the Core database.
pub fn configured_artifact_root() -> PathBuf {
    if let Some(custom) = std::env::var_os("AETHER_ARTIFACT_DIR") {
        let path = PathBuf::from(custom);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(
        || PathBuf::from("."),
        |local| PathBuf::from(local).join("AetherOS").join("Core"),
    );
    base.join("artifacts")
}

/// `sha256:<lowercase hex>` over `bytes`.
///
/// This is the same format the v10 schema checks and the same value an
/// `agent_results.content_digest` uses, so the two are comparable.
#[must_use]
pub fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

/// Minimal SHA-256 (FIPS 180-4), local to this crate.
///
/// The Core already has an implementation, but it is private to its persistence
/// module and this crate has no hash dependency; a second ~40-line copy is
/// cheaper than widening the Core's public surface or adding a dependency for
/// one call site.
fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = bytes.to_vec();
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for block in message.chunks_exact(64) {
        let mut w = [0_u32; 64];
        for (index, chunk) in block.chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let mut a = h;
        for index in 0..64 {
            let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
            let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
            let temp1 = a[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
            let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
            let temp2 = s0.wrapping_add(maj);
            a[7] = a[6];
            a[6] = a[5];
            a[5] = a[4];
            a[4] = a[3].wrapping_add(temp1);
            a[3] = a[2];
            a[2] = a[1];
            a[1] = a[0];
            a[0] = temp1.wrapping_add(temp2);
        }
        for index in 0..8 {
            h[index] = h[index].wrapping_add(a[index]);
        }
    }

    h.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos());
        std::env::temp_dir().join(format!("aether-artifact-fs-{label}-{nanos}"))
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn store_then_read_round_trips() {
        let root = temp_root("roundtrip");
        let store = FileArtifactStore::open(&root).expect("open");
        let stored = store.store(b"paper body").expect("store");
        assert_eq!(stored.size_bytes, 10);
        assert_eq!(stored.digest.len(), 71);
        let bytes = store
            .read_verified(&stored.storage_key, &stored.digest)
            .expect("read");
        assert_eq!(bytes, b"paper body");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_modified_payload_is_reported_as_corrupted() {
        let root = temp_root("corrupt");
        let store = FileArtifactStore::open(&root).expect("open");
        let stored = store.store(b"original").expect("store");
        std::fs::write(store.root().join(&stored.storage_key), b"tampered").expect("rewrite");
        let error = store
            .read_verified(&stored.storage_key, &stored.digest)
            .expect_err("must refuse");
        assert!(matches!(error, ArtifactStoreError::Corrupted { .. }), "{error:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn traversal_keys_are_refused_before_any_filesystem_access() {
        let root = temp_root("traversal");
        let store = FileArtifactStore::open(&root).expect("open");
        for key in ["../escape", "..\\escape", "a/b", "a\\b", "..", ""] {
            assert_eq!(
                store.path_for(key),
                Err(ArtifactStoreError::InvalidKey),
                "key {key:?} must be refused"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_payload_is_reported_as_not_found() {
        let root = temp_root("missing");
        let store = FileArtifactStore::open(&root).expect("open");
        let digest = sha256_digest(b"x");
        assert_eq!(
            store.read_verified("deadbeef-00000001", &digest),
            Err(ArtifactStoreError::NotFound)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn distinct_payloads_get_distinct_keys() {
        let root = temp_root("keys");
        let store = FileArtifactStore::open(&root).expect("open");
        let one = store.store(b"same").expect("store");
        let two = store.store(b"same").expect("store");
        assert_ne!(one.storage_key, two.storage_key);
        assert_eq!(one.digest, two.digest);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_is_idempotent() {
        let root = temp_root("remove");
        let store = FileArtifactStore::open(&root).expect("open");
        let stored = store.store(b"gone").expect("store");
        store.remove(&stored.storage_key).expect("first remove");
        store.remove(&stored.storage_key).expect("second remove");
        let _ = std::fs::remove_dir_all(&root);
    }
}
