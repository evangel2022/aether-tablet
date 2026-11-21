use std::path::Path;

use aether_platform_api::PlatformError;

/// No verified exclusive writer-lock implementation is available here.
#[derive(Debug)]
pub(super) struct PlatformLock {
    _private: (),
}

pub(super) fn acquire(_lock_path: &Path) -> Result<PlatformLock, PlatformError> {
    Err(PlatformError::UnsupportedPlatform)
}
