//! CP2-B2 loopback HTTP adapter.
//!
//! Transport only: every business operation delegates to
//! [`aether_core::host_api::CoreTaskApi`]. This module owns no task state, holds
//! no database transaction and never writes business state.
//!
//! Request handling uses a fixed pool of worker threads; each request holds a
//! cloneable `CoreTaskApi` handle and never owns the `CoreRuntime`.

mod auth_routes;
pub mod routes;
pub mod security;

use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use aether_core::host_api::CoreTaskApi;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use security::{RequestLimits, SessionToken, ALLOWED_ORIGIN};

/// Default loopback port for the HTTP adapter.
pub const DEFAULT_PORT: u16 = 48_712;

/// Fixed number of request-handling worker threads (bounded, never grows).
const WORKER_THREADS: usize = 4;

/// Failure to start the adapter.
#[derive(Debug)]
pub enum HttpStartError {
    /// Could not bind the requested loopback address.
    Bind(String),
    /// The OS entropy source is unavailable, so no safe token could be made.
    NoEntropy,
    /// A worker thread could not be spawned.
    Spawn(String),
}

impl std::fmt::Display for HttpStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bind(m) => write!(f, "http bind failed: {m}"),
            Self::NoEntropy => write!(f, "csprng unavailable"),
            Self::Spawn(m) => write!(f, "http worker spawn failed: {m}"),
        }
    }
}

impl std::error::Error for HttpStartError {}

/// Shared, immutable configuration for every request.
pub struct HttpContext {
    pub api: CoreTaskApi,
    /// P1-2E-B2-8.1-R1: the bearer credential, replaceable while running.
    ///
    /// Rotation happens on a successful bootstrap; authentication always reads
    /// the CURRENT value, so a replaced token stops verifying immediately.
    pub token: security::RotatingToken,
    /// The exact `Host` value clients must send, e.g. `127.0.0.1:48712`.
    pub bound_authority: String,
    pub limits: RequestLimits,
    pub started_at: Instant,
    /// Set once shutdown begins: new business requests are refused.
    admission_closed: AtomicBool,
    /// Number of requests currently being served.
    active: AtomicUsize,
    /// Total requests observed (diagnostics only, no payloads).
    pub requests: AtomicU64,
    /// Sliding-window limiter for the credential bootstrap endpoint.
    /// Serialises bootstrap so one rotation completes before the next begins.
    ///
    /// A plain lock, not a rate limiter: this application is a single-user
    /// desktop process bound to loopback, so there is no untrusted traffic to
    /// throttle -- the only thing concurrency here could corrupt is the token
    /// rotation itself, which is what the lock protects. What used to be here was
    /// a per-minute budget that a user reloading the window a few times tripped
    /// through no fault of their own.
    pub bootstrap: Mutex<()>,
    /// P1-2E-B2-8.1: idle window for the bearer session.
    ///
    /// Holds only timestamps, never the token: expiring a session must not
    /// require copying the secret anywhere new.
    pub session: security::IdleSession,
    /// AETHER-LOCAL-IDENTITY-2: who is signed in at the keyboard.
    ///
    /// A different question from `token`, which only answers "is this the app's
    /// own webview". `/api/v1/bootstrap` requires a live local session, so the
    /// bearer token can no longer be had without a password.
    pub local_sessions: std::sync::Arc<crate::local_session::LocalSessionStore>,
    /// AETHER-LOCAL-IDENTITY-2A: the identity surface. `None` for a Host that
    /// was never given a runtime (read-only probe), in which case every auth
    /// route fails closed rather than pretending the user is set up.
    pub identity: Option<crate::local_identity_host::IdentityStore>,
    /// AETHER-LOCAL-IDENTITY-2: one-time password-reset challenges, held only
    /// while a UAC confirmation is in flight.
    pub reset_challenges: std::sync::Arc<crate::local_reset::ResetChallengeStore>,
}

impl HttpContext {
    fn new(
        api: CoreTaskApi,
        token: security::RotatingToken,
        bound_authority: String,
    ) -> Self {
        let limits = RequestLimits::default();
        Self {
            api,
            token,
            bound_authority,
            bootstrap: Mutex::new(()),
            limits,
            started_at: Instant::now(),
            admission_closed: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            requests: AtomicU64::new(0),
            session: security::IdleSession::new(security::DEFAULT_IDLE_TIMEOUT),
            // The default has no identity surface; `with_identity` installs one,
            // and until then every auth route refuses.
            local_sessions: std::sync::Arc::new(crate::local_session::LocalSessionStore::new()),
            identity: None,
            reset_challenges: std::sync::Arc::new(crate::local_reset::ResetChallengeStore::new()),
        }
    }

    /// Install the identity store and the session store this Host will use.
    ///
    /// Called once at startup, before the server begins accepting requests. A
    /// Host that never calls this cannot authenticate anybody, which is the
    /// correct behaviour for the probe-only modes.
    #[must_use]
    pub fn with_identity(
        mut self,
        store: crate::local_identity_host::IdentityStore,
        sessions: std::sync::Arc<crate::local_session::LocalSessionStore>,
    ) -> Self {
        self.local_sessions = sessions;
        self.identity = Some(store);
        self
    }

    /// Install *only* the identity store, keeping the default session store
    /// (which starts with nobody signed in).
    ///
    /// AETHER-LOCAL-IDENTITY-2A. The auth routes need this and nothing else: they
    /// read and write the identity tables and call `local_sessions` themselves.
    #[must_use]
    pub fn with_identity_store(
        mut self,
        store: crate::local_identity_host::IdentityStore,
    ) -> Self {
        self.identity = Some(store);
        self
    }

    /// Whether the adapter still accepts business requests.
    #[must_use]
    pub fn is_open(&self) -> bool {
        !self.admission_closed.load(Ordering::SeqCst)
    }

    fn try_acquire_slot(&self) -> Option<ActiveSlot<'_>> {
        let mut current = self.active.load(Ordering::SeqCst);
        loop {
            if current >= self.limits.max_concurrent {
                return None;
            }
            match self.active.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(ActiveSlot { context: self }),
                Err(observed) => current = observed,
            }
        }
    }
}

/// RAII guard tracking one in-flight request.
struct ActiveSlot<'a> {
    context: &'a HttpContext,
}

impl Drop for ActiveSlot<'_> {
    fn drop(&mut self) {
        self.context.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A running loopback HTTP adapter.
pub struct HttpServer {
    context: Arc<HttpContext>,
    server: Arc<Server>,
    workers: Vec<JoinHandle<()>>,
    address: SocketAddr,
}

/// Starts the adapter against an existing Core API handle.
pub struct HttpServerBuilder {
    api: CoreTaskApi,
    port: u16,
    /// AETHER-LOCAL-IDENTITY-2C-R2: an explicit session store, when the caller
    /// supplies one. Production never does; the expiry E2E test does, so it can
    /// observe a short window without the shipped 30-minute default changing.
    sessions: Option<std::sync::Arc<crate::local_session::LocalSessionStore>>,
    /// AETHER-LOCAL-IDENTITY-2A: installed before the workers start, so the
    /// auth routes are live on the first request.
    identity: Option<crate::local_identity_host::IdentityStore>,
}

impl HttpServerBuilder {
    #[must_use]
    pub fn new(api: CoreTaskApi, port: u16) -> Self {
        Self {
            api,
            port,
            sessions: None,
            identity: None,
        }
    }

    /// Install an explicit session store.
    ///
    /// AETHER-LOCAL-IDENTITY-2C-R2: production leaves this unset and gets the
    /// shipped store. The session-expiry E2E test supplies one built with a short
    /// window, so expiry is observable without the 30-minute default being
    /// compiled differently for tests.
    #[must_use]
    pub fn with_session_store(
        mut self,
        sessions: std::sync::Arc<crate::local_session::LocalSessionStore>,
    ) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// Install the identity store the auth routes will use.
    #[must_use]
    pub fn with_identity_store(mut self, store: crate::local_identity_host::IdentityStore) -> Self {
        self.identity = Some(store);
        self
    }

    /// Bind `127.0.0.1:<port>` and start serving.
    ///
    /// Binding is IPv4 loopback by construction; no other address is reachable
    /// from this code path.
    pub fn start(self) -> Result<HttpServer, HttpStartError> {
        let Some(token) = security::RotatingToken::generate() else {
            return Err(HttpStartError::NoEntropy);
        };
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let server = Server::http(addr).map_err(|error| HttpStartError::Bind(error.to_string()))?;
        let actual = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| HttpStartError::Bind("listener is not an ip socket".to_owned()))?;
        let bound_authority = format!("127.0.0.1:{}", actual.port());

        let mut context = HttpContext::new(self.api, token, bound_authority);
        // AETHER-LOCAL-IDENTITY-2C-R2: an explicitly supplied store wins. It is
        // installed before any worker exists, so no request can observe the
        // default and then the replacement.
        if let Some(sessions) = self.sessions {
            context.local_sessions = sessions;
        }
        if let Some(store) = self.identity {
            context = context.with_identity_store(store);
        }
        let context = Arc::new(context);
        let server = Arc::new(server);

        let mut workers = Vec::with_capacity(WORKER_THREADS);
        for _ in 0..WORKER_THREADS {
            let server = Arc::clone(&server);
            let context = Arc::clone(&context);
            let worker = thread::Builder::new()
                .name("aether-http".to_owned())
                .spawn(move || worker_loop(&server, &context))
                .map_err(|error| HttpStartError::Spawn(error.to_string()))?;
            workers.push(worker);
        }

        Ok(HttpServer {
            context,
            server,
            workers,
            address: actual,
        })
    }
}

fn worker_loop(server: &Server, context: &HttpContext) {
    loop {
        let request = match server.recv() {
            Ok(request) => request,
            // recv returns an error once unblock() has been signalled.
            Err(_) => return,
        };
        // handle_request owns the shutdown gate and the concurrency slot, so
        // the worker only forwards requests after reserving a slot.
        context.requests.fetch_add(1, Ordering::Relaxed);
        let Some(_slot) = context.try_acquire_slot() else {
            respond_error(request, routes::ErrorKind::Overloaded);
            continue;
        };
        handle_request(request, context);
    }
}

impl HttpServer {
    /// The port the listener actually bound.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// The exact `Host` authority clients must send.
    #[must_use]
    pub fn authority(&self) -> &str {
        &self.context.bound_authority
    }

    /// The loopback socket address actually bound.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// The shared request context.
    #[must_use]
    pub fn context(&self) -> &Arc<HttpContext> {
        &self.context
    }

    /// The session token currently in force.
    ///
    /// Returns a copy: the live value must not be handed out by reference, or a
    /// rotation could leave a caller holding a stale secret it still believes is
    /// current. Never logged by the host.
    ///
    /// Returns `None` only when the lock is poisoned, which fails closed.
    #[must_use]
    pub fn token(&self) -> Option<SessionToken> {
        self.context.token.current()
    }

    /// Stop admitting new business requests. In-flight requests finish.
    pub fn close_admission(&self) {
        self.context.admission_closed.store(true, Ordering::SeqCst);
    }

    /// Close admission, stop the listener and join every worker.
    ///
    /// Safe to call at most once per server (it consumes `self`).
    pub fn shutdown(self) -> Result<(), HttpStartError> {
        self.close_admission();
        // Wake each blocked `recv()`; one `unblock` per worker.
        for _ in 0..self.workers.len() {
            self.server.unblock();
        }
        for worker in self.workers {
            let _ = worker.join();
        }
        Ok(())
    }
}

/* -------------------------------------------------------------------------- */
/*  Request handling                                                          */
/* -------------------------------------------------------------------------- */

/// Validate, authenticate and route one request.
///
/// Each rejection path consumes the request and writes exactly one response.
fn handle_request(mut request: Request, context: &HttpContext) {
    let method = request.method().clone();
    let url = request.url().to_owned();

    // 1. URI length.
    if !context.limits.uri_ok(&url) {
        return respond_error(request, routes::ErrorKind::UriTooLong);
    }
    // 2. Header size limits.
    if !header_limits_ok(&request, context) {
        return respond_error(request, routes::ErrorKind::HeaderTooLarge);
    }
    // 3. Host (anti DNS-rebinding).
    if !security::host_allowed(header(&request, "Host"), &context.bound_authority) {
        return respond_error(request, routes::ErrorKind::ForbiddenHost);
    }
    let path = url.split('?').next().unwrap_or("").to_owned();
    let is_health_path = method == Method::Get && path == "/api/v1/health";

    // 4. Origin.
    //
    // A present Origin must match the allowlist exactly. An absent Origin is
    // admitted only for GET/HEAD requests that independently prove
    // `Sec-Fetch-Site: same-origin`, because a browser omits Origin on
    // same-origin reads. This gate never authenticates: the bearer check below
    // still runs on every business endpoint.
    let fetch_site = header(&request, "Sec-Fetch-Site");
    let fetch_mode = header(&request, "Sec-Fetch-Mode");
    if matches!(
        security::origin_gate(header(&request, "Origin"), method.as_str(), fetch_site),
        security::OriginCheck::Rejected
    ) {
        return respond_error(request, routes::ErrorKind::ForbiddenOrigin);
    }
    // 5. Fetch Metadata.
    //
    // Two separate refusals, and the second is the one that matters here:
    //
    //  * `Rejected` covers a browser that named something other than same-origin
    //    (`cross-site`, `same-site`, or the `none` of a top-level navigation). These
    //    headers are forbidden to JavaScript, so this is the browser's own account
    //    of where the request came from and cannot be overridden by the page.
    //
    //  * `Absent` means neither header was sent at all. That used to be admitted
    //    wholesale on the theory that only a non-browser caller omits them -- and
    //    for a read that is fine, because the Origin gate already matched exactly.
    //    For a *mutation* it is not: an exact Origin is the one header a hostile
    //    page can arrange to have present, so a DELETE that supplies no Fetch
    //    Metadata has proven nothing about who is asking. It is refused unless the
    //    method is read-only.
    //
    // The read-only exception keeps every existing GET/HEAD path working exactly as
    // before; this only narrows what a mutating method may omit.
    //
    // `OPTIONS` is exempt from the `Absent` refusal for a different reason: a CORS
    // preflight is the browser's own probe, sent before the real request and
    // carrying no Fetch Metadata, so refusing it would break every cross-port
    // client -- the UI included -- without protecting anything, since a preflight
    // changes no state. It still has to pass the Origin gate above, and a
    // *`Rejected`* Fetch Metadata value is refused even on OPTIONS: an explicit
    // `cross-site` is never a legitimate preflight.
    let is_preflight = method == Method::Options;
    let metadata = security::fetch_metadata(fetch_site, fetch_mode);
    if matches!(metadata, security::FetchMetadata::Rejected)
        || (matches!(metadata, security::FetchMetadata::Absent)
            && !security::is_read_method(method.as_str())
            && !is_preflight)
    {
        return respond_error(request, routes::ErrorKind::ForbiddenOrigin);
    }

    // 6. Shutdown gate (health stays available for liveness probing).
    if !is_health_path && !context.is_open() {
        return respond_error(request, routes::ErrorKind::ShuttingDown);
    }

    // 7. Declared body length.
    if !context.limits.body_length_ok(request.body_length()) {
        return respond_error(request, routes::ErrorKind::PayloadTooLarge);
    }
    // 8. Read the body under a hard cap.
    let mut body = Vec::new();
    let cap = u64::try_from(context.limits.max_body_bytes).unwrap_or(u64::MAX);
    if request
        .as_reader()
        .take(cap + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        return respond_error(request, routes::ErrorKind::InvalidBody);
    }
    if body.len() > context.limits.max_body_bytes {
        return respond_error(request, routes::ErrorKind::PayloadTooLarge);
    }

    // 9. Authenticate business endpoints (bootstrap issues the credential and
    //    CORS preflight is unauthenticated by definition).
    //    `is_preflight` is the one computed at step 5; re-deriving it here would
    //    let the two drift apart.
    // AETHER-LOCAL-IDENTITY-2A: the auth routes are reached WITHOUT a bearer
    // token by construction -- the login page has no token yet. Each one does
    // its own authorisation (a live session for `password`, a password check for
    // `login`, a first-run check for `initialize`). Everything else, bootstrap
    // included, still needs the token.
    let is_auth_path = path.starts_with("/api/v1/auth/");
    let needs_auth = !is_health_path && !is_auth_path && path != "/api/v1/bootstrap" && !is_preflight;
    if needs_auth {
        let authenticated = match header(&request, "Authorization") {
            Some(value) => context.token.verify(bearer(value).unwrap_or("")),
            None => false,
        };
        if !authenticated {
            return respond_error(request, routes::ErrorKind::Unauthorized);
        }
        // P1-2E-B2-8.1: a valid token in an idle-expired session is refused.
        // The check runs AFTER the token comparison so an unauthenticated caller
        // can never probe how long the session has been idle, and only a request
        // that actually authenticated refreshes the window.
        if context.session.touch(Instant::now()) == security::SessionState::Expired {
            return respond_error(request, routes::ErrorKind::Unauthorized);
        }
        // AETHER-LOCAL-IDENTITY-2A-R1: the bearer token is not the whole story.
        //
        // A token answers "is this the webview this Host launched". It does not
        // answer "has the local user signed in", and it used to outlive a logout:
        // the session could be revoked while a token holder kept working. Every
        // business request therefore also presents the session id, and it must
        // still verify here. Logout kills access immediately because this check
        // reads the same in-memory store that logout clears.
        //
        // The token is verified first so a caller with no token never learns
        // anything about session state.
        if context
            .local_sessions
            .verify_request(
                header(&request, "X-Aether-Session").as_deref().unwrap_or(""),
                Instant::now(),
            )
            .is_err()
        {
            return respond_error(request, routes::ErrorKind::Unauthorized);
        }
    }

    // 10. Delegate to the router, which only calls CoreTaskApi.
    //
    // P1-2E-B2-8.1: the optional operator display name is a LOCAL
    // SELF-DESCRIPTION, cleaned here and forwarded only as an audit label. It is
    // never used as a credential, never compared against anything, and its
    // absence changes nothing about admission: the bearer check above already
    // ran and is the only thing that authorises the request.
    let operator = security::LocalOperator::from_display_name(
        header(&request, "X-Operator-Name").as_deref(),
    );
    let operator_label = if operator.is_anonymous() {
        None
    } else {
        Some(operator.audit_operator())
    };
    match routes::dispatch(
        context,
        &method,
        &path,
        &url,
        &body,
        operator_label.as_deref(),
        header(&request, "X-Aether-Session").as_deref(),
    ) {
        Ok(outcome) => write_outcome(request, outcome),
        Err(kind) => respond_error(request, kind),
    }
}

fn header_limits_ok(request: &Request, context: &HttpContext) -> bool {
    let mut total = 0_usize;
    for header in request.headers() {
        let field = header.field.as_str();
        let name = field.as_str().len();
        let value = header.value.as_str().len();
        if name + value > context.limits.max_single_header_bytes {
            return false;
        }
        total += name + value + 4;
        if total > context.limits.max_header_bytes {
            return false;
        }
    }
    true
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|candidate| candidate.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|candidate| candidate.value.as_str())
}

/// Extract the token from `Bearer <token>`.
fn bearer(value: &str) -> Option<&str> {
    let rest = value.strip_prefix("Bearer ")?;
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/* -------------------------------------------------------------------------- */
/*  Responses                                                                 */
/* -------------------------------------------------------------------------- */

/// Headers attached to every response.
pub fn cors_headers() -> Vec<Header> {
    vec![
        Header::from_bytes("Access-Control-Allow-Origin", ALLOWED_ORIGIN).expect("static header"),
        Header::from_bytes("Vary", "Origin").expect("static header"),
        Header::from_bytes("Cache-Control", "no-store").expect("static header"),
        Header::from_bytes("X-Content-Type-Options", "nosniff").expect("static header"),
    ]
}

fn write_outcome(request: Request, outcome: routes::HttpOutcome) {
    let mut headers = cors_headers();
    headers.extend(outcome.headers);
    let status = StatusCode(outcome.status);
    let data = outcome.body;
    let length = data.len();
    let mut cursor = std::io::Cursor::new(data);
    let response = Response::new(status, headers, &mut cursor, Some(length), None);
    let _ = request.respond(response);
}

fn respond_error(request: Request, kind: routes::ErrorKind) {
    write_outcome(request, routes::error_response(&kind));
}

/// Send one raw HTTP/1.1 request and return the raw response text.
///
/// Test/diagnostic helper; used by integration tests that must exercise the
/// real listener rather than calling handler functions directly.
#[doc(hidden)]
pub fn raw_request(addr: SocketAddr, raw: &[u8]) -> std::io::Result<String> {
    use std::io::Write as _;
    let mut stream = std::net::TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    stream.write_all(raw)?;
    stream.flush()?;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if response_complete(&buffer) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

fn response_complete(buffer: &[u8]) -> bool {
    let Some(split) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&buffer[..split]).to_ascii_lowercase();
    let body_len = buffer.len() - (split + 4);
    for line in head.lines() {
        if let Some(rest) = line.strip_prefix("content-length:") {
            if let Ok(expected) = rest.trim().parse::<usize>() {
                return body_len >= expected;
            }
        }
    }
    true
}
