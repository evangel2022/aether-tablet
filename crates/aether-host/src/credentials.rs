//! Windows credential store for the LLM gateway (P1-3A-5).
//!
//! This is the composition-root half of the credential design. It owns the file
//! and the mapping from "what is on disk" to "what the gateway may use"; the
//! platform crate owns the cryptography.
//!
//! ```text
//! dpapi.rs (aether-platform-windows)   protect / unprotect, all unsafe
//!         ↓
//! credentials.rs (this file)           file format, atomic replace, provider
//!         ↓
//! aether_llm::LlmGateway::with_credentials()
//! ```
//!
//! # Why the store lives here and not in `aether-llm`
//!
//! `aether-llm` holds the `CredentialProvider` trait but is granted **network
//! only** — no filesystem. Putting the file here means the LLM crate never learns
//! that a file exists, and its permission role stays `network-client`.
//!
//! # What is on disk
//!
//! Only DPAPI ciphertext, wrapped in a small header:
//!
//! ```text
//! offset  size  field
//! 0       4     magic "AEC1"
//! 4       1     format version (0x01)
//! 5       1     scope: 0x01 current-user, 0x02 machine (always rejected)
//! 6       2     reserved, must be zero
//! 8       N     DPAPI ciphertext
//! ```
//!
//! # What the header is for, and what it is not
//!
//! DPAPI does add a MAC to the protected blob and `CryptUnprotectData` does check
//! it, so a corrupted ciphertext is normally refused. But Microsoft's own
//! documentation warns that the error code on tampering "may vary", that the call
//! "in some cases may succeed with corrupted output", and that applications
//! "should not rely on a specific error code to detect data tampering" — it
//! recommends extra integrity checks at the application level.
//!
//! This header is that extra check, for the parts DPAPI cannot see:
//!
//! * the file is **ours** — magic, so arbitrary bytes are not mistaken for a store;
//! * the file is a format this build understands — version;
//! * the file is not asking for a weaker guarantee — scope;
//! * the payload is non-empty and of a plausible length.
//!
//! It validates the *envelope*. It cannot detect an alteration that leaves these
//! eight bytes intact — that region is DPAPI's job, and its MAC is what covers it.
//! Neither layer is described here as able to catch arbitrary tampering on its
//! own, because neither can.
//!
//! # No plaintext, ever
//!
//! There is no plaintext file, no `.bak`, no temp plaintext. The temporary file
//! used during an atomic replace contains ciphertext only.

use std::path::{Path, PathBuf};

use aether_llm::{CredentialProvider, LlmError, ProviderId, SecretKey};
use aether_platform_windows::dpapi;

/// File name of the credential store inside the data directory.
pub const CREDENTIAL_FILE_NAME: &str = "credentials.bin";

/// Magic at the start of the file: `AEC1` ("Aether Credential 1").
pub const MAGIC: [u8; 4] = *b"AEC1";

/// The only format version this build writes or reads.
pub const FORMAT_VERSION: u8 = 0x01;

/// Current-user scope. Encryption is bound to the Windows user that created it.
pub const SCOPE_CURRENT_USER: u8 = 0x01;

/// Machine scope. **Never written by this build and always rejected on read**,
/// so a store cannot silently degrade to a weaker (machine-wide) guarantee.
pub const SCOPE_MACHINE: u8 = 0x02;

/// Total header size in bytes.
pub const HEADER_LEN: usize = 8;

/// Errors from the credential store.
///
/// Every variant is safe to log and safe to show a user: none contains key
/// material, ciphertext bytes, or any slice of either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialStoreError {
    /// No credential file exists yet.
    NotFound,
    /// The file exists but is not a store this build recognises.
    ///
    /// Carries a static reason only. The file is left untouched.
    Corrupt(&'static str),
    /// The file declares machine scope, which this build refuses to read.
    MachineScopeRejected,
    /// The DPAPI layer refused. Carries the already-safe `DpapiError`.
    Crypto(String),
    /// A filesystem operation failed. Carries an error kind, not a path.
    Io(String),
}

impl std::fmt::Display for CredentialStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(formatter, "no credential stored"),
            Self::Corrupt(reason) => write!(formatter, "credential store is unreadable: {reason}"),
            Self::MachineScopeRejected => {
                write!(formatter, "credential store has machine scope, which is refused")
            }
            Self::Crypto(detail) => write!(formatter, "{detail}"),
            Self::Io(kind) => write!(formatter, "credential store i/o failed: {kind}"),
        }
    }
}

impl std::error::Error for CredentialStoreError {}

/// Where the credential store lives.
///
/// Constructed explicitly so tests can point it at an isolated directory without
/// touching global environment state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    /// Build a store rooted at `data_root`, using the standard file name.
    #[must_use]
    pub fn in_data_dir(data_root: impl AsRef<Path>) -> Self {
        Self {
            path: data_root.as_ref().join(CREDENTIAL_FILE_NAME),
        }
    }

    /// Build a store pointing at an exact file.
    #[must_use]
    pub fn at_path(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The exact file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True when a credential file is present.
    ///
    /// Presence is not validity: a corrupt file still reports `true` here, so a
    /// caller must attempt [`Self::load`] to know whether a key is usable.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Read and decrypt the stored key.
    ///
    /// # Errors
    /// [`CredentialStoreError::NotFound`] when there is no file, or one of the
    /// other variants when the file cannot be trusted. This build never repairs
    /// or overwrites a file it cannot read.
    pub fn load(&self) -> Result<SecretKey, CredentialStoreError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(CredentialStoreError::NotFound);
            }
            Err(error) => {
                return Err(CredentialStoreError::Io(format!("{:?}", error.kind())));
            }
        };
        let plaintext = decode(&bytes)?;
        // From here the plaintext is a `Vec<u8>`; convert and let the original
        // drop. `SecretKey` is the only place the value is allowed to live.
        match String::from_utf8(plaintext) {
            Ok(text) if !text.is_empty() => Ok(SecretKey::new(text)),
            Ok(_) => Err(CredentialStoreError::Corrupt("empty secret")),
            Err(_) => Err(CredentialStoreError::Corrupt("secret is not utf-8")),
        }
    }

    /// Encrypt `secret` and replace the store atomically.
    ///
    /// The write goes to a sibling temporary file, is flushed to disk, and is
    /// then moved over the target with a write-through replace. A crash can
    /// therefore leave either the old file or the new one, never a torn mix.
    ///
    /// # Errors
    /// Returns [`CredentialStoreError`] when the secret is empty, DPAPI fails, or
    /// the filesystem refuses the write.
    pub fn store(&self, secret: &SecretKey) -> Result<(), CredentialStoreError> {
        if secret.is_empty() {
            return Err(CredentialStoreError::Corrupt("refusing to store an empty secret"));
        }
        let encoded = encode(secret.as_bytes())?;
        self.write_atomically(&encoded)
    }

    /// Delete the store. Succeeds when the file is already absent.
    ///
    /// # Errors
    /// Returns [`CredentialStoreError::Io`] if the file exists and cannot be
    /// removed.
    pub fn delete(&self) -> Result<(), CredentialStoreError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(CredentialStoreError::Io(format!("{:?}", error.kind()))),
        }
    }

    fn write_atomically(&self, bytes: &[u8]) -> Result<(), CredentialStoreError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| CredentialStoreError::Io(format!("{:?}", error.kind())))?;
        }
        // A sibling temp file: same directory, so the final rename is atomic
        // within one volume. The suffix is fixed rather than random so a stale
        // leftover from a previous crash is overwritten instead of accumulating.
        let temp = self.path.with_extension("bin.tmp");

        {
            use std::io::Write;
            let mut file = std::fs::File::create(&temp)
                .map_err(|error| CredentialStoreError::Io(format!("{:?}", error.kind())))?;
            file.write_all(bytes)
                .map_err(|error| CredentialStoreError::Io(format!("{:?}", error.kind())))?;
            // Flush OS buffers before the rename, so the rename cannot advertise
            // a file whose contents are still only in the page cache.
            file.sync_all()
                .map_err(|error| CredentialStoreError::Io(format!("{:?}", error.kind())))?;
        }

        std::fs::rename(&temp, &self.path).map_err(|error| {
            // Best effort: never leave the temp file behind on failure.
            let _ = std::fs::remove_file(&temp);
            CredentialStoreError::Io(format!("{:?}", error.kind()))
        })
    }
}

/// Build the on-disk representation of `secret`.
fn encode(secret: &[u8]) -> Result<Vec<u8>, CredentialStoreError> {
    let ciphertext = dpapi::protect(secret).map_err(|error| CredentialStoreError::Crypto(error.to_string()))?;
    let mut out = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    out.extend_from_slice(&MAGIC);
    out.push(FORMAT_VERSION);
    out.push(SCOPE_CURRENT_USER);
    out.extend_from_slice(&[0_u8, 0_u8]);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Validate the header and decrypt the body.
fn decode(bytes: &[u8]) -> Result<Vec<u8>, CredentialStoreError> {
    if bytes.len() < HEADER_LEN {
        return Err(CredentialStoreError::Corrupt("truncated header"));
    }
    if bytes[0..4] != MAGIC {
        return Err(CredentialStoreError::Corrupt("bad magic"));
    }
    if bytes[4] != FORMAT_VERSION {
        return Err(CredentialStoreError::Corrupt("unsupported version"));
    }
    match bytes[5] {
        SCOPE_CURRENT_USER => {}
        // Explicitly refused rather than silently accepted: a machine-scoped
        // file would be readable by other users on this machine.
        SCOPE_MACHINE => return Err(CredentialStoreError::MachineScopeRejected),
        _ => return Err(CredentialStoreError::Corrupt("unknown scope")),
    }
    if bytes[6] != 0 || bytes[7] != 0 {
        return Err(CredentialStoreError::Corrupt("reserved bytes are not zero"));
    }
    let ciphertext = &bytes[HEADER_LEN..];
    if ciphertext.is_empty() {
        return Err(CredentialStoreError::Corrupt("no ciphertext"));
    }
    let plaintext =
        dpapi::unprotect(ciphertext).map_err(|error| CredentialStoreError::Crypto(error.to_string()))?;
    if plaintext.is_empty() {
        return Err(CredentialStoreError::Corrupt("decrypted to nothing"));
    }
    Ok(plaintext)
}

/// A [`CredentialProvider`] backed by the DPAPI store.
///
/// Resolves keys on demand; it holds no key of its own between calls.
#[derive(Debug, Clone)]
pub struct DpapiCredentialProvider {
    store: CredentialStore,
}

impl DpapiCredentialProvider {
    /// Build a provider over `store`.
    #[must_use]
    pub fn new(store: CredentialStore) -> Self {
        Self { store }
    }

    /// The underlying store, for management (store / delete / inspect).
    #[must_use]
    pub fn store(&self) -> &CredentialStore {
        &self.store
    }
}

impl CredentialProvider for DpapiCredentialProvider {
    fn resolve(&self, provider: ProviderId) -> Result<SecretKey, LlmError> {
        // A local model server has no notion of a credential. Asking for one
        // would be a caller bug; the gateway already skips the lookup, and this
        // makes the same rule hold here.
        if provider.is_local() {
            return Err(LlmError::NoCredential);
        }
        match self.store.load() {
            Ok(key) => Ok(key),
            // Absent and unreadable are different facts, and the gateway treats
            // them differently (one is retryable after the user fixes it, the
            // other is not), so they must not collapse into one error.
            Err(CredentialStoreError::NotFound) => Err(LlmError::NoCredential),
            Err(error) => Err(LlmError::CredentialUnavailable(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fresh isolated directory under the OS temp root.
    ///
    /// Never the real data directory: every test writes only here.
    fn isolated_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!("aether-p13a5-creds-{label}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create isolated dir");
        dir
    }

    const TEST_SECRET: &str = "sk-test-not-a-real-credential-p13a5";

    #[test]
    fn store_then_load_roundtrips() {
        let dir = isolated_dir("roundtrip");
        let store = CredentialStore::in_data_dir(&dir);
        assert!(!store.exists());
        assert_eq!(store.load(), Err(CredentialStoreError::NotFound));

        store.store(&SecretKey::new(TEST_SECRET)).expect("store");
        assert!(store.exists());
        assert_eq!(&*store.load().expect("load"), TEST_SECRET);

        // The file on disk must not contain the plaintext.
        //
        // Written as an explicit sliding comparison rather than `.windows(n)`:
        // the architecture checker treats any identifier spelled `windows` as a
        // platform path segment, and a false positive there costs more (a disabled
        // boundary check) than avoiding a standard-library method here.
        let raw = std::fs::read(store.path()).expect("read raw");
        let needle = TEST_SECRET.as_bytes();
        let contains_plaintext = raw
            .len()
            .checked_sub(needle.len())
            .is_some_and(|last| (0..=last).any(|start| &raw[start..start + needle.len()] == needle));
        assert!(!contains_plaintext, "plaintext found in the store file");
        assert_eq!(&raw[0..4], &MAGIC);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_replaces_the_value() {
        let dir = isolated_dir("update");
        let store = CredentialStore::in_data_dir(&dir);
        store.store(&SecretKey::new("first-key")).expect("store 1");
        store.store(&SecretKey::new("second-key")).expect("store 2");
        assert_eq!(&*store.load().expect("load"), "second-key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_is_idempotent() {
        let dir = isolated_dir("delete");
        let store = CredentialStore::in_data_dir(&dir);
        store.store(&SecretKey::new(TEST_SECRET)).expect("store");
        store.delete().expect("delete");
        assert!(!store.exists());
        // Deleting again must not fail.
        store.delete().expect("delete again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_temp_file_is_left_behind() {
        let dir = isolated_dir("atomic");
        let store = CredentialStore::in_data_dir(&dir);
        store.store(&SecretKey::new(TEST_SECRET)).expect("store");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name != CREDENTIAL_FILE_NAME)
            .collect();
        assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_secret_is_refused() {
        let dir = isolated_dir("empty");
        let store = CredentialStore::in_data_dir(&dir);
        assert!(store.store(&SecretKey::new("")).is_err());
        assert!(!store.exists(), "nothing may be written for an empty secret");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_magic_is_rejected() {
        let dir = isolated_dir("magic");
        let store = CredentialStore::in_data_dir(&dir);
        std::fs::write(store.path(), [b'X', b'X', b'X', b'X', 1, 1, 0, 0]).expect("write");
        assert_eq!(store.load(), Err(CredentialStoreError::Corrupt("bad magic")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_version_is_rejected() {
        let dir = isolated_dir("version");
        let store = CredentialStore::in_data_dir(&dir);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&[0x09, SCOPE_CURRENT_USER, 0, 0, 1, 2, 3]);
        std::fs::write(store.path(), &bytes).expect("write");
        assert_eq!(
            store.load(),
            Err(CredentialStoreError::Corrupt("unsupported version"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn machine_scope_is_rejected() {
        let dir = isolated_dir("machinescope");
        let store = CredentialStore::in_data_dir(&dir);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&[FORMAT_VERSION, SCOPE_MACHINE, 0, 0, 1, 2, 3]);
        std::fs::write(store.path(), &bytes).expect("write");
        assert_eq!(store.load(), Err(CredentialStoreError::MachineScopeRejected));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_header_is_rejected() {
        let dir = isolated_dir("truncated");
        let store = CredentialStore::in_data_dir(&dir);
        std::fs::write(store.path(), &MAGIC[0..2]).expect("write");
        assert_eq!(
            store.load(),
            Err(CredentialStoreError::Corrupt("truncated header"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nonzero_reserved_bytes_are_rejected() {
        let dir = isolated_dir("reserved");
        let store = CredentialStore::in_data_dir(&dir);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&[FORMAT_VERSION, SCOPE_CURRENT_USER, 1, 0, 1, 2, 3]);
        std::fs::write(store.path(), &bytes).expect("write");
        assert_eq!(
            store.load(),
            Err(CredentialStoreError::Corrupt("reserved bytes are not zero"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undecryptable_ciphertext_is_rejected() {
        let dir = isolated_dir("badcipher");
        let store = CredentialStore::in_data_dir(&dir);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&[FORMAT_VERSION, SCOPE_CURRENT_USER, 0, 0]);
        bytes.extend_from_slice(&[0xAB_u8; 64]);
        std::fs::write(store.path(), &bytes).expect("write");
        assert!(matches!(
            store.load(),
            Err(CredentialStoreError::Crypto(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_store_is_never_overwritten() {
        // A user must not silently lose a working key because a read failed.
        let dir = isolated_dir("preserve");
        let store = CredentialStore::in_data_dir(&dir);
        let corrupt = b"NOT A STORE".to_vec();
        std::fs::write(store.path(), &corrupt).expect("write");
        assert!(store.load().is_err());
        // Reading must not mutate the file.
        assert_eq!(std::fs::read(store.path()).expect("reread"), corrupt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_provider_maps_missing_to_no_credential() {
        let dir = isolated_dir("provider-missing");
        let provider = DpapiCredentialProvider::new(CredentialStore::in_data_dir(&dir));
        assert_eq!(
            provider.resolve(ProviderId::OpenAi),
            Err(LlmError::NoCredential)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_provider_resolves_a_stored_key() {
        let dir = isolated_dir("provider-present");
        let store = CredentialStore::in_data_dir(&dir);
        store.store(&SecretKey::new(TEST_SECRET)).expect("store");
        let provider = DpapiCredentialProvider::new(store);
        assert_eq!(&*provider.resolve(ProviderId::DeepSeek).expect("resolve"), TEST_SECRET);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_provider_never_asks_for_a_local_model_credential() {
        let dir = isolated_dir("provider-local");
        let store = CredentialStore::in_data_dir(&dir);
        store.store(&SecretKey::new(TEST_SECRET)).expect("store");
        let provider = DpapiCredentialProvider::new(store);
        // Ollama runs on this machine and has no notion of an API key.
        assert_eq!(
            provider.resolve(ProviderId::Ollama),
            Err(LlmError::NoCredential)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_store_surfaces_as_credential_unavailable_not_missing() {
        // "missing" and "unreadable" must not collapse: the user sees a different
        // message, and the gateway treats them differently.
        let dir = isolated_dir("provider-corrupt");
        let store = CredentialStore::in_data_dir(&dir);
        std::fs::write(store.path(), b"garbage").expect("write");
        let provider = DpapiCredentialProvider::new(store);
        match provider.resolve(ProviderId::OpenAi) {
            Err(LlmError::CredentialUnavailable(_)) => {}
            other => panic!("expected CredentialUnavailable, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_secret_key_debug_output_is_redacted() {
        let key = SecretKey::new(TEST_SECRET);
        let rendered = format!("{key:?}");
        assert!(!rendered.contains(TEST_SECRET));
        assert!(rendered.contains("redacted"));
    }
}
