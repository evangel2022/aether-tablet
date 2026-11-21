//! Test-only platform provider for Store lock-lifecycle tests.
//!
//! Real cross-process Windows lock behavior lives in
//! `aether-platform-windows`; Core tests use this in-process provider so the
//! protected Core package never depends on a platform implementation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aether_platform_api::{PlatformCapabilities, PlatformError, PlatformProvider, WriterLockGuard};

#[derive(Debug, Clone, Default)]
pub(crate) struct TestPlatform {
    held: Arc<Mutex<HashSet<PathBuf>>>,
}

impl TestPlatform {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_held(&self, path: &Path) -> bool {
        self.held
            .lock()
            .expect("test platform lock")
            .contains(&path.to_path_buf())
    }
}

#[derive(Debug)]
struct TestWriterLock {
    held: Arc<Mutex<HashSet<PathBuf>>>,
    lock_path: PathBuf,
}

impl WriterLockGuard for TestWriterLock {
    fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for TestWriterLock {
    fn drop(&mut self) {
        self.held
            .lock()
            .expect("test platform lock")
            .remove(&self.lock_path);
    }
}

impl PlatformProvider for TestPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::writer_lock_only()
    }

    fn acquire_writer_lock(
        &self,
        database_path: &Path,
    ) -> Result<Box<dyn WriterLockGuard>, PlatformError> {
        let lock_path = aether_platform_api::writer_lock_path(database_path);
        let mut held = self.held.lock().expect("test platform lock");
        if !held.insert(lock_path.clone()) {
            return Err(PlatformError::AlreadyHeld { os_code: None });
        }
        drop(held);
        Ok(Box::new(TestWriterLock {
            held: Arc::clone(&self.held),
            lock_path,
        }))
    }
}
