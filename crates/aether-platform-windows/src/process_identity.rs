//! AETHER-LOCAL-IDENTITY-2C-R1: a process handle whose identity is proven.
//!
//! # The defect this closes
//!
//! The first implementation asked the kernel for the pipe client's **pid**, then
//! called `OpenProcess` on that pid in a second step. Two things were wrong with
//! that:
//!
//! 1. **PID reuse.** Between the two calls the helper can exit and Windows can
//!    hand its pid to an unrelated process. The token that then gets verified
//!    belongs to a different process than the one that connected.
//! 2. **No image check.** `TokenElevation` answers "is this process elevated",
//!    not "is this *our* helper". Any elevated program on the machine passed.
//!
//! The fix is to hold a **handle** for the whole conversation, and to check the
//! handle's image path against the helper we actually launched.
//!
//! # How the identity is established
//!
//! 1. `GetNamedPipeClientProcessId` gives a pid, which is only a *starting point*.
//! 2. `OpenProcess` turns it into a handle **immediately**. From here on the pid
//!    is never consulted again, so pid reuse cannot change what we are looking at.
//! 3. `QueryFullProcessImageNameW` on that handle returns the image the process
//!    was actually started from. Windows will not let a process change its own
//!    image after start, so this value is fixed for the process's lifetime.
//! 4. The path is compared to the helper path, case-insensitively and after
//!    resolving both to an absolute form.
//! 5. `TokenElevation` on the same handle confirms elevation.
//!
//! Every one of those queries uses the handle, and a handle keeps the process
//! alive while it is open, so nothing can be swapped underneath us.

#![allow(unsafe_code)]

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

/// The longest image path we will accept from `QueryFullProcessImageNameW`.
const MAX_IMAGE_PATH_CHARS: usize = 4096;

/// Why a process identity could not be established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    /// `OpenProcess` failed: the process is gone, or we may not ask.
    Unavailable(String),
    /// The image path could not be read.
    UnknownImage(String),
    /// The image is not the helper we launched.
    WrongImage { expected: String, actual: String },
}

impl std::fmt::Display for IdentityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(formatter, "process unavailable: {reason}"),
            Self::UnknownImage(reason) => write!(formatter, "image unknown: {reason}"),
            Self::WrongImage { expected, actual } => {
                write!(formatter, "image mismatch: expected {expected}, got {actual}")
            }
        }
    }
}

impl std::error::Error for IdentityError {}

/// A process handle that is closed on drop.
///
/// The handle is the whole point: while it is open the process object cannot be
/// recycled, so a pid obtained from the kernel cannot be swapped for a different
/// process between the moment we look and the moment we decide.
#[derive(Debug)]
pub struct ProcessHandle(HANDLE);

impl ProcessHandle {
    /// Open a handle to `process_id` for the queries this module needs.
    ///
    /// # Errors
    ///
    /// [`IdentityError::Unavailable`] when the process cannot be opened.
    pub fn open(process_id: u32) -> Result<Self, IdentityError> {
        if process_id == 0 {
            return Err(IdentityError::Unavailable("the pid is 0".to_owned()));
        }
        // SAFETY: the returned handle is owned by `Self` and closed by `Drop`.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
            .map_err(|error| IdentityError::Unavailable(format!("OpenProcess({process_id}): {error}")))?;
        Ok(Self(handle))
    }

    /// The image path the process was started from.
    ///
    /// # Errors
    ///
    /// [`IdentityError::UnknownImage`] when the query fails.
    pub fn image_path(&self) -> Result<PathBuf, IdentityError> {
        let mut buffer = vec![0_u16; MAX_IMAGE_PATH_CHARS];
        let mut size = u32::try_from(buffer.len()).unwrap_or(0);
        // SAFETY: `buffer` is writable for `size` UTF-16 code units, and `size`
        // is what the API is told it may write.
        unsafe {
            QueryFullProcessImageNameW(self.0, PROCESS_NAME_WIN32, windows::core::PWSTR(buffer.as_mut_ptr()), &mut size)
                .map_err(|error| IdentityError::UnknownImage(format!("QueryFullProcessImageNameW: {error}")))?;
        }
        let length = usize::try_from(size).unwrap_or(0);
        if length == 0 || length > buffer.len() {
            return Err(IdentityError::UnknownImage("the image path is empty".to_owned()));
        }
        buffer.truncate(length);
        Ok(PathBuf::from(OsString::from_wide(&buffer)))
    }

    /// Raw access for the elevation query, which lives in the parent module.
    #[must_use]
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Normalise a path for comparison.
///
/// Windows paths are case-insensitive and may use either separator, and the
/// `\\?\` prefix appears on paths that came back from some APIs. Folding those
/// differences here means the comparison is about *which file*, not which
/// spelling.
#[must_use]
pub fn normalise(path: &Path) -> String {
    let text = path.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    stripped.replace('/', r"\").to_lowercase()
}

/// Whether `actual` is the same file as `expected`.
///
/// Compares normalised paths. A non-canonicalisation step is deliberate: the
/// helper path comes from the Host's own directory and is checked for existence
/// before launch, while the actual path comes from the kernel, so both are
/// already absolute and resolve through the same volume.
#[must_use]
pub fn same_image(expected: &Path, actual: &Path) -> bool {
    normalise(expected) == normalise(actual)
}

/// Verify that a connected process is the helper we launched.
///
/// Returns the image path on success so the caller can log what it accepted.
///
/// # Errors
///
/// [`IdentityError::WrongImage`] when the process is something else.
pub fn verify_image(peer: &ProcessHandle, helper: &Path) -> Result<PathBuf, IdentityError> {
    let actual = peer.image_path()?;
    if !same_image(helper, &actual) {
        return Err(IdentityError::WrongImage {
            expected: helper.display().to_string(),
            actual: actual.display().to_string(),
        });
    }
    Ok(actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_folds_case_and_separators() {
        assert_eq!(
            normalise(Path::new(r"C:\A\B\helper.exe")),
            normalise(Path::new(r"c:/a/b/HELPER.EXE"))
        );
    }

    #[test]
    fn normalise_strips_the_extended_prefix() {
        assert_eq!(
            normalise(Path::new(r"\\?\C:\A\helper.exe")),
            normalise(Path::new(r"C:\A\helper.exe"))
        );
    }

    #[test]
    fn different_files_are_not_the_same_image() {
        assert!(!same_image(
            Path::new(r"C:\A\helper.exe"),
            Path::new(r"C:\B\helper.exe")
        ));
    }

    #[test]
    fn the_same_file_in_different_spellings_matches() {
        assert!(same_image(
            Path::new(r"C:\A\helper.exe"),
            Path::new(r"\\?\c:\a\HELPER.exe")
        ));
    }

    #[test]
    fn a_zero_pid_is_refused() {
        assert!(matches!(
            ProcessHandle::open(0),
            Err(IdentityError::Unavailable(_))
        ));
    }

    #[test]
    fn an_impossible_pid_is_refused() {
        assert!(matches!(
            ProcessHandle::open(u32::MAX - 1),
            Err(IdentityError::Unavailable(_))
        ));
    }

    #[test]
    fn our_own_image_reads_back() {
        // SAFETY: `GetCurrentProcessId` takes no arguments and cannot fail.
        let pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
        let peer = ProcessHandle::open(pid).expect("own peer opens");
        let image = peer.image_path().expect("own image readable");
        assert!(!image.as_os_str().is_empty());
        // The test binary is a real file with a name.
        assert!(image.to_string_lossy().to_lowercase().ends_with(".exe"));
    }

    #[test]
    fn verifying_our_own_indirection_fails() {
        // SAFETY: `GetCurrentProcessId` takes no arguments and cannot fail.
        let pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
        let peer = ProcessHandle::open(pid).expect("own peer opens");
        let wrong = PathBuf::from(r"C:\definitely\not\the\helper.exe");
        match verify_image(&peer, &wrong) {
            Err(IdentityError::WrongImage { .. }) => {}
            other => panic!("expected a mismatch, got {other:?}"),
        }
    }
}
