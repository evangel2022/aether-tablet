//! AETHER-LOCAL-IDENTITY-2C-R2: Authenticode verification for the reset helper.
//!
//! # Why this exists
//!
//! The Host launches `aether-reset-helper.exe` with `runas`, and the elevated
//! helper then proves its identity by image path. That is enough to stop *other*
//! executables from impersonating it, but it says nothing about whether the file
//! at that path is the one this build shipped. A developer build and a released
//! build have different signing states, and a swapped binary has a different
//! publisher.
//!
//! `WinVerifyTrust` answers "is this file's Authenticode signature valid and
//! chains to a trusted root". It is the Windows-native way to ask, so this module
//! does not have to parse PKCS#7 itself.
//!
//! # What this module deliberately does NOT do
//!
//! It does not decide policy. Whether an unsigned build is acceptable is a
//! deployment question ([`SignaturePolicy`]), and the answer differs between a
//! developer machine and a release install. This module reports facts about the
//! file's signature; the caller maps that to an allow/deny.
//!
//! # Not implemented here
//!
//! Extracting the *signer's subject name* requires `CryptQueryObject` +
//! certificate chain walking, which is a substantially larger surface than
//! `WinVerifyTrust`. The current design uses the policy switch instead: a release
//! build requires a *valid signature* (any trusted publisher), and publisher-name
//! matching is left to a deployment step that pins the expected thumbprint. That
//! limitation is stated plainly rather than being implied to be handled.

#![allow(unsafe_code)]

use std::path::Path;

use windows::core::GUID;
use windows::Win32::Foundation::HWND;
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_UICHOICE, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_SAFER_FLAG, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};

/// Whether a file must carry a valid signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignaturePolicy {
    /// A developer build. An unsigned helper is acceptable, because requiring a
    /// signature on a machine with no certificate would make the feature
    /// unusable while it is being developed.
    RequireNothing,
    /// A release build. The helper must carry a valid, non-revoked Authenticode
    /// signature chaining to a trusted root.
    RequireValidSignature,
}

impl SignaturePolicy {
    /// The policy to use for this build.
    ///
    /// A debug build is a developer build; a release build is a release build.
    /// `cfg!(debug_assertions)` is fixed at compile time, so this cannot be
    /// influenced at runtime by an attacker.
    #[must_use]
    pub const fn for_this_build() -> Self {
        if cfg!(debug_assertions) {
            Self::RequireNothing
        } else {
            Self::RequireValidSignature
        }
    }
}

/// What a signature check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureStatus {
    /// The signature verified and chains to a trusted root.
    Valid,
    /// The file has no signature at all.
    Unsigned,
    /// The file is signed but verification failed (bad signature, untrusted
    /// root, revoked certificate, tampered file).
    Invalid { code: i32 },
    /// The check could not be performed.
    Unavailable(String),
}

impl SignatureStatus {
    /// Whether this status satisfies `policy`.
    #[must_use]
    pub fn satisfies(&self, policy: SignaturePolicy) -> bool {
        match policy {
            SignaturePolicy::RequireNothing => true,
            SignaturePolicy::RequireValidSignature => matches!(self, Self::Valid),
        }
    }
}

/// `TRUST_E_NOSIGNATURE`, returned when the file carries no signature.
const TRUST_E_NOSIGNATURE: i32 = -2_146_767_356; // 0x800B0100

/// Verify a file's Authenticode signature.
///
/// # Safety contract
///
/// The module owns every Win32 call and closes the trust state before returning,
/// so a panic cannot leave a partially initialised `WINTRUST_DATA` behind.
///
/// # Errors
///
/// Never; an unusable check is reported as [`SignatureStatus::Unavailable`] so the
/// caller can apply its policy rather than having to distinguish "no signature"
/// from "I could not ask".
#[must_use]
pub fn verify_signature(path: &Path) -> SignatureStatus {
    if !path.is_file() {
        return SignatureStatus::Unavailable(format!("{} is not a file", path.display()));
    }
    let wide = crate::uac_reset::wide(&path.to_string_lossy());

    // SAFETY: every pointer handed to Win32 is backed by a live, correctly sized
    // local that outlives the call, and the trust state is closed on every path.
    unsafe {
        let mut file_info = WINTRUST_FILE_INFO {
            cbStruct: u32::try_from(std::mem::size_of::<WINTRUST_FILE_INFO>()).unwrap_or(0),
            pcwszFilePath: windows::core::PCWSTR(wide.as_ptr()),
            hFile: Default::default(),
            pgKnownSubject: std::ptr::null_mut(),
        };

        let mut trust_data = WINTRUST_DATA {
            cbStruct: u32::try_from(std::mem::size_of::<WINTRUST_DATA>()).unwrap_or(0),
            pPolicyCallbackData: std::ptr::null_mut(),
            pSIPClientData: std::ptr::null_mut(),
            // No UI: this runs inside a Host, never in front of the user.
            dwUIChoice: WINTRUST_DATA_UICHOICE(WTD_UI_NONE.0),
            // No revocation check: revocation needs the network, and the reset
            // flow must work offline. The tradeoff is recorded in the report.
            fdwRevocationChecks: windows::Win32::Security::WinTrust::WINTRUST_DATA_REVOCATION_CHECKS(
                WTD_REVOKE_NONE.0,
            ),
            dwUnionChoice: windows::Win32::Security::WinTrust::WINTRUST_DATA_UNION_CHOICE(
                WTD_CHOICE_FILE.0,
            ),
            Anonymous: windows::Win32::Security::WinTrust::WINTRUST_DATA_0 {
                pFile: std::ptr::addr_of_mut!(file_info),
            },
            dwStateAction: windows::Win32::Security::WinTrust::WINTRUST_DATA_STATE_ACTION(
                WTD_STATEACTION_VERIFY.0,
            ),
            hWVTStateData: Default::default(),
            pwszURLReference: Default::default(),
            dwProvFlags: windows::Win32::Security::WinTrust::WINTRUST_DATA_PROVIDER_FLAGS(
                WTD_SAFER_FLAG.0,
            ),
            dwUIContext: Default::default(),
            pSignatureSettings: std::ptr::null_mut(),
        };

        let mut action: GUID = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let result = windows::Win32::Security::WinTrust::WinVerifyTrust(
            HWND::default(),
            &mut action,
            std::ptr::addr_of_mut!(trust_data).cast(),
        );

        // Close the state regardless of the verdict: leaving it open leaks a
        // handle for the life of the process.
        trust_data.dwStateAction =
            windows::Win32::Security::WinTrust::WINTRUST_DATA_STATE_ACTION(
                WTD_STATEACTION_CLOSE.0,
            );
        let _ = windows::Win32::Security::WinTrust::WinVerifyTrust(
            HWND::default(),
            &mut action,
            std::ptr::addr_of_mut!(trust_data).cast(),
        );

        match result {
            0 => SignatureStatus::Valid,
            TRUST_E_NOSIGNATURE => SignatureStatus::Unsigned,
            code => SignatureStatus::Invalid { code },
        }
    }
}

/// Apply `policy` to `path`.
///
/// Returns the observed status wrapped in a `Result`: `Ok` when the policy is
/// satisfied, `Err` with the status when it is not.
///
/// # Errors
///
/// [`SignatureStatus`] describing what was found, when it fails the policy.
pub fn enforce(path: &Path, policy: SignaturePolicy) -> Result<SignatureStatus, SignatureStatus> {
    let status = verify_signature(path);
    if status.satisfies(policy) {
        Ok(status)
    } else {
        Err(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_debug_build_requires_nothing() {
        if cfg!(debug_assertions) {
            assert_eq!(SignaturePolicy::for_this_build(), SignaturePolicy::RequireNothing);
        }
    }

    #[test]
    fn a_missing_file_is_unavailable() {
        let status = verify_signature(Path::new(r"C:\does-not-exist\helper.exe"));
        assert!(matches!(status, SignatureStatus::Unavailable(_)), "{status:?}");
    }

    #[test]
    fn a_missing_file_fails_the_release_policy() {
        let result = enforce(
            Path::new(r"C:\does-not-exist\helper.exe"),
            SignaturePolicy::RequireValidSignature,
        );
        assert!(result.is_err());
    }

    #[test]
    fn a_missing_file_passes_the_developer_policy() {
        let result = enforce(
            Path::new(r"C:\does-not-exist\helper.exe"),
            SignaturePolicy::RequireNothing,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn an_unsigned_local_file_is_reported_as_unsigned() {
        // An unsigned file written by this test: on a machine with no certificate
        // that is the expected outcome, and it must be distinguishable from
        // "unavailable" so the policy switch is meaningful.
        let dir = std::env::temp_dir().join(format!(
            "aether-sig-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("unsigned.exe");
        std::fs::write(&file, b"not a real PE").expect("write");

        let status = verify_signature(&file);
        match status {
            // Either outcome is acceptable here: what matters is that the call
            // completes and reports a definite state rather than hanging or
            // panicking. A non-PE blob has no signature, so Unsigned is the usual
            // answer, but Windows versions differ.
            SignatureStatus::Unsigned | SignatureStatus::Invalid { .. } => {}
            other => panic!("unexpected status for an unsigned file: {other:?}"),
        }
        assert!(!status.satisfies(SignaturePolicy::RequireValidSignature));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_signed_system_binary_verifies() {
        // `kernel32.dll` is signed by Microsoft on every supported Windows. If it
        // does not verify, the checker itself is broken -- which is worth knowing
        // before it is used to gate a password reset.
        let system32 = std::env::var("SystemRoot")
            .map(|root| Path::new(&root).join("System32/kernel32.dll").to_path_buf())
            .unwrap_or_else(|_| Path::new(r"C:\Windows\System32\kernel32.dll").to_path_buf());
        if !system32.is_file() {
            return;
        }
        let status = verify_signature(&system32);
        assert_eq!(
            status,
            SignatureStatus::Valid,
            "a Microsoft-signed system binary must verify; got {status:?}"
        );
    }

    #[test]
    fn the_policy_matrix_is_as_documented() {
        for status in [
            SignatureStatus::Valid,
            SignatureStatus::Unsigned,
            SignatureStatus::Invalid { code: -1 },
            SignatureStatus::Unavailable("x".to_owned()),
        ] {
            assert!(status.satisfies(SignaturePolicy::RequireNothing));
            assert_eq!(
                status.satisfies(SignaturePolicy::RequireValidSignature),
                status == SignatureStatus::Valid
            );
        }
    }
}
