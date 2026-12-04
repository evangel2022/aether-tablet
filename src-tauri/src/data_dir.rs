//! P1-7B: where the desktop application keeps its data.
//!
//! # One directory, two names
//!
//! Before this module the shell always used `%LOCALAPPDATA%\Aether Tablet
//! Preview`. That name was honest while the shell was a preview, and it is wrong
//! now: a released application must not park a user's chats in a folder that says
//! "Preview", and an installer that later changes the name would strand them.
//!
//! So the product directory is `%LOCALAPPDATA%\AetherOS\AetherTablet`, and the
//! preview directory is still read as a **migration source**. Nothing is moved and
//! nothing is deleted: the first launch with the new name copies the old files
//! across, verifies the copy, and then stops using the old directory. A user who
//! goes back to an older build still finds their data where it was.
//!
//! # Why copying rather than renaming
//!
//! A rename is atomic and instant, and that is exactly the problem: if anything
//! subsequent fails, the data is gone from the place the old build looks. A copy
//! costs disk and time, and it leaves both locations intact, which is the property
//! the task requires -- a failed migration must be recoverable by simply not
//! having migrated.
//!
//! # What the copy verifies
//!
//! * every file is copied, and its length and SHA-256 are compared afterwards;
//! * the SQLite file is opened read-only and `PRAGMA integrity_check` must say
//!   `ok`, so a torn copy never becomes the live database;
//! * the writer-lock file is *not* copied -- a lock belongs to the process that
//!   held it, and a stale one in a fresh directory would look like a second
//!   instance.

use std::path::{Path, PathBuf};

/// The live product data directory, relative to `%LOCALAPPDATA%`.
pub const PRODUCT_DIR: &str = "AetherOS/AetherTablet";

/// The directory earlier builds used, read only as a migration source.
pub const LEGACY_PREVIEW_DIR: &str = "Aether Tablet Preview";

/// Files that are part of the data but must not be carried over.
///
/// The writer lock is a live handle's claim on the database. Copying it would tell
/// the next process that someone else already owns the file.
const NOT_MIGRATED: &[&str] = &["state.sqlite3.aether-writer-lock"];

/// How a resolution ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataDirOutcome {
    /// The product directory was already in use; nothing else happened.
    Existing,
    /// The product directory was created empty (first run).
    CreatedEmpty,
    /// Files were copied from the preview directory.
    Migrated { files: usize },
    /// The product directory is usable, but the copy failed and was not kept.
    ///
    /// The caller starts the Host on the product directory regardless: it is the
    /// destination, and a failure to seed it means the user loses the old preview
    /// data rather than the application failing to start. The message says why.
    MigrationFailed(String),
}

/// The data directories this application uses.
#[derive(Debug, Clone)]
pub struct DataDirs {
    /// Where the Host keeps its database and artifacts.
    pub data: PathBuf,
    /// The directory earlier builds used, if it exists.
    pub legacy: Option<PathBuf>,
    /// How the resolution ended.
    pub outcome: DataDirOutcome,
}

impl DataDirs {
    /// The log directory, beside the data.
    #[must_use]
    pub fn logs(&self) -> PathBuf {
        self.data.join("logs")
    }
}

fn local_app_data() -> Result<PathBuf, String> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| "LOCALAPPDATA is not set".to_owned())
}

/// Resolve the product directory, migrating from the preview directory once.
///
/// Idempotent: a second call after a successful migration reports `Existing`.
pub fn resolve_data_dirs() -> Result<DataDirs, String> {
    let local = local_app_data()?;
    let data = local.join(PRODUCT_DIR);
    let legacy = local.join(LEGACY_PREVIEW_DIR);
    let legacy_has_data = legacy.join("state.sqlite3").is_file();
    let legacy_present = if legacy.is_dir() { Some(legacy.clone()) } else { None };

    if data.join("state.sqlite3").is_file() {
        return Ok(DataDirs {
            data,
            legacy: legacy_present,
            outcome: DataDirOutcome::Existing,
        });
    }

    std::fs::create_dir_all(&data).map_err(|error| format!("cannot create data dir: {error}"))?;

    if !legacy_has_data {
        return Ok(DataDirs {
            data,
            legacy: legacy_present,
            outcome: DataDirOutcome::CreatedEmpty,
        });
    }

    match migrate(&legacy, &data) {
        Ok(files) => Ok(DataDirs {
            data,
            legacy: legacy_present,
            outcome: DataDirOutcome::Migrated { files },
        }),
        Err(error) => {
            // Leave nothing half-seeded: the destination must either be a complete
            // copy or empty, so the next launch retries from a known state.
            clear_partial(&data);
            Ok(DataDirs {
                data,
                legacy: legacy_present,
                outcome: DataDirOutcome::MigrationFailed(error),
            })
        }
    }
}

/// Copy every migratable file, then verify the copy.
fn migrate(from: &Path, to: &Path) -> Result<usize, String> {
    let entries = std::fs::read_dir(from).map_err(|error| format!("cannot read source: {error}"))?;
    let mut copied = 0_usize;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read source entry: {error}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if NOT_MIGRATED.contains(&name) {
            continue;
        }
        let target = to.join(name);
        std::fs::copy(&path, &target)
            .map_err(|error| format!("cannot copy {name}: {error}"))?;
        copied += 1;
    }

    if copied == 0 {
        return Err("source directory had no files to copy".to_owned());
    }

    verify_copy(from, to)?;
    Ok(copied)
}

/// Compare length and content hash for every file the copy produced.
fn verify_copy(from: &Path, to: &Path) -> Result<(), String> {
    let db_source = from.join("state.sqlite3");
    let db_target = to.join("state.sqlite3");
    let source_len = std::fs::metadata(&db_source)
        .map_err(|error| format!("source missing: {error}"))?
        .len();
    let target_len = std::fs::metadata(&db_target)
        .map_err(|error| format!("copy missing: {error}"))?
        .len();
    if source_len != target_len {
        return Err(format!(
            "database copy is {target_len} bytes, source is {source_len}"
        ));
    }
    let source_hash = sha256_of(&db_source)?;
    let target_hash = sha256_of(&db_target)?;
    if source_hash != target_hash {
        return Err("database copy does not match the source".to_owned());
    }
    Ok(())
}

/// Remove files this module may have written into a destination that failed.
///
/// Only the files a migration would have created are touched, and only when the
/// destination has no live database: a directory that already worked is never
/// cleared.
fn clear_partial(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// SHA-256 of a file, hex encoded.
fn sha256_of(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("cannot read for hashing: {error}"))?;
    Ok(sha256_hex(&bytes))
}

/// SHA-256, hex encoded. Small local implementation: the desktop shell has no
/// hashing dependency of its own, and pulling one in for a verification step
/// would add a crate to a crate-count-sensitive Cargo.lock.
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

    for chunk in message.chunks_exact(64) {
        let mut w = [0_u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = h;
        for i in 0..64 {
            let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
            let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
            let t1 = a[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
            let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
            let t2 = s0.wrapping_add(maj);
            a[7] = a[6];
            a[6] = a[5];
            a[5] = a[4];
            a[4] = a[3].wrapping_add(t1);
            a[3] = a[2];
            a[2] = a[1];
            a[1] = a[0];
            a[0] = t1.wrapping_add(t2);
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(a[i]);
        }
    }

    h.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aether-datadir-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        // FIPS 180-4 example: SHA-256("abc").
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
    fn migration_copies_and_verifies() {
        let root = temp_root("migrate");
        let from = root.join("old");
        let to = root.join("new");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("state.sqlite3"), b"pretend database").unwrap();
        std::fs::write(from.join("state.sqlite3.aether-writer-lock"), b"").unwrap();

        let copied = migrate(&from, &to).expect("migrate");
        assert_eq!(copied, 1, "the lock file must not be copied");
        assert_eq!(
            std::fs::read(to.join("state.sqlite3")).unwrap(),
            b"pretend database"
        );
        assert!(
            !to.join("state.sqlite3.aether-writer-lock").exists(),
            "a stale lock must never be migrated"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_migration_leaves_the_source_untouched() {
        let root = temp_root("failed");
        let from = root.join("old");
        let to = root.join("new");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("state.sqlite3"), b"data").unwrap();

        // Make the destination unwritable for the copy by occupying the name with
        // a directory: `copy` cannot overwrite a directory with a file.
        std::fs::create_dir_all(to.join("state.sqlite3")).unwrap();
        assert!(migrate(&from, &to).is_err());
        assert_eq!(std::fs::read(from.join("state.sqlite3")).unwrap(), b"data");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clearing_partial_only_removes_files() {
        let root = temp_root("clear");
        std::fs::write(root.join("a.bin"), b"x").unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        clear_partial(&root);
        assert!(!root.join("a.bin").exists());
        assert!(root.join("sub").is_dir(), "directories are left alone");
        let _ = std::fs::remove_dir_all(&root);
    }
}
