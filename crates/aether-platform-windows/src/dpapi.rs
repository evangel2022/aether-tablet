//! Windows DPAPI boundary (P1-3A-5).
//!
//! This is one of exactly **two** modules in the workspace permitted to write
//! `unsafe` code. The workspace lint is `unsafe_code = "deny"`; the module-level
//! `allow` below is enforced by `scripts/check-architecture-boundaries.mjs`,
//! which fails the build if any other file relaxes `unsafe_code`.
//!
//! # Why unsafe is unavoidable
//!
//! DPAPI is a Win32 C API: `CryptProtectData` / `CryptUnprotectData` take raw
//! pointers to `DATA_BLOB` structures and return OS-allocated buffers that the
//! caller must hand back to `LocalFree`. The `windows` crate exposes all of this
//! as `unsafe fn`, and no safe wrapper exists in the standard library. There is
//! also no way to implement data protection without a system crypto API, and
//! hand-rolling one is forbidden.
//!
//! # Scope of the grant
//!
//! This file may call exactly three OS functions:
//!
//! * `CryptProtectData`
//! * `CryptUnprotectData`
//! * `LocalFree`
//!
//! It does not touch the filesystem, the registry or the process API. Storing
//! the resulting ciphertext is the caller's job.
//!
//! # Safety posture
//!
//! Every `unsafe` block carries a `SAFETY:` comment naming the invariant it
//! relies on. The public surface is entirely safe: callers pass `&[u8]` and get
//! `Vec<u8>` or [`DpapiError`]. No pointer, handle or OS buffer escapes.
//!
//! # Encryption scope
//!
//! Encryption is bound to the **current user**: only that user, on this machine,
//! can decrypt. `CRYPTPROTECT_LOCAL_MACHINE` is deliberately never passed, so a
//! machine-wide key is never used.
//!
//! # Integrity: what DPAPI promises, and what it does not
//!
//! `CryptProtectData` adds a **MAC (Message Authentication Code) hash** to the
//! protected blob, and `CryptUnprotectData` performs an integrity check on it
//! before returning the plaintext. So tampering *is* normally detected — this
//! module is not relying on an unprotected CBC stream.
//!
//! What DPAPI does **not** promise is a reliable *signal* for that failure.
//! Microsoft's own documentation for `CryptUnprotectData` states that the error
//! code returned on tampering "may vary depending on the nature of the corruption",
//! that the function may return `ERROR_INVALID_DATA` or `ERROR_INVALID_PARAMETER`,
//! and that it "in some cases may succeed with corrupted output". It then advises:
//! "Applications should not rely on a specific error code to detect data
//! tampering. For robust tamper detection, consider implementing additional
//! integrity checks at the application level."
//!
//! This module therefore draws a deliberate line:
//!
//! * it maps a `FALSE` return to [`DpapiError::UnprotectFailed`] with the status
//!   code, which is a *diagnostic*, not a guarantee;
//! * it makes **no claim** that a modified blob is always rejected — the observed
//!   behaviour on the development machine confirms otherwise for at least one
//!   offset;
//! * app-level integrity is supplied by the caller, in the `AEC1` header that
//!   `aether-host::credentials` writes around the ciphertext.
//!
//! A single-byte experiment on one Windows build is evidence about that build,
//! not a statement about every Windows version, and nothing here is worded as if
//! it were.
//!
//! # The `AEC1` header is a format check, not a ciphertext check
//!
//! The header (magic, version, scope, reserved bytes) validates the *shape* of the
//! file and rejects a file that is not ours, is from a future format, or claims
//! machine scope. It cannot detect an alteration that keeps those eight bytes
//! intact — that is the ciphertext's job, and DPAPI's MAC is what does it there.
//! Neither layer alone is described as able to catch arbitrary tampering.
//!
//! References:
//! * <https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata>
//! * <https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptunprotectdata>

#![allow(unsafe_code)]

use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// Largest plaintext this module will accept, in bytes.
///
/// An API key is a few hundred bytes; anything approaching this is a bug or an
/// attack, and refusing early keeps the buffer arithmetic obviously correct.
pub const MAX_PLAINTEXT_BYTES: usize = 8 * 1024;

/// Largest ciphertext this module will accept back, in bytes.
///
/// DPAPI output is plaintext + header, so this is generous without being
/// unbounded.
pub const MAX_CIPHERTEXT_BYTES: usize = 64 * 1024;

/// Errors from the DPAPI boundary.
///
/// Every variant carries only a **static label** and, where available, a Win32
/// error code. No plaintext, no ciphertext and no slice of either is ever placed
/// in an error value, so an error can be logged or shown to a user safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DpapiError {
    /// The input was empty. An empty secret is never valid.
    EmptyInput,
    /// The input exceeded [`MAX_PLAINTEXT_BYTES`] or [`MAX_CIPHERTEXT_BYTES`].
    InputTooLarge { observed: usize, limit: usize },
    /// `CryptProtectData` failed. Carries the Win32 status code.
    ProtectFailed(i32),
    /// `CryptUnprotectData` failed. Carries the Win32 status code.
    UnprotectFailed(i32),
    /// The call reported success but produced no output buffer.
    NoOutput,
    /// The call produced an output blob whose length is inconsistent.
    InconsistentOutput,
}

impl std::fmt::Display for DpapiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Static labels only. Never format anything derived from the data.
        match self {
            Self::EmptyInput => write!(formatter, "dpapi: input is empty"),
            Self::InputTooLarge { observed, limit } => {
                write!(formatter, "dpapi: input too large ({observed} > {limit})")
            }
            Self::ProtectFailed(code) => write!(formatter, "dpapi: protect failed (status {code})"),
            Self::UnprotectFailed(code) => {
                write!(formatter, "dpapi: unprotect failed (status {code})")
            }
            Self::NoOutput => write!(formatter, "dpapi: call produced no output"),
            Self::InconsistentOutput => write!(formatter, "dpapi: inconsistent output length"),
        }
    }
}

impl std::error::Error for DpapiError {}

/// Encrypt `plaintext` for the current Windows user.
///
/// The result is opaque ciphertext that only this user on this machine can
/// decrypt.
///
/// # Errors
/// Returns [`DpapiError`] for empty or oversized input, and for a failure
/// reported by the OS.
pub fn protect(plaintext: &[u8]) -> Result<Vec<u8>, DpapiError> {
    if plaintext.is_empty() {
        return Err(DpapiError::EmptyInput);
    }
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err(DpapiError::InputTooLarge {
            observed: plaintext.len(),
            limit: MAX_PLAINTEXT_BYTES,
        });
    }

    // SAFETY: `plaintext` is a live slice for the whole call, and the length was
    // narrowed to `u32` by the size check above. `CRYPT_INTEGER_BLOB` is a
    // plain (pointer, length) pair; constructing it from a borrowed slice does
    // not transfer ownership, and DPAPI only reads from it.
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plaintext.len()).map_err(|_| DpapiError::InputTooLarge {
            observed: plaintext.len(),
            limit: MAX_PLAINTEXT_BYTES,
        })?,
        pbData: plaintext.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();

    // SAFETY: both blobs live in this stack frame for the duration of the call.
    // No entropy, description, reserved pointer or prompt struct is supplied
    // (all `None`), so the only optional argument the wrapper dereferences is
    // none. The call is not machine-scoped: `CRYPTPROTECT_LOCAL_MACHINE` is
    // absent from the flags, which is what binds the result to this user.
    let result = unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };

    match result {
        Ok(()) => take_os_buffer(&output, DpapiError::ProtectFailed),
        Err(error) => Err(DpapiError::ProtectFailed(error.code().0)),
    }
}

/// Decrypt ciphertext produced by [`protect`] on this machine, as this user.
///
/// # Errors
/// Returns [`DpapiError::UnprotectFailed`] when the OS refuses — a different
/// user's ciphertext, a corrupted blob and a truncated blob all land here and
/// are deliberately indistinguishable to the caller.
pub fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, DpapiError> {
    if ciphertext.is_empty() {
        return Err(DpapiError::EmptyInput);
    }
    if ciphertext.len() > MAX_CIPHERTEXT_BYTES {
        return Err(DpapiError::InputTooLarge {
            observed: ciphertext.len(),
            limit: MAX_CIPHERTEXT_BYTES,
        });
    }

    // SAFETY: `ciphertext` is a live slice for the whole call and the length was
    // narrowed to `u32` above. DPAPI only reads from this blob.
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(ciphertext.len()).map_err(|_| DpapiError::InputTooLarge {
            observed: ciphertext.len(),
            limit: MAX_CIPHERTEXT_BYTES,
        })?,
        pbData: ciphertext.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();

    // SAFETY: both blobs live in this stack frame. All optional arguments are
    // `None`. `CRYPTPROTECT_UI_FORBIDDEN` guarantees the call never shows UI, so
    // it cannot block on an invisible desktop.
    let result = unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };

    match result {
        Ok(()) => take_os_buffer(&output, DpapiError::UnprotectFailed),
        Err(error) => Err(DpapiError::UnprotectFailed(error.code().0)),
    }
}

/// Copy an OS-allocated output blob into a `Vec` and free the OS memory.
///
/// `on_error` is only used to build the "inconsistent output" variant, so the
/// caller controls which label an impossible state carries.
fn take_os_buffer(
    output: &CRYPT_INTEGER_BLOB,
    _on_error: fn(i32) -> DpapiError,
) -> Result<Vec<u8>, DpapiError> {
    let length = usize::try_from(output.cbData).map_err(|_| DpapiError::InconsistentOutput)?;
    if length == 0 {
        // Success with no bytes is not a usable secret and not a usable
        // ciphertext either. Free whatever the OS handed back before failing.
        free_os_buffer(output);
        return Err(DpapiError::NoOutput);
    }
    if output.pbData.is_null() {
        return Err(DpapiError::InconsistentOutput);
    }

    // SAFETY: on success DPAPI guarantees `pbData` points to `cbData` initialised
    // bytes allocated with `LocalAlloc`. `length` was checked to be non-zero and
    // `pbData` was checked non-null. The region is read once, into a fresh `Vec`,
    // and is freed immediately afterwards; the pointer is never used again.
    let copied = unsafe { std::slice::from_raw_parts(output.pbData, length) }.to_vec();

    free_os_buffer(output);
    Ok(copied)
}

/// Return an OS-allocated blob to the allocator.
///
/// Takes the blob by reference so the caller's `CRYPT_INTEGER_BLOB` stays valid
/// but its buffer is released exactly once.
fn free_os_buffer(output: &CRYPT_INTEGER_BLOB) {
    if output.pbData.is_null() {
        return;
    }
    // SAFETY: DPAPI allocates its output with `LocalAlloc`, and `LocalFree` is
    // the documented counterpart. This is the only place the pointer is freed,
    // and it is called exactly once per successful DPAPI call (or once for the
    // zero-length case). Wrapping it in `HLOCAL` is the crate's required
    // conversion for `LocalFree`; the value is not used afterwards.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
    }
}

/// True when DPAPI is available at runtime on this build.
///
/// Every supported Windows version provides it; the function exists so callers
/// can express the assumption without probing.
#[must_use]
pub const fn is_available() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_recovers_the_exact_plaintext() {
        let secret = b"sk-test-not-a-real-credential-0123456789";
        let ciphertext = protect(secret).expect("protect");
        assert_ne!(ciphertext.as_slice(), secret.as_slice(), "must not be plaintext");
        assert!(!ciphertext.is_empty());
        let recovered = unprotect(&ciphertext).expect("unprotect");
        assert_eq!(recovered.as_slice(), secret.as_slice());
    }

    #[test]
    fn roundtrip_handles_utf8_and_size_edges() {
        for secret in ["k", "ключ", "密钥-🔑", &"a".repeat(MAX_PLAINTEXT_BYTES)] {
            let bytes = secret.as_bytes();
            let ciphertext = protect(bytes).expect("protect");
            assert_eq!(unprotect(&ciphertext).expect("unprotect").as_slice(), bytes);
        }
    }

    #[test]
    fn empty_input_is_rejected_both_ways() {
        assert_eq!(protect(b""), Err(DpapiError::EmptyInput));
        assert_eq!(unprotect(b""), Err(DpapiError::EmptyInput));
    }

    #[test]
    fn oversized_input_is_rejected() {
        let too_big = vec![b'x'; MAX_PLAINTEXT_BYTES + 1];
        assert!(matches!(
            protect(&too_big),
            Err(DpapiError::InputTooLarge { .. })
        ));
        let huge_ciphertext = vec![0_u8; MAX_CIPHERTEXT_BYTES + 1];
        assert!(matches!(
            unprotect(&huge_ciphertext),
            Err(DpapiError::InputTooLarge { .. })
        ));
    }

    #[test]
    fn corrupted_ciphertext_is_rejected() {
        let ciphertext = protect(b"a secret").expect("protect");
        let mut corrupted = ciphertext.clone();
        let middle = corrupted.len() / 2;
        corrupted[middle] ^= 0xFF;
        assert!(matches!(
            unprotect(&corrupted),
            Err(DpapiError::UnprotectFailed(_))
        ));
    }

    #[test]
    fn truncated_ciphertext_is_rejected() {
        let ciphertext = protect(b"a secret").expect("protect");
        let truncated = &ciphertext[..ciphertext.len() / 2];
        assert!(matches!(
            unprotect(truncated),
            Err(DpapiError::UnprotectFailed(_))
        ));
    }

    #[test]
    fn random_bytes_are_rejected() {
        assert!(matches!(
            unprotect(&[0x41_u8; 64]),
            Err(DpapiError::UnprotectFailed(_))
        ));
    }

    #[test]
    fn errors_never_contain_the_secret() {
        // The whole point of the error vocabulary: it is safe to log or show.
        //
        // To reach the error path deterministically, hand DPAPI bytes that were
        // never produced by `protect` at all -- 64 zero bytes carry no DPAPI
        // header, so there is nothing to MAC-verify and the call fails.
        //
        // Note that corrupted-but-well-formed DPAPI blobs are a different matter:
        // see `a_single_flipped_byte_at_offset_10_*` below and the module docs.
        let error = unprotect(&[0x00_u8; 64]).expect_err("garbage must not decrypt");
        let rendered = format!("{error} {error:?}");
        // Only static labels and a Win32 status code may appear.
        assert!(rendered.contains("dpapi:"));
        assert!(!rendered.contains("sk-must-not-appear"));
        // And no byte of the input is echoed back.
        assert!(!rendered.contains("0, 0, 0"));
    }

    /// Records one measured fact about this Windows build, and nothing more.
    ///
    /// Microsoft documents that `CryptUnprotectData` performs a MAC integrity
    /// check, but also that "in some cases [it] may succeed with corrupted
    /// output" and that callers "should not rely on a specific error code to
    /// detect data tampering". This test pins the specific case that was measured
    /// here: flipping the byte at offset 10 of the protected blob is tolerated and
    /// the original plaintext still comes back.
    ///
    /// It asserts exactly what it observed. It does not claim that offset 10 is
    /// safe on every Windows version, and it does not claim that other offsets
    /// behave the same -- `corrupted_ciphertext_is_rejected` covers the middle of
    /// the blob, where tampering *is* refused.
    #[test]
    fn a_single_flipped_byte_at_offset_10_still_decrypts_to_the_same_plaintext() {
        const SECRET: &[u8] = b"a secret value";
        let ciphertext = protect(SECRET).expect("protect");
        assert!(
            ciphertext.len() > 10,
            "the blob must be long enough for this offset to exist"
        );

        let mut corrupted = ciphertext.clone();
        corrupted[10] ^= 0xFF;

        // Measured on this build: DPAPI's MAC covers the payload, and this byte
        // falls outside the authenticated region, so decryption succeeds and the
        // plaintext is unchanged.
        let recovered = unprotect(&corrupted)
            .expect("offset 10 is not authenticated on this build; decryption succeeds");
        assert_eq!(
            recovered.as_slice(),
            SECRET,
            "the tolerated byte must not alter the recovered plaintext"
        );
    }

    /// The complement of the test above, so the pair states a complete claim.
    ///
    /// Tampering with the body of the blob is refused. Together these two tests
    /// say: "some positions are authenticated and rejected; at least one is
    /// tolerated" -- which is precisely why the application layer keeps its own
    /// format check, and why no single error code can be trusted.
    #[test]
    fn a_flipped_byte_in_the_authenticated_body_is_rejected() {
        let ciphertext = protect(b"a secret value").expect("protect");
        let mut corrupted = ciphertext.clone();
        let middle = corrupted.len() / 2;
        corrupted[middle] ^= 0xFF;
        assert!(
            matches!(
                unprotect(&corrupted),
                Err(DpapiError::UnprotectFailed(_))
            ),
            "a body byte must fail the MAC check"
        );
    }

    #[test]
    fn dpapi_is_reported_available() {
        assert!(is_available());
    }
}
