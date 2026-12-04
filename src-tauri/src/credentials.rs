//! P1-7B: the desktop shell's own credential store.
//!
//! # Why this file exists rather than reusing `aether-host::credentials`
//!
//! The Host's store is the reference implementation, and its file format is the
//! contract this one must match byte for byte -- a `credentials.bin` written by
//! either must be readable by the other, because the Host is the process that
//! actually signs the provider request. What cannot be reused is the *code*: the
//! desktop shell is a standalone Cargo workspace (`src-tauri/Cargo.toml`), and the
//! platform crates it would need declare `version.workspace = true`, which has no
//! definition outside the Core workspace. Depending on them from here would either
//! fail to compile or force the two lock files to merge.
//!
//! So this module restates the format and calls the same Windows API the platform
//! crate calls. The duplication is deliberate and narrow: a magic header, a
//! version byte, a scope byte, and a DPAPI blob. The cross-format test below is
//! what keeps the two honest.
//!
//! # File format (`AEC1`)
//!
//! ```text
//! offset  size  field
//! 0       4     magic "AEC1"
//! 4       1     format version (0x01)
//! 5       1     scope: 0x01 current-user (0x02 machine is written by nobody)
//! 6       2     reserved, must be zero
//! 8       N     DPAPI ciphertext
//! ```
//!
//! # What is never done here
//!
//! * No plaintext is written anywhere -- not to a file, not to a log line, not to
//!   an error message. The key exists as bytes only between `unprotect` and the
//!   Host process being handed a path to read.
//! * The key is never passed on a command line. A command line is visible to every
//!   process on the machine; the credential file is protected by DPAPI and scoped
//!   to the current Windows user.

use std::path::{Path, PathBuf};

/// File name of the credential store inside the data directory.
pub const CREDENTIAL_FILE_NAME: &str = "credentials.bin";

/// Magic at the start of the file.
pub const MAGIC: [u8; 4] = *b"AEC1";

/// The only format version this build writes or reads.
pub const FORMAT_VERSION: u8 = 0x01;

/// Current Windows user.
const SCOPE_CURRENT_USER: u8 = 0x01;

/// Header length before the DPAPI blob.
const HEADER_LEN: usize = 8;

/// Why a credential operation failed.
///
/// Deliberately without any payload taken from the key material: a variant may
/// carry a path or an OS error, never bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    /// No credential file exists yet.
    NotFound,
    /// The file exists but is not a credential store this build understands.
    Malformed(String),
    /// DPAPI refused to protect or unprotect.
    Dpapi(String),
    /// A filesystem operation failed.
    Io(String),
    /// The secret was empty, which is never a valid key.
    Empty,
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no credential is stored"),
            Self::Malformed(detail) => write!(f, "credential file is not usable: {detail}"),
            Self::Dpapi(detail) => write!(f, "Windows could not protect the credential: {detail}"),
            Self::Io(detail) => write!(f, "credential file error: {detail}"),
            Self::Empty => write!(f, "the API key is empty"),
        }
    }
}

impl std::error::Error for CredentialError {}

/// A credential store bound to one exact file.
#[derive(Debug, Clone)]
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    /// The store inside `data_root`.
    #[must_use]
    pub fn in_data_dir(data_root: &Path) -> Self {
        Self {
            path: data_root.join(CREDENTIAL_FILE_NAME),
        }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a credential file is present.
    ///
    /// Presence is not validity: a corrupt file still reports `true`. Only
    /// [`Self::load`] can say whether the key is usable.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    /// Remove the stored credential, if any.
    pub fn clear(&self) -> Result<(), CredentialError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(CredentialError::Io(error.to_string())),
        }
    }

    /// Protect and write one secret.
    ///
    /// The write is atomic: a temporary file is written beside the target and
    /// renamed over it, so a crash mid-write cannot leave a half-file that looks
    /// like a credential.
    pub fn store(&self, secret: &str) -> Result<(), CredentialError> {
        if secret.trim().is_empty() {
            return Err(CredentialError::Empty);
        }
        let ciphertext = dpapi_protect(secret.as_bytes())?;
        let mut bytes = Vec::with_capacity(HEADER_LEN + ciphertext.len());
        bytes.extend_from_slice(&MAGIC);
        bytes.push(FORMAT_VERSION);
        bytes.push(SCOPE_CURRENT_USER);
        bytes.push(0);
        bytes.push(0);
        bytes.extend_from_slice(&ciphertext);

        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| CredentialError::Io(error.to_string()))?;
        }
        let temp = self.path.with_extension("bin.tmp");
        std::fs::write(&temp, &bytes).map_err(|error| CredentialError::Io(error.to_string()))?;
        std::fs::rename(&temp, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            CredentialError::Io(error.to_string())
        })?;
        Ok(())
    }

    /// Unprotect and return the stored secret.
    ///
    /// The caller owns the returned string and must not log it.
    pub fn load(&self) -> Result<String, CredentialError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(CredentialError::NotFound);
            }
            Err(error) => return Err(CredentialError::Io(error.to_string())),
        };
        if bytes.len() <= HEADER_LEN {
            return Err(CredentialError::Malformed("file is too short".to_owned()));
        }
        if bytes[0..4] != MAGIC {
            return Err(CredentialError::Malformed("wrong magic".to_owned()));
        }
        if bytes[4] != FORMAT_VERSION {
            return Err(CredentialError::Malformed(format!(
                "unsupported version {}",
                bytes[4]
            )));
        }
        if bytes[5] != SCOPE_CURRENT_USER {
            return Err(CredentialError::Malformed(format!(
                "unsupported scope {}",
                bytes[5]
            )));
        }
        let plaintext = dpapi_unprotect(&bytes[HEADER_LEN..])?;
        String::from_utf8(plaintext)
            .map_err(|_| CredentialError::Malformed("secret is not UTF-8".to_owned()))
    }
}

/* -------------------------------------------------------------------------- */
/*  DPAPI                                                                     */
/* -------------------------------------------------------------------------- */

#[cfg(windows)]
mod dpapi {
    use super::CredentialError;

    /// DPAPI's own blob: a header plus ciphertext, allocated by the API.
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            description: *const u16,
            entropy: *const DataBlob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            description: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    /// `CRYPTPROTECT_UI_FORBIDDEN`: never show a dialog, fail instead.
    ///
    /// The desktop app is a GUI process, so a DPAPI prompt would appear behind its
    /// own window and look like a hang. Failing is better.
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    fn describe(code: u32) -> String {
        match code {
            5 => "access denied".to_owned(),
            87 => "invalid parameter".to_owned(),
            13 => "invalid data".to_owned(),
            other => format!("win32 error {other}"),
        }
    }

    pub(super) fn protect(plaintext: &[u8]) -> Result<Vec<u8>, CredentialError> {
        let input = DataBlob {
            cb_data: u32::try_from(plaintext.len())
                .map_err(|_| CredentialError::Dpapi("secret is too long".to_owned()))?,
            pb_data: plaintext.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(CredentialError::Dpapi(describe(code)));
        }
        let bytes = unsafe {
            let slice = std::slice::from_raw_parts(output.pb_data, output.cb_data as usize);
            let owned = slice.to_vec();
            LocalFree(output.pb_data as *mut std::ffi::c_void);
            owned
        };
        Ok(bytes)
    }

    pub(super) fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, CredentialError> {
        let input = DataBlob {
            cb_data: u32::try_from(ciphertext.len())
                .map_err(|_| CredentialError::Dpapi("ciphertext is too long".to_owned()))?,
            pb_data: ciphertext.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(CredentialError::Dpapi(describe(code)));
        }
        let bytes = unsafe {
            let slice = std::slice::from_raw_parts(output.pb_data, output.cb_data as usize);
            let owned = slice.to_vec();
            LocalFree(output.pb_data as *mut std::ffi::c_void);
            owned
        };
        Ok(bytes)
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLastError() -> u32;
    }
}

#[cfg(not(windows))]
mod dpapi {
    use super::CredentialError;

    pub(super) fn protect(_plaintext: &[u8]) -> Result<Vec<u8>, CredentialError> {
        Err(CredentialError::Dpapi(
            "DPAPI is only available on Windows".to_owned(),
        ))
    }

    pub(super) fn unprotect(_ciphertext: &[u8]) -> Result<Vec<u8>, CredentialError> {
        Err(CredentialError::Dpapi(
            "DPAPI is only available on Windows".to_owned(),
        ))
    }
}

fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, CredentialError> {
    dpapi::protect(plaintext)
}

fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, CredentialError> {
    dpapi::unprotect(ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aether-desktop-cred-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn a_stored_secret_round_trips() {
        let dir = temp_dir("roundtrip");
        let store = CredentialStore::in_data_dir(&dir);
        assert!(!store.exists());
        store.store("sk-test-value-not-a-real-key").expect("store");
        assert!(store.exists());
        assert_eq!(store.load().expect("load"), "sk-test-value-not-a-real-key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_is_dpapi_ciphertext_not_the_secret() {
        // The single most important property: the raw bytes must not contain the
        // key. If this ever fails, the file is a plaintext leak.
        let dir = temp_dir("ciphertext");
        let store = CredentialStore::in_data_dir(&dir);
        let secret = "sk-unique-marker-9f3a2c1e7b";
        store.store(secret).expect("store");
        let bytes = std::fs::read(store.path()).expect("read");
        assert_eq!(&bytes[0..4], &MAGIC, "header present");
        assert_eq!(bytes[4], FORMAT_VERSION);
        assert_eq!(bytes[5], SCOPE_CURRENT_USER);
        assert!(
            !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "the plaintext secret must not appear in the file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_secret_is_refused() {
        let dir = temp_dir("empty");
        let store = CredentialStore::in_data_dir(&dir);
        assert_eq!(store.store(""), Err(CredentialError::Empty));
        assert_eq!(store.store("   "), Err(CredentialError::Empty));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_reports_not_found() {
        let dir = temp_dir("missing");
        let store = CredentialStore::in_data_dir(&dir);
        assert_eq!(store.load(), Err(CredentialError::NotFound));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_foreign_file_is_refused_not_interpreted() {
        let dir = temp_dir("foreign");
        let store = CredentialStore::in_data_dir(&dir);
        std::fs::write(store.path(), b"not a credential file at all").expect("write");
        match store.load() {
            Err(CredentialError::Malformed(_)) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_is_idempotent() {
        let dir = temp_dir("clear");
        let store = CredentialStore::in_data_dir(&dir);
        store.store("sk-value").expect("store");
        store.clear().expect("clear");
        assert!(!store.exists());
        store.clear().expect("second clear is a no-op");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cross-format check: a file written by this module must be readable by the
    /// same format rules, and the header layout must match the Host's.
    #[test]
    fn the_header_layout_matches_the_host_format() {
        let dir = temp_dir("layout");
        let store = CredentialStore::in_data_dir(&dir);
        store.store("sk-value").expect("store");
        let bytes = std::fs::read(store.path()).expect("read");
        assert_eq!(&bytes[0..4], b"AEC1");
        assert_eq!(bytes[4], 0x01, "format version");
        assert_eq!(bytes[5], 0x01, "current-user scope");
        assert_eq!(&bytes[6..8], &[0, 0], "reserved must be zero");
        assert!(bytes.len() > HEADER_LEN, "ciphertext follows the header");
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// Interop: a file written by the Host must load here, byte for byte.
    ///
    /// This is the test that keeps the two implementations honest. It reads the
    /// real `%LOCALAPPDATA%\AetherOS\Core\credentials.bin` **read-only**, and
    /// asserts only that it parses -- the key itself is never printed, never
    /// returned by an assertion message, and never written anywhere.
    ///
    /// Ignored by default so an ordinary `cargo test` never touches a real user
    /// credential file; run it explicitly with `--ignored` when verifying interop.
    #[test]
    #[ignore = "reads the real user credential file; run with --ignored"]
    fn the_host_format_loads_here() {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            eprintln!("no LOCALAPPDATA; skipping");
            return;
        };
        let path = std::path::PathBuf::from(local)
            .join("AetherOS")
            .join("Core")
            .join(CREDENTIAL_FILE_NAME);
        if !path.is_file() {
            eprintln!("no host credential file; skipping");
            return;
        }
        let store = CredentialStore { path };
        match store.load() {
            Ok(secret) => {
                // Report only the length. The value must never be logged.
                assert!(!secret.is_empty(), "parsed credential is empty");
                eprintln!("host credential parsed: {} bytes", secret.len());
            }
            Err(error) => panic!("host credential did not parse: {error}"),
        }
    }
}
