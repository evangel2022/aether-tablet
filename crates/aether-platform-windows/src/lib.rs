//! Windows implementation of Aether OS platform abstractions.
//!
//! This crate is the only workspace location allowed to reach the reviewed
//! Windows dependency closure. It is not reachable from `aether-core`; the
//! composition root (`aether-host`) injects it through `aether-platform-api`.

#[cfg(windows)]
pub mod acl;
#[cfg(windows)]
pub mod dpapi;
// AETHER-LOCAL-IDENTITY-2C: the UAC-elevated password-reset helper launcher and
// the elevation checks that make its verdict trustworthy.
#[cfg(windows)]
pub mod uac_reset;
// AETHER-LOCAL-IDENTITY-2C-R1: what "this process is our helper" actually means.
// A handle-based identity check, because a pid alone can be recycled.
#[cfg(windows)]
pub mod process_identity;
// AETHER-LOCAL-IDENTITY-2C-R2: Authenticode verification for the reset helper.
#[cfg(windows)]
pub mod authenticode;

use std::path::Path;

use aether_platform_api::{
    now_unix_ms, writer_lock_path, LockReceipt, PlatformCapabilities, PlatformError,
    PlatformProvider, WriterLockGuard,
};

#[cfg(not(windows))]
mod unsupported;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
use unsupported::PlatformLock;
#[cfg(windows)]
use windows::PlatformLock;

/// Owns a live exclusive OS handle for the writer lock.
///
/// The type is intentionally not `Clone` and exposes no raw handle or
/// underlying `File`. Dropping it closes the OS handle. The lock file remains
/// on disk.
#[derive(Debug)]
pub struct WriterLock {
    inner: PlatformLock,
    lock_path: std::path::PathBuf,
    acquired_at_ms: u64,
}

impl WriterLock {
    /// Acquire the exclusive lock at `lock_path`.
    pub fn acquire(lock_path: impl AsRef<Path>) -> Result<Self, PlatformError> {
        let lock_path = lock_path.as_ref();
        let inner = platform_acquire(lock_path)?;
        Ok(Self {
            inner,
            lock_path: lock_path.to_path_buf(),
            acquired_at_ms: now_unix_ms(),
        })
    }

    /// Release the live handle and return an in-process receipt.
    #[must_use]
    pub fn release(self) -> LockReceipt {
        let lock_path = self.lock_path.clone();
        let acquired_at_ms = self.acquired_at_ms;
        drop(self.inner);
        LockReceipt {
            lock_path,
            acquired_at_ms,
            released_at_ms: now_unix_ms(),
        }
    }
}

impl WriterLockGuard for WriterLock {
    fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

/// Windows platform provider used by the composition root.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsPlatform;

impl WindowsPlatform {
    /// Construct the Windows platform provider.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl PlatformProvider for WindowsPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::writer_lock_only()
    }

    fn acquire_writer_lock(
        &self,
        database_path: &Path,
    ) -> Result<Box<dyn WriterLockGuard>, PlatformError> {
        let lock = WriterLock::acquire(writer_lock_path(database_path))?;
        Ok(Box::new(lock))
    }
}

#[cfg(windows)]
fn platform_acquire(lock_path: &Path) -> Result<PlatformLock, PlatformError> {
    windows::acquire(lock_path)
}

#[cfg(not(windows))]
fn platform_acquire(lock_path: &Path) -> Result<PlatformLock, PlatformError> {
    unsupported::acquire(lock_path)
}
