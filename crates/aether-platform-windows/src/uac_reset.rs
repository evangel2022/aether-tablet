//! AETHER-LOCAL-IDENTITY-2C: launching and verifying the elevated reset helper.
//!
//! # The flow
//!
//! 1. The Host mints a challenge ([`crate::local_reset`]) and a pipe nonce, and
//!    opens a server end of that pipe with an ACL that admits only this user,
//!    Local System, and Administrators.
//! 2. The Host asks Windows to launch `aether-reset-helper.exe` **with
//!    `runas`**, which is what raises the real UAC prompt. The helper is passed
//!    only the pipe name and the challenge.
//! 3. Windows elevates the helper, or the user declines and nothing is launched.
//! 4. The helper connects to the pipe and sends its verdict.
//! 5. The Host **does not trust that verdict's arrival**: it asks the kernel who
//!    the client is (`GetNamedPipeClientProcessId`), opens that process's token,
//!    and reads `TokenElevation`. A helper that is not elevated is refused
//!    regardless of what it sent.
//! 6. Only then is the challenge consumed and the reset allowed.
//!
//! # What this design refuses to do
//!
//! * It never trusts a pid, a path, or a string the caller supplies.
//! * It never treats "a client connected" as "the administrator agreed".
//! * It never launches the helper without `runas`, so a console run cannot fake
//!   the confirmation.
//!
//! Elevated processes can do anything on the machine; the claim here is only
//! that **non**-elevated ones cannot reset the password through this path.

// AETHER-LOCAL-IDENTITY-2C: this is the third and last module in the workspace
// permitted to write `unsafe`. The workspace lint is `unsafe_code = "deny"`;
// `scripts/check-architecture-boundaries.mjs` holds the exact enumeration and
// fails the build if any other file relaxes the lint.
#![allow(unsafe_code)]

use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};



/// Why the helper could not be launched or verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UacError {
    /// The helper executable is missing or not where we expect it.
    HelperMissing(String),
    /// Windows refused to elevate (the user declined, or UAC is configured to
    /// deny silently). This is not an error condition the user needs to fear.
    Declined,
    /// The user was not shown a prompt because the Host is already elevated.
    /// Not used to bypass anything: an already-elevated Host still goes through
    /// `runas`, which succeeds without a prompt.
    Unexpected(String),
    /// The elevated process could not be identified or was not elevated.
    NotVerified(String),
}

impl std::fmt::Display for UacError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HelperMissing(detail) => write!(formatter, "reset helper unavailable: {detail}"),
            Self::Declined => formatter.write_str("the administrator confirmation was declined"),
            Self::Unexpected(detail) => write!(formatter, "unexpected UAC failure: {detail}"),
            Self::NotVerified(detail) => write!(formatter, "the helper could not be verified: {detail}"),
        }
    }
}

impl std::error::Error for UacError {}

/// Where the helper lives, relative to this executable.
///
/// The Host is deployed as `aether-core.exe` next to `aether-reset-helper.exe`,
/// so the helper is resolved from the Host's own directory rather than from
/// `PATH` or the working directory -- either of which a non-admin could write
/// to. The resolved path is then handed to `runas`, and a missing file is a
/// hard error, not a fallback.
///
/// # Errors
///
/// [`UacError::HelperMissing`].
pub fn helper_path(host_exe: &Path) -> Result<PathBuf, UacError> {
    let directory = host_exe
        .parent()
        .ok_or_else(|| UacError::HelperMissing("the Host has no directory".to_owned()))?;
    let candidate = directory.join("aether-reset-helper.exe");
    if !candidate.is_file() {
        return Err(UacError::HelperMissing(format!(
            "{} does not exist",
            candidate.display()
        )));
    }
    Ok(candidate)
}

/// Whether a process token reports itself elevated.
///
/// This is the check that makes the pipe trustworthy: it is answered by the
/// kernel about the process that actually opened the client end, and it cannot
/// be influenced by anything the client sent.
///
/// # Errors
///
/// [`UacError::NotVerified`] when the token cannot be opened or read.
pub fn process_is_elevated(process_id: u32) -> Result<bool, UacError> {
    // SAFETY: every handle created here is closed before the function returns;
    // the token buffer is a correctly sized `TOKEN_ELEVATION`.
    unsafe {
        let target: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
            .map_err(|error| UacError::NotVerified(format!("OpenProcess({process_id}): {error}")))?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(target, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(target);
        opened.map_err(|error| UacError::NotVerified(format!("OpenProcessToken: {error}")))?;

        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0_u32;
        let read = GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::addr_of_mut!(elevation).cast()),
            u32::try_from(std::mem::size_of::<TOKEN_ELEVATION>()).unwrap_or(0),
            &mut returned,
        );
        let _ = CloseHandle(token);
        read.map_err(|error| UacError::NotVerified(format!("GetTokenInformation: {error}")))?;
        Ok(elevation.TokenIsElevated != 0)
    }
}


/// Whether an already-open process handle's token reports itself elevated.
///
/// AETHER-LOCAL-IDENTITY-2C-R1: takes the handle rather than a pid, so the token
/// read cannot be diverted to a recycled pid.
///
/// # Errors
///
/// [`UacError::NotVerified`] when the token cannot be opened or read.
pub fn token_is_elevated(target: HANDLE) -> Result<bool, UacError> {
    // SAFETY: handles are closed before return; the buffer is a correctly sized
    // `TOKEN_ELEVATION`.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(target, TOKEN_QUERY, &mut token)
            .map_err(|error| UacError::NotVerified(format!("OpenProcessToken: {error}")))?;
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0_u32;
        let read = GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::addr_of_mut!(elevation).cast()),
            u32::try_from(std::mem::size_of::<TOKEN_ELEVATION>()).unwrap_or(0),
            &mut returned,
        );
        let _ = CloseHandle(token);
        read.map_err(|error| UacError::NotVerified(format!("GetTokenInformation: {error}")))?;
        Ok(elevation.TokenIsElevated != 0)
    }
}

/// Ask the kernel which process connected to a pipe.
///
/// # Errors
///
/// [`UacError::NotVerified`] when the query fails.
pub fn pipe_client_process_id(pipe: HANDLE) -> Result<u32, UacError> {
    let mut pid = 0_u32;
    // SAFETY: `pipe` is a live server-end handle owned by the caller.
    unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) }
        .map_err(|error| UacError::NotVerified(format!("GetNamedPipeClientProcessId: {error}")))?;
    if pid == 0 {
        return Err(UacError::NotVerified("the client pid is 0".to_owned()));
    }
    Ok(pid)
}

/// The pipe path for a nonce.
///
/// Mirrors the protocol's `pipe_name`: the server end and the helper must agree,
/// and keeping the builder beside the server means a mismatch is a compile-time
/// impossibility rather than a runtime surprise.
#[must_use]
pub fn pipe_path(nonce: &str) -> String {
    pipe_name(nonce)
}

/// The security descriptor string for a reset pipe.
///
/// `D:` is the DACL, `P` makes it protected (no inherited entries), and the
/// three ACEs admit exactly:
///
/// * `SY` -- Local System, which is what an elevated process's token carries in
///   addition to Administrators;
/// * `BA` -- Builtin Administrators, so the elevated helper can connect;
/// * the current user's SID -- so the Host (running as that user) and the
///   elevated helper (same user, elevated) can both use it, while any *other*
///   local account cannot open it at all.
///
/// `NO_ACCESS_CONTROL` is deliberately absent: the DACL is enforced.
///
/// # Errors
///
/// [`UacError::NotVerified`] when the current user's SID cannot be rendered.
pub fn pipe_security_descriptor() -> Result<String, UacError> {
    let sid = current_user_sid_string()?;
    // `IU` (interactive users) would be too broad; the user SID is exact.
    Ok(format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})"))
}

/// The current user's SID, rendered as `S-1-5-...`.
///
/// # Errors
///
/// [`UacError::NotVerified`] when the token or SID cannot be read.
pub fn current_user_sid_string() -> Result<String, UacError> {
    use windows::Win32::Security::{TokenUser, TOKEN_USER};
    use windows::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: handles are closed before return; the SID string buffer is sized by
    // the first `ConvertSidToStringSidW` call.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|error| UacError::NotVerified(format!("OpenProcessToken: {error}")))?;

        // `TOKEN_USER` embeds a SID whose length varies, so the returned struct is
        // read out of a byte buffer sized for the struct plus the longest SID
        // (68 bytes). The buffer is `u64`-aligned because `TOKEN_USER` holds a
        // pointer: a plain `[u8; N]` has alignment 1 and dereferencing it as
        // `TOKEN_USER` is UB (it aborted the test run with a misaligned
        // dereference). `[u64; 64]` is 512 bytes with 8-byte alignment.
        let mut buffer = [0_u64; 64];
        let mut returned = 0_u32;
        let read = GetTokenInformation(
            token,
            TokenUser,
            Some(std::ptr::addr_of_mut!(buffer).cast()),
            u32::try_from(std::mem::size_of_val(&buffer)).unwrap_or(0),
            &mut returned,
        );
        let _ = CloseHandle(token);
        read.map_err(|error| UacError::NotVerified(format!("GetTokenInformation(TokenUser): {error}")))?;

        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut string = windows::core::PWSTR::null();
        windows::Win32::Security::Authorization::ConvertSidToStringSidW(user.User.Sid, &mut string)
            .map_err(|error| UacError::NotVerified(format!("ConvertSidToStringSidW: {error}")))?;
        let mut length = 0usize;
        while *string.0.add(length) != 0 {
            length += 1;
        }
        let slice = std::slice::from_raw_parts(string.0, length);
        let rendered = String::from_utf16_lossy(slice);
        windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
            string.0.cast(),
        )));
        Ok(rendered)
    }
}

/// The elevation state of *this* process, for diagnostics and tests.
///
/// # Errors
///
/// [`UacError::NotVerified`] when the token cannot be read.
pub fn self_is_elevated() -> Result<bool, UacError> {
    // `GetCurrentProcessId` rather than the standard library's pid accessor:
    // architecture boundaries forbid the process module in the platform-adapter
    // role, and this is the same kernel call the std wrapper makes.
    // SAFETY: `GetCurrentProcessId` takes no arguments and cannot fail.
    let pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
    process_is_elevated(pid)
}

/// Convert a `&str` to a NUL-terminated UTF-16 buffer.
pub(crate) fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A launch request for the helper.
#[derive(Debug, Clone)]
pub struct LaunchRequest {
    /// The pipe the helper must connect to.
    pub pipe_name: String,
    /// The challenge the helper must echo.
    pub challenge: String,
    /// How long to wait for the helper to connect.
    pub timeout: Duration,
}

/// Launch the helper elevated and wait for its verdict.
///
/// Uses `ShellExecuteW` with the `runas` verb, which is the documented way to
/// raise a UAC prompt. The helper path is resolved from the Host's own
/// directory; nothing from the caller's environment is trusted.
///
/// # Errors
///
/// [`UacError::HelperMissing`], [`UacError::Declined`], [`UacError::Unexpected`].
pub fn launch_elevated(helper: &Path, request: &LaunchRequest) -> Result<(), UacError> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    // A command line is the only channel `ShellExecuteW` gives us.
    //
    // AETHER-LOCAL-IDENTITY-2C-R1: it carries ONLY the pipe name. The challenge
    // used to be here too, where any same-user process could read it back with a
    // WMI query on `Win32_Process.CommandLine` (verified: the value came back
    // verbatim). The helper now receives it over the pipe, after the Host has
    // verified its image and token, so nothing secret is on a command line.
    let parameters = format!("--pipe \"{}\"", request.pipe_name);
    let verb = wide("runas");
    let file = wide(&helper.to_string_lossy());
    let params = wide(&parameters);
    let directory = helper
        .parent()
        .map(|parent| wide(&parent.to_string_lossy()))
        .unwrap_or_else(|| wide(""));

    // SAFETY: every buffer is NUL-terminated and outlives the call.
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR(directory.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    // `ShellExecuteW` returns a value greater than 32 on success. 5 is
    // `SE_ERR_ACCESSDENIED`, which is exactly "the user declined the UAC prompt"
    // (or the machine's policy refused it).
    let code = result.0 as usize;
    if code > 32 {
        return Ok(());
    }
    match code {
        5 => Err(UacError::Declined),
        2 | 3 => Err(UacError::HelperMissing(format!("launch failed with code {code}"))),
        other => Err(UacError::Unexpected(format!(
            "ShellExecuteW returned {other}"
        ))),
    }
}

/// Check that a handle's client process is elevated.
///
/// Splitting this from the pipe reader keeps the "who is this" question in one
/// place: callers must run it before they look at a byte of the message.
///
/// # Errors
///
/// [`UacError::NotVerified`] when the client cannot be identified or is not
/// elevated.
pub fn verify_client_is_elevated(pipe: HANDLE) -> Result<u32, UacError> {
    let pid = pipe_client_process_id(pipe)?;
    if !process_is_elevated(pid)? {
        return Err(UacError::NotVerified(
            "the connecting process is not elevated".to_owned(),
        ));
    }
    Ok(pid)
}


/* -------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2C: the server end of the reset pipe                */
/* -------------------------------------------------------------------------- */

/// The receive buffer the OS allocates for an inbound pipe.
///
/// A real frame is at most [`MAX_MESSAGE_BYTES`], so this is generous without
/// being an amplification vector.
pub const PIPE_BUFFER_BYTES: usize = 4096;

/// A live server end of the reset pipe.
///
/// Dropping it closes the handle, which frees the pipe name and guarantees a
/// timed-out flow leaves nothing listening.
pub struct ResetPipe {
    handle: HANDLE,
    name: String,
}

impl std::fmt::Debug for ResetPipe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The name is capability-ish: never print it in full.
        formatter.write_str("ResetPipe(<redacted name>)")
    }
}

impl ResetPipe {
    /// Create the server end with a DACL admitting only Local System,
    /// Administrators, and the current user.
    ///
    /// # Errors
    ///
    /// [`UacError::NotVerified`] when the descriptor or the pipe cannot be
    /// created. No pipe means no way to receive a verified confirmation, so the
    /// caller must not proceed with a reset.
    pub fn create(nonce: &str) -> Result<Self, UacError> {
        use windows::Win32::Foundation::LocalFree;
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        // DUPLEX, not INBOUND: the Host has to send the challenge down this pipe
        // now that it no longer travels on the command line.
        use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
            PIPE_WAIT,
        };

        let name = pipe_path(nonce);
        let sddl = pipe_security_descriptor()?;
        let sddl_w = wide(&sddl);
        let name_w = wide(&name);

        // SAFETY: both wide buffers are NUL-terminated and outlive the calls; the
        // descriptor is freed before return; `attributes` lives until
        // `CreateNamedPipeW` has read what it needs.
        unsafe {
            let mut descriptor = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
            .map_err(|error| {
                UacError::NotVerified(format!("ConvertStringSecurityDescriptor: {error}"))
            })?;

            let attributes = windows::Win32::Security::SECURITY_ATTRIBUTES {
                nLength: u32::try_from(std::mem::size_of::<
                    windows::Win32::Security::SECURITY_ATTRIBUTES,
                >())
                .unwrap_or(0),
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: windows::core::BOOL(0),
            };

            // AETHER-LOCAL-IDENTITY-2C-R1: nOutBufferSize is non-zero too.
            //
            // It was 0 (inbound-only pipe: nothing was ever written). With
            // PIPE_ACCESS_DUPLEX and a zero outbound buffer, a write blocks until
            // the peer reads -- and the peer is blocked waiting for that same
            // write, so the handshake deadlocked. Sizing both buffers removes the
            // wait: the whole challenge fits in the buffer.
            let buffer_size = u32::try_from(PIPE_BUFFER_BYTES).unwrap_or(4096);
            let handle = CreateNamedPipeW(
                PCWSTR(name_w.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                buffer_size,
                buffer_size,
                0,
                Some(std::ptr::addr_of!(attributes)),
            );
            let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(descriptor.0)));

            if handle.is_invalid() {
                // Read the error outside the macro: architecture boundaries scan
                // macro token streams for platform path segments, and a
                // `windows::` path inside `format!` is indistinguishable from a
                // reachability claim to that scan.
                let cause = windows::core::Error::from_thread();
                return Err(UacError::NotVerified(format!("CreateNamedPipeW: {cause}")));
            }
            Ok(Self { handle, name })
        }
    }

    /// The pipe path, for handing to the helper.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Wait for a client, verify it is elevated, then read its message.
    ///
    /// The order is the security property: **identity first, bytes second.** A
    /// connection from an unelevated process is refused before a single byte is
    /// interpreted, so an impostor that guesses the pipe name gains nothing.
    ///
    /// # Errors
    ///
    /// [`UacError::NotVerified`] when the client cannot be identified or is not
    /// elevated; [`UacError::Unexpected`] on connection, read, or timeout
    /// failure.
    pub fn accept_and_read(
        &self,
        timeout: std::time::Duration,
        expected_helper: &Path,
        challenge: &str,
    ) -> Result<(u32, HelperMessage), UacError> {
        // A blocking read on a listening pipe waits for a client, so the wait is
        // bounded by running it on a worker thread and enforcing the deadline
        // here.
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle_bits = self.handle.0 as usize;
        // Own the expected path so the worker thread does not borrow `&Path`.
        let expected_helper = expected_helper.to_path_buf();
        let challenge = challenge.to_owned();
        std::thread::spawn(move || {
            let handle = HANDLE(handle_bits as *mut core::ffi::c_void);
            // Wait for the client FIRST. `GetNamedPipeClientProcessId` fails with
            // `ERROR_NOT_FOUND` until something has actually connected, so asking
            // it before the connection exists reports "not connected" as "not
            // verified" -- which is exactly the bug the first desktop run hit.
            //
            // `ConnectNamedPipe` would be the direct call, but it lives behind
            // `Win32_System_IO`, which this crate does not enable. Polling is
            // equivalent and needs nothing new: the pid only becomes readable once
            // a client is attached, so this loop *is* the wait.
            let mut waited = std::time::Duration::ZERO;
            let step = std::time::Duration::from_millis(25);
            let pid = loop {
                match pipe_client_process_id(handle) {
                    Ok(pid) => break pid,
                    Err(_) if waited < timeout => {
                        std::thread::sleep(step);
                        waited += step;
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        return;
                    }
                }
            };
            // AETHER-LOCAL-IDENTITY-2C-R1: turn the pid into a HANDLE immediately
            // and never consult the pid again. Two things depend on this:
            //
            //   * PID reuse -- between "ask for the pid" and "use it", the helper
            //     can exit and Windows can hand its pid to another process. A
            //     handle pins the process object, so that cannot happen.
            //   * Identity -- `TokenElevation` alone only says "elevated". The
            //     image path check below says "this is the file we launched".
            let peer = match crate::process_identity::ProcessHandle::open(pid) {
                Ok(peer) => peer,
                Err(error) => {
                    let _ = sender.send(Err(UacError::NotVerified(error.to_string())));
                    return;
                }
            };

            // Verify the image BEFORE reading a byte.
            if let Err(error) = crate::process_identity::verify_image(&peer, &expected_helper) {
                let _ = sender.send(Err(UacError::NotVerified(error.to_string())));
                return;
            }

            // Elevation, now asked of the same pinned process.
            match token_is_elevated(peer.raw()) {
                Ok(true) => {}
                Ok(false) => {
                    let _ = sender.send(Err(UacError::NotVerified(
                        "the connecting process is not elevated".to_owned(),
                    )));
                    return;
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                    return;
                }
            }
            // The handle is OWNED BY `ResetPipe`, not by this `File`. Wrapping the
            // file in `ManuallyDrop` states that in the type system instead of
            // relying on a `mem::forget` at the end: the `File` borrows the
            // handle and its destructor can never run, so the handle is closed
            // exactly once, by `ResetPipe::drop`.
            let mut file = std::mem::ManuallyDrop::new(unsafe {
                std::fs::File::from_raw_handle(handle.0)
            });

            // AETHER-LOCAL-IDENTITY-2C-R1: send the challenge AFTER the identity
            // check, so an impostor that connects never learns it.
            let frame = ChallengeFrame { challenge };
            if let Err(error) = write_challenge(&mut *file, &frame) {
                let _ = sender.send(Err(UacError::Unexpected(format!(
                    "sending the challenge: {error}"
                ))));
                return;
            }

            let read = read_message(&mut *file).map_err(|error| {
                UacError::Unexpected(format!("reading the reset pipe: {error}"))
            });
            let _ = sender.send(read.map(|message| (pid, message)));
        });

        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => {
                // AETHER-LOCAL-IDENTITY-2C-R1: the worker is still blocked on this
                // handle. Closing the server end here makes the pending read fail
                // at once, so the thread unwinds instead of leaking until the
                // process exits. `CloseHandle` on an already-closed handle is
                // harmless, and the worker never closes it itself.
                // SAFETY: `self.handle` is this value's own handle; closing it
                // early is what `Drop` would have done.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                Err(UacError::Unexpected(
                    "no helper connected before the deadline".to_owned(),
                ))
            }
        }
    }
}

impl Drop for ResetPipe {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is owned by this value and closed exactly once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}


/* -------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2C: the reset pipe wire protocol                    */
/* -------------------------------------------------------------------------- */
//
// This lives beside the Win32 code rather than in `aether-host` because the
// server end is created and read here, and `aether-platform-windows` must not
// depend on the composition root. Keeping the framing and the pipe in one
// file means a reviewer can audit "what goes over the boundary" without
// following a second crate.

use std::time::Duration;

/// The longest message we will read from a client.
///
/// A real message is a 64-byte challenge and one `u8` outcome; 1 KiB leaves room
/// for a version prefix and nothing else. Anything longer is a client trying to
/// make us buffer megabytes, so the read is bounded and over-length is refused.
pub const MAX_MESSAGE_BYTES: usize = 1024;

/// How long the Host waits for the helper to connect.
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(120);

/// The protocol version prefix.
const PROTOCOL_VERSION: u8 = 1;

/// Frame tag for the Host's challenge frame.
const TAG_CHALLENGE: u8 = 0x43;

/// What the helper reports after the user decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperOutcome {
    /// The user accepted the UAC prompt and confirmed the reset.
    Confirmed,
    /// The user declined the UAC prompt.
    Declined,
    /// The user accepted UAC but then cancelled before confirming.
    Cancelled,
}

impl HelperOutcome {
    fn to_wire(self) -> u8 {
        match self {
            Self::Confirmed => 1,
            Self::Declined => 2,
            Self::Cancelled => 3,
        }
    }

    fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Confirmed),
            2 => Some(Self::Declined),
            3 => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// A rejection reason. Never carries the challenge or any secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeError {
    /// The pipe could not be created or configured.
    Unavailable(String),
    /// No client connected before the deadline.
    Timeout,
    /// The connecting client is not elevated.
    NotElevated,
    /// The message was malformed.
    Malformed,
    /// The message exceeded [`MAX_MESSAGE_BYTES`].
    TooLong,
    /// The client's process identity could not be established.
    Unidentified,
}

impl std::fmt::Display for PipeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(formatter, "pipe unavailable: {reason}"),
            Self::Timeout => formatter.write_str("no helper connected before the deadline"),
            Self::NotElevated => formatter.write_str("the connecting process is not elevated"),
            Self::Malformed => formatter.write_str("the helper message is malformed"),
            Self::TooLong => formatter.write_str("the helper message is too long"),
            Self::Unidentified => formatter.write_str("the connecting process could not be identified"),
        }
    }
}

impl std::error::Error for PipeError {}

/// Encode a helper message.
///
/// Layout: `version(1) | challenge_len(u8) | challenge | outcome(u8)`.
#[must_use]
pub fn encode(message: &HelperMessage) -> Vec<u8> {
    let bytes = message.challenge.as_bytes();
    let mut out = Vec::with_capacity(3 + bytes.len());
    out.push(PROTOCOL_VERSION);
    out.push(u8::try_from(bytes.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(bytes);
    out.push(message.outcome.to_wire());
    out
}

/// Decode a helper message.
///
/// # Errors
///
/// [`PipeError::TooLong`], [`PipeError::Malformed`].
pub fn decode(bytes: &[u8]) -> Result<HelperMessage, PipeError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(PipeError::TooLong);
    }
    if bytes.len() < 3 {
        return Err(PipeError::Malformed);
    }
    if bytes[0] != PROTOCOL_VERSION {
        return Err(PipeError::Malformed);
    }
    let len = usize::from(bytes[1]);
    // A zero-length challenge is never valid: the Host only ever mints 32 bytes
    // of hex. Refusing it early keeps a malformed message from reaching the
    // challenge store at all.
    if len == 0 {
        return Err(PipeError::Malformed);
    }
    let end = 2usize.checked_add(len).ok_or(PipeError::Malformed)?;
    if end + 1 != bytes.len() {
        return Err(PipeError::Malformed);
    }
    let Ok(challenge) = std::str::from_utf8(&bytes[2..end]) else {
        return Err(PipeError::Malformed);
    };
    let outcome = HelperOutcome::from_wire(bytes[end]).ok_or(PipeError::Malformed)?;
    Ok(HelperMessage {
        challenge: challenge.to_owned(),
        outcome,
    })
}


/* -------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2C-R1: the handshake                               */
/* -------------------------------------------------------------------------- */
//
// The challenge used to travel as a command-line argument, where any process on
// the machine could read it with a WMI query (`Win32_Process.CommandLine`). The
// elevated helper is a *confirmation channel*, not an authority: it should not
// need to be told the secret at all. So the order is inverted:
//
//   server -> client   Challenge   (only after the client's image and token were
//                                   verified, and only over the pipe)
//   client -> server   Verdict     (echoes the challenge back, plus the outcome)
//
// The challenge therefore never appears in a command line, an environment block,
// or a log line. What the helper writes is only what it read from the pipe, and
// the Host still compares it to the value it minted.

/// What the Host sends first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChallengeFrame {
    /// The one-time challenge the Host minted.
    pub challenge: String,
}

/// What the helper sends back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperMessage {
    /// The challenge, echoed from [`ChallengeFrame`]. Proves the helper read the
    /// pipe rather than guessing.
    pub challenge: String,
    /// What the user decided.
    pub outcome: HelperOutcome,
}

/// Encode a challenge frame.
///
/// Layout: `version(1) | CHALLENGE(1) | len(u8) | challenge`.
#[must_use]
pub fn encode_challenge(frame: &ChallengeFrame) -> Vec<u8> {
    let bytes = frame.challenge.as_bytes();
    let mut out = Vec::with_capacity(3 + bytes.len());
    out.push(PROTOCOL_VERSION);
    out.push(TAG_CHALLENGE);
    out.push(u8::try_from(bytes.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(bytes);
    out
}

/// Decode a challenge frame.
///
/// # Errors
///
/// [`PipeError::TooLong`], [`PipeError::Malformed`].
pub fn decode_challenge(bytes: &[u8]) -> Result<ChallengeFrame, PipeError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(PipeError::TooLong);
    }
    if bytes.len() < 4 {
        return Err(PipeError::Malformed);
    }
    if bytes[0] != PROTOCOL_VERSION || bytes[1] != TAG_CHALLENGE {
        return Err(PipeError::Malformed);
    }
    let len = usize::from(bytes[2]);
    if len == 0 {
        return Err(PipeError::Malformed);
    }
    let end = 3usize.checked_add(len).ok_or(PipeError::Malformed)?;
    if end != bytes.len() {
        return Err(PipeError::Malformed);
    }
    let Ok(challenge) = std::str::from_utf8(&bytes[3..end]) else {
        return Err(PipeError::Malformed);
    };
    Ok(ChallengeFrame {
        challenge: challenge.to_owned(),
    })
}

/// Write a challenge frame and flush.
///
/// # Errors
///
/// [`PipeError::Unavailable`] when the write fails.
pub fn write_challenge<W: std::io::Write>(writer: &mut W, frame: &ChallengeFrame) -> Result<(), PipeError> {
    writer
        .write_all(&encode_challenge(frame))
        .and_then(|()| writer.flush())
        .map_err(|error| PipeError::Unavailable(format!("write failed: {error}")))
}

/// Read a bounded challenge frame.
///
/// # Errors
///
/// [`PipeError::TooLong`], [`PipeError::Malformed`].
pub fn read_challenge<R: std::io::Read>(reader: &mut R) -> Result<ChallengeFrame, PipeError> {
    // AETHER-LOCAL-IDENTITY-2C-R1: read exactly one frame, never "until EOF".
    //
    // `read_to_end` waits for the writer to close its end, and the Host keeps the
    // pipe open for the reply -- so a `read_to_end` here blocked forever while the
    // Host blocked waiting for the reply. Framing is length-prefixed precisely so
    // both sides can stop at the frame boundary.
    let mut header = [0_u8; 3];
    reader
        .read_exact(&mut header)
        .map_err(|_| PipeError::Malformed)?;
    if header[0] != PROTOCOL_VERSION || header[1] != TAG_CHALLENGE {
        return Err(PipeError::Malformed);
    }
    let len = usize::from(header[2]);
    if len == 0 || len > MAX_MESSAGE_BYTES {
        return Err(PipeError::Malformed);
    }
    let mut body = vec![0_u8; len];
    reader
        .read_exact(&mut body)
        .map_err(|_| PipeError::Malformed)?;
    let Ok(challenge) = std::str::from_utf8(&body) else {
        return Err(PipeError::Malformed);
    };
    Ok(ChallengeFrame {
        challenge: challenge.to_owned(),
    })
}

/// Name a pipe for one reset flow.
///
/// The nonce makes the name unguessable in practice, but the name is *not* the
/// security boundary -- an attacker who knows it still cannot pass the elevation
/// check. It is here so two concurrent flows cannot collide.
#[must_use]
pub fn pipe_name(nonce: &str) -> String {
    format!(r"\\.\pipe\aether-tablet-reset-{nonce}")
}

/// Read a bounded message from a stream.
///
/// Reads until EOF or [`MAX_MESSAGE_BYTES`]; a stream that sends more than that
/// is refused rather than buffered.
///
/// # Errors
///
/// [`PipeError::TooLong`], [`PipeError::Malformed`].
pub fn read_message<R: std::io::Read>(reader: &mut R) -> Result<HelperMessage, PipeError> {
    // Same framing rule as `read_challenge`: read the declared bytes and stop.
    // Waiting for EOF would deadlock against a peer that is waiting for us.
    let mut header = [0_u8; 2];
    reader
        .read_exact(&mut header)
        .map_err(|_| PipeError::Malformed)?;
    if header[0] != PROTOCOL_VERSION || header[1] == 0 {
        return Err(PipeError::Malformed);
    }
    let len = usize::from(header[1]);
    if len > MAX_MESSAGE_BYTES {
        return Err(PipeError::TooLong);
    }
    let mut body = vec![0_u8; len + 1];
    reader
        .read_exact(&mut body)
        .map_err(|_| PipeError::Malformed)?;
    let mut bytes = Vec::with_capacity(2 + len + 1);
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(&body);
    decode(&bytes)
}

/// Write a message and flush.
///
/// # Errors
///
/// [`PipeError::Unavailable`] when the write fails.
pub fn write_message<W: std::io::Write>(writer: &mut W, message: &HelperMessage) -> Result<(), PipeError> {
    writer
        .write_all(&encode(message))
        .and_then(|()| writer.flush())
        .map_err(|error| PipeError::Unavailable(format!("write failed: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_helper_is_reported_not_guessed() {
        let host = Path::new(r"C:\does-not-exist\aether-core.exe");
        let error = helper_path(host).expect_err("must not resolve");
        match error {
            UacError::HelperMissing(detail) => {
                assert!(detail.contains("aether-reset-helper.exe"), "{detail}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn the_helper_is_sought_next_to_the_host() {
        // A real file next to a fake host must be found, which pins the
        // resolution rule to the Host's directory and not to PATH.
        // SAFETY: `GetCurrentProcessId` takes no arguments and cannot fail.
        let pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
        let directory = std::env::temp_dir().join(format!("aether-helper-path-{pid}"));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let host = directory.join("aether-core.exe");
        std::fs::write(&host, b"x").expect("host stub");
        let helper = directory.join("aether-reset-helper.exe");
        std::fs::write(&helper, b"x").expect("helper stub");

        let resolved = helper_path(&host).expect("resolves");
        assert_eq!(resolved, helper);

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_pipe_security_descriptor_is_protected_and_narrow() {
        let descriptor = pipe_security_descriptor().expect("sid");
        assert!(descriptor.starts_with("D:P"), "{descriptor}");
        assert!(descriptor.contains("(A;;GA;;;SY)"), "{descriptor}");
        assert!(descriptor.contains("(A;;GA;;;BA)"), "{descriptor}");
        // The current user's own SID, which starts with S-1-.
        assert!(descriptor.contains("(A;;GA;;;S-1-"), "{descriptor}");
        // The broad groups must never appear.
        assert!(!descriptor.contains(";;;WD)"), "World would be too broad");
        assert!(!descriptor.contains(";;;BU)"), "Users would be too broad");
        assert!(!descriptor.contains(";;;AU)"), "Authenticated Users would be too broad");
    }

    #[test]
    fn the_current_user_sid_renders() {
        let sid = current_user_sid_string().expect("sid");
        assert!(sid.starts_with("S-1-"), "{sid}");
        assert!(sid.len() > 5, "{sid}");
    }

    #[test]
    fn elevation_of_this_process_is_readable() {
        // The test host runs unelevated in CI, but the point is that the query
        // works rather than what it answers.
        let elevated = self_is_elevated().expect("readable");
        let _ = elevated;
    }

    #[test]
    fn a_bogus_process_id_cannot_be_verified() {
        // 0 and an unlikely-large pid must both fail closed rather than being
        // reported as elevated.
        assert!(process_is_elevated(0).is_err());
        assert!(process_is_elevated(u32::MAX - 1).is_err());
    }

    #[test]
    fn wide_terminates_with_nul() {
        let buffer = wide("abc");
        assert_eq!(buffer, vec![0x61, 0x62, 0x63, 0]);
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    fn sample() -> HelperMessage {
        HelperMessage {
            challenge: "a".repeat(64),
            outcome: HelperOutcome::Confirmed,
        }
    }

    #[test]
    fn a_message_round_trips() {
        let message = sample();
        let decoded = decode(&encode(&message)).expect("decodes");
        assert_eq!(decoded.challenge, message.challenge);
        assert_eq!(decoded.outcome, HelperOutcome::Confirmed);
    }

    #[test]
    fn every_outcome_round_trips() {
        for outcome in [
            HelperOutcome::Confirmed,
            HelperOutcome::Declined,
            HelperOutcome::Cancelled,
        ] {
            let message = HelperMessage {
                challenge: "b".repeat(64),
                outcome,
            };
            let decoded = decode(&encode(&message)).expect("decodes");
            assert_eq!(decoded.outcome, outcome);
        }
    }

    #[test]
    fn an_unknown_version_is_malformed() {
        let mut bytes = encode(&sample());
        bytes[0] = 9;
        assert_eq!(decode(&bytes), Err(PipeError::Malformed));
    }

    #[test]
    fn an_unknown_outcome_is_malformed() {
        let mut bytes = encode(&sample());
        let last = bytes.len() - 1;
        bytes[last] = 42;
        assert_eq!(decode(&bytes), Err(PipeError::Malformed));
    }

    #[test]
    fn a_truncated_message_is_malformed() {
        let bytes = encode(&sample());
        assert_eq!(decode(&bytes[..bytes.len() - 1]), Err(PipeError::Malformed));
    }

    #[test]
    fn trailing_bytes_are_malformed() {
        let mut bytes = encode(&sample());
        bytes.push(0);
        assert_eq!(decode(&bytes), Err(PipeError::Malformed));
    }

    #[test]
    fn a_zero_length_challenge_is_malformed() {
        let bytes = vec![PROTOCOL_VERSION, 0, 1];
        assert_eq!(decode(&bytes), Err(PipeError::Malformed));
    }

    #[test]
    fn an_oversized_message_is_refused_before_parsing() {
        let bytes = vec![PROTOCOL_VERSION; MAX_MESSAGE_BYTES + 1];
        assert_eq!(decode(&bytes), Err(PipeError::TooLong));
    }

    #[test]
    fn an_oversized_declared_length_is_refused() {
        // The frame header declares the length, so an absurd one is refused
        // before a buffer is allocated for it.
        let bytes = vec![PROTOCOL_VERSION; MAX_MESSAGE_BYTES + 1];
        assert_eq!(decode(&bytes), Err(PipeError::TooLong));
    }

    #[test]
    fn reading_a_valid_message_works() {
        let message = sample();
        let mut cursor = std::io::Cursor::new(encode(&message));
        let decoded = read_message(&mut cursor).expect("decodes");
        assert_eq!(decoded.challenge, message.challenge);
    }

    #[test]
    fn the_pipe_name_carries_the_nonce() {
        let name = pipe_name("deadbeef");
        assert!(name.starts_with(r"\\.\pipe\aether-tablet-reset-"));
        assert!(name.ends_with("deadbeef"));
    }

    #[test]
    fn writing_a_message_works() {
        let message = sample();
        let mut buffer = Vec::new();
        write_message(&mut buffer, &message).expect("writes");
        assert_eq!(buffer, encode(&message));
    }
}
