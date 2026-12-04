//! P1-5: the artifact storage contract the Core depends on.
//!
//! The Core is a `core` role crate: `TD-02` forbids it from touching the
//! filesystem, network or process APIs at all. Delivered files therefore live
//! behind this trait, which the composition root (`aether-host`) implements in
//! `aether_host::artifact_fs`.
//!
//! # Why the trait lives here and the bytes do not
//!
//! The Core is the only thing that knows an artifact's digest, its run and its
//! conversation, so it must be able to *name* a payload and *verify* it. It must
//! not be able to *open* one. Splitting the two is what keeps the layering rule
//! intact rather than carving an exemption into it.
//!
//! # Why the key is generated, never derived
//!
//! A storage key is minted by the implementation from a digest and a monotonic
//! serial. It is never built from a filename, a media type, an id or a client
//! field, so there is no caller-controlled component in the path at all.
//!
//! The v10 schema additionally constrains the key to contain no `/`, no `\` and
//! no `..`, so even a corrupted row cannot address something outside the
//! artifact root.

use std::fmt;

/// Largest single artifact the pipeline will accept (64 MiB).
///
/// Matches `CHECK (size_bytes <= 67108864)` in the v10 schema, so an over-sized
/// write fails before it can reach storage.
pub const MAX_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;

/// Why an artifact storage operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactStoreError {
    /// The bytes could not be written to, or read from, the artifact root.
    Io(String),
    /// The stored bytes do not match the digest recorded for them.
    Corrupted { expected: String, found: String },
    /// The key is not one the store could have generated.
    InvalidKey,
    /// The payload exceeds [`MAX_ARTIFACT_BYTES`].
    TooLarge { size: usize, limit: usize },
    /// Nothing is stored under this key.
    NotFound,
}

impl fmt::Display for ArtifactStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(detail) => write!(formatter, "artifact io failure: {detail}"),
            Self::Corrupted { expected, found } => write!(
                formatter,
                "artifact digest mismatch: expected {expected}, found {found}"
            ),
            Self::InvalidKey => formatter.write_str("artifact storage key is not a valid key"),
            Self::TooLarge { size, limit } => {
                write!(formatter, "artifact is {size} bytes, limit is {limit}")
            }
            Self::NotFound => formatter.write_str("artifact payload is not stored"),
        }
    }
}

impl std::error::Error for ArtifactStoreError {}

/// One stored payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredArtifact {
    /// The opaque key the metadata row records.
    pub storage_key: String,
    /// `sha256:<hex>` over the exact bytes written.
    pub digest: String,
    /// Number of bytes written.
    pub size_bytes: u64,
}

/// Where delivered file payloads are kept.
///
/// Every method takes or returns only a key or bytes: no implementation detail
/// (a root directory, a handle) crosses this boundary, so the Core cannot
/// acquire filesystem capability by using it.
pub trait ArtifactStore: Send + Sync {
    /// Store `bytes` and return the key and digest that identify them.
    fn store(&self, bytes: &[u8]) -> Result<StoredArtifact, ArtifactStoreError>;

    /// Read the payload under `storage_key`, verifying it against
    /// `expected_digest`.
    ///
    /// A mismatch must be reported as [`ArtifactStoreError::Corrupted`], never
    /// served: handing back different bytes than the metadata promises is worse
    /// than saying the file is damaged.
    fn read_verified(
        &self,
        storage_key: &str,
        expected_digest: &str,
    ) -> Result<Vec<u8>, ArtifactStoreError>;

    /// Remove a payload.
    ///
    /// Used when a delivery transaction rolls back after the bytes were already
    /// written. Removing something absent is not an error.
    fn remove(&self, storage_key: &str) -> Result<(), ArtifactStoreError>;
}

/// Whether `key` is a string the store could have generated and the schema
/// would accept.
#[must_use]
pub fn is_valid_storage_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.contains('/')
        && !key.contains('\\')
        && !key.contains("..")
        && !key.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_keys_are_refused() {
        for key in [
            "../escape",
            "..\\escape",
            "a/b",
            "a\\b",
            "..",
            "",
            "with\u{0}control",
        ] {
            assert!(!is_valid_storage_key(key), "key {key:?} must be refused");
        }
    }

    #[test]
    fn plain_keys_are_accepted() {
        for key in ["0123456789abcdef-00000001", "abc-def", "x"] {
            assert!(is_valid_storage_key(key), "key {key:?} must be accepted");
        }
    }
}
