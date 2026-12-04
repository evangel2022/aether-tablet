//! P1-7B-3: open a delivered artifact with the program Windows associates it with.
//!
//! # Why the shell is handed bytes rather than a path
//!
//! The Host owns the artifact store. It exposes `GET
//! /api/v1/artifacts/{id}/download`, which the renderer already calls to download a
//! file, and that route resolves the id to a stored blob on the server side and
//! checks the artifact belongs to the conversation being viewed. The renderer is
//! therefore the only component that can obtain the bytes, and it does so with the
//! Host's own authentication.
//!
//! What that leaves for this module is deliberately small: take bytes plus a
//! claimed filename, write them somewhere only this app writes, and hand that one
//! path to the shell. Nothing here resolves an artifact id, reads the store, or
//! accepts a path from the caller. A renderer that has been compromised can at
//! worst write a file into the app's own temporary directory and open it -- which
//! is what the feature is for.
//!
//! # The filename is not trusted
//!
//! The renderer sends a display name. It is used only after [`sanitize_filename`]
//! has reduced it to a bare file name with no separators, no drive letter, no
//! reserved device name, and no leading dot. The directory the file is written to
//! is chosen here, and the final path is checked to be inside it before the shell
//! is called -- so a name like `..\..\Windows\System32\x.exe` becomes an ordinary
//! file inside the staging directory.
//!
//! # Windows only
//!
//! Opening a file with its associated program is a shell operation with no
//! portable equivalent. On other targets the command reports that plainly rather
//! than pretending to open something.

use std::path::{Path, PathBuf};

/// Longest file name this module will produce, in characters.
///
/// Windows allows 255; a display name that long is almost certainly a mistake or
/// an attack, and truncating it keeps the path inside the staging directory
/// without truncating the extension away.
const MAX_NAME_CHARS: usize = 120;

/// Characters Windows forbids in a file name.
const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Device names Windows reserves regardless of extension.
const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Why an open failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// The renderer sent no bytes.
    Empty,
    /// The supplied name had nothing usable left after sanitising.
    NoFilename,
    /// The bytes could not be written.
    Write(String),
    /// No program is registered to open this kind of file.
    ///
    /// This is the failure `ShellExecuteW` cannot report: asking it to `open` a
    /// file with no association returns a value above 32, which its documentation
    /// calls success even though nothing was started. Checking the association
    /// first is what turns that silent nothing into a message.
    NoAssociation { extension: String },
    /// Windows refused to open the file, or reported that it could not.
    Shell(String),
    /// This build cannot open files.
    Unsupported,
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "the file is empty"),
            Self::NoFilename => write!(f, "the file name is not usable"),
            Self::Write(detail) => write!(f, "could not save the file: {detail}"),
            Self::NoAssociation { extension } => {
                if extension.is_empty() {
                    write!(f, "no application is associated with this file type")
                } else {
                    write!(f, "no application is associated with {extension} files")
                }
            }
            Self::Shell(detail) => write!(f, "Windows could not open the file: {detail}"),
            Self::Unsupported => write!(f, "opening files is only supported on Windows"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Reduce a display name to a bare file name that is safe to create.
///
/// Returns `None` when nothing usable remains. The rules, in order:
///
/// 1. take the last path component, so separators cannot contribute;
/// 2. strip characters Windows forbids;
/// 3. reject a leading dot, so the result is never a hidden or `..`-like name;
/// 4. reject a reserved device name (with or without an extension);
/// 5. trim trailing dots and spaces, which Windows silently discards;
/// 6. cap the length while keeping the extension.
#[must_use]
pub fn sanitize_filename(claimed: &str) -> Option<String> {
    // 1. Last component under either separator. `Path::file_name` does this on
    //    Windows, but the input comes from a webview and may carry forward
    //    slashes on a platform where `Path` would not split them.
    let last = claimed.rsplit(['/', '\\']).next().unwrap_or(claimed);

    // 2. Drop forbidden characters.
    let cleaned: String = last.chars().filter(|c| !FORBIDDEN_CHARS.contains(c)).collect();
    let cleaned = cleaned.trim();

    // 3. No leading dot: `.` and `..` are directory references, and a hidden
    //    name is not something a user asked to open.
    if cleaned.is_empty() || cleaned.starts_with('.') {
        return None;
    }

    // 4. Reserved device names apply to the stem, not the whole name.
    let stem = cleaned.split('.').next().unwrap_or(cleaned);
    let stem_upper = stem.trim_end().to_ascii_uppercase();
    if RESERVED_NAMES.contains(&stem_upper.as_str()) {
        return None;
    }

    // 5. Windows trims these, which would change the name we later verify.
    let cleaned = cleaned.trim_end_matches(['.', ' ']);
    if cleaned.is_empty() {
        return None;
    }

    // 6. Cap the length, keeping the extension so the association still works.
    let capped = if cleaned.chars().count() <= MAX_NAME_CHARS {
        cleaned.to_string()
    } else {
        let (stem, ext) = match cleaned.rfind('.') {
            Some(idx) if idx + 1 < cleaned.len() => (&cleaned[..idx], &cleaned[idx..]),
            _ => (cleaned, ""),
        };
        let keep = MAX_NAME_CHARS.saturating_sub(ext.chars().count());
        let truncated: String = stem.chars().take(keep).collect();
        format!("{truncated}{ext}")
    };

    if capped.is_empty() {
        None
    } else {
        Some(capped)
    }
}

/// Where opened artifacts are staged.
///
/// A single directory under the app's own data directory, so every file this
/// feature writes is somewhere the user's data already lives and an uninstall that
/// preserves user data leaves these alone.
#[must_use]
pub fn staging_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("opened")
}

/// Write `bytes` under `dir` as `claimed_name`, then open it with the shell.
///
/// The path handed to the shell is built from `dir` and the sanitised name only,
/// and is re-checked to be a direct child of `dir` before the call.
pub fn write_and_open(
    dir: &Path,
    claimed_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, OpenError> {
    if bytes.is_empty() {
        return Err(OpenError::Empty);
    }
    let name = sanitize_filename(claimed_name).ok_or(OpenError::NoFilename)?;

    std::fs::create_dir_all(dir).map_err(|error| OpenError::Write(error.to_string()))?;

    let path = dir.join(&name);
    // The sanitiser already removed separators, but the check is what actually
    // guarantees containment rather than trusting that reasoning.
    if path.parent() != Some(dir) {
        return Err(OpenError::NoFilename);
    }

    std::fs::write(&path, bytes).map_err(|error| OpenError::Write(error.to_string()))?;

    shell_open(&path)?;
    Ok(path)
}

/// Lower-case extension of a path including the dot, or the empty string.
///
/// Used only for reporting and for the association query; an absent extension is
/// not itself an error, because Windows can associate extensionless files too.
fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default()
}

#[cfg(windows)]
fn shell_open(path: &Path) -> Result<(), OpenError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    let wide = |text: &OsStr| -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    };

    let extension = extension_of(path);

    // Step 1: is there a program registered for this extension at all?
    //
    // This must come first. `ShellExecuteW(..., "open", ...)` on an unassociated
    // file returns 42 -- above the documented `> 32` success threshold -- and
    // still starts nothing, so the return check alone cannot tell "opened" from
    // "quietly did nothing". The association query is what distinguishes them.
    let program = associated_program(&extension)?;
    crate::report(
        "desktop",
        &format!("open_artifact: {extension} association resolved to {program}"),
    );

    let file = wide(path.as_os_str());
    // `open` is the canonical verb for "do whatever double-clicking does".
    let verb: Vec<u16> = OsStr::new("open")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }

    // Step 2: ask the shell to launch it. A return value of 32 or less is an
    // error code, not a handle; the documented threshold is `> 32` for the call
    // itself succeeding.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    let code = result & 0xFFFF_FFFF;
    if code > 32 {
        crate::report(
            "desktop",
            &format!("open_artifact: ShellExecuteW returned {code}"),
        );
        Ok(())
    } else {
        let detail = describe_shell_error(code);
        crate::report(
            "desktop!",
            &format!("open_artifact: ShellExecuteW failed: {code} ({detail})"),
        );
        Err(OpenError::Shell(format!("ShellExecuteW returned {code} ({detail})")))
    }
}

/// Look up the executable Windows would use to open `extension`, or report that
/// there is none.
///
/// # Why `ASSOCF_VERIFY`
///
/// Without verification the query happily returns a ProgID that resolves to
/// nothing -- the stub associations Windows ships for some extensions. `VERIFY`
/// makes the shell resolve the association all the way to an executable and fail
/// when it cannot, which is exactly the question being asked.
///
/// # Why the fallback names are rejected
///
/// When no real association exists, Windows will still offer the "Open with"
/// picker, and the executable behind it is a stub (`OpenWith.exe`,
/// `rundll32.exe` running the Open With entry point, `dllhost.exe`). Starting one
/// of those is not opening the user's file -- it is opening a dialog that asks
/// them to decide, and reporting that as success is what produced the silent
/// nothing this check exists to prevent.
#[cfg(windows)]
fn associated_program(extension: &str) -> Result<String, OpenError> {
    /// Stubs the shell falls back to when nothing real is registered.
    const FALLBACK_EXECUTABLES: &[&str] = &[
        "openwith.exe",
        "rundll32.exe",
        "dllhost.exe",
        "shell32.dll",
        "unknown",
    ];

    #[link(name = "shlwapi")]
    extern "system" {
        fn AssocQueryStringW(
            flags: u32,
            string_type: u32,
            association: *const u16,
            extra: *const u16,
            out: *mut u16,
            out_length: *mut u32,
        ) -> i32;
    }

    // ASSOCF_VERIFY: resolve to an executable, failing when none exists.
    // ASSOCF_NOTRUNCATE: the first call is a length probe, not a truncated read.
    const ASSOCF_VERIFY: u32 = 0x0000_0040;
    const ASSOCF_NOTRUNCATE: u32 = 0x0000_0020;
    // ASSOCSTR_EXECUTABLE: the command to run.
    const ASSOCSTR_EXECUTABLE: u32 = 2;

    if extension.is_empty() {
        return Err(OpenError::NoAssociation {
            extension: String::new(),
        });
    }

    let assoc: Vec<u16> = extension
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();

    let mut length: u32 = 0;
    // First call: ask for the required length.
    let probe = unsafe {
        AssocQueryStringW(
            ASSOCF_VERIFY | ASSOCF_NOTRUNCATE,
            ASSOCSTR_EXECUTABLE,
            assoc.as_ptr(),
            verb.as_ptr(),
            std::ptr::null_mut(),
            &mut length,
        )
    };
    // S_FALSE (1) means "buffer too small, here is the length"; S_OK (0) means the
    // length was filled in. Anything else is a refusal.
    if probe != 0 && probe != 1 {
        return Err(OpenError::NoAssociation {
            extension: extension.to_owned(),
        });
    }
    if length == 0 {
        return Err(OpenError::NoAssociation {
            extension: extension.to_owned(),
        });
    }

    let mut buffer = vec![0_u16; length as usize];
    let read = unsafe {
        AssocQueryStringW(
            ASSOCF_VERIFY,
            ASSOCSTR_EXECUTABLE,
            assoc.as_ptr(),
            verb.as_ptr(),
            buffer.as_mut_ptr(),
            &mut length,
        )
    };
    if read != 0 {
        return Err(OpenError::NoAssociation {
            extension: extension.to_owned(),
        });
    }

    // A length that grew between the probe and the read leaves the buffer
    // unterminated; take the shorter of the two.
    let used = buffer.len().min(length as usize);
    let end = buffer[..used].iter().position(|c| *c == 0).unwrap_or(used);

    let raw = String::from_utf16(&buffer[..end]).map_err(|_| OpenError::NoAssociation {
        extension: extension.to_owned(),
    })?;
    let executable = raw.trim();
    if executable.is_empty() {
        return Err(OpenError::NoAssociation {
            extension: extension.to_owned(),
        });
    }

    // The association may be a bare path or a command line that appends the
    // placeholder (`"C:\Program Files\X\code.exe" "%1"`). Splitting on whitespace
    // is wrong either way, because an unquoted path routinely contains spaces --
    // `C:\Program Files\WindowsApps\...\Notepad.exe` would reduce to
    // `C:\Program`. So: an opening quote delimits the path; otherwise the whole
    // string is the path, since `ASSOCSTR_EXECUTABLE` returns a path rather than a
    // command line when no placeholder is involved.
    let program = match executable.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest).trim(),
        None => executable,
    };
    let program = Path::new(program);
    let file_name = program
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_ascii_lowercase())
        .unwrap_or_default();

    if FALLBACK_EXECUTABLES.contains(&file_name.as_str()) {
        crate::report(
            "desktop!",
            &format!("open_artifact: {extension} resolves only to a fallback ({file_name})"),
        );
        return Err(OpenError::NoAssociation {
            extension: extension.to_owned(),
        });
    }

    Ok(file_name)
}

/// Human-readable meaning of a `ShellExecuteW` error code.
#[cfg(windows)]
fn describe_shell_error(code: isize) -> &'static str {
    match code {
        0 => "out of memory or resources",
        2 => "file not found",
        3 => "path not found",
        5 => "access denied",
        26 => "sharing violation",
        27 => "association incomplete",
        28 => "DDE timeout",
        29 => "DDE failed",
        30 => "DDE busy",
        31 => "no association for this file type",
        32 => "DLL not found",
        _ => "unknown shell error",
    }
}

#[cfg(not(windows))]
fn shell_open(_path: &Path) -> Result<(), OpenError> {
    Err(OpenError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aether-open-{label}-{}-{}",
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
    fn an_ordinary_name_is_kept() {
        assert_eq!(sanitize_filename("report.md").as_deref(), Some("report.md"));
        assert_eq!(sanitize_filename("调研笔记.md").as_deref(), Some("调研笔记.md"));
    }

    #[test]
    fn path_separators_are_stripped_to_the_last_component() {
        assert_eq!(
            sanitize_filename("../../Windows/System32/evil.exe").as_deref(),
            Some("evil.exe")
        );
        assert_eq!(sanitize_filename(r"C:\Windows\evil.dll").as_deref(), Some("evil.dll"));
        assert_eq!(sanitize_filename("a/b/c.txt").as_deref(), Some("c.txt"));
    }

    #[test]
    fn a_pure_traversal_name_is_refused() {
        assert_eq!(sanitize_filename(".."), None);
        assert_eq!(sanitize_filename("."), None);
        assert_eq!(sanitize_filename("../"), None);
        assert_eq!(sanitize_filename("..\\.."), None);
    }

    #[test]
    fn a_leading_dot_is_refused() {
        assert_eq!(sanitize_filename(".hidden"), None);
        assert_eq!(sanitize_filename("..."), None);
    }

    #[test]
    fn forbidden_characters_are_removed() {
        assert_eq!(sanitize_filename("a<b>c:d.e").as_deref(), Some("abcd.e"));
        assert_eq!(sanitize_filename("a|b?c*d").as_deref(), Some("abcd"));
    }

    #[test]
    fn a_reserved_device_name_is_refused() {
        assert_eq!(sanitize_filename("CON"), None);
        assert_eq!(sanitize_filename("con.txt"), None);
        assert_eq!(sanitize_filename("NUL.md"), None);
        assert_eq!(sanitize_filename("COM1.txt"), None);
        // A name that merely starts with a device name is fine.
        assert_eq!(sanitize_filename("CONSOLE.md").as_deref(), Some("CONSOLE.md"));
    }

    #[test]
    fn trailing_dots_and_spaces_are_removed() {
        assert_eq!(sanitize_filename("file.txt...").as_deref(), Some("file.txt"));
        assert_eq!(sanitize_filename("file.txt   ").as_deref(), Some("file.txt"));
    }

    #[test]
    fn a_long_name_keeps_its_extension() {
        let long = format!("{}.md", "a".repeat(300));
        let out = sanitize_filename(&long).expect("some");
        assert!(out.chars().count() <= MAX_NAME_CHARS);
        assert!(out.ends_with(".md"), "extension kept: {out}");
    }

    #[test]
    fn an_empty_name_is_refused() {
        assert_eq!(sanitize_filename(""), None);
        assert_eq!(sanitize_filename("   "), None);
    }

    #[test]
    fn writing_is_contained_in_the_staging_directory() {
        // The traversal name must land inside `dir`, not beside it.
        let root = temp_dir("contain");
        let dir = root.join("opened");
        let name = "../../escaped.txt";
        // `write_and_open` calls the shell, which would launch a text editor in a
        // test run; reproduce only the containment part here.
        let safe = sanitize_filename(name).expect("sanitised");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(&safe);
        assert_eq!(path.parent(), Some(dir.as_path()));
        std::fs::write(&path, b"x").unwrap();
        assert!(path.starts_with(&dir));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_bytes_are_refused_before_any_file_is_written() {
        let root = temp_dir("empty");
        assert_eq!(
            write_and_open(&root.join("opened"), "a.txt", b""),
            Err(OpenError::Empty)
        );
        assert!(!root.join("opened").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unusable_name_writes_nothing() {
        let root = temp_dir("noname");
        assert_eq!(
            write_and_open(&root.join("opened"), "..", b"data"),
            Err(OpenError::NoFilename)
        );
        assert!(!root.join("opened").join("data").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_staging_directory_sits_under_the_data_directory() {
        let data = PathBuf::from(r"C:\Users\someone\AppData\Local\AetherOS\AetherTablet");
        let dir = staging_dir(&data);
        assert!(dir.starts_with(&data));
        assert_eq!(dir.file_name().unwrap(), "opened");
    }

    #[test]
    fn the_extension_is_lower_cased_with_its_dot() {
        assert_eq!(extension_of(Path::new(r"C:\x\a.MD")), ".md");
        assert_eq!(extension_of(Path::new("/x/a.Txt")), ".txt");
        assert_eq!(extension_of(Path::new(r"C:\x\noext")), "");
    }

    #[test]
    fn an_unassociated_extension_is_reported_as_such() {
        // `Display` must name the extension so the message tells the user which
        // file type has no program, rather than a generic failure.
        let error = OpenError::NoAssociation {
            extension: ".zzq-no-such-association".to_owned(),
        };
        let text = error.to_string();
        assert!(text.contains(".zzq-no-such-association"), "{text}");
        assert!(text.contains("no application"), "{text}");
    }

    #[test]
    fn an_extensionless_file_reports_a_generic_no_association() {
        let error = OpenError::NoAssociation {
            extension: String::new(),
        };
        let text = error.to_string();
        assert!(text.contains("no application"), "{text}");
        assert!(!text.contains("  files"), "no doubled space: {text}");
    }

    #[test]
    fn a_shell_error_names_the_code_and_its_meaning() {
        let error = OpenError::Shell("ShellExecuteW returned 31 (no association for this file type)".to_owned());
        let text = error.to_string();
        assert!(text.contains("31"), "{text}");
        assert!(text.contains("no association"), "{text}");
    }

    #[cfg(windows)]
    #[test]
    fn the_shell_error_codes_are_named() {
        assert_eq!(describe_shell_error(0), "out of memory or resources");
        assert_eq!(describe_shell_error(2), "file not found");
        assert_eq!(describe_shell_error(3), "path not found");
        assert_eq!(describe_shell_error(5), "access denied");
        assert_eq!(describe_shell_error(26), "sharing violation");
        assert_eq!(describe_shell_error(27), "association incomplete");
        assert_eq!(describe_shell_error(31), "no association for this file type");
        assert_eq!(describe_shell_error(32), "DLL not found");
        assert_eq!(describe_shell_error(9999), "unknown shell error");
    }

    /// The bug this fix exists for: `ShellExecuteW` reports success for a file
    /// with no association, and the old code believed it.
    ///
    /// A private extension no program can plausibly claim is used, so the result
    /// does not depend on what this machine has installed. The assertion is that
    /// the association query refuses -- which is precisely what makes the
    /// `ShellExecuteW` return value irrelevant in that case.
    #[cfg(windows)]
    #[test]
    fn an_extension_with_no_program_is_refused_before_the_shell_is_called() {
        match associated_program(".zzqt-no-such-extension") {
            Err(OpenError::NoAssociation { extension }) => {
                assert_eq!(extension, ".zzqt-no-such-extension");
            }
            other => panic!("expected NoAssociation, got {other:?}"),
        }
    }

    /// The complement: a real association must be found, or the feature cannot
    /// work at all. `.txt` is used because Windows always has a handler for it;
    /// if a machine somehow does not, skipping is honest, but on the machines this
    /// has run on it passes.
    #[cfg(windows)]
    #[test]
    fn a_registered_extension_resolves_to_a_program() {
        match associated_program(".txt") {
            Ok(program) => {
                assert!(!program.is_empty(), "resolved program is empty");
                assert!(
                    program.ends_with(".exe"),
                    "expected an executable, got {program}"
                );
                // The fallback stubs are never acceptable as a real association.
                for stub in ["openwith.exe", "rundll32.exe", "dllhost.exe"] {
                    assert_ne!(program, stub, "a fallback stub was accepted");
                }
            }
            Err(OpenError::NoAssociation { .. }) => {
                eprintln!(".txt has no association on this machine; skipping");
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
}
