//! Controlled Win32 DACL boundary (P0-4C-B2-A6-P1-R1).
//!
//! This is the **only** module in the workspace permitted to call `unsafe`
//! Windows security APIs. The workspace lint is `unsafe_code = "deny"`; the
//! module-level `allow` below is enforced by
//! `scripts/check-architecture-boundaries.mjs`, which fails the build if any
//! other file in the repository relaxes `unsafe_code`.
//!
//! # Why unsafe is unavoidable
//!
//! Reading or writing a Windows DACL requires `GetNamedSecurityInfoW` /
//! `SetNamedSecurityInfoW` / `GetSecurityDescriptorDacl`, all exposed by the
//! `windows` crate as `unsafe fn`. The Rust standard library has no DACL
//! abstraction (`std::fs::set_permissions` only toggles the read-only bit), and
//! `unsafe_code = "forbid"` cannot be overridden by any `allow` — so the
//! workspace posture is `deny` and this single module opts back in.
//!
//! # Safety posture
//!
//! Every `unsafe` block carries a `SAFETY:` comment naming the invariant it
//! relies on. Pointers passed to the OS are either produced by the OS in the
//! same function or owned by a binding that outlives the call. The public
//! surface is entirely safe: callers pass a `&Path` and get [`AclError`].

#![allow(unsafe_code)]

use std::path::Path;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL};
use windows::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    AddAccessAllowedAceEx, CreateWellKnownSid, GetAce, GetAclInformation,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation, IsValidSid,
    IsWellKnownSid, TokenUser, ACL, ACL_REVISION, ACL_SIZE_INFORMATION, AclSizeInformation,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    TOKEN_QUERY, TOKEN_USER, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, FILE_ALL_ACCESS};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `ACCESS_ALLOWED_ACE_TYPE` from winnt.h.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x00;
/// `DRIVE_FIXED` from winbase.h.
const DRIVE_FIXED: u32 = 3;
/// `FILE_ATTRIBUTE_REPARSE_POINT` from winnt.h.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Errors from the data-directory ACL guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AclError {
    /// The current user SID could not be determined.
    CurrentUserSidUnavailable(String),
    /// The directory's security descriptor could not be read.
    ReadFailed(String),
    /// The DACL could not be written.
    WriteFailed(String),
    /// The DACL was written but does not satisfy policy on read-back.
    PolicyViolation(String),
    /// The path is not a plain local directory (reparse point, network, etc.).
    UnsafePath(String),
}

impl std::fmt::Display for AclError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CurrentUserSidUnavailable(m) => write!(f, "current user SID unavailable: {m}"),
            Self::ReadFailed(m) => write!(f, "cannot read directory DACL: {m}"),
            Self::WriteFailed(m) => write!(f, "cannot set directory DACL: {m}"),
            Self::PolicyViolation(m) => write!(f, "directory DACL policy violation: {m}"),
            Self::UnsafePath(m) => write!(f, "unsafe data directory path: {m}"),
        }
    }
}

impl std::error::Error for AclError {}

/// Summary of the principals granted access by a verified DACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDacl {
    /// Whether the DACL is protected from inheritance.
    pub is_protected: bool,
    /// Number of ACEs present in the DACL.
    pub ace_count: u32,
    /// The current user holds Full Control.
    pub current_user_full_control: bool,
    /// LOCAL SYSTEM holds Full Control.
    pub system_full_control: bool,
    /// Builtin Administrators holds Full Control.
    pub administrators_full_control: bool,
    /// Any principal outside the approved set holds access, or any ACE is a
    /// deny/partial ACE the policy does not approve.
    pub other_principal_granted: bool,
}

/// Convert a Rust path into a NUL-terminated UTF-16 buffer.
fn wide(path: &Path) -> Result<Vec<u16>, AclError> {
    use std::os::windows::ffi::OsStrExt;
    let mut buf: Vec<u16> = path.as_os_str().encode_wide().collect();
    if buf.contains(&0) {
        return Err(AclError::UnsafePath("path contains an interior NUL".into()));
    }
    buf.push(0);
    Ok(buf)
}

/// Reject anything that is not a plain directory on a fixed local volume.
fn ensure_plain_local_directory(path: &Path) -> Result<(), AclError> {
    use std::os::windows::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| AclError::UnsafePath(format!("{}: {e}", path.display())))?;
    if !meta.is_dir() {
        return Err(AclError::UnsafePath(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(AclError::UnsafePath(format!(
            "{} is a reparse point or symbolic link",
            path.display()
        )));
    }
    // Resolve the volume root and require a fixed local drive: local ACL
    // semantics are not guaranteed on network or removable volumes.
    let mut root = path.to_path_buf();
    while let Some(parent) = root.parent() {
        if parent.as_os_str().is_empty() {
            break;
        }
        root = parent.to_path_buf();
    }
    let drive = root.to_string_lossy().into_owned();
    if drive.len() >= 2 && drive.as_bytes()[1] == b':' {
        let w = wide(&root)?;
        // SAFETY: `w` is a NUL-terminated UTF-16 string that outlives the call.
        let kind = unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) };
        if kind != DRIVE_FIXED {
            return Err(AclError::UnsafePath(format!(
                "{drive} is not a fixed local volume (drive type {kind})"
            )));
        }
    }
    Ok(())
}

/// Copy a SID into an owned buffer so it outlives its source descriptor.
fn copy_sid(sid: PSID) -> Result<Vec<u8>, AclError> {
    if sid.is_invalid() {
        return Err(AclError::ReadFailed("null SID".into()));
    }
    // SAFETY: callers pass a SID produced by the OS (inside a token buffer or a
    // security descriptor) that is still alive here. `IsValidSid` only reads the
    // revision and sub-authority count, and the SID layout is
    // header(8) + 4 * SubAuthorityCount.
    unsafe {
        if !IsValidSid(sid).as_bool() {
            return Err(AclError::ReadFailed("invalid SID".into()));
        }
        let bytes = sid.0.cast::<u8>();
        let count = *bytes.add(1);
        let len = 8 + (count as usize) * 4;
        Ok(std::slice::from_raw_parts(bytes, len).to_vec())
    }
}

/// Fetch the current process user SID as an owned buffer.
pub fn current_user_sid() -> Result<Vec<u8>, AclError> {
    let mut token = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that must NOT be closed.
    // OpenProcessToken writes a real handle into `token`, closed below.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| AclError::CurrentUserSidUnavailable(format!("OpenProcessToken: {e}")))?;
    }

    let mut needed = 0u32;
    // SAFETY: a null buffer with length 0 is the documented size query.
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
    }
    if needed == 0 {
        // SAFETY: `token` came from OpenProcessToken; closed exactly once here.
        unsafe { let _ = windows::Win32::Foundation::CloseHandle(token); }
        return Err(AclError::CurrentUserSidUnavailable(
            "empty token information size".into(),
        ));
    }

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is exactly `needed` bytes, the size the API just reported.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    };
    // SAFETY: `token` came from OpenProcessToken; closed exactly once here.
    unsafe { let _ = windows::Win32::Foundation::CloseHandle(token); }
    ok.map_err(|e| AclError::CurrentUserSidUnavailable(format!("GetTokenInformation: {e}")))?;

    // SAFETY: the buffer holds a TOKEN_USER whose `User.Sid` points inside
    // `buf`, which is still alive; `copy_sid` copies the bytes out.
    let sid = unsafe {
        let token_user = buf.as_ptr().cast::<TOKEN_USER>();
        copy_sid((*token_user).User.Sid)?
    };
    Ok(sid)
}

/// Read the DACL at `path` and report which principals hold access.
fn read_dacl(path_w: &[u16], user_sid: &[u8]) -> Result<VerifiedDacl, AclError> {
    let mut pdacl: *mut ACL = std::ptr::null_mut();
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `path_w` is NUL-terminated and outlives the call. `pdacl`/`psd`
    // are out-params; the API allocates `psd`, released with LocalFree below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(path_w.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut pdacl),
            None,
            &mut psd,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(AclError::ReadFailed(format!(
            "GetNamedSecurityInfoW failed with status {}",
            status.0
        )));
    }

    let result = read_dacl_inner(psd, user_sid);

    // SAFETY: `psd` was allocated by GetNamedSecurityInfoW and is released
    // exactly once here, after all reads are complete.
    unsafe { let _ = LocalFree(Some(HLOCAL(psd.0))); }
    result
}

/// Extract policy-relevant facts from a valid security descriptor.
fn read_dacl_inner(psd: PSECURITY_DESCRIPTOR, user_sid: &[u8]) -> Result<VerifiedDacl, AclError> {
    if psd.is_invalid() {
        return Err(AclError::ReadFailed("null security descriptor".into()));
    }

    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: `psd` is a valid security descriptor owned by the caller.
    // `lpdwrevision` must be a writable pointer: the API dereferences it
    // unconditionally and faults on null (verified empirically, 0xC0000005).
    unsafe {
        GetSecurityDescriptorControl(psd, &mut control, &mut revision)
            .map_err(|e| AclError::ReadFailed(format!("GetSecurityDescriptorControl: {e}")))?;
    }
    let is_protected = control & SE_DACL_PROTECTED.0 != 0;

    let mut present = windows::core::BOOL(0);
    let mut defaulted = windows::core::BOOL(0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `psd` is valid; the three out-params are written by the API.
    unsafe {
        GetSecurityDescriptorDacl(psd, &mut present, &mut dacl, &mut defaulted)
            .map_err(|e| AclError::ReadFailed(format!("GetSecurityDescriptorDacl: {e}")))?;
    }
    if !present.as_bool() || dacl.is_null() {
        // A null DACL grants Everyone full access.
        return Ok(VerifiedDacl {
            is_protected,
            ace_count: 0,
            current_user_full_control: false,
            system_full_control: false,
            administrators_full_control: false,
            other_principal_granted: true,
        });
    }

    // SAFETY: `ACL_SIZE_INFORMATION` is a plain C struct of integers, so an
    // all-zero bit pattern is a valid initial value.
    let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `dacl` is non-null and valid; `info` is the correctly sized
    // out-struct for `AclSizeInformation`.
    unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
        .map_err(|e| AclError::ReadFailed(format!("GetAclInformation: {e}")))?;
    }

    let mut user_fc = false;
    let mut system_fc = false;
    let mut admin_fc = false;
    let mut other = false;

    for index in 0..info.AceCount {
        let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `index < AceCount` as reported for this DACL.
        if unsafe { GetAce(dacl, index, &mut ace) }.is_err() || ace.is_null() {
            other = true;
            continue;
        }
        // SAFETY: an ACE begins with an ACE_HEADER; only its first byte (the
        // ACE type) is read here.
        let ace_type = unsafe { *ace.cast::<u8>() };
        if ace_type != ACCESS_ALLOWED_ACE_TYPE {
            // Deny ACEs are not silently stripped; they are surfaced as
            // unapproved so the operator sees them.
            other = true;
            continue;
        }
        // SAFETY: ACCESS_ALLOWED_ACE is { ACE_HEADER(4), ACCESS_MASK(4),
        // DWORD SidStart }, so the mask is at offset 4 and the SID at offset 8.
        // The ACE was validated by GetAce.
        unsafe {
            let mask = *ace.cast::<u8>().add(4).cast::<u32>();
            let sid = PSID(ace.cast::<u8>().add(8).cast());
            let full = mask & FILE_ALL_ACCESS.0 == FILE_ALL_ACCESS.0;
            if equal_sid_bytes(sid, user_sid) {
                if full {
                    user_fc = true;
                } else {
                    other = true;
                }
            } else if IsWellKnownSid(sid, WinLocalSystemSid).as_bool() {
                if full {
                    system_fc = true;
                } else {
                    other = true;
                }
            } else if IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool() {
                if full {
                    admin_fc = true;
                } else {
                    other = true;
                }
            } else {
                // Everyone, RESTRICTED, or any unapproved principal.
                other = true;
            }
        }
    }

    Ok(VerifiedDacl {
        is_protected,
        ace_count: info.AceCount,
        current_user_full_control: user_fc,
        system_full_control: system_fc,
        administrators_full_control: admin_fc,
        other_principal_granted: other,
    })
}

/// Compare a raw SID against an owned SID byte buffer.
fn equal_sid_bytes(sid: PSID, owned: &[u8]) -> bool {
    if sid.is_invalid() {
        return false;
    }
    // SAFETY: `sid` points at a SID inside an ACE validated by GetAce, and
    // `owned` came from `copy_sid` with the same layout.
    unsafe {
        if !IsValidSid(sid).as_bool() {
            return false;
        }
        let bytes = sid.0.cast::<u8>();
        let count = *bytes.add(1) as usize;
        let len = 8 + count * 4;
        if owned.len() != len {
            return false;
        }
        std::slice::from_raw_parts(bytes, len) == owned
    }
}

/// Enforce policy on a read-back DACL.
fn check_policy(dacl: &VerifiedDacl) -> Result<(), AclError> {
    if !dacl.is_protected {
        return Err(AclError::PolicyViolation(
            "DACL is not protected; inherited ACEs may grant access".into(),
        ));
    }
    if !dacl.current_user_full_control {
        return Err(AclError::PolicyViolation(
            "the current user does not hold Full Control".into(),
        ));
    }
    if !dacl.system_full_control {
        return Err(AclError::PolicyViolation(
            "LOCAL SYSTEM does not hold Full Control".into(),
        ));
    }
    if !dacl.administrators_full_control {
        return Err(AclError::PolicyViolation(
            "Builtin Administrators does not hold Full Control".into(),
        ));
    }
    if dacl.other_principal_granted {
        return Err(AclError::PolicyViolation(
            "an unapproved principal holds access".into(),
        ));
    }
    Ok(())
}

/// Validate an existing DACL against policy without modifying it.
pub fn validate_directory_dacl(path: &Path) -> Result<VerifiedDacl, AclError> {
    ensure_plain_local_directory(path)?;
    let user_sid = current_user_sid()?;
    let path_w = wide(path)?;
    let dacl = read_dacl(&path_w, &user_sid)?;
    check_policy(&dacl)?;
    Ok(dacl)
}

/// Create a well-known SID into an owned buffer (`SECURITY_MAX_SID_SIZE` = 68).
fn well_known_sid(
    kind: windows::Win32::Security::WELL_KNOWN_SID_TYPE,
) -> Result<Vec<u8>, AclError> {
    let mut buf = vec![0u8; 68];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is 68 bytes (the documented SECURITY_MAX_SID_SIZE) and
    // `len` states its capacity; the API writes at most that many bytes.
    let ok = unsafe {
        CreateWellKnownSid(
            kind,
            None,
            Some(PSID(buf.as_mut_ptr().cast())),
            &mut len,
        )
    };
    if ok.is_err() || len as usize > buf.len() {
        return Err(AclError::WriteFailed(format!(
            "CreateWellKnownSid({}) failed", kind.0
        )));
    }
    buf.truncate(len as usize);
    Ok(buf)
}

/// Set the restrictive DACL on `path`, then read it back and verify.
///
/// Policy: the current user, LOCAL SYSTEM and Builtin Administrators each get
/// Full Control (inheritable); inheritance is disabled; no other principal is
/// granted access.
pub fn harden_directory_dacl(path: &Path) -> Result<VerifiedDacl, AclError> {
    ensure_plain_local_directory(path)?;
    let user_sid = current_user_sid()?;
    let system_sid = well_known_sid(WinLocalSystemSid)?;
    let admin_sid = well_known_sid(WinBuiltinAdministratorsSid)?;
    let path_w = wide(path)?;

    // Room for three ACCESS_ALLOWED_ACE entries plus their short SIDs.
    let mut acl_buf = vec![0u8; 512];
    let acl = acl_buf.as_mut_ptr().cast::<ACL>();
    // SAFETY: `acl_buf` is a writable 512-byte buffer and `InitializeAcl`
    // records that size in the ACL header.
    unsafe {
        windows::Win32::Security::InitializeAcl(acl, acl_buf.len() as u32, ACL_REVISION)
            .map_err(|e| AclError::WriteFailed(format!("InitializeAcl: {e}")))?;
    }

    let inherit = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
    for (label, sid) in [
        ("current user", &user_sid),
        ("LOCAL SYSTEM", &system_sid),
        ("Administrators", &admin_sid),
    ] {
        // SAFETY: `acl` has room for one more short ACE (512 bytes for three);
        // `sid` outlives the call through the loop binding. PSID is passed as a
        // mutable pointer because the Win32 signature declares it so even
        // though the API only reads the SID.
        let ok = unsafe {
            AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                inherit,
                FILE_ALL_ACCESS.0,
                PSID(sid.as_ptr().cast_mut().cast()),
            )
        };
        ok.map_err(|e| AclError::WriteFailed(format!("AddAccessAllowedAceEx({label}): {e}")))?;
    }

    // SAFETY: `path_w` is NUL-terminated and outlives the call; `acl` is a valid
    // ACL that lives until the call returns. PROTECTED_DACL disables inheritance.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(path_w.as_ptr().cast_mut()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(AclError::WriteFailed(format!(
            "SetNamedSecurityInfoW failed with status {}",
            status.0
        )));
    }

    // Never trust the write alone: re-read and enforce policy on the actual DACL.
    let _ = &acl_buf;
    validate_directory_dacl(path)
}

/// Ensure `path` exists and carries the policy DACL.
pub fn ensure_secure_directory(path: &Path) -> Result<VerifiedDacl, AclError> {
    if path.exists() {
        ensure_plain_local_directory(path)?;
        if let Ok(dacl) = validate_directory_dacl(path) {
            return Ok(dacl);
        }
    } else {
        std::fs::create_dir_all(path)
            .map_err(|e| AclError::UnsafePath(format!("cannot create {}: {e}", path.display())))?;
    }
    harden_directory_dacl(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-acl-{label}-{nanos}"))
    }

    #[test]
    fn current_user_sid_is_available_and_valid() {
        let sid = current_user_sid().expect("SID must be retrievable on Windows");
        assert!(sid.len() >= 8, "SID must have at least a header");
        assert_eq!(sid[0], 1, "SID revision must be 1");
        assert!(sid[1] > 0, "a user SID has at least one sub-authority");
    }

    #[test]
    fn harden_then_validate_succeeds() {
        let dir = tmp_dir("harden");
        std::fs::create_dir_all(&dir).expect("create");
        let dacl = harden_directory_dacl(&dir).expect("harden must succeed");
        assert!(dacl.is_protected, "DACL must be protected");
        assert!(dacl.current_user_full_control, "user needs Full Control");
        assert!(dacl.system_full_control, "SYSTEM needs Full Control");
        assert!(
            dacl.administrators_full_control,
            "Administrators need Full Control"
        );
        assert!(!dacl.other_principal_granted, "no other principal may hold access");
        let again = validate_directory_dacl(&dir).expect("re-validate");
        assert_eq!(dacl, again, "read-back must be stable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_directory_dacl_fails_policy() {
        let dir = tmp_dir("default");
        std::fs::create_dir_all(&dir).expect("create");
        assert!(
            validate_directory_dacl(&dir).is_err(),
            "a freshly created directory inherits ACEs and must not pass policy"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_secure_directory_is_idempotent() {
        let dir = tmp_dir("idem");
        let first = ensure_secure_directory(&dir).expect("first");
        let second = ensure_secure_directory(&dir).expect("second");
        assert_eq!(first, second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_directory_path_is_rejected() {
        let file = tmp_dir("file");
        std::fs::write(&file, b"x").expect("write");
        let err = ensure_secure_directory(&file).unwrap_err();
        assert!(matches!(err, AclError::UnsafePath(_)), "got {err:?}");
        let _ = std::fs::remove_file(&file);
    }
}
