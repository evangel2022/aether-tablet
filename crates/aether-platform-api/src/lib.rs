//! OS-independent Aether platform abstractions.
//!
//! This crate is a protected architecture boundary: it must never contain
//! Windows, filesystem, process, or network implementation code. Platform
//! implementations live in `aether-platform-windows` and are injected by the
//! composition root.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;

/// A held writer-lock guard.
///
/// Implementations release the native lock in `Drop`. The trait deliberately
/// exposes no raw handle, pointer, or platform-specific type.
pub trait WriterLockGuard: fmt::Debug + Send {
    /// Exact lock-file path held by this guard.
    fn lock_path(&self) -> &Path;
}

/// Safe services made available to Core by the composition root.
pub trait PlatformProvider: fmt::Debug + Send + Sync {
    /// Capabilities implemented by this provider.
    fn capabilities(&self) -> PlatformCapabilities;

    /// Acquire the exclusive writer lock before SQLite is opened.
    fn acquire_writer_lock(
        &self,
        database_path: &Path,
    ) -> Result<Box<dyn WriterLockGuard>, PlatformError>;
}

/// Implemented platform capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    /// Exclusive cross-process writer lock.
    pub writer_lock: bool,
    /// Observed file identity from an opened handle (not implemented in B4a).
    pub observed_file_identity: bool,
    /// Identity bound to the actual SQLite connection (not implemented).
    pub sqlite_handle_identity: bool,
}

impl PlatformCapabilities {
    /// Capability set for the current B4a split: writer lock only.
    #[must_use]
    pub const fn writer_lock_only() -> Self {
        Self {
            writer_lock: true,
            observed_file_identity: false,
            sqlite_handle_identity: false,
        }
    }
}

/// Failure to acquire or use a platform service.
#[derive(Debug)]
pub enum PlatformError {
    /// Another live owner holds the lock.
    AlreadyHeld {
        /// Native OS error code when available.
        os_code: Option<i32>,
    },
    /// The lock path could not be opened for a non-exclusion reason.
    Unavailable(io::Error),
    /// This platform does not implement the capability.
    UnsupportedPlatform,
}

impl PlatformError {
    /// Map an OS I/O error into an exclusion-aware platform error.
    #[must_use]
    pub fn from_io(error: io::Error) -> Self {
        match error.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION) => Self::AlreadyHeld {
                os_code: error.raw_os_error(),
            },
            _ => Self::Unavailable(error),
        }
    }

    /// Native OS error code when available.
    #[must_use]
    pub fn os_code(&self) -> Option<i32> {
        match self {
            Self::AlreadyHeld { os_code } => *os_code,
            Self::Unavailable(error) => error.raw_os_error(),
            Self::UnsupportedPlatform => None,
        }
    }

    /// Whether another live owner holds the lock.
    #[must_use]
    pub fn is_already_held(&self) -> bool {
        matches!(self, Self::AlreadyHeld { .. })
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyHeld { os_code } => {
                write!(
                    formatter,
                    "writer lock is already held (os_code={os_code:?})"
                )
            }
            Self::Unavailable(error) => write!(formatter, "writer lock unavailable: {error}"),
            Self::UnsupportedPlatform => {
                formatter.write_str("writer lock is unsupported on this platform")
            }
        }
    }
}

impl std::error::Error for PlatformError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable(error) => Some(error),
            Self::AlreadyHeld { .. } | Self::UnsupportedPlatform => None,
        }
    }
}

/// Observation returned after an explicit lock release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockReceipt {
    /// Lock-file path that was held.
    pub lock_path: PathBuf,
    /// Acquisition time in Unix milliseconds.
    pub acquired_at_ms: u64,
    /// Release time in Unix milliseconds.
    pub released_at_ms: u64,
}

/// Stable lock-file path for a configured database path.
#[must_use]
pub fn writer_lock_path(database_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.aether-writer-lock", database_path.display()))
}

/// Legacy path construction retained for comparison only; not used by Core.
#[allow(dead_code)]
fn writer_lock_path_os_string(database_path: &Path) -> PathBuf {
    let mut lock_path = database_path.as_os_str().to_os_string();
    lock_path.push(".aether-writer-lock");
    PathBuf::from(lock_path)
}

/// Current Unix time in milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{writer_lock_path, PlatformCapabilities, PlatformError};
    use std::path::Path;

    #[test]
    fn lock_path_appends_without_replacing_extension() {
        assert_eq!(
            writer_lock_path(Path::new("data/aether.db")),
            std::path::PathBuf::from("data/aether.db.aether-writer-lock")
        );
    }

    #[test]
    fn b4a_identity_capabilities_remain_unimplemented() {
        let capabilities = PlatformCapabilities::writer_lock_only();
        assert!(capabilities.writer_lock);
        assert!(!capabilities.observed_file_identity);
        assert!(!capabilities.sqlite_handle_identity);
    }

    #[test]
    fn platform_error_reports_exclusion_codes() {
        let error = PlatformError::AlreadyHeld { os_code: Some(32) };
        assert!(error.is_already_held());
        assert_eq!(error.os_code(), Some(32));
    }
}
