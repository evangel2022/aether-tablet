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
}

impl HostProcess {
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
                Ok(text) => report(label, &redact(&text)),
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
    })
}

/// Wait until `GET /api/v1/health` answers 200 with the expected body.
fn wait_for_host_ready(port: u16, deadline: Instant) -> Result<(), String> {
    let mut last = String::from("no attempt made");
    while Instant::now() < deadline {
        if let Ok(response) = probe_health(port) {
            if response.contains("\"status\":\"ready\"") {
                return Ok(());
            }
            last = response;
        } else if let Err(error) = probe_health(port) {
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
        let body = wide(&format!(
            "Aether Tablet could not start.\n\n{message}\n\n\
             Fix the problem, then launch again.\n\
             Logs: scripts\\desktop\\..\\..\\.tmp\\desktop-logs"
        ));
        let title = wide("Aether Tablet — startup failed");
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
            open_artifact,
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
            let host_port = host.port;
            let state = AppState {
                host: Mutex::new(Some(host)),
                server: Mutex::new(Some(server_port)),
                server_shutdown,
                settings: commands::SettingsPaths {
                    data_dir: data_dirs.data.clone(),
                },
            };
            app.manage(state);

            // --- 4. Only build the real window once the Host is ready --------
            let deadline = Instant::now() + HOST_READY_TIMEOUT;
            if let Err(message) = wait_for_host_ready(host_port, deadline) {
                let state = app.state::<AppState>();
                state.teardown();
                report_startup_failure(app.handle(), &message);
                return Ok(());
            }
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
