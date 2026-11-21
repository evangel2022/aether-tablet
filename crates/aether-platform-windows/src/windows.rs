use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use aether_platform_api::PlatformError;

/// The live Windows file handle. Its Drop closes the handle; the lock file is
/// intentionally never deleted.
#[derive(Debug)]
pub(super) struct PlatformLock {
    // The field's only purpose is to keep the OS handle open; Drop closes it.
    #[allow(dead_code)]
    file: File,
}

pub(super) fn acquire(lock_path: &Path) -> Result<PlatformLock, PlatformError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        // No sharing: a second open receives ERROR_SHARING_VIOLATION, and the
        // file cannot be deleted/replaced while this handle is alive.
        .share_mode(0)
        .open(lock_path)
        .map_err(PlatformError::from_io)?;
    Ok(PlatformLock { file })
}
