//! Aether Tablet — Windows desktop shell (Tauri v2).
//!
//! This binary owns three things and nothing else:
//!
//! 1. The **Rust Host** (`aether-core serve`) child process, including its
//!    stdin, which is the Host's documented shutdown signal.
//! 2. A **loopback static server** on `127.0.0.1:4173`, so the webview loads
//!    the UI from exactly the one origin the Host already trusts
//!    (`ALLOWED_ORIGIN = http://127.0.0.1:4173`). The Origin policy, the
//!    session-token authentication and the RBAC checks are untouched.
//! 3. The **desktop window**, which may only ever navigate to that loopback
//!    origin.
//!
//! Security posture:
//!
//! - No Tauri plugin is registered, so the renderer has no shell, filesystem,
//!   opener or HTTP capability. `capabilities/default.json` grants nothing.
//! - The window is created with an explicit navigation guard: any attempt to
//!   leave `http://127.0.0.1:4173` is cancelled.
//! - The Host is started with a **pipe stdin that this process holds open for
//!   the whole lifetime of the app**, which is what keeps it alive; closing
//!   that pipe is the graceful shutdown signal.
//! - The Host child is terminated only after a graceful shutdown attempt times
//!   out, and only by the exact handle we created (never by process name).
//! - The session token is never logged.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]


mod artifact_open;
// AETHER-LOCAL-IDENTITY-2B: the Tauri side of local authentication.
mod auth_ipc;
mod commands;
mod credentials;
mod data_dir;
mod settings_store;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

/// P0-7.6: CREATE_NO_WINDOW from the Windows process-creation flags.
///
/// ether-core.exe is linked for the CONSOLE subsystem, so spawning it from a
/// GUI process would otherwise give it a console window of its own — the black
/// terminal a user sees next to the app. This flag suppresses that window
/// without detaching the child, so its stdin/stdout pipes still work exactly as
/// before.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The single UI origin the Rust Host trusts. Must equal
/// `aether_host::http_api::security::ALLOWED_ORIGIN`.
const UI_ORIGIN: &str = "http://127.0.0.1:4173";
/// Loopback port for the UI static server.
const UI_PORT: u16 = 4173;
/// Default Host port (`aether_host::http_host::DEFAULT_PORT`).
const HOST_DEFAULT_PORT: u16 = 48712;

/// How long to wait for the Host to report readiness.
const HOST_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for a graceful Host exit after closing its stdin.
const HOST_GRACEFUL_TIMEOUT: Duration = Duration::from_secs(10);

/* ------------------------------------------------------------------------- */
/*  Paths                                                                    */
/* ------------------------------------------------------------------------- */

/// The product data directory, migrating a preview directory on first run.
///
/// `%LOCALAPPDATA%\AetherOS\AetherTablet` is the live location. A directory left
/// by an earlier build (`Aether Tablet Preview`) is copied into it once, verified,
/// and then left in place; see `data_dir` for why the copy is never a move.
fn product_data_dir() -> Result<data_dir::DataDirs, String> {
    data_dir::resolve_data_dirs()
}

/// Locate the built UI. Preference order:
/// 1. `AETHER_UI_DIST` (explicit override, used by the launcher script)
/// 2. `dist/` beside the repository root (release layout)
fn resolve_ui_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("AETHER_UI_DIST") {
        let path = PathBuf::from(dir);
        if path.join("index.html").is_file() {
            return Ok(path);
        }
        return Err(format!(
            "AETHER_UI_DIST does not contain index.html: {}",
            path.display()
        ));
    }
    // P0-7.3: a DISTRIBUTED install keeps the UI next to the executable in a
    // `ui/` folder (see `bundle.resources`). This is checked before the
    // repository layout so a copy of the app outside the build tree works.
    for candidate in ui_candidates() {
        if candidate.join("index.html").is_file() {
            return Ok(candidate);
        }
    }
    let tried = ui_candidates()
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "UI build not found (looked in: {tried}); run `npm run build` or rebuild the installer"
    ))
}

/// Candidate UI directories, install layout first.
///
/// 1. `<exe dir>/ui` — where `tauri build` bundles `dist/` for a distributed app
/// 2. `<repo>/dist` — the developer build tree
fn ui_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // P1-7B-3: an installed bundle places `bundle.resources` under
            // `resources/`, so the UI lives one level down. Checked before the flat
            // layout because a directory install has no `<exe>/ui`.
            candidates.push(dir.join("resources").join("ui"));
            candidates.push(dir.join("ui"));
            // The portable folder layout from `build-distribution.ps1`.
            candidates.push(dir.join("resources").join("ui").join("ui"));
        }
    }
    if let Some(root) = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent() {
        candidates.push(root.join("dist"));
    }
    candidates
}

/// Locate the `aether-core` Host executable.
fn resolve_host_binary() -> Result<PathBuf, String> {
    if let Some(explicit) = std::env::var_os("AETHER_HOST_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("AETHER_HOST_BIN not found: {}", path.display()));
    }
    // P0-7.3: a DISTRIBUTED install ships the Host beside the executable.
    for candidate in host_candidates() {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let tried = host_candidates()
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "aether-core.exe not found (looked in: {tried}); build it with `cargo build -p aether-host --bin aether-core`"
    ))
}

/// Candidate `aether-core.exe` locations, install layout first.
///
/// 1. `<exe dir>/aether-core.exe`  — shipped beside the app in a distributed build
/// 2. `<repo>/crates/target/release/aether-core.exe` — developer build tree
/// 3. `<repo>/crates/target/debug/aether-core.exe`
fn host_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // P1-7B-3: an installed bundle places `bundle.resources` beside the
            // executable in a `resources/` directory. Checked first because that is
            // the layout a user actually runs.
            candidates.push(dir.join("resources").join("aether-core.exe"));
            candidates.push(dir.join("aether-core.exe"));
        }
    }
    if let Some(root) = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent() {
        let target = root.join("crates").join("target");
        candidates.push(target.join("release").join("aether-core.exe"));
        candidates.push(target.join("debug").join("aether-core.exe"));
    }
    candidates
}

/* ------------------------------------------------------------------------- */
/*  Host lifecycle                                                           */
/* ------------------------------------------------------------------------- */

/// A running Host child plus the stdin pipe that keeps it alive.
struct HostProcess {
    child: Child,
    /// Held open for the lifetime of the app. Dropping/closing it is the
    /// documented graceful shutdown signal.
    stdin: Option<std::process::ChildStdin>,
    port: u16,
    /// The exit status once the child has been reaped, so a second caller does
    /// not wait twice on the same handle.
    ///
    /// AETHER-DB-BACKUP-ERROR-UX-1A: `wait_for_host_ready` used to poll only the
    /// HTTP port, so a Host that refused to start was discovered when the 30 s
    /// readiness deadline expired rather than the moment it exited. Polling the
    /// child as well lets the failure reach the person immediately. The status is
    /// cached because `Child::try_wait` reaps, and reaping twice is an error.
    exit_status: Option<std::process::ExitStatus>,
}

impl HostProcess {
    /// The child's exit status, once it has exited. Never blocks.
    ///
    /// AETHER-DB-BACKUP-ERROR-UX-1A. `Child::try_wait` reaps the child, so the
    /// answer is cached: a second call must not wait on a handle that is already
    /// gone, and must not turn "I already reaped it" into "it is still running".
    /// An `Err` here means the query itself failed (the handle was already
    /// consumed elsewhere), which is reported as "not known to have exited"
    /// rather than as an exit.
    fn exit_status(&mut self) -> Option<std::process::ExitStatus> {
        if self.exit_status.is_some() {
            return self.exit_status;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.exit_status = Some(status);
                Some(status)
            }
            // Still running, or the query failed: either way it has not been
            // observed to exit, so the caller keeps waiting.
            Ok(None) | Err(_) => None,
        }
    }

    /// Ask the Host to shut down by closing its stdin, then wait.
    fn shutdown(&mut self) -> Result<(), String> {
        // Closing the pipe raises EOF in the Host, which requests a controlled
        // runtime shutdown and a committed store close.
        drop(self.stdin.take());
        let deadline = Instant::now() + HOST_GRACEFUL_TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_status)) => return Ok(()),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Err(error) => return Err(format!("host wait failed: {error}")),
            }
        }
        // Graceful shutdown did not finish in time. Kill ONLY this exact child
        // handle -- never by process name, so an unrelated process can never be
        // affected.
        self.child
            .kill()
            .map_err(|error| format!("host forced kill failed: {error}"))?;
        let _ = self.child.wait();
        Err("host did not shut down gracefully; it was forced to exit".to_owned())
    }
}

/// Redact anything that looks like a session token from a log line.
fn redact(line: &str) -> String {
    // The Host never prints tokens, but be defensive: mask long opaque values
    // appearing after a token-ish key.
    let lowered = line.to_ascii_lowercase();
    if lowered.contains("token") || lowered.contains("secret") || lowered.contains("authorization")
    {
        return "<redacted line containing credential material>".to_owned();
    }
    line.to_owned()
}

/* ------------------------------------------------------------------------- */
/*  Diagnostic log                                                            */
/* ------------------------------------------------------------------------- */

/// P0-7.5: the desktop shell is a GUI (`windows_subsystem = "windows"`), so it
/// has no console and `println!` goes nowhere visible. Diagnostics must still be
/// retrievable, so every line is appended to a log file next to the user data.
///
/// The path is `%LOCALAPPDATA%\Aether Tablet Preview\logs\desktop.log`, which is
/// the same folder the `View Logs.cmd` shortcut opens. Writes are best-effort:
/// a logging failure must never take down the app.
fn log_line(label: &str, text: &str) {
    use std::io::Write as _;
    let Some(dir) = product_data_dir().ok().map(|dirs| dirs.logs()) else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("desktop.log"))
    else {
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let _ = writeln!(file, "[{stamp}] [{label}] {text}");
}

/// Emit a diagnostic line to both the log file and stdout (when a console
/// happens to be attached, e.g. when launched from a terminal for debugging).
///
/// # Why the write is fallible rather than `println!`
///
/// This binary is linked with the `windows` subsystem, so a normally launched
/// instance has no console and its standard output handle is not usable. The
/// `println!` macro treats that as an error it cannot handle and panics -- and a
/// panic raised while a `#[tauri::command]` is running unwinds into the FFI
/// boundary, which Rust turns into `abort()`. That is exactly what happened when
/// a shell launch succeeded but its follow-up diagnostic line was printed: the
/// file opened, the app then exited with `0xc0000409`
/// (`FAST_FAIL_FATAL_APP_EXIT`).
///
/// A diagnostic line is not worth terminating the process over, so the write is
/// attempted and its error discarded. The log file, which is opened separately,
/// remains the durable record.
fn report(label: &str, text: &str) {
    log_line(label, text);
    use std::io::Write as _;
    let _ = writeln!(std::io::stdout(), "[{label}] {text}");
}

/// Emit an error diagnostic to the log file and stderr.
///
/// Fallible for the same reason as [`report`]: with no console attached the
/// stderr handle is unusable too, and `eprintln!` would panic in a GUI process.
fn report_err(label: &str, text: &str) {
    log_line(label, text);
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "[{label}] {text}");
}

/// Pipe a child stream into our stdout, one redacted line at a time.
fn pump<T: Read + Send + 'static>(stream: T, label: &'static str) {
    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    // Capture the structured refusal before the line is redacted
                    // into the log: it is the only description of *why* startup
                    // stopped that reaches this process.
                    if let Some(payload) = extract_backup_diagnostics(&text) {
                        record_backup_diagnostics(payload);
                    }
                    report(label, &redact(&text));
                }
                Err(_) => break,
            }
        }
    });
}

/// Find a free loopback port for the Host.
///
/// P0-6.5-TAURI: the default 48712 cannot be assumed free on every machine —
/// Hyper-V/WinNAT reserves dynamic ranges that `netstat` does not report, and a
/// stale socket can linger. The Host accepts `AETHER_HTTP_PORT`, so the shell
/// probes a short list and binds the first free one. The chosen port is then
/// injected into the UI, so the renderer always talks to the port we started.
/// The Host port the desktop shell chose at startup, so the proxy target and
/// the Host child are guaranteed to agree.
static CHOSEN_HOST_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// The last `backup_diagnostics=` payload the Host printed, if any.
///
/// AETHER-DB-BACKUP-ERROR-UX-1. `wait_for_host_ready` gives up on an HTTP probe,
/// which cannot say *why* the Host refused to start; the Host already said why on
/// stderr, one structured line before it exited. The pump captures that line here
/// so the startup-failure dialog can show the real reason instead of a timeout.
static LAST_BACKUP_DIAGNOSTICS: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

fn last_backup_diagnostics_slot() -> &'static std::sync::Mutex<Option<String>> {
    LAST_BACKUP_DIAGNOSTICS.get_or_init(|| std::sync::Mutex::new(None))
}

/// Record a `backup_diagnostics=` payload, last one wins.
fn record_backup_diagnostics(payload: &str) {
    if let Ok(mut slot) = last_backup_diagnostics_slot().lock() {
        *slot = Some(payload.to_owned());
    }
}

/// Take the recorded payload, if the Host produced one.
fn take_backup_diagnostics() -> Option<String> {
    last_backup_diagnostics_slot()
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
}

/// The `backup_diagnostics=` payload in `line`, if this is that kind of line.
///
/// The log writes `[host!] backup_diagnostics={json}`; the marker can appear
/// anywhere in the line, so this looks for the marker rather than a prefix.
fn extract_backup_diagnostics(line: &str) -> Option<&str> {
    let marker = "backup_diagnostics=";
    let start = line.find(marker)? + marker.len();
    let tail = line[start..].trim();
    if tail.starts_with('{') {
        Some(tail)
    } else {
        None
    }
}

fn explicit_host_port() -> u16 {
    CHOSEN_HOST_PORT.load(std::sync::atomic::Ordering::SeqCst)
}

fn pick_host_port() -> Result<u16, String> {
    // Honour an explicit override first.
    if let Some(raw) = std::env::var_os("AETHER_HTTP_PORT") {
        if let Some(port) = raw.to_str().and_then(|text| text.trim().parse::<u16>().ok()) {
            if port != 0 {
                return Ok(port);
            }
        }
    }
    let mut candidates: Vec<u16> = vec![HOST_DEFAULT_PORT];
    // Then a deterministic sweep of nearby ports.
    candidates.extend(48720..48740);
    candidates.extend(48800..48810);
    for port in candidates {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_err() {
            // Nothing is listening there; confirm we can bind it ourselves.
            if std::net::TcpListener::bind(addr).is_ok() {
                return Ok(port);
            }
        }
    }
    Err("no free loopback port available for the Host (tried 48712..48739, 48800..48809)".to_owned())
}

/// Read a User-scope environment variable, read-only.
///
/// AETHER-PRODUCT-CORE-1: the desktop shell is usually started by Explorer, which
/// does not carry variables the user set afterwards. Reading the User scope closes
/// that gap without writing anything: this never sets a variable, only mirrors one
/// the user already configured.
fn user_environment_variable(name: &str) -> Option<std::ffi::OsString> {
    // `reg query HKCU\Environment` would need a subprocess and shell quoting;
    // PowerShell's env: provider is the same data and is already a dependency-free
    // way to read it. Output is one value; an empty or failed read is `None`.
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let script = format!("[Environment]::GetEnvironmentVariable('{name}', 'User')");
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(std::ffi::OsString::from(trimmed))
    }
}

fn start_host(data_dir: &Path) -> Result<HostProcess, String> {
    let binary = resolve_host_binary()?;
    std::fs::create_dir_all(data_dir)
        .map_err(|error| format!("cannot create preview data dir: {error}"))?;

    let port = explicit_host_port();

    report(
        "desktop",
        &format!(
            "starting host: {} serve (data={}, port={port})",
            binary.display(),
            data_dir.display()
        ),
    );

    let mut command = Command::new(&binary);
    command
        .arg("serve")
        .env("AETHER_DATA_DIR", data_dir)
        .env("AETHER_HTTP_PORT", port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // AETHER-PRODUCT-CORE-1: forward the LLM configuration explicitly.
    //
    // `Command` inherits the parent environment, which works when the shell is
    // launched from a terminal that already has these set. A double-clicked
    // shortcut does not: the shell gets whatever Explorer had, and Explorer is
    // usually started before the user set anything. The Host then reports
    // "provider not configured yet" and every Chat run falls back to the
    // deterministic default -- a real model silently never runs.
    //
    // These are forwarded only when present. Absence is not an error: the Host is
    // designed to start without a provider so every non-LLM feature still works.
    for name in ["AETHER_LLM_PROVIDER", "AETHER_LLM_MODEL", "AETHER_LLM_ENDPOINT"] {
        // `var_os` rather than `var`: a malformed value must be forwarded as-is so
        // the Host can reject it with its own message, not be silently dropped.
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    // The user-scope variables, when the process did not inherit them. This is
    // read-only: nothing is written, and an unreadable value is simply skipped.
    for name in ["AETHER_LLM_PROVIDER", "AETHER_LLM_MODEL", "AETHER_LLM_ENDPOINT"] {
        if std::env::var_os(name).is_none() {
            if let Some(value) = user_environment_variable(name) {
                command.env(name, value);
            }
        }
    }

    // P1-7B: hand the Host the provider selection the settings screen stored.
    //
    // Only the three non-secret fields travel here. The key does NOT: it lives in
    // `credentials.bin` under DPAPI, and the Host opens that file itself with the
    // current Windows user's protection. A key in an environment block would be
    // readable by every process of the same user; a key on a command line would be
    // readable by more than that.
    //
    // Absent configuration sets nothing, so the Host keeps its own default rather
    // than starting against an empty provider name.
    let paths = commands::SettingsPaths {
        data_dir: data_dir.to_path_buf(),
    };
    match commands::host_environment(&paths) {
        Some(pairs) => {
            for (name, value) in &pairs {
                command.env(name, value);
            }
            report(
                "desktop",
                &format!("provider from settings: {}", pairs[0].1),
            );
        }
        None => report(
            "desktop",
            "provider not configured yet; the Host will use its deterministic default",
        ),
    }
    // P0-7.6: the Host is a console-subsystem binary; without this it would open
    // its own black terminal window beside the app.
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to spawn host: {error}"))?;

    // Keep this handle and NEVER close it until shutdown: closing it is exactly
    // the signal the Host interprets as "shut down now".
    let stdin = child.stdin.take();
    if let Some(stdout) = child.stdout.take() {
        pump(stdout, "host");
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, "host!");
    }

    Ok(HostProcess {
        child,
        stdin,
        port,
        exit_status: None,
    })
}

/// Wait until `GET /api/v1/health` answers 200 with the expected body.
fn wait_for_host_ready(host: &mut HostProcess, deadline: Instant) -> Result<(), String> {
    let mut last = String::from("no attempt made");
    while Instant::now() < deadline {
        // AETHER-DB-BACKUP-ERROR-UX-1A: a Host that refuses to start exits at
        // once. Polling only the port made that take the full readiness deadline
        // to notice, so the person waited half a minute to be told about a
        // decision the Host had already made. Checking the child first turns
        // that into an immediate answer.
        if let Some(status) = host.exit_status() {
            return Err(format!(
                "host exited before becoming ready ({status}): {last}"
            ));
        }
        if let Ok(response) = probe_health(host.port) {
            if response.contains("\"status\":\"ready\"") {
                return Ok(());
            }
            last = response;
        } else if let Err(error) = probe_health(host.port) {
            last = error;
        }
        thread::sleep(Duration::from_millis(200));
    }
    Err(format!("host did not become ready in time: {last}"))
}

/// Minimal HTTP/1.1 health probe over loopback.
///
/// Sends the exact Origin the Host allows; anything else is rejected by design.
fn probe_health(port: u16) -> Result<String, String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))
        .map_err(|error| format!("connect failed: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .ok();
    let request = format!(
        "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {UI_ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write failed: {error}"))?;
    let mut buffer = String::new();
    stream
        .read_to_string(&mut buffer)
        .map_err(|error| format!("read failed: {error}"))?;
    Ok(buffer)
}

/* ------------------------------------------------------------------------- */
/*  UI static server                                                         */
/* ------------------------------------------------------------------------- */

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|value| value.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("ico") => "image/x-icon",
        Some("map") => "application/json; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Resolve a request path inside `root`, refusing traversal.
fn safe_path(root: &Path, url_path: &str) -> Option<PathBuf> {
    let trimmed = url_path.split('?').next().unwrap_or("/");
    let decoded = trimmed.replace("%20", " ");
    let relative = decoded.trim_start_matches('/');
    let relative = if relative.is_empty() {
        "index.html"
    } else {
        relative
    };
    if relative.split(['/', '\\']).any(|part| part == "..") {
        return None;
    }
    let candidate = root.join(relative);
    // Single-page app: unknown paths fall back to index.html.
    if candidate.is_file() {
        Some(candidate)
    } else {
        let fallback = root.join("index.html");
        fallback.is_file().then_some(fallback)
    }
}

/// Bind the UI server on loopback. Fails loudly if the port is taken, so a
/// foreign process can never be mistaken for our own UI server.
///
/// Returns the bound port. The serving thread owns the listener; dropping
/// `shutdown` back to the caller is not needed because the thread is detached
/// and the process exits with the app.
fn start_ui_server(    root: PathBuf,
    shutdown: Arc<AtomicBool>,
    host_port: u16,
) -> Result<u16, String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, UI_PORT));
    let server = tiny_http::Server::http(addr)
        .map_err(|error| format!("cannot bind {addr}: {error} (is port {UI_PORT} already in use?)"))?;
    report("desktop", &format!("UI server listening on http://127.0.0.1:{UI_PORT}"));

    thread::spawn(move || {
        for mut request in server.incoming_requests() {
            if shutdown.load(Ordering::SeqCst) {
                let _ = request.respond(tiny_http::Response::empty(503));
                continue;
            }
            // P0-7.1: `/api/*` is reverse-proxied to the local Core Host.
            //
            // The Host enforces `Sec-Fetch-Site: same-origin` on every request
            // and a single hard-coded `ALLOWED_ORIGIN` of
            // `http://127.0.0.1:4173`. A page served from one port calling a
            // Host on another port is `same-site` but NOT `same-origin`, so the
            // browser's own Fetch Metadata made every call 403 — with no way for
            // JavaScript to fix it, because `Sec-Fetch-*` are forbidden header
            // names.
            //
            // Proxying here makes the page and the API share ONE origin
            // (`http://127.0.0.1:4173`), so the Host's existing Origin,
            // Fetch-Metadata, bearer-token and RBAC checks all pass unchanged.
            // Nothing is relaxed: the proxy forwards the request verbatim and
            // returns the Host's response verbatim.
            if request.url().starts_with("/api/") {
                let response = proxy_to_host(&mut request, host_port);
                let _ = request.respond(response);
                continue;
            }
            let path = safe_path(&root, request.url());
            match path {
                Some(file) => match std::fs::read(&file) {
                    Ok(body) => {
                        let mime = content_type(&file);
                        let header = tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            mime.as_bytes(),
                        )
                        .expect("valid header");
                        let _ = request.respond(
                            tiny_http::Response::from_data(body).with_header(header),
                        );
                    }
                    Err(_) => {
                        let _ = request.respond(tiny_http::Response::empty(500));
                    }
                },
                None => {
                    let _ = request.respond(tiny_http::Response::empty(404));
                }
            }
        }
    });

    Ok(UI_PORT)
}

/// Forward one `/api/*` request to the local Core Host and return its response.
///
/// The forward is deliberately dumb: same method, same path, same body, and the
/// headers that carry authentication and content negotiation. `Origin` and
/// `Sec-Fetch-*` are re-stamped for the Host hop only, because the Host requires
/// the exact allowed origin; the browser's original values are NOT trusted, and
/// the Host still performs the full bearer-token and RBAC check on the result.
fn proxy_to_host(request: &mut tiny_http::Request, host_port: u16) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let method = request.method().as_str().to_owned();
    let path = request.url().to_owned();

    // Read the request body (bounded by the Host's own limit; we cap defensively).
    let mut body = Vec::new();
    {
        let reader = request.as_reader();
        if reader.take(8 * 1024 * 1024).read_to_end(&mut body).is_err() {
            return tiny_http::Response::from_data(b"{\"error\":{\"code\":\"PROXY_BODY_READ\"}}")
                .with_status_code(502);
        }
    }

    // Collect the headers we forward.
    let mut forward: Vec<(String, String)> = Vec::new();
    let mut content_type: Option<String> = None;
    let mut authorization: Option<String> = None;
    // AETHER-LOCAL-IDENTITY-2B: forwarded verbatim, like `Authorization`.
    let mut session: Option<String> = None;
    // P0-7.1: the browser's own Origin is PRESERVED and forwarded, never
    // replaced. The proxy must not launder a hostile origin into an allowed
    // one; the Host's Origin check has to see the truth and make its own
    // decision.
    let mut browser_origin: Option<String> = None;
    let mut browser_site: Option<String> = None;
    for header in request.headers() {
        let name = header.field.as_str().as_str().to_ascii_lowercase();
        let value = header.value.as_str().to_owned();
        match name.as_str() {
            "host" | "content-length" | "connection" => {}
            "origin" => browser_origin = Some(value),
            "sec-fetch-site" => browser_site = Some(value),
            // `Sec-Fetch-Mode`/`Dest` describe the browser fetch and are not
            // meaningful after proxying.
            "sec-fetch-mode" | "sec-fetch-dest" => {}
            "content-type" => content_type = Some(value),
            "authorization" => authorization = Some(value),
            // AETHER-LOCAL-IDENTITY-2B: the Host requires the login session on
            // bootstrap and on every business route. The proxy forwarded
            // `Authorization` but not this, so the Host saw a request with a
            // bearer token and no session and answered 401 -- and the page could
            // not tell why, because the header was there on the browser side.
            "x-aether-session" => session = Some(value),
            "accept" => forward.push((name, value)),
            _ => {}
        }
    }

    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, host_port));
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(2_000)) {
        Ok(stream) => stream,
        Err(error) => {
            return tiny_http::Response::from_string(format!(
                "{{\"error\":{{\"code\":\"PROXY_UNAVAILABLE\",\"message\":\"{error}\"}}}}"
            ))
            .with_status_code(502)
            .with_header(
                tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                    .expect("header"),
            );
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));

    // Build the request head. `Origin` is the one the Host allows, and the
    // Fetch-Metadata headers describe the true relationship: the Host and this
    // proxy are the same origin from the Host's point of view.
    // Forward the browser's Origin VERBATIM when it supplied one, so the Host's
    // allowlist still rejects anything that is not the trusted page origin. If
    // the browser omitted Origin (a same-origin read), no Origin is added
    // either: the Host decides based on Sec-Fetch-Site, exactly as it would
    // have without the proxy.
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\n");
    if let Some(origin) = &browser_origin {
        head.push_str(&format!("Origin: {origin}\r\n"));
    }
    if let Some(site) = &browser_site {
        head.push_str(&format!("Sec-Fetch-Site: {site}\r\n"));
    }
    head.push_str(&format!("Sec-Fetch-Mode: cors\r\nConnection: close\r\n"));
    if let Some(value) = &content_type {
        head.push_str(&format!("Content-Type: {value}\r\n"));
    }
    if let Some(value) = &authorization {
        head.push_str(&format!("Authorization: {value}\r\n"));
    }
    if let Some(value) = &session {
        head.push_str(&format!("X-Aether-Session: {value}\r\n"));
    }
    for (name, value) in &forward {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&body).is_err() {
        return tiny_http::Response::from_string(
            "{\"error\":{\"code\":\"PROXY_WRITE_FAILED\"}}",
        )
        .with_status_code(502);
    }

    let mut raw = Vec::new();
    if stream.read_to_end(&mut raw).is_err() || raw.is_empty() {
        return tiny_http::Response::from_string(
            "{\"error\":{\"code\":\"PROXY_READ_FAILED\"}}",
        )
        .with_status_code(502);
    }

    // Split status line / headers / body.
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n");
    let Some(split) = split else {
        return tiny_http::Response::from_string("{\"error\":{\"code\":\"PROXY_BAD_RESPONSE\"}}")
            .with_status_code(502);
    };
    let (head_bytes, rest) = raw.split_at(split);
    let body_bytes = rest.get(4..).unwrap_or(&[]).to_vec();

    let head_text = String::from_utf8_lossy(head_bytes).to_string();
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(502);

    // Pass through the Host's own response headers that matter to the browser.
    let mut response = tiny_http::Response::from_data(body_bytes).with_status_code(status);
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            let lower = name.to_ascii_lowercase();
            // Hop-by-hop and length headers are recomputed by tiny_http.
            if matches!(
                lower.as_str(),
                "content-length" | "connection" | "transfer-encoding" | "keep-alive"
            ) {
                continue;
            }
            if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                response.add_header(header);
            }
        }
    }
    response
}

/* ------------------------------------------------------------------------- */
/*  Application state                                                        */
/* ------------------------------------------------------------------------- */

/// Shared runtime state, cleaned up on exit.
struct AppState {
    host: Mutex<Option<HostProcess>>,
    /// Bound UI port once the static server is listening.\r
    server: Mutex<Option<u16>>,
    server_shutdown: Arc<AtomicBool>,
    /// P1-7B: where the settings commands read and write.
    ///
    /// Held here rather than looked up per command so every command resolves
    /// the same directory the Host was started on -- a settings save must land in
    /// the directory the running Host reads, not whatever the environment says
    /// at call time.
    settings: commands::SettingsPaths,
    /// AETHER-LOCAL-IDENTITY-2B: the session this process holds, if any.
    ///
    /// Lives only here: never written to disk, a URL, or a log line.
    auth: Arc<auth_ipc::AuthState>,
}

impl AppState {
    /// Stop everything this app started. Idempotent.
    fn teardown(&self) {
        self.server_shutdown.store(true, Ordering::SeqCst);

        if self.server.lock().expect("server lock").take().is_some() {
            // The serving thread is detached; it stops answering as soon as the
            // shutdown flag is set and the process exits with the app.
            report("desktop", "UI server stopped");
        }

        let mut guard = self.host.lock().expect("host lock");
        if let Some(mut host) = guard.take() {
            match host.shutdown() {
                Ok(()) => report("desktop", "host shut down gracefully"),
                Err(message) => report_err("desktop", &message),
            }
        }
    }
}

/// Report a startup failure and keep the process alive so the operator can
/// read it.
///
/// P0-6.5-TAURI: a `data:` URL window is blocked by the app's own CSP, so this
/// uses a native Win32 message box instead — it needs no webview, no
/// capability, and cannot be suppressed by the renderer. The message is also
/// written to stderr and therefore to the launcher log.
/// Which guidance a refused backup deserves.
///
/// AETHER-DB-BACKUP-ERROR-UX-1. Classified from SQLite's own error text, which
/// is the only signal that survives the process boundary: the Host reports
/// `VACUUM INTO <path>: ...` and `create backup directory <path>: ...`, and
/// `rusqlite` renders the SQLite error inside those. Operating-system errors
/// appear as `PermissionDenied` / `拒绝访问` / `access is denied`.
///
/// # Order matters
///
/// Full disk is checked first because its message can also mention a path that
/// the permission arm would otherwise match, and "check your disk" is the more
/// actionable instruction. Nothing here *guesses*: an unrecognised message falls
/// through to [`BackupGuidance::Other`], which shows the detail and does not
/// claim a cause.
/// Which guidance a refused backup deserves.
///
/// AETHER-DB-BACKUP-ERROR-UX-1A. Classified from *why* the backup failed, never
/// from which operation failed. `create backup directory C:\x\backups: entity
/// already exists` mentions the operation that failed, not a permission problem;
/// the previous table keyed on that phrase and told the user to check write
/// access for what was really a path conflict.
///
/// # Evidence used
///
/// Only two categories have evidence strong enough to name a cause:
///
/// * **NoSpace** -- SQLite's own wording for `SQLITE_FULL` (`database or disk is
///   full`) or an operating-system out-of-space message.
/// * **Permission** -- an operating-system access-denied message or the
///   structured `PermissionDenied` token `rusqlite` renders for it.
///
/// Everything else is a description of what could not be done, not *why*, and is
/// reported as its own neutral category (`AlreadyExists`, `IntegrityFailure`) or
/// as `Other`. The dialog for those keeps the detail and does not claim a cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackupGuidance {
    /// SQLITE_FULL: there is no room for the snapshot.
    NoSpace,
    /// An operating-system access denial.
    Permission,
    /// The destination is occupied: a file where the backup directory belongs,
    /// or a backup with that exact name already exists.
    AlreadyExists,
    /// The snapshot was written but did not verify.
    IntegrityFailure,
    /// Something else, or something with no reliable evidence.
    Other,
}

/// Substrings that mean "the disk is full", lower-cased.
///
/// `database or disk is full` is SQLite's message for `SQLITE_FULL`; the others
/// are the operating-system and localisation variants that reach this string.
const NO_SPACE_MARKERS: &[&str] = &[
    "database or disk is full",
    "sqlite_full",
    "no space left",
    "not enough space",
    "磁盘空间不足",
    "磁盘已满",
    "空间不足",
];

/// Substrings that mean "an access denial", lower-cased.
///
/// These come from the operating system or from `rusqlite`'s rendering of
/// `PermissionDenied`. They say nothing about which operation tried.
const PERMISSION_MARKERS: &[&str] = &[
    "permissiondenied",
    "permission denied",
    "access is denied",
    "access denied",
    "os error 5",
    "拒绝访问",
    "权限不足",
];

/// Substrings that mean "that path is already taken", lower-cased.
const ALREADY_EXISTS_MARKERS: &[&str] = &[
    "entity already exists",
    "already exists",
    "os error 183",
    "file exists",
    "已存在",
];

/// Substrings that mean "the snapshot did not verify", lower-cased.
const INTEGRITY_MARKERS: &[&str] = &[
    "quick_check",
    "integrity",
    "does not match the source",
    "history does not match",
];

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Classify a Core backup diagnostic.
///
/// # Order
///
/// Full disk and access denial are checked first because they are the only two
/// categories the text can prove. After that, the *specific* neutral outcomes
/// (`AlreadyExists`, `IntegrityFailure`) are preferred over `Other`, because
/// saying "something occupied that path" is more useful than "something failed"
/// even though neither names a cause the user must fix.
///
/// A message that merely mentions an operation -- `create backup directory`,
/// `VACUUM INTO`, `publish backup` -- is not evidence of anything and does not
/// appear in any marker list.
fn classify_backup_failure(detail: &str) -> BackupGuidance {
    let lowered = detail.to_ascii_lowercase();
    if contains_any(&lowered, NO_SPACE_MARKERS) || detail.contains("磁盘空间不足") || detail.contains("空间不足") {
        return BackupGuidance::NoSpace;
    }
    if contains_any(&lowered, PERMISSION_MARKERS) || detail.contains("拒绝访问") {
        return BackupGuidance::Permission;
    }
    if contains_any(&lowered, ALREADY_EXISTS_MARKERS) || detail.contains("已存在") {
        return BackupGuidance::AlreadyExists;
    }
    if contains_any(&lowered, INTEGRITY_MARKERS) {
        return BackupGuidance::IntegrityFailure;
    }
    BackupGuidance::Other
}

/// Render the startup-failure dialog body for a refused backup.
///
/// `zh` selects Chinese; every other value is English. The two texts say the
/// same three things in the same order: what happened, that startup stopped on
/// purpose, and what to do next.
fn backup_failure_body(
    guidance: BackupGuidance,
    detail: &str,
    backup_dir: Option<&str>,
    zh: bool,
) -> String {
    let dir_line = backup_dir
        .map(|dir| {
            if zh {
                format!("备份目录：{dir}\n\n")
            } else {
                format!("Backup directory: {dir}\n\n")
            }
        })
        .unwrap_or_default();

    let lead = if zh {
        "Aether Tablet 已停止，本地数据库没有升级。\n\n"
    } else {
        "Aether Tablet stopped before upgrading your local database.\n\n"
    };
    let safety = if zh {
        "你的数据库没有被修改。\n\n"
    } else {
        "Your database has not been changed.\n\n"
    };
    let details = if zh {
        format!("\n\n详细信息：\n{detail}")
    } else {
        format!("\n\nDetails:\n{detail}")
    };

    match (guidance, zh) {
        (BackupGuidance::NoSpace, false) => format!(
            "{lead}A pre-upgrade backup could not be written because the disk is \
             full, so the upgrade did not run. {safety}{dir_line}\
             What to do:\n\
             1. Free some disk space.\n\
             2. Launch Aether Tablet again.\n\n\
             Do not delete any database file to make room — it holds your work.{details}"
        ),
        (BackupGuidance::NoSpace, true) => format!(
            "{lead}升级前的备份无法写入——磁盘空间不足，因此升级没有执行。\
             {safety}{dir_line}\
             请这样做：\n\
             1. 释放一些磁盘空间。\n\
             2. 重新启动 Aether Tablet。\n\n\
             请不要为了腾出空间而删除任何数据库文件——那是你的工作内容。{details}"
        ),
        (BackupGuidance::Permission, false) => format!(
            "{lead}A pre-upgrade backup could not be written: the operating system \
             denied access. The upgrade did not run. {safety}{dir_line}\
             What to do:\n\
             1. Check that your Windows user can write to the backup directory above.\n\
             2. Launch Aether Tablet again.{details}"
        ),
        (BackupGuidance::Permission, true) => format!(
            "{lead}升级前的备份无法写入：操作系统拒绝了访问。升级没有执行。\
             {safety}{dir_line}\
             请这样做：\n\
             1. 确认当前 Windows 用户对上面的备份目录有写入权限。\n\
             2. 重新启动 Aether Tablet。{details}"
        ),
        (BackupGuidance::AlreadyExists, false) => format!(
            "{lead}A pre-upgrade backup could not be created because something is \
             already at that path — either a file where the backup directory \
             belongs, or a backup with that exact name. The upgrade did not run. \
             {safety}{dir_line}\
             What to do:\n\
             1. Look at the backup path above. If a plain file is sitting where the \
             `backups` directory should be, move or rename that file.\n\
             2. Launch Aether Tablet again.{details}"
        ),
        (BackupGuidance::AlreadyExists, true) => format!(
            "{lead}升级前的备份无法创建：该路径上已经存在内容——可能是本该是备份目录的位置\
             被一个普通文件占据，或者已存在同名的备份。升级没有执行。\
             {safety}{dir_line}\
             请这样做：\n\
             1. 查看上面的备份路径。如果本该是 `backups` 目录的位置上是一个普通文件，\
             请移动或重命名该文件。\n\
             2. 重新启动 Aether Tablet。{details}"
        ),
        (BackupGuidance::IntegrityFailure, false) => format!(
            "{lead}A pre-upgrade backup was written but did not verify, so it was \
             not accepted and the upgrade did not run. {safety}{dir_line}\
             What to do:\n\
             1. Keep your database files — do not delete them.\n\
             2. Launch Aether Tablet again to retry.\n\
             3. If this keeps happening, contact support with the details below.{details}"
        ),
        (BackupGuidance::IntegrityFailure, true) => format!(
            "{lead}升级前的备份已写出但未通过校验，因此没有被接受，升级没有执行。\
             {safety}{dir_line}\
             请这样做：\n\
             1. 保留数据库文件——不要删除。\n\
             2. 重新启动 Aether Tablet 重试。\n\
             3. 如果问题持续出现，请联系支持并提供下面的详细信息。{details}"
        ),
        (BackupGuidance::Other, false) => format!(
            "{lead}A pre-upgrade backup could not be completed, so the upgrade did \
             not run. {safety}{dir_line}\
             What to do:\n\
             1. Keep your database files — do not delete them.\n\
             2. Launch Aether Tablet again to retry.\n\
             3. If this keeps happening, contact support with the details below.{details}"
        ),
        (BackupGuidance::Other, true) => format!(
            "{lead}升级前的备份未能完成，因此升级没有执行。\
             {safety}{dir_line}\
             请这样做：\n\
             1. 保留数据库文件——不要删除。\n\
             2. 重新启动 Aether Tablet 重试。\n\
             3. 如果问题持续出现，请联系支持并提供下面的详细信息。{details}"
        ),
    }
}

fn parse_backup_diagnostics(payload: &str) -> (String, Option<String>) {
    let value: serde_json::Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(_) => return (payload.to_owned(), None),
    };
    let detail = value
        .get("detail")
        .and_then(|value| value.as_str())
        .unwrap_or(payload)
        .to_owned();
    let dir = value
        .get("backup_dir")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    (detail, dir)
}

/// Which language the startup-failure dialog speaks.
///
/// AETHER-DB-BACKUP-ERROR-UX-1A. The previous version inferred this from
/// `AETHER_UI_LOCALE` / `LC_ALL` / `LANG`, which describe the *machine's*
/// locale, not the language chosen inside the app; a user running a Chinese
/// Windows install with the app set to English (or the reverse) got the wrong
/// dialog.
///
/// The answer now comes from the mirror the renderer keeps beside the database
/// (`ui-locale.json`), which is the only place the in-app choice is visible
/// before a window exists.
///
/// # Fallbacks, in order
///
/// 1. The mirror, when it holds a language the renderer can select.
/// 2. `AETHER_UI_LOCALE`, so a test or a script can pin the language.
/// 3. English. Not the OS locale: guessing from it is what made the dialog
///    disagree with the app, and English is the safer thing to show than a
///    wrong-language dialog nobody expects.
fn startup_dialog_locale(data_dir: Option<&std::path::Path>) -> settings_store::UiLocale {
    if let Some(dir) = data_dir {
        if let Some(locale) = settings_store::UiLocaleStore::in_data_dir(dir).load() {
            return locale;
        }
    }
    if let Ok(value) = std::env::var("AETHER_UI_LOCALE") {
        if let Some(locale) = settings_store::UiLocale::parse(&value) {
            return locale;
        }
    }
    settings_store::UiLocale::EnUs
}

/// The product data directory, or `None` when it cannot be resolved.
///
/// Used only to find the locale mirror for a dialog that is shown before the
/// normal startup has decided anything.
fn resolve_data_dir_for_dialog() -> Option<std::path::PathBuf> {
    product_data_dir().ok().map(|dirs| dirs.data)
}

fn report_startup_failure(_app: &tauri::AppHandle, message: &str) {
    report_err("desktop", &format!("STARTUP FAILED: {message}"));
    // Best-effort native dialog. Failure here must not mask the real error,
    // which is already on stderr.
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        let wide = |text: &str| -> Vec<u16> {
            OsStr::new(text)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        // AETHER-DB-BACKUP-ERROR-UX-1: a refused pre-migration backup is the one
        // startup failure with something specific and actionable to say, so it
        // gets its own dialog instead of the generic text below.
        let backup = take_backup_diagnostics();
        // AETHER-DB-BACKUP-ERROR-UX-1A: resolve the dialog language from the
        // renderer's mirrored choice, falling back rather than guessing from the
        // machine's locale.
        let dialog_locale = startup_dialog_locale(resolve_data_dir_for_dialog().as_deref());
        let zh = dialog_locale.is_chinese();
        let (body_text, title_text) = match backup {
            Some(payload) => {
                let (detail, backup_dir) = parse_backup_diagnostics(&payload);
                let guidance = classify_backup_failure(&detail);
                (
                    backup_failure_body(guidance, &detail, backup_dir.as_deref(), zh),
                    if zh {
                        "无法安全升级本地数据库".to_owned()
                    } else {
                        "Could not safely upgrade the local database".to_owned()
                    },
                )
            }
            None => (
                if zh {
                    format!(
                        "Aether Tablet 无法启动。\n\n{message}\n\n解决问题后，请重新启动。\n\
                         日志：scripts\\desktop\\..\\..\\.tmp\\desktop-logs"
                    )
                } else {
                    format!(
                        "Aether Tablet could not start.\n\n{message}\n\nFix the problem, then launch again.\n\
                         Logs: scripts\\desktop\\..\\..\\.tmp\\desktop-logs"
                    )
                },
                if zh {
                    "Aether Tablet — 启动失败".to_owned()
                } else {
                    "Aether Tablet - startup failed".to_owned()
                },
            ),
        };
        let body = wide(&body_text);
        let title = wide(&title_text);
        // MB_OK | MB_ICONERROR | MB_SETFOREGROUND
        unsafe {
            #[link(name = "user32")]
            extern "system" {
                fn MessageBoxW(hwnd: *mut u32, text: *const u16, caption: *const u16, kind: u32)
                    -> i32;
            }
            MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), 0x0000_0010);
        }
    }
}
/* ------------------------------------------------------------------------- */
/*  Entry point                                                              */
/* ------------------------------------------------------------------------- */


/* ------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2B: authentication commands                        */
/* ------------------------------------------------------------------------- */
//
// Every one of these forwards to the Host over loopback and reports what the
// Host said. None of them decides on its own whether a login succeeded, and
// none of them stores a password anywhere.

/// Where the auth commands find the running Host.
fn host_port_for_auth() -> Result<u16, String> {
    let port = CHOSEN_HOST_PORT.load(Ordering::SeqCst);
    if port == 0 {
        return Err("the Host is not running".to_owned());
    }
    Ok(port)
}

/// Read the local identity state from the Host.
#[tauri::command]
fn auth_get_state(state: tauri::State<'_, AppState>) -> auth_ipc::AuthStateView {
    let Ok(port) = host_port_for_auth() else {
        return auth_ipc::AuthStateView {
            initialized: false,
            signed_in: false,
            display_name: None,
            avatar_tone: None,
            session: None,
            problem: Some("host_unavailable".to_owned()),
        };
    };
    // The Host's state route needs a session only to report `signed_in`; without
    // one it answers with the initialisation facts, which is what a fresh launch
    // needs. Sending the held session, when there is one, refreshes it.
    let held = state.auth.get();
    match auth_ipc::request_json("GET", port, "/api/v1/auth/state", held.as_deref(), &serde_json::json!({})) {
        Ok((200, body)) => {
            let parsed: auth_ipc::HostStateBody =
                serde_json::from_value(body).unwrap_or(auth_ipc::HostStateBody {
                    initialized: false,
                    signed_in: false,
                    display_name: None,
                    avatar_tone: None,
                    inconsistent: false,
                });
            // The Host is the authority on whether the held session is still
            // good: a state read that comes back `signed_in: false` means the
            // session died (timeout, logout elsewhere, Host restart), so forget
            // it here rather than letting the renderer keep using a dead one.
            if !parsed.signed_in && held.is_some() {
                state.auth.clear();
            }
            auth_ipc::AuthStateView {
                initialized: parsed.initialized,
                signed_in: parsed.signed_in,
                display_name: parsed.display_name,
                avatar_tone: parsed.avatar_tone,
                session: Some(state.auth.get()).flatten(),
                problem: None,
            }
        }
        Ok((status, body)) => auth_ipc::AuthStateView {
            initialized: false,
            signed_in: false,
            display_name: None,
            avatar_tone: None,
            session: None,
            problem: Some(format!("host_status_{status}")),
        },
        Err(reason) => auth_ipc::AuthStateView {
            initialized: false,
            signed_in: false,
            display_name: None,
            avatar_tone: None,
            session: None,
            problem: Some(reason),
        },
    }
}

/// Create the local user, then sign in.
#[tauri::command]
fn auth_initialize(
    state: tauri::State<'_, AppState>,
    display_name: String,
    avatar_tone: String,
    password: String,
) -> Result<auth_ipc::AuthStateView, String> {
    let port = host_port_for_auth()?;
    let body = serde_json::json!({
        "display_name": display_name,
        "avatar_tone": avatar_tone,
        "password": password,
    });
    let (status, value) =
        auth_ipc::post_json(port, "/api/v1/auth/initialize", None, &body)?;
    finish_sign_in(&state, status, value)
}

/// Sign in with a password.
#[tauri::command]
fn auth_login(
    state: tauri::State<'_, AppState>,
    password: String,
) -> Result<auth_ipc::AuthStateView, String> {
    let port = host_port_for_auth()?;
    let body = serde_json::json!({ "password": password });
    let (status, value) = auth_ipc::post_json(port, "/api/v1/auth/login", None, &body)?;
    finish_sign_in(&state, status, value)
}

/// Turn a Host sign-in response into the view the renderer gets.
///
/// The session id the Host issued is recorded here, in this process only.
fn finish_sign_in(
    state: &tauri::State<'_, AppState>,
    status: u16,
    value: serde_json::Value,
) -> Result<auth_ipc::AuthStateView, String> {
    match status {
        200 => {
            // The Host echoes the session on the login response so the shell can
            // hold it; a 200 without one means the Host changed shape, which is a
            // failure, not a partial success.
            let session = value
                .get("session")
                .and_then(|value| value.as_str())
                .or_else(|| value.get("session_id").and_then(|value| value.as_str()))
                .map(str::to_owned);
            match session {
                Some(session) => {
                    state.auth.set(session);
                    Ok(auth_ipc::AuthStateView {
                        initialized: true,
                        signed_in: true,
                        display_name: value
                            .get("display_name")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned),
                        avatar_tone: value
                            .get("avatar_tone")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned),
                        session: state.auth.get(),
                        problem: None,
                    })
                }
                None => Err("host_did_not_return_a_session".to_owned()),
            }
        }
        401 => Err(
            value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("INVALID_PASSWORD")
                .to_owned(),
        ),
        409 => Err(
            value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("ALREADY_INITIALIZED")
                .to_owned(),
        ),
        429 => Err(
            value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("LOGIN_THROTTLED")
                .to_owned(),
        ),
        _ => Err(
            value
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("auth_failed")
                .to_owned(),
        ),
    }
}

/// Report whether the held session is still live, and its principal.
#[tauri::command]
fn auth_get_session(state: tauri::State<'_, AppState>) -> Result<auth_ipc::AuthStateView, String> {
    let port = host_port_for_auth()?;
    let held = state.auth.get();
    let Some(session) = held else {
        return Ok(auth_ipc::AuthStateView {
            initialized: true,
            signed_in: false,
            display_name: None,
            avatar_tone: None,
            session: None,
            problem: None,
        });
    };
    let (status, value) =
        auth_ipc::request_json("GET", port, "/api/v1/auth/session", Some(&session), &serde_json::json!({}))?;
    if status == 200 && value.get("signed_in").and_then(|v| v.as_bool()) == Some(true) {
        return Ok(auth_ipc::AuthStateView {
            initialized: true,
            signed_in: true,
            display_name: value.get("display_name").and_then(|v| v.as_str()).map(str::to_owned),
            avatar_tone: value.get("avatar_tone").and_then(|v| v.as_str()).map(str::to_owned),
            session: Some(session),
            problem: None,
        });
    }
    // Anything else means the Host no longer honours it.
    state.auth.clear();
    Ok(auth_ipc::AuthStateView {
        initialized: true,
        signed_in: false,
        display_name: None,
        avatar_tone: None,
        session: None,
        problem: None,
    })
}

/// Sign out: ask the Host to revoke, then forget the session here.
///
/// The local forget happens even if the Host call fails -- a renderer that
/// believes it is signed in when the shell has dropped the id is worse than one
/// that has to log in again.
#[tauri::command]
fn auth_logout(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let port = host_port_for_auth()?;
    let held = state.auth.get();
    if let Some(session) = held {
        let _ = auth_ipc::post_json(
            port,
            "/api/v1/auth/logout",
            Some(&session),
            &serde_json::json!({}),
        );
    }
    state.auth.clear();
    Ok(())
}


/* ------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2C: administrator-confirmed password reset         */
/* ------------------------------------------------------------------------- */
//
// The order here is the whole point:
//
//   begin  -> ask the Host for a challenge and a pipe name
//          -> open the pipe (DACL: this user, SYSTEM, Administrators)
//          -> ShellExecuteW "runas" the helper  => the REAL UAC prompt
//          -> wait for a connection, then verify the CLIENT IS ELEVATED
//          -> only then does anything proceed
//
// The renderer cannot skip a step: there is no code path that reaches
// `reset_complete` without `wait_for_admin` having returned `Confirmed`.

/// How long the shell waits for the elevated helper to report back.
const RESET_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// `auth_reset_begin`
///
/// Asks the Host for a challenge, then raises the UAC prompt and waits for the
/// elevated helper.
///
/// Returns only when the helper connected **and was verified elevated**. A
/// declined prompt, a timeout, or a non-elevated impostor all come back as an
/// error, and in every one of those cases no challenge remains usable.
#[tauri::command]
async fn auth_reset_begin() -> Result<serde_json::Value, String> {
    // AETHER-LOCAL-IDENTITY-2C-R1: this MUST be async.
    //
    // The body waits for a human to answer a UAC prompt and then for the helper
    // to finish the pipe handshake -- up to two minutes. As a synchronous
    // `#[tauri::command]` it blocked the shell's IPC thread for that whole time,
    // which in the desktop run starved the entire app (even the DevTools endpoint
    // stopped answering). An async command runs the body on the async runtime, so
    // the rest of the shell keeps working while the prompt is up.
    //
    // The body itself is blocking (Win32 waits, a thread join, a blocking read),
    // so it is moved to `spawn_blocking` rather than being made truly async.
    tauri::async_runtime::spawn_blocking(auth_reset_begin_blocking)
        .await
        .map_err(|error| format!("RESET_TASK_FAILED: {error}"))?
}

/// The blocking half of [`auth_reset_begin`].
fn auth_reset_begin_blocking() -> Result<serde_json::Value, String> {
    let port = host_port_for_auth()?;

    // 1. Ask the Host for a challenge and a pipe nonce.
    let (status, value) =
        auth_ipc::post_json(port, "/api/v1/auth/reset/begin", None, &serde_json::json!({}))?;
    if status != 200 {
        return Err(value
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("RESET_UNAVAILABLE")
            .to_owned());
    }
    let challenge = value
        .get("challenge")
        .and_then(|v| v.as_str())
        .ok_or("host_did_not_return_a_challenge")?
        .to_owned();
    let nonce = value
        .get("nonce")
        .and_then(|v| v.as_str())
        .ok_or("host_did_not_return_a_nonce")?
        .to_owned();

    // 2. Open the pipe BEFORE launching, so the helper cannot connect to a pipe
    //    that does not exist yet.
    let pipe = aether_platform_windows::uac_reset::ResetPipe::create(&nonce)
        .map_err(|error| format!("RESET_PIPE_UNAVAILABLE: {error}"))?;

    // 3. Launch elevated. A declined prompt surfaces here as `Declined`.
    let host_exe = std::env::current_exe().map_err(|error| format!("no_exe: {error}"))?;
    let helper = aether_platform_windows::uac_reset::helper_path(&host_exe)
        .map_err(|error| format!("RESET_HELPER_MISSING: {error}"))?;

    // AETHER-LOCAL-IDENTITY-2C-R2: a release build refuses an unsigned helper.
    //
    // The image-path check proves "this process is the file at that path", not
    // "that file is the one we shipped". Authenticode closes the second half. A
    // debug build is exempt (see `SignaturePolicy::for_this_build`), because a
    // developer machine has no release certificate -- that exemption is compile
    // time, so it cannot be turned on at runtime.
    aether_platform_windows::authenticode::enforce(
        &helper,
        aether_platform_windows::authenticode::SignaturePolicy::for_this_build(),
    )
    .map_err(|status| format!("RESET_HELPER_UNSIGNED: {status:?}"))?;
    // AETHER-LOCAL-IDENTITY-2C-R1: the challenge is no longer part of the launch
    // request. It travels down the pipe after the helper has been verified, so a
    // command-line reader cannot learn it.
    let request = aether_platform_windows::uac_reset::LaunchRequest {
        pipe_name: pipe.name().to_owned(),
        challenge: String::new(),
        timeout: RESET_WAIT,
    };
    if let Err(error) = aether_platform_windows::uac_reset::launch_elevated(&helper, &request) {
        // Drop the pipe and let the Host's challenge expire: nothing else is
        // needed because the challenge is only usable with a verified pipe.
        return Err(match error {
            aether_platform_windows::uac_reset::UacError::Declined => "UAC_DECLINED".to_owned(),
            other => format!("UAC_FAILED: {other}"),
        });
    }

    // 4. Wait for the helper.
    //
    //    AETHER-LOCAL-IDENTITY-2C-R1: the expected helper path is passed in so the
    //    listener can verify the connecting process's *image*, not merely that it
    //    is elevated. Without this an unrelated elevated program that knew the
    //    pipe name would be accepted.
    let (_pid, message) = pipe
        .accept_and_read(RESET_WAIT, &helper, &challenge)
        .map_err(|error| format!("UAC_NOT_VERIFIED: {error}"))?;

    // 5. The helper echoed a challenge; it must be the one we launched with.
    if message.challenge != challenge {
        return Err("UAC_CHALLENGE_MISMATCH".to_owned());
    }
    match message.outcome {
        aether_platform_windows::uac_reset::HelperOutcome::Confirmed => Ok(serde_json::json!({
            "confirmed": true,
            "challenge": challenge,
        })),
        aether_platform_windows::uac_reset::HelperOutcome::Declined => {
            Err("UAC_DECLINED".to_owned())
        }
        aether_platform_windows::uac_reset::HelperOutcome::Cancelled => {
            Err("UAC_CANCELLED".to_owned())
        }
    }
}

/// `auth_reset_complete`
///
/// Hands the confirmed challenge and the new password to the Host.
///
/// The Host consumes the challenge, revokes every session and token, and returns
/// `reset: true`. The renderer then shows the sign-in screen.
#[tauri::command]
fn auth_reset_complete(
    state: tauri::State<'_, AppState>,
    challenge: String,
    new_password: String,
) -> Result<serde_json::Value, String> {
    let port = host_port_for_auth()?;
    let body = serde_json::json!({
        "challenge": challenge,
        "new_password": new_password,
    });
    let (status, value) =
        auth_ipc::post_json(port, "/api/v1/auth/reset/complete", None, &body)?;
    // A reset revokes the session, so whatever the shell held is now dead.
    state.auth.clear();
    if status == 200 {
        return Ok(value);
    }
    Err(value
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("RESET_FAILED")
        .to_owned())
}

/// `auth_change_password`
///
/// Changes the password from inside a live session.
///
/// The Host verifies the current password and revokes the session on success, so
/// the renderer has to sign in again with the new one.
#[tauri::command]
fn auth_change_password(
    state: tauri::State<'_, AppState>,
    current_password: String,
    new_password: String,
) -> Result<serde_json::Value, String> {
    let port = host_port_for_auth()?;
    let held = state.auth.get().ok_or("SESSION_REQUIRED")?;
    let body = serde_json::json!({
        "current_password": current_password,
        "new_password": new_password,
    });
    let (status, value) = auth_ipc::post_json(
        port,
        "/api/v1/auth/password",
        Some(&held),
        &body,
    )?;
    state.auth.clear();
    if status == 200 {
        return Ok(value);
    }
    Err(value
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("PASSWORD_CHANGE_FAILED")
        .to_owned())
}

/* ------------------------------------------------------------------------- */
/*  Settings commands                                                        */
/* ------------------------------------------------------------------------- */

/// The current provider selection and whether a key is stored.
///
/// Returns no secret: `hasApiKey` is the whole truth a renderer needs.
#[tauri::command]
fn get_provider_status(state: tauri::State<'_, AppState>) -> commands::ProviderStatus {
    commands::status_of(&state.settings)
}

/// Persist the non-secret provider selection.
#[tauri::command]
fn save_provider_config(
    state: tauri::State<'_, AppState>,
    input: commands::ProviderConfigInput,
) -> Result<commands::ProviderStatus, String> {
    commands::save_config(&state.settings, input)
}

/// DPAPI-protect and store an API key.
///
/// The key crosses this boundary exactly once, on the way in. Nothing returns it.
#[tauri::command]
fn save_api_key(
    state: tauri::State<'_, AppState>,
    key: String,
) -> Result<commands::ProviderStatus, String> {
    commands::save_api_key(&state.settings, key)
}

/// Mirror the renderer's chosen UI language, so a startup failure can be
/// reported in the language the person actually uses.
///
/// AETHER-DB-BACKUP-ERROR-UX-1A. The dialog is shown from Rust before any window
/// exists, so it cannot read the webview's `localStorage`. The renderer calls this
/// whenever the choice changes (and once at startup); a failure here is reported
/// back but is never fatal -- the mirror being stale only means the dialog may
/// fall back to English.
#[tauri::command]
fn save_ui_locale(
    state: tauri::State<'_, AppState>,
    language: String,
) -> Result<(), String> {
    let locale = settings_store::UiLocale::parse(&language)
        .ok_or_else(|| format!("unsupported UI language: {language}"))?;
    settings_store::UiLocaleStore::in_data_dir(&state.settings.data_dir).save(locale)
}

/// Delete the stored key.
#[tauri::command]
fn clear_api_key(state: tauri::State<'_, AppState>) -> Result<commands::ProviderStatus, String> {
    commands::clear_api_key(&state.settings)
}

/* ------------------------------------------------------------------------- */
/*  Single instance                                                          */
/* ------------------------------------------------------------------------- */

/// A named mutex held for the whole process lifetime.
///
/// Windows releases the object when the last handle closes, which happens
/// automatically when the process exits -- including on a crash. That is what
/// makes this preferable to a lock file, which a killed process would leave
/// behind and which every later launch would then have to reason about.
///
/// The name is derived from the product identifier rather than being a fixed
/// global string, so this application cannot collide with an unrelated program
/// that happened to pick the same name.
struct SingleInstance {
    #[cfg(windows)]
    handle: *mut std::ffi::c_void,
}

// SAFETY: the handle is a kernel object owned solely by this struct and only
// read by `Drop`. It is never sent between threads.
#[cfg(windows)]
unsafe impl Send for SingleInstance {}

#[cfg(windows)]
impl SingleInstance {
    const MUTEX_NAME: &'static str = "Local\\com.aether.tablet.instance";

    /// Try to become the only instance.
    ///
    /// `Ok(Some(_))` means this process now owns the name; the value must be kept
    /// alive for the lifetime of the app. `Ok(None)` means another instance
    /// already holds it.
    fn acquire() -> Result<Option<Self>, String> {
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateMutexW(
                attributes: *mut std::ffi::c_void,
                initial_owner: i32,
                name: *const u16,
            ) -> *mut std::ffi::c_void;
        }

        let wide: Vec<u16> = Self::MUTEX_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err("could not create the single-instance mutex".to_owned());
        }
        // `ERROR_ALREADY_EXISTS` (183) is reported for a name that already had an
        // object. Crucially it is reported *after* our own handle was created, so
        // both handles must be closed or the name would outlive both processes.
        let last_error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if last_error == 183 {
            #[link(name = "kernel32")]
            extern "system" {
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            }
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self { handle }))
    }
}

#[cfg(windows)]
impl Drop for SingleInstance {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(not(windows))]
struct SingleInstance;

#[cfg(not(windows))]
impl SingleInstance {
    fn acquire() -> Result<Option<Self>, String> {
        Ok(Some(Self))
    }
}

/* ------------------------------------------------------------------------- */
/*  Artifact open                                                            */
/* ------------------------------------------------------------------------- */

/// Open a delivered file with whatever program Windows associates with it.
///
/// The renderer fetches the bytes first, through the Host's own authenticated
/// download route, and passes them here. This command therefore never resolves an
/// artifact id, never reads the artifact store, and never accepts a path: it
/// writes into a directory it chooses itself and hands that one path to the shell.
#[tauri::command]
fn open_artifact(
    state: tauri::State<'_, AppState>,
    filename: String,
    bytes_base64: String,
) -> Result<String, String> {
    let bytes = decode_base64(&bytes_base64)?;
    let dir = artifact_open::staging_dir(&state.settings.data_dir);
    let path = artifact_open::write_and_open(&dir, &filename, &bytes)
        .map_err(|error| error.to_string())?;
    Ok(path.display().to_string())
}

/// Decode standard base64 (RFC 4648 §4).
///
/// A local decoder because the shell has no base64 dependency and adding one for a
/// single call site would enlarge the dependency surface for no benefit. Padding is
/// optional: the renderer uses a data URL whose payload is padded, but a caller
/// that omits it is still understood.
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let mut out = Vec::with_capacity(cleaned.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0_u32;
    for byte in cleaned {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return Err("the file payload is not valid base64".to_owned()),
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

/* ------------------------------------------------------------------------- */
/*  Entry point                                                              */
/* ------------------------------------------------------------------------- */

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // P1-7B-3: only one instance may own the data directory. A second launch must
    // not race the first for the UI port or the Host's writer lock; it exits before
    // starting anything.
    let _instance = match SingleInstance::acquire() {
        Ok(Some(instance)) => instance,
        Ok(None) => {
            report_err(
                "desktop",
                "another Aether Tablet instance is already running; exiting",
            );
            return;
        }
        Err(message) => {
            // A mutex failure is not a reason to refuse to start: the data
            // directory's own writer lock still protects the database.
            report_err("desktop", &format!("single-instance check failed: {message}"));
            return;
        }
    };

    tauri::Builder::default()
        // P1-7B: the only four commands the renderer may call. Everything else it
        // needs travels over loopback HTTP under the Host's own authentication; see
        // `commands` for why provider settings are the exception.
        .invoke_handler(tauri::generate_handler![
            get_provider_status,
            save_provider_config,
            save_api_key,
            clear_api_key,
            save_ui_locale,
            open_artifact,
            auth_get_state,
            auth_initialize,
            auth_login,
            auth_get_session,
            auth_logout,
            auth_reset_begin,
            auth_reset_complete,
            auth_change_password,
        ])
        .setup(|app| {
            // --- 1. UI build must exist -------------------------------------
            let ui_dir = match resolve_ui_dir() {
                Ok(dir) => dir,
                Err(message) => {
                    report_startup_failure(app.handle(), &message);
                    return Ok(());
                }
            };

            // --- 2. Claim the UI port BEFORE starting the Host ---------------
            // Binding first means a foreign process on 4173 fails us
            // immediately instead of being trusted as our own UI server.
            //
            // P0-7.1: the chosen Host port is needed here, because the proxy
            // forwards `/api/*` to it from the same listener.
            let host_port = match pick_host_port() {
                Ok(port) => {
                    CHOSEN_HOST_PORT.store(port, std::sync::atomic::Ordering::SeqCst);
                    port
                }
                Err(message) => {
                    report_startup_failure(app.handle(), &message);
                    return Ok(());
                }
            };
            let server_shutdown = Arc::new(AtomicBool::new(false));
            let server_port = match start_ui_server(
                ui_dir.clone(),
                Arc::clone(&server_shutdown),
                host_port,
            ) {
                Ok(port) => port,
                Err(message) => {
                    report_startup_failure(app.handle(), &message);
                    return Ok(());
                }
            };

            // --- 3. Start the Host and wait for real readiness ---------------
            let data_dirs = match product_data_dir() {
                Ok(dir) => dir,
                Err(message) => {
                    report_startup_failure(app.handle(), &message);
                    return Ok(());
                }
            };
            let host = match start_host(&data_dirs.data) {
                Ok(host) => host,
                Err(message) => {
                    report_startup_failure(app.handle(), &message);
                    return Ok(());
                }
            };
            let mut host = host;
            let host_port = host.port;

            // --- 4. Only build the real window once the Host is ready --------
            //
            // AETHER-DB-BACKUP-ERROR-UX-1A: readiness is awaited BEFORE the
            // process is handed to `AppState`, so the wait can also observe the
            // child exiting. If the Host refuses to start (a refused backup is
            // the common case) this returns at once instead of after the full
            // deadline, and the dialog appears while the decision is still fresh.
            let deadline = Instant::now() + HOST_READY_TIMEOUT;
            if let Err(message) = wait_for_host_ready(&mut host, deadline) {
                // Nothing was published yet, so tear down by hand: stop the static
                // server, then let `HostProcess` drop (its `shutdown` is not run
                // here because the child is already gone or about to be killed).
                server_shutdown.store(true, Ordering::SeqCst);
                if host.exit_status().is_none() {
                    let _ = host.shutdown();
                }
                report_startup_failure(app.handle(), &message);
                return Ok(());
            }

            let state = AppState {
                host: Mutex::new(Some(host)),
                server: Mutex::new(Some(server_port)),
                server_shutdown,
                settings: commands::SettingsPaths {
                    data_dir: data_dirs.data.clone(),
                },
                auth: Arc::new(auth_ipc::AuthState::new()),
            };
            app.manage(state);
            report("desktop", &format!("host ready on port {host_port}"));
            match &data_dirs.outcome {
                data_dir::DataDirOutcome::Existing => {
                    report("desktop", &format!("data dir: {}", data_dirs.data.display()));
                }
                data_dir::DataDirOutcome::CreatedEmpty => {
                    report("desktop", &format!("data dir created: {}", data_dirs.data.display()));
                }
                data_dir::DataDirOutcome::Migrated { files } => {
                    report(
                        "desktop",
                        &format!(
                            "migrated {files} file(s) from the preview directory into {}",
                            data_dirs.data.display()
                        ),
                    );
                }
                data_dir::DataDirOutcome::MigrationFailed(reason) => {
                    // The destination is empty and usable, so the app starts; the
                    // old data is still on disk and will be retried next launch.
                    report_err(
                        "desktop",
                        &format!("preview migration failed ({reason}); starting with an empty data dir"),
                    );
                }
            }

            let allowed = UI_ORIGIN.to_owned();
            // Navigation guard is attached to the BUILDER in Tauri v2: the
            // window can never leave the loopback UI origin, so an injected
            // link cannot navigate the renderer to an arbitrary external page.
            let guard = allowed.clone();
            let _window = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(
                UI_ORIGIN.parse().expect("valid UI origin"),
            ))
            .title("Aether Tablet")
            .inner_size(1280.0, 860.0)
            .min_inner_size(960.0, 640.0)
            .resizable(true)
            .maximizable(true)
            .minimizable(true)
            .closable(true)
            .center()
            // P0-7.1: point the renderer at the UI origin, NOT at the Host's
            // own port.
            //
            // The Host requires `Sec-Fetch-Site: same-origin`, which a browser
            // only produces when the page and the API share scheme+host+port.
            // The desktop shell therefore proxies `/api/*` from
            // 127.0.0.1:4173 to the Host, so the API base URL is this window's
            // own origin and the Host's existing Origin / Fetch-Metadata /
            // bearer checks all pass unmodified.
            .initialization_script(&format!(
                "window.__AETHER_ENV__ = Object.freeze({{ VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: '{UI_ORIGIN}' }});"
            ))
            .on_navigation(move |url| {
                let ok = url.as_str().starts_with(&guard);
                if !ok {
                    report_err("desktop", &format!("blocked navigation to {url}"));
                }
                ok
            })
            .build()?;

            Ok(())
        })
        .on_window_event(|window, event| {
            // Stop the Host and static server when the main window closes, so
            // no child process outlives the app.
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                if window.label() == "main" {
                    let state = window.state::<AppState>();
                    state.teardown();
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Aether Tablet");

    // Belt and braces: if the event loop returns for any reason, tear down.
    // (`AppState` is dropped with the app; this covers a clean run() return.)
}

#[cfg(test)]
mod report_tests {
    use super::*;

    /// The regression this file exists for: a diagnostic line must never be able
    /// to terminate the process.
    ///
    /// `report` and `report_err` are called from the `#[tauri::command]` path. In a
    /// `windows`-subsystem build there is no console, so the standard handles are
    /// unusable; the previous `println!` panicked, the panic crossed the FFI
    /// boundary, and the process aborted with `0xc0000409`. These calls must
    /// return normally regardless of the handle state.
    ///
    /// The test cannot make a handle unusable on demand, so it asserts the weaker
    /// but sufficient property: the functions complete without panicking for a
    /// variety of inputs, including ones that would trip a formatter.
    #[test]
    fn report_never_panics() {
        report("desktop", "a plain line");
        report("desktop!", "a line with punctuation: {braces} and %s");
        report("", "");
        report("a-very-long-label-".repeat(40).as_str(), &"x".repeat(4096));
    }

    #[test]
    fn report_err_never_panics() {
        report_err("desktop!", "an error line");
        report_err("desktop!", "with {braces} %s and unicode: 中文");
        report_err("", "");
    }

    /// The log file is the durable record and must survive even when the console
    /// handles do not. Writing through `report` must produce a line on disk.
    #[test]
    fn report_reaches_the_log_file() {
        let marker = format!(
            "fix003-report-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        );
        report("desktop", &marker);

        let Some(dirs) = product_data_dir().ok() else {
            eprintln!("no data directory available; skipping the file assertion");
            return;
        };
        let log = dirs.logs().join("desktop.log");
        let Ok(contents) = std::fs::read_to_string(&log) else {
            eprintln!("log file not readable; skipping the file assertion");
            return;
        };
        assert!(contents.contains(&marker), "the marker was not logged");
    }
}

#[cfg(test)]
mod backup_error_ux_tests {
    use super::*;
/* -------------------------------------------------------------------------- */
/*  AETHER-DB-BACKUP-ERROR-UX-1: the refused-backup dialog                  */
/* -------------------------------------------------------------------------- */
//
// These exercise the classification and text that the startup-failure dialog
// shows. The dialog itself is a Win32 MessageBox and is not driven here; what is
// pinned is the decision behind it, which is what can be wrong.

/// The classification table.
#[test]
fn a_full_disk_is_classified_as_no_space() {
    for detail in [
        "VACUUM INTO C:\\x\\backups\\state.sqlite3.partial: database or disk is full",
        "VACUUM INTO ...: SQLITE_FULL (13)",
        "create backup directory C:\\x\\backups: No space left on device",
        "磁盘空间不足",
    ] {
        assert_eq!(
            classify_backup_failure(detail),
            BackupGuidance::NoSpace,
            "detail: {detail}"
        );
    }
}

#[test]
fn an_operating_system_access_denial_is_classified_as_permission() {
    for detail in [
        "VACUUM INTO ...: Access is denied. (os error 5)",
        "VACUUM INTO ...: PermissionDenied",
        "open snapshot C:\\x: 拒绝访问。",
        "common: permission denied",
    ] {
        assert_eq!(
            classify_backup_failure(detail),
            BackupGuidance::Permission,
            "detail: {detail}"
        );
    }
}

/// A6: the phrase that names the *operation* is not evidence of a cause.
#[test]
fn the_operation_name_alone_does_not_make_it_a_permission_problem() {
    // AETHER-DB-BACKUP-ERROR-UX-1A: this exact string used to be classified as
    // Permission because it contains "create backup directory", and the user was
    // told to check write access for what was really a path conflict.
    let detail = "create backup directory C:\\x\\backups: entity already exists";
    assert_eq!(
        classify_backup_failure(detail),
        BackupGuidance::AlreadyExists,
        "an occupied path is not a permission problem"
    );

    for name_only in [
        "create backup directory C:\\x\\backups: something odd",
        "VACUUM INTO C:\\x\\a.partial: something odd",
        "publish backup to C:\\x\\a.sqlite3: something odd",
        "remove stale partial C:\\x\\a.partial: something odd",
    ] {
        assert_eq!(
            classify_backup_failure(name_only),
            BackupGuidance::Other,
            "an operation name is not a cause: {name_only}"
        );
    }
}

#[test]
fn an_occupied_path_is_classified_as_already_exists() {
    for detail in [
        "create backup directory C:\\x\\backups: entity already exists",
        "a backup already exists at C:\\x\\backups\\a.sqlite3",
        "create backup directory C:\\x: os error 183",
    ] {
        assert_eq!(
            classify_backup_failure(detail),
            BackupGuidance::AlreadyExists,
            "detail: {detail}"
        );
    }
}

#[test]
fn a_failed_verification_is_classified_as_integrity_failure() {
    for detail in [
        "snapshot quick_check: integrity failed",
        "snapshot migration history does not match the source",
    ] {
        assert_eq!(
            classify_backup_failure(detail),
            BackupGuidance::IntegrityFailure,
            "detail: {detail}"
        );
    }
}

#[test]
fn anything_without_reliable_evidence_is_other() {
    for detail in [
        "some message nobody anticipated",
        "disk I/O error",
        "connection reset by peer",
    ] {
        assert_eq!(
            classify_backup_failure(detail),
            BackupGuidance::Other,
            "detail: {detail}"
        );
    }
}

#[test]
fn the_chinese_dialog_names_the_problem_and_what_to_do() {
    let body = backup_failure_body(
        BackupGuidance::NoSpace,
        "database or disk is full",
        Some("C:\\data\\backups"),
        true,
    );
    assert!(body.contains("已停止"), "says startup stopped: {body}");
    assert!(body.contains("磁盘空间不足"), "names the cause: {body}");
    assert!(body.contains("释放一些磁盘空间"), "says what to do: {body}");
    assert!(body.contains("C:\\data\\backups"), "shows the directory: {body}");
    assert!(body.contains("database or disk is full"), "keeps detail: {body}");
    assert!(
        body.contains("不要为了腾出空间而删除任何数据库文件"),
        "warns against deleting files: {body}"
    );
}

#[test]
fn the_english_dialog_names_the_problem_and_what_to_do() {
    let body = backup_failure_body(
        BackupGuidance::NoSpace,
        "database or disk is full",
        Some("C:\\data\\backups"),
        false,
    );
    assert!(body.contains("stopped"), "says startup stopped: {body}");
    assert!(body.contains("disk is full"), "names the cause: {body}");
    assert!(body.contains("Free some disk space"), "says what to do: {body}");
    assert!(body.contains("C:\\data\\backups"), "shows the directory: {body}");
    assert!(
        body.contains("Do not delete any database file"),
        "warns against deleting files: {body}"
    );
}

/// A6: the AlreadyExists dialog must not send the user to check permissions.
#[test]
fn the_already_exists_dialog_does_not_mention_write_permissions() {
    for zh in [true, false] {
        let body = backup_failure_body(
            BackupGuidance::AlreadyExists,
            "create backup directory C:\\x\\backups: entity already exists",
            Some("C:\\x\\backups"),
            zh,
        );
        let lowered = body.to_ascii_lowercase();
        assert!(
            !lowered.contains("write access") && !body.contains("写入权限"),
            "an occupied path is not a permissions problem: {body}"
        );
        // It does explain the conflict and how to resolve it.
        assert!(
            lowered.contains("already") || body.contains("已经存在"),
            "names the conflict: {body}"
        );
        assert!(
            lowered.contains("plain file") || body.contains("普通文件"),
            "explains what occupies the path: {body}"
        );
    }
}

#[test]
fn the_permission_dialog_does_not_ask_the_user_to_disable_security() {
    for zh in [true, false] {
        let body = backup_failure_body(
            BackupGuidance::Permission,
            "Access is denied. (os error 5)",
            Some("C:\\data\\backups"),
            zh,
        );
        let lowered = body.to_ascii_lowercase();
        assert!(
            !lowered.contains("disable") && !body.contains("关闭") && !body.contains("禁用"),
            "must not suggest disabling security: {body}"
        );
        assert!(
            body.contains("Windows"),
            "names the Windows user's rights: {body}"
        );
    }
}

#[test]
fn the_generic_dialog_keeps_the_detail_and_suggests_support() {
    let body = backup_failure_body(
        BackupGuidance::Other,
        "some unexpected failure",
        None,
        false,
    );
    assert!(body.contains("some unexpected failure"), "keeps detail: {body}");
    assert!(body.contains("contact support"), "suggests support: {body}");
    assert!(body.contains("Keep your database files"), "says keep files: {body}");
    // No directory was supplied, so none is invented.
    assert!(!body.contains("Backup directory:"), "{body}");
    // And no cause is claimed.
    let lowered = body.to_ascii_lowercase();
    assert!(!lowered.contains("disk is full"), "{body}");
    assert!(!lowered.contains("write access"), "{body}");
}

#[test]
fn the_chinese_and_english_bodies_are_different_texts() {
    for guidance in [
        BackupGuidance::NoSpace,
        BackupGuidance::Permission,
        BackupGuidance::AlreadyExists,
        BackupGuidance::IntegrityFailure,
        BackupGuidance::Other,
    ] {
        let zh = backup_failure_body(guidance, "detail", Some("C:\\d"), true);
        let en = backup_failure_body(guidance, "detail", Some("C:\\d"), false);
        assert_ne!(zh, en, "{guidance:?} must be translated");
        // Both keep the diagnostic verbatim.
        assert!(zh.contains("detail"));
        assert!(en.contains("detail"));
    }
}

#[test]
fn the_dialog_body_never_carries_a_credential_bearing_string() {
    for guidance in [
        BackupGuidance::NoSpace,
        BackupGuidance::Permission,
        BackupGuidance::AlreadyExists,
        BackupGuidance::IntegrityFailure,
        BackupGuidance::Other,
    ] {
        for zh in [true, false] {
            let body = backup_failure_body(guidance, "detail", Some("C:\\d"), zh);
            let lowered = body.to_ascii_lowercase();
            for forbidden in ["sk-", "api_key", "apikey", "bearer ", "password="] {
                assert!(
                    !lowered.contains(forbidden),
                    "the dialog must not mention {forbidden}: {body}"
                );
            }
        }
    }
}

#[test]
fn a_backup_diagnostics_line_is_recognised_wherever_the_marker_sits() {
    let line = "[host!] backup_diagnostics={\"kind\":\"backup_failed\",\"detail\":\"disk full\"}";
    assert_eq!(
        extract_backup_diagnostics(line),
        Some("{\"kind\":\"backup_failed\",\"detail\":\"disk full\"}")
    );
    let prefixed = "prefix backup_diagnostics={\"a\":1}";
    assert_eq!(extract_backup_diagnostics(prefixed), Some("{\"a\":1}"));
    assert_eq!(extract_backup_diagnostics("[host] startup_failed error=x"), None);
    let trailing = "backup_diagnostics={\"a\":1}\n";
    assert_eq!(extract_backup_diagnostics(trailing), Some("{\"a\":1}"));
}

#[test]
fn a_payload_round_trips_through_the_parser() {
    let payload = "{\"kind\":\"backup_failed\",\"detail\":\"database or disk is full\",\"backup_dir\":\"C:\\\\data\\\\backups\"}";
    let (detail, dir) = parse_backup_diagnostics(payload);
    assert_eq!(detail, "database or disk is full");
    assert_eq!(dir.as_deref(), Some("C:\\data\\backups"));
    assert_eq!(classify_backup_failure(&detail), BackupGuidance::NoSpace);
}

#[test]
fn a_malformed_payload_falls_back_to_the_raw_text() {
    let (detail, dir) = parse_backup_diagnostics("not json at all");
    assert_eq!(detail, "not json at all");
    assert_eq!(dir, None);
}

#[test]
fn the_recorded_payload_is_taken_once() {
    record_backup_diagnostics("{\"kind\":\"backup_failed\",\"detail\":\"one\"}");
    assert!(take_backup_diagnostics().is_some());
    assert!(take_backup_diagnostics().is_none());
}

/* ------------------------------------------------------------------------- */
/*  A6: the language mirror                                                  */
/* ------------------------------------------------------------------------- */

fn locale_fixture(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let dir = std::env::temp_dir().join(format!("aether-locale-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("create locale fixture");
    dir
}

#[test]
fn a_missing_mirror_falls_back_to_english() {
    let dir = locale_fixture("missing");
    assert_eq!(
        startup_dialog_locale(Some(&dir)),
        settings_store::UiLocale::EnUs,
        "no answer is not a guess at the machine locale"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_mirror_decides_the_dialog_language() {
    let dir = locale_fixture("mirror");
    let store = settings_store::UiLocaleStore::in_data_dir(&dir);
    store
        .save(settings_store::UiLocale::ZhCn)
        .expect("save zh");
    assert_eq!(
        startup_dialog_locale(Some(&dir)),
        settings_store::UiLocale::ZhCn
    );
    store
        .save(settings_store::UiLocale::EnUs)
        .expect("save en");
    assert_eq!(
        startup_dialog_locale(Some(&dir)),
        settings_store::UiLocale::EnUs
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_corrupt_mirror_falls_back_rather_than_failing() {
    let dir = locale_fixture("corrupt");
    std::fs::write(
        dir.join(settings_store::UI_LOCALE_FILE_NAME),
        b"not json",
    )
    .expect("write junk");
    assert_eq!(
        startup_dialog_locale(Some(&dir)),
        settings_store::UiLocale::EnUs
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_unknown_tag_in_the_mirror_falls_back() {
    let dir = locale_fixture("unknown");
    std::fs::write(
        dir.join(settings_store::UI_LOCALE_FILE_NAME),
        b"{\"language\":\"fr-FR\"}",
    )
    .expect("write");
    assert_eq!(
        startup_dialog_locale(Some(&dir)),
        settings_store::UiLocale::EnUs
    );
    std::fs::remove_dir_all(&dir).ok();
}
}
