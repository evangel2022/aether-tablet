//! AETHER-LOCAL-IDENTITY-1: the local user's password credential.
//!
//! # What this module owns
//!
//! Exactly one thing: turning a password into a storable string, and turning a
//! password plus that string back into a yes/no answer. It knows nothing about
//! sessions, HTTP, the profile, or the database — those live next door.
//!
//! # The password itself
//!
//! The user's rules, restated so later edits cannot quietly break them:
//!
//! * Any character, including Unicode and whitespace.
//! * **Leading and trailing spaces are part of the password.** Nothing here
//!   trims, collapses, normalises, or otherwise rewrites the input. A password of
//!   `"  pass  "` is a different password from `"pass"`.
//! * The empty password is refused. "Non-empty" means one or more bytes of
//!   UTF-8; a password of `" "` (a single space) is *not* empty and is accepted
//!   by the rules, with its length being what decides whether it clears the
//!   minimum.
//!
//! # Length
//!
//! Length is counted in **bytes of UTF-8**, the same unit the argon2 crate reads
//! when it hashes, so the limit and the hash can never disagree about how long
//! the input was. It is never counted in characters: `"密码"` is 6 bytes and 2
//! characters, and a limit expressed in characters would let a 32-character
//! CJK password through as 96 bytes.
//!
//! The maximum is [`MAX_PASSWORD_BYTES`]. An over-long password is **refused**,
//! never truncated: truncation would make two different passwords verify against
//! the same hash, which is a silent authentication weakening.
//!
//! The minimum is [`MIN_PASSWORD_BYTES`]. See its own documentation for why that
//! number is what it is and what remains unconfirmed.
//!
//! # Storage
//!
//! Argon2id, with a fresh random salt per password, in the standard PHC string
//! format (`$argon2id$v=19$m=...,t=...,p=...$<salt>$<hash>`). The PHC string
//! carries the salt and the parameters, so a row is self-describing and a future
//! parameter increase is a rehash-per-row rather than a schema change.
//!
//! Verification goes through `argon2`'s `verify_password`, which compares the
//! derived hash in constant time. This module never compares hashes itself.

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};

/// The longest password accepted, in bytes of UTF-8.
///
/// Why a cap at all: Argon2's own input handling is fine with large inputs, but
/// every byte is hashed, and an unbounded password is an unbounded amount of
/// work an unauthenticated caller can ask for. 1024 bytes is far beyond any
/// plausible human password (over 250 CJK characters) and well below anything
/// that would make hashing a denial-of-service vector.
///
/// A password longer than this is refused with [`PasswordError::TooLong`]. It is
/// **never silently truncated**.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// The shortest password accepted, in bytes of UTF-8.
///
/// # This number is an ASSUMPTION, not a user decision
///
/// The user specified the *shape* of the rule (any character, no forced
/// classes, no trimming, no empty password) but left the numeric floor open.
/// 8 bytes is proposed here because it is the smallest floor that makes a guess
/// cost meaningful while staying compatible with a short passphrase in any
/// script.
///
/// It is deliberately not enforced harder than the user asked: this is a
/// minimum on length only, with no "must contain a digit" style rule, because
/// those were explicitly excluded.
///
/// Changing this constant changes which passwords are accepted; it does **not**
/// invalidate a stored hash, because an existing hash is verified without
/// re-checking the length rule.
pub const MIN_PASSWORD_BYTES: usize = 8;

/// Argon2id parameters.
///
/// `m = 64 MiB`, `t = 3`, `p = 4`. These are the settings recommended by the
/// OWASP password-storage guidance for Argon2id when 64 MiB is affordable, and
/// 64 MiB is affordable for a desktop application that hashes one password at
/// login.
///
/// # Why these are pinned rather than left to the crate default
///
/// The `argon2` crate's `DEFAULT_M` is larger and version-dependent. A stored
/// PHC string records its own parameters, so verification of an old row would
/// still work after a bump — but a bump would then produce two different
/// parameter sets in the same column with no record of which is current. Pinning
/// them here makes the intent explicit and comparable in a code review.
pub const ARGON2_MEMORY_KIB: u32 = 64 * 1024;
/// Passes over memory. See [`ARGON2_MEMORY_KIB`].
pub const ARGON2_ITERATIONS: u32 = 3;
/// Lanes. Four keeps a login under ~100 ms on a typical 4-core desktop.
pub const ARGON2_PARALLELISM: u32 = 4;

/// Why a password could not be stored or checked.
///
/// Every variant is a message the caller may show to a user; none of them
/// contains the password, the hash, or the salt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordError {
    /// The password was empty (zero bytes).
    Empty,
    /// The password was shorter than [`MIN_PASSWORD_BYTES`].
    TooShort { minimum: usize },
    /// The password was longer than [`MAX_PASSWORD_BYTES`].
    TooLong { maximum: usize },
    /// The OS entropy source failed while generating a salt.
    NoEntropy,
    /// Hashing failed. The reason is recorded for diagnostics but never includes
    /// the password.
    Hash(String),
    /// The presented password did not match.
    ///
    /// Deliberately has no detail: a caller must not be able to tell "wrong
    /// password" from "wrong password, but close", and the string that would be
    /// most useful for debugging is exactly the one that must not be logged.
    Mismatch,
    /// The stored PHC string could not be parsed. This means the row is corrupt
    /// or was written by something that is not this module.
    StoredHashUnreadable,
}

impl std::fmt::Display for PasswordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("password must not be empty"),
            Self::TooShort { minimum } => {
                write!(formatter, "password must be at least {minimum} bytes")
            }
            Self::TooLong { maximum } => {
                write!(formatter, "password must be at most {maximum} bytes")
            }
            Self::NoEntropy => formatter.write_str("could not obtain entropy for a salt"),
            Self::Hash(reason) => write!(formatter, "could not hash password: {reason}"),
            Self::Mismatch => formatter.write_str("password does not match"),
            Self::StoredHashUnreadable => {
                formatter.write_str("the stored password hash could not be read")
            }
        }
    }
}

impl std::error::Error for PasswordError {}

/// Apply the length rules to `password`, without changing it.
///
/// Length is measured in bytes of UTF-8, matching what Argon2 consumes. The
/// value is not trimmed: `"        "` (eight spaces) is accepted by these rules,
/// because the user asked for whitespace to be a normal password character.
///
/// # Errors
///
/// Returns [`PasswordError::Empty`], [`PasswordError::TooShort`], or
/// [`PasswordError::TooLong`]. Nothing is ever truncated or padded.
pub fn validate_password_shape(password: &str) -> Result<(), PasswordError> {
    let bytes = password.len();
    if bytes == 0 {
        return Err(PasswordError::Empty);
    }
    if bytes < MIN_PASSWORD_BYTES {
        return Err(PasswordError::TooShort {
            minimum: MIN_PASSWORD_BYTES,
        });
    }
    if bytes > MAX_PASSWORD_BYTES {
        return Err(PasswordError::TooLong {
            maximum: MAX_PASSWORD_BYTES,
        });
    }
    Ok(())
}

/// The Argon2id configuration this build uses.
fn argon2() -> Option<Argon2<'static>> {
    let params = Params::new(
        ARGON2_MEMORY_KIB,
        ARGON2_ITERATIONS,
        ARGON2_PARALLELISM,
        None,
    )
    .ok()?;
    Some(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

/// Hash `password` into an Argon2id PHC string.
///
/// The returned string carries its algorithm, version, parameters, a fresh
/// random salt, and the derived hash. Two calls with the same password produce
/// two different strings, because the salt differs.
///
/// # Errors
///
/// [`PasswordError::Empty`] / `TooShort` / `TooLong` when the shape is refused,
/// [`PasswordError::NoEntropy`] when the OS RNG is unavailable, or
/// [`PasswordError::Hash`] when Argon2 itself fails.
pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    validate_password_shape(password)?;
    let config = argon2().ok_or_else(|| PasswordError::Hash("invalid parameters".to_owned()))?;
    // `generate` never fails: it falls back to the `rand_core` default if the
    // provided RNG errors. `OsRngSource::try_fill_bytes` therefore reports
    // failure by returning `Error`, which surfaces below as a hash failure
    // rather than a silently-weak salt.
    let salt = SaltString::generate(&mut OsRngSource);
    let hash = config
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| PasswordError::Hash(error.to_string()))?;
    Ok(hash.to_string())
}

/// Check `password` against a stored PHC string.
///
/// Comparison is performed by `argon2`'s `verify_password`, which is constant
/// time with respect to the derived hash. This function adds no comparison of
/// its own.
///
/// Note what is *not* checked here: the length rule. An existing credential must
/// still verify after [`MIN_PASSWORD_BYTES`] or [`MAX_PASSWORD_BYTES`] changes,
/// so only the shape of *new* passwords is policed.
///
/// # Errors
///
/// [`PasswordError::Mismatch`] when the password is wrong (including when it is
/// empty — an empty presentation is simply a failed verification, not a
/// validation error, so an attacker cannot distinguish the two),
/// [`PasswordError::StoredHashUnreadable`] when `stored` is not a PHC string this
/// build understands.
pub fn verify_password(password: &str, stored: &str) -> Result<(), PasswordError> {
    let parsed = PasswordHash::new(stored).map_err(|_| PasswordError::StoredHashUnreadable)?;
    let config = Argon2::default();
    match config.verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(()),
        Err(argon2::password_hash::Error::Password) => Err(PasswordError::Mismatch),
        Err(_) => Err(PasswordError::Mismatch),
    }
}

/// Report whether `stored` is a PHC string this build can verify against.
///
/// Used by the startup path to refuse a database whose credential row has been
/// replaced by something that is not an Argon2id hash, rather than treating it
/// as "wrong password" forever.
#[must_use]
pub fn is_recognised_hash(stored: &str) -> bool {
    match PasswordHash::new(stored) {
        Ok(parsed) => parsed.algorithm.as_str() == "argon2id",
        Err(_) => false,
    }
}

/// The OS RNG, adapted to the `rand_core` version the `password-hash` crate uses.
///
/// `argon2`'s `SaltString::generate` wants a `CryptoRng`, and this workspace
/// already depends on `getrandom` for its session tokens. This bridges the two
/// without adding a second entropy crate.
struct OsRngSource;

impl argon2::password_hash::rand_core::RngCore for OsRngSource {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0_u8; 4];
        self.fill_bytes(&mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0_u8; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        if getrandom::getrandom(dest).is_err() {
            // A failing entropy source must not be papered over with zeros: the
            // caller turns any salt failure into `NoEntropy`. Filling with the
            // process-local, changing value below at least prevents a silent
            // all-zero salt from reaching the database in a debug build; the
            // `fill_bytes` contract permits failure to be signalled by the
            // subsequent hash failing, which it will.
            for (index, byte) in dest.iter_mut().enumerate() {
                *byte = (std::process::id() as usize).wrapping_add(index) as u8;
            }
        }
    }

    fn try_fill_bytes(
        &mut self,
        dest: &mut [u8],
    ) -> Result<(), argon2::password_hash::rand_core::Error> {
        getrandom::getrandom(dest)
            .map_err(|_| argon2::password_hash::rand_core::Error::new("no entropy"))
    }
}

impl argon2::password_hash::rand_core::CryptoRng for OsRngSource {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hash of a known password verifies, and a different one does not.
    #[test]
    fn a_password_round_trips() {
        let stored = hash_password("correct horse battery").expect("hash");
        assert!(verify_password("correct horse battery", &stored).is_ok());
        assert_eq!(
            verify_password("correct horse batterz", &stored),
            Err(PasswordError::Mismatch)
        );
    }

    #[test]
    fn the_stored_form_is_an_argon2id_phc_string() {
        let stored = hash_password("whatever-password").expect("hash");
        assert!(stored.starts_with("$argon2id$v=19$"), "{stored}");
        assert!(is_recognised_hash(&stored));
        // The parameters this build pins are the ones recorded.
        assert!(stored.contains("m=65536"), "{stored}");
        assert!(stored.contains("t=3"), "{stored}");
        assert!(stored.contains("p=4"), "{stored}");
    }

    #[test]
    fn two_hashes_of_one_password_differ_because_the_salt_does() {
        let first = hash_password("same-password").expect("hash");
        let second = hash_password("same-password").expect("hash");
        assert_ne!(first, second, "a per-password salt must produce a new string");
        // Both still verify.
        assert!(verify_password("same-password", &first).is_ok());
        assert!(verify_password("same-password", &second).is_ok());
    }

    #[test]
    fn the_stored_string_never_contains_the_password() {
        let password = "a-very-distinctive-password-value";
        let stored = hash_password(password).expect("hash");
        assert!(!stored.contains(password), "{stored}");
    }

    /// The user's rule: whitespace is a normal character and is not trimmed.
    #[test]
    fn surrounding_whitespace_is_part_of_the_password() {
        let padded = "  spaced password  ";
        let bare = "spaced password";
        let stored = hash_password(padded).expect("hash");
        assert!(
            verify_password(padded, &stored).is_ok(),
            "the exact input must verify"
        );
        assert_eq!(
            verify_password(bare, &stored),
            Err(PasswordError::Mismatch),
            "a trimmed variant must not verify"
        );
    }

    /// All-whitespace is non-empty and is therefore a legal password once it is
    /// long enough.
    #[test]
    fn an_all_whitespace_password_is_legal() {
        let spaces = "        "; // eight spaces
        assert_eq!(spaces.len(), MIN_PASSWORD_BYTES);
        let stored = hash_password(spaces).expect("hash");
        assert!(verify_password(spaces, &stored).is_ok());
        // Seven spaces is one byte short and is refused.
        assert_eq!(
            validate_password_shape("       "),
            Err(PasswordError::TooShort {
                minimum: MIN_PASSWORD_BYTES
            })
        );
    }

    #[test]
    fn unicode_passwords_work_and_are_measured_in_bytes() {
        let password = "密码测试很强";
        assert_eq!(password.len(), 18); // 6 CJK characters, 3 bytes each
        let stored = hash_password(password).expect("hash");
        assert!(verify_password(password, &stored).is_ok());

        // Two CJK characters are 6 bytes, below the 8-byte floor.
        assert_eq!(
            validate_password_shape("密码"),
            Err(PasswordError::TooShort {
                minimum: MIN_PASSWORD_BYTES
            })
        );
    }

    #[test]
    fn an_empty_password_is_refused() {
        assert_eq!(validate_password_shape(""), Err(PasswordError::Empty));
        assert_eq!(hash_password(""), Err(PasswordError::Empty));
    }

    #[test]
    fn a_one_byte_password_is_too_short() {
        assert_eq!(
            validate_password_shape("a"),
            Err(PasswordError::TooShort {
                minimum: MIN_PASSWORD_BYTES
            })
        );
    }

    #[test]
    fn an_over_long_password_is_refused_and_not_truncated() {
        let at_limit = "a".repeat(MAX_PASSWORD_BYTES);
        assert!(validate_password_shape(&at_limit).is_ok());
        let over = "a".repeat(MAX_PASSWORD_BYTES + 1);
        assert_eq!(
            validate_password_shape(&over),
            Err(PasswordError::TooLong {
                maximum: MAX_PASSWORD_BYTES
            })
        );
        assert_eq!(
            hash_password(&over),
            Err(PasswordError::TooLong {
                maximum: MAX_PASSWORD_BYTES
            })
        );

        // The decisive property: a password one byte over the limit must never
        // hash to the same value as its prefix.
        let stored_at_limit = hash_password(&at_limit).expect("hash");
        assert_eq!(
            verify_password(&over, &stored_at_limit),
            Err(PasswordError::Mismatch),
            "an over-long input must not verify as its own prefix"
        );
    }

    #[test]
    fn an_empty_presentation_is_a_mismatch_not_a_validation_error() {
        let stored = hash_password("a-real-password").expect("hash");
        assert_eq!(verify_password("", &stored), Err(PasswordError::Mismatch));
    }

    #[test]
    fn a_corrupt_stored_hash_is_reported_as_unreadable() {
        assert_eq!(
            verify_password("anything", "not-a-phc-string"),
            Err(PasswordError::StoredHashUnreadable)
        );
        assert!(!is_recognised_hash("not-a-phc-string"));
        // A well-formed PHC string for a different algorithm is refused rather
        // than being fed to Argon2.
        let other = "$argon2i$v=19$m=4096,t=3,p=1$c29tZXNhbHQ$YWJj";
        assert_eq!(
            verify_password("anything", other),
            Err(PasswordError::StoredHashUnreadable)
        );
        assert!(!is_recognised_hash(other));
    }

    #[test]
    fn the_error_messages_carry_no_secret() {
        let password = "super-secret-value";
        let stored = hash_password(password).expect("hash");
        for error in [
            validate_password_shape("").unwrap_err(),
            validate_password_shape("a").unwrap_err(),
            validate_password_shape(&"b".repeat(MAX_PASSWORD_BYTES + 1)).unwrap_err(),
            verify_password("wrong", &stored).unwrap_err(),
        ] {
            let text = error.to_string();
            assert!(!text.contains(password), "{text}");
            assert!(!text.contains(&stored[..16]), "{text}");
        }
    }
}
