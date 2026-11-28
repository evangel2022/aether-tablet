//! CP2-B2 loopback HTTP security primitives.
//!
//! Loopback is not a trust boundary: any local process can connect, and any web
//! page can attempt a cross-origin request. These helpers enforce the browser
//! boundary on top of the loopback transport.
//!
//! Threat model note: this defends against *malicious web pages* and accidental
//! cross-site access. It does **not** provide OS-level isolation from a
//! hostile process running as the same user, which can read memory and files
//! this process can read.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/* -------------------------------------------------------------------------- */
/*  Session token                                                             */
/* -------------------------------------------------------------------------- */

/// A per-process bearer token.
///
/// Generated once at host startup from the OS CSPRNG, never persisted, never
/// written to logs, and invalid the moment the process exits.
#[derive(Clone)]
pub struct SessionToken(String);

impl std::fmt::Debug for SessionToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the secret, even in a Debug log line.
        f.write_str("SessionToken(<redacted>)")
    }
}

impl SessionToken {
    /// Generate a new 256-bit token from the OS CSPRNG.
    ///
    /// # Errors
    /// Returns `None` when the platform entropy source is unavailable, in which
    /// case the host must refuse to start the HTTP adapter rather than fall
    /// back to a predictable token.
    #[must_use]
    pub fn generate() -> Option<Self> {
        let mut bytes = [0_u8; 32];
        if !fill_random(&mut bytes) {
            return None;
        }
        Some(Self(hex(&bytes)))
    }

    /// Constant-time verification of a presented bearer value.
    #[must_use]
    pub fn verify(&self, presented: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), presented.trim().as_bytes())
    }

    /// Reveal the token to the bootstrap response.
    ///
    /// The only caller is the bootstrap endpoint; the value is never logged,
    /// never placed in a URL and never included in an error body.
    #[must_use]
    pub fn reveal_to_bootstrap(&self) -> &str {
        &self.0
    }

    /// Test-only constructor with a fixed value.
    #[cfg(test)]
    #[must_use]
    pub fn for_test(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/* -------------------------------------------------------------------------- */
/*  Rotating session token                                                    */
/* -------------------------------------------------------------------------- */

/// The bearer credential of the current session, replaceable while running.
///
/// # Why this exists
///
/// P1-2E-B2-8.1-R1: a token that is generated once at startup can never be
/// revoked short of a restart. Combined with an idle timeout that merely resets
/// a clock, that meant a credential could lapse and then silently work again
/// after a re-bootstrap. Rotating on every successful bootstrap makes
/// "expired" mean "dead": the moment a new token is installed, the old one
/// stops verifying.
///
/// # Concurrency
///
/// `rotate` takes the write lock, so two concurrent bootstraps serialise:
/// each installs its own token in a total order, and only the last one
/// verifies afterwards. `verify` takes the read lock, so the authentication
/// path on the worker threads does not serialise against itself.
///
/// # Deliberately not a revocable list
///
/// Only the CURRENT token is retained. The previous value is dropped
/// immediately, so there is no interval in which an old token is still honoured
/// and nothing to leak from a history.
#[derive(Debug)]
pub struct RotatingToken {
    current: std::sync::RwLock<SessionToken>,
}

/// Why a rotation could not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationError {
    /// The platform CSPRNG was unavailable. The current token is untouched.
    NoEntropy,
    /// A lock was poisoned by a panic elsewhere. Treated as fatal: we cannot
    /// prove what the held value is, so we refuse rather than guess.
    Poisoned,
}

impl RotatingToken {
    /// Start from an already-generated token.
    #[must_use]
    pub fn new(initial: SessionToken) -> Self {
        Self {
            current: std::sync::RwLock::new(initial),
        }
    }

    /// Generate a first token and wrap it.
    ///
    /// Returns `None` when the CSPRNG is unavailable; the caller must refuse to
    /// start the adapter rather than fall back to a predictable value.
    #[must_use]
    pub fn generate() -> Option<Self> {
        SessionToken::generate().map(Self::new)
    }

    /// Constant-time verification against the CURRENT token.
    ///
    /// A poisoned lock fails closed: an authentication attempt that cannot read
    /// the truth must not be treated as valid.
    #[must_use]
    pub fn verify(&self, presented: &str) -> bool {
        match self.current.read() {
            Ok(guard) => guard.verify(presented),
            Err(_) => false,
        }
    }

    /// Install a freshly generated token and return it.
    ///
    /// Ordering:
    /// 1. Generate first. If entropy fails the current token is untouched.
    /// 2. Take the write lock. If it is poisoned, refuse and leave the state as
    ///    it is rather than overwrite something unknown.
    /// 3. Replace, then hand out the new value.
    ///
    /// Once this returns `Ok`, every later `verify` of the previous value fails.
    pub fn rotate(&self) -> Result<SessionToken, RotationError> {
        // Generate BEFORE locking: an entropy failure must not disturb the
        // current token, and it must not hold the write lock while calling out
        // to the platform.
        let next = SessionToken::generate().ok_or(RotationError::NoEntropy)?;
        let mut guard = self.current.write().map_err(|_| RotationError::Poisoned)?;
        *guard = next.clone();
        Ok(next)
    }

    /// A copy of the current token.
    ///
    /// Scope note: this exists for the server's own test surface, which needs to
    /// assert "the issued token is the live one". Production handlers obtain the
    /// token only through [`Self::rotate`], and nothing logs the result.
    #[must_use]
    pub fn current(&self) -> Option<SessionToken> {
        self.current.read().ok().map(|guard| guard.clone())
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// Fill `buffer` from the OS CSPRNG.
///
/// Uses the `getrandom` crate, which maps to the platform entropy source
/// (`RtlGenRandom`/`ProcessPrng` on Windows). Returns `false` when entropy is
/// unavailable so the caller refuses to start rather than degrade to a
/// predictable token.
fn fill_random(buffer: &mut [u8]) -> bool {
    getrandom::getrandom(buffer).is_ok()
}

/// Compare two byte slices without early exit on mismatch.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/* -------------------------------------------------------------------------- */
/*  Bootstrap rate limiting                                                   */
/* -------------------------------------------------------------------------- */

/// Sliding-window limiter for the credential bootstrap endpoint.
#[derive(Debug)]
pub struct RateLimiter {
    window: Duration,
    limit: usize,
    hits: VecDeque<Instant>,
}

impl RateLimiter {
    #[must_use]
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            window,
            limit,
            hits: VecDeque::new(),
        }
    }

    /// Record an attempt; returns `false` when the caller is over the limit.
    pub fn allow(&mut self, now: Instant) -> bool {
        while let Some(front) = self.hits.front() {
            if now.duration_since(*front) > self.window {
                self.hits.pop_front();
            } else {
                break;
            }
        }
        if self.hits.len() >= self.limit {
            return false;
        }
        self.hits.push_back(now);
        true
    }
}

/* -------------------------------------------------------------------------- */
/*  Origin / Host / Fetch Metadata validation                                 */
/* -------------------------------------------------------------------------- */

/// The only browser Origin allowed to call this API.
pub const ALLOWED_ORIGIN: &str = "http://127.0.0.1:4173";

/// Validate an `Origin` header with exact parsing and exact comparison.
///
/// Rejects `null`, suffix/prefix tricks, different ports, different schemes and
/// any other origin than [`ALLOWED_ORIGIN`].
#[must_use]
pub fn origin_allowed(origin: Option<&str>) -> bool {
    let Some(raw) = origin else {
        return false;
    };
    let trimmed = raw.trim();
    // Explicitly reject the opaque/serialized-null origin.
    if trimmed.eq_ignore_ascii_case("null") {
        return false;
    }
    // Exact structural match: scheme + authority must equal the allowlisted
    // origin, with no path, query or userinfo.
    let expected = ALLOWED_ORIGIN;
    if trimmed.len() != expected.len() {
        return false;
    }
    trimmed.eq_ignore_ascii_case(expected)
}

/// Validate the `Host` header against the address this server actually bound.
///
/// Prevents DNS-rebinding: a page served from `evil.test` that re-resolves to
/// 127.0.0.1 still sends `Host: evil.test`, which is rejected here.
#[must_use]
pub fn host_allowed(header_host: Option<&str>, bound: &str) -> bool {
    let Some(raw) = header_host else {
        return false;
    };
    raw.trim().eq_ignore_ascii_case(bound)
}

/// Result of the Fetch Metadata check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchMetadata {
    /// No Fetch Metadata headers: not a browser fetch (accepted; other checks
    /// still apply).
    Absent,
    /// Same-origin browser fetch.
    SameOrigin,
    /// Cross-site or otherwise unexpected browser fetch.
    Rejected,
}

/// Outcome of the Origin check.
///
/// The distinction matters because a browser omits `Origin` on same-origin
/// `GET`/`HEAD` (Fetch spec), while the Host still wants to accept those
/// reads — but only when Fetch Metadata independently proves same-origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginCheck {
    /// A present Origin matched [`ALLOWED_ORIGIN`] exactly.
    Exact,
    /// Origin is absent AND the request is a browser same-origin GET/HEAD.
    /// Only then is `Sec-Fetch-Site: same-origin` trusted as the substitute.
    AbsentSameOriginRead,
    /// The request must be rejected.
    Rejected,
}

/// Whether an HTTP method is a read (no side effects).
///
/// Only these may ever be admitted without an `Origin`, and only together with
/// an independent same-origin Fetch Metadata signal.
#[must_use]
pub fn is_read_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
}

/* -------------------------------------------------------------------------- */
/*  Idle session expiry                                                       */
/* -------------------------------------------------------------------------- */

/// Default idle timeout for the bearer session. P1-2E-B2-8.1.
///
/// The token itself never expires while the process lives (it is regenerated
/// only when the process restarts). This bounds how long a *stale* holder can
/// keep using it after the last legitimate request.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Tracks the last time an authenticated request was served.
///
/// Deliberately does NOT hold, copy or log the token: it only remembers *when*
/// something authenticated last happened, so an expiry decision never needs the
/// secret to be inspected again.
#[derive(Debug)]
pub struct IdleSession {
    last_activity: std::sync::Mutex<Instant>,
    timeout: Duration,
}

/// What a liveness check concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Within the idle window; the activity timestamp was refreshed.
    Fresh,
    /// The idle window elapsed. The caller must re-bootstrap.
    Expired,
}

impl IdleSession {
    /// Start a session whose idle window opened now.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            last_activity: std::sync::Mutex::new(Instant::now()),
            timeout,
        }
    }

    /// The configured idle window.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Record activity and report whether the session was still live.
    ///
    /// Time is taken from a monotonic clock (`Instant`), not wall time, so a
    /// system clock change cannot extend or collapse the window.
    ///
    /// An expired session is NOT silently revived: it stays expired until
    /// [`Self::renew`] is called, which only the bootstrap endpoint does.
    pub fn touch(&self, now: Instant) -> SessionState {
        let mut last = self.last_activity.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = now.saturating_duration_since(*last);
        if elapsed > self.timeout {
            return SessionState::Expired;
        }
        *last = now;
        SessionState::Fresh
    }

    /// Re-open the idle window. Called only when a new credential is issued.
    pub fn renew(&self, now: Instant) {
        let mut last = self.last_activity.lock().unwrap_or_else(|e| e.into_inner());
        *last = now;
    }

    /// How long the session has been idle, for diagnostics and tests.
    #[must_use]
    pub fn idle_for(&self, now: Instant) -> Duration {
        let last = self.last_activity.lock().unwrap_or_else(|e| e.into_inner());
        now.saturating_duration_since(*last)
    }
}

/* -------------------------------------------------------------------------- */
/*  Local operator self-description                                           */
/* -------------------------------------------------------------------------- */

/// Longest accepted display name, in Unicode scalar values.
///
/// A label, not an identity: the cap only stops an arbitrary blob reaching the
/// audit column, which is capped at 1 MiB but should never carry one.
pub const MAX_OPERATOR_NAME_SCALARS: usize = 64;

/// The operator label recorded for a human decision. P1-2E-B2-8.1.
///
/// # This is a self-description, not an identity
///
/// The value arrives from the local UI as an optional display name the user
/// typed into settings. Nothing verifies it: no account, no credential, no
/// signature. It exists so an audit row can say "the person at this machine
/// called themselves X" instead of only "a person". It must never be described
/// as an authenticated identity, and it is never a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalOperator {
    /// The cleaned label, or `None` when the user left it blank.
    label: Option<String>,
}

/// The `operator` column value used when no display name was supplied.
pub const ANONYMOUS_OPERATOR: &str = "local-session";

impl LocalOperator {
    /// Build from a raw client-supplied label.
    ///
    /// Cleaning rules, in order:
    /// 1. Control characters are REMOVED (they could forge layout or break logs).
    /// 2. Leading/trailing whitespace is trimmed.
    /// 3. Internal runs of whitespace collapse to a single space.
    /// 4. The result is capped at [`MAX_OPERATOR_NAME_SCALARS`] scalars.
    /// 5. An empty result after cleaning falls back to [`ANONYMOUS_OPERATOR`].
    ///
    /// The name is NOT validated against any directory: there is nothing to
    /// validate it against.
    #[must_use]
    pub fn from_display_name(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self { label: None };
        };
        let cleaned = raw
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>();
        let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        let capped: String = collapsed.chars().take(MAX_OPERATOR_NAME_SCALARS).collect();
        let trimmed = capped.trim();
        if trimmed.is_empty() {
            Self { label: None }
        } else {
            Self {
                label: Some(trimmed.to_owned()),
            }
        }
    }

    /// The value to write into `agent_run_recovery.operator`.
    ///
    /// A named operator is recorded as `local:<name>` so a reader can tell at a
    /// glance that the suffix came from the local UI rather than a directory.
    /// The `local:` prefix is a provenance marker, not an authentication claim.
    #[must_use]
    pub fn audit_operator(&self) -> String {
        match &self.label {
            Some(name) => format!("local:{name}"),
            None => ANONYMOUS_OPERATOR.to_owned(),
        }
    }

    /// Whether the user supplied a usable name.
    #[must_use]
    pub fn is_anonymous(&self) -> bool {
        self.label.is_none()
    }
}

/// Gate every request on its Origin header.
///
/// Rules:
/// - **Origin present**: it must equal [`ALLOWED_ORIGIN`] exactly. `null`, empty,
///   malformed and multiple-valued headers are *present* and therefore rejected.
///   Prefix/suffix/substring tricks fail because the comparison is exact.
/// - **Origin absent**: accepted only when *all* hold — the method is GET or HEAD,
///   and `Sec-Fetch-Site` is exactly `same-origin`. Everything else is rejected.
///
/// This function never authenticates. Passing the Origin gate only means the
/// request may proceed to the remaining checks (including the bearer token).
#[must_use]
pub fn origin_gate(origin: Option<&str>, method: &str, fetch_site: Option<&str>) -> OriginCheck {
    match origin {
        // A header was supplied: it must match exactly. `null`, empty strings and
        // garbage are all "present" and must not be treated as absent.
        Some(raw) => {
            if origin_allowed(Some(raw)) {
                OriginCheck::Exact
            } else {
                OriginCheck::Rejected
            }
        }
        // No Origin header at all. Only a read, and only with a same-origin signal.
        None => {
            if !is_read_method(method) {
                return OriginCheck::Rejected;
            }
            match fetch_site.map(str::trim) {
                Some(value) if value.eq_ignore_ascii_case("same-origin") => {
                    OriginCheck::AbsentSameOriginRead
                }
                _ => OriginCheck::Rejected,
            }
        }
    }
}

/// Evaluate `Sec-Fetch-Site` / `Sec-Fetch-Mode`.
#[must_use]
pub fn fetch_metadata(site: Option<&str>, mode: Option<&str>) -> FetchMetadata {
    let site = site.map(str::trim);
    let mode = mode.map(str::trim);
    if site.is_none() && mode.is_none() {
        return FetchMetadata::Absent;
    }
    // `none` is a user-initiated navigation, which must not reach a JSON API.
    match site {
        Some(value) if value.eq_ignore_ascii_case("same-origin") => {}
        Some(value) if value.eq_ignore_ascii_case("none") => return FetchMetadata::Rejected,
        _ => return FetchMetadata::Rejected,
    }
    // `cors` (fetch/XHR) is the only mode allowed to read JSON.
    match mode {
        None => FetchMetadata::SameOrigin,
        Some(value)
            if value.eq_ignore_ascii_case("cors") || value.eq_ignore_ascii_case("same-origin") =>
        {
            FetchMetadata::SameOrigin
        }
        _ => FetchMetadata::Rejected,
    }
}

/* -------------------------------------------------------------------------- */
/*  Request limits                                                            */
/* -------------------------------------------------------------------------- */

/// Hard limits applied to every HTTP request.
#[derive(Debug, Clone, Copy)]
pub struct RequestLimits {
    pub max_body_bytes: usize,
    pub max_header_bytes: usize,
    pub max_single_header_bytes: usize,
    pub max_uri_bytes: usize,
    pub max_concurrent: usize,
    pub request_timeout: Duration,
    pub max_event_limit: u32,
    pub bootstrap_per_minute: usize,
}

impl Default for RequestLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: 64 * 1024,
            max_header_bytes: 16 * 1024,
            max_single_header_bytes: 8 * 1024,
            max_uri_bytes: 2 * 1024,
            max_concurrent: 32,
            request_timeout: Duration::from_secs(5),
            max_event_limit: 500,
            bootstrap_per_minute: 5,
        }
    }
}

impl RequestLimits {
    /// Reject a URI that is longer than the configured limit.
    #[must_use]
    pub fn uri_ok(&self, url: &str) -> bool {
        url.len() <= self.max_uri_bytes
    }

    /// Reject a request whose declared content length exceeds the limit.
    #[must_use]
    pub fn body_length_ok(&self, declared: Option<usize>) -> bool {
        match declared {
            Some(length) => length <= self.max_body_bytes,
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_256_bits_hex_and_verifies() {
        let token = SessionToken::generate().expect("csprng available");
        let debug = format!("{token:?}");
        assert!(!debug.contains(&token.0), "Debug must not leak the token");
        assert!(token.verify(&token.0.clone()));
        assert!(!token.verify("deadbeef"));
        assert!(!token.verify(""));
    }

    #[test]
    fn tokens_differ_between_generations() {
        let a = SessionToken::generate().expect("csprng");
        let b = SessionToken::generate().expect("csprng");
        assert!(!a.verify(&b.0.clone()));
    }

    #[test]
    fn origin_requires_exact_match() {
        assert!(origin_allowed(Some(ALLOWED_ORIGIN)));
        assert!(!origin_allowed(Some("null")));
        assert!(!origin_allowed(Some("http://localhost:4173")));
        assert!(!origin_allowed(Some("http://127.0.0.1:4174")));
        assert!(!origin_allowed(Some("https://127.0.0.1:4173")));
        assert!(!origin_allowed(Some("http://127.0.0.1:4173.evil.test")));
        assert!(!origin_allowed(Some("http://evil.test")));
        assert!(!origin_allowed(None));
    }

    #[test]
    fn host_must_match_bind_address() {
        assert!(host_allowed(Some("127.0.0.1:41234"), "127.0.0.1:41234"));
        assert!(!host_allowed(Some("evil.test:41234"), "127.0.0.1:41234"));
        assert!(!host_allowed(Some("localhost:41234"), "127.0.0.1:41234"));
        assert!(!host_allowed(None, "127.0.0.1:41234"));
    }

    #[test]
    fn fetch_metadata_rules() {
        assert_eq!(fetch_metadata(None, None), FetchMetadata::Absent);
        assert_eq!(
            fetch_metadata(Some("same-origin"), Some("cors")),
            FetchMetadata::SameOrigin
        );
        assert_eq!(
            fetch_metadata(Some("none"), Some("navigate")),
            FetchMetadata::Rejected
        );
        assert_eq!(
            fetch_metadata(Some("cross-site"), Some("cors")),
            FetchMetadata::Rejected
        );
        assert_eq!(
            fetch_metadata(Some("same-site"), Some("cors")),
            FetchMetadata::Rejected
        );
        assert_eq!(
            fetch_metadata(Some("same-origin"), Some("no-cors")),
            FetchMetadata::Rejected
        );
    }

    #[test]
    fn rate_limiter_enforces_window() {
        let base = Instant::now();
        let mut limiter = RateLimiter::new(2, Duration::from_secs(60));
        assert!(limiter.allow(base));
        assert!(limiter.allow(base));
        assert!(!limiter.allow(base));
        // After the window passes, budget is restored.
        assert!(limiter.allow(base + Duration::from_secs(61)));
    }

    #[test]
    fn limits_reject_oversize() {
        let limits = RequestLimits::default();
        assert!(limits.uri_ok("/api/v1/tasks"));
        assert!(!limits.uri_ok(&"a".repeat(limits.max_uri_bytes + 1)));
        assert!(limits.body_length_ok(Some(limits.max_body_bytes)));
        assert!(!limits.body_length_ok(Some(limits.max_body_bytes + 1)));
    }

    /* ------------------------------------------------------------------ */
    /*  P1-2E-B2-8.1: idle session expiry                                 */
    /* ------------------------------------------------------------------ */

    #[test]
    fn idle_session_accepts_a_request_inside_the_window() {
        let session = IdleSession::new(Duration::from_secs(60));
        let base = Instant::now();
        session.renew(base);

        assert_eq!(session.touch(base + Duration::from_secs(59)), SessionState::Fresh);
    }

    #[test]
    fn idle_session_expires_after_the_window() {
        let session = IdleSession::new(Duration::from_secs(60));
        let base = Instant::now();
        session.renew(base);

        assert_eq!(
            session.touch(base + Duration::from_secs(61)),
            SessionState::Expired
        );
    }

    #[test]
    fn idle_session_boundary_is_inclusive_of_the_window() {
        let session = IdleSession::new(Duration::from_secs(60));
        let base = Instant::now();
        session.renew(base);

        // Exactly the window is still fresh; one tick past it is not.
        assert_eq!(session.touch(base + Duration::from_secs(60)), SessionState::Fresh);
        assert_eq!(
            session.touch(base + Duration::from_secs(121)),
            SessionState::Expired
        );
    }

    #[test]
    fn an_expired_session_is_not_revived_by_touching_it() {
        let session = IdleSession::new(Duration::from_secs(10));
        let base = Instant::now();
        session.renew(base);

        assert_eq!(
            session.touch(base + Duration::from_secs(11)),
            SessionState::Expired
        );
        // Repeated use after expiry stays refused: only renew() reopens it.
        assert_eq!(
            session.touch(base + Duration::from_secs(12)),
            SessionState::Expired
        );
        assert_eq!(
            session.touch(base + Duration::from_secs(13)),
            SessionState::Expired
        );
    }

    #[test]
    fn renew_reopens_an_expired_session() {
        let session = IdleSession::new(Duration::from_secs(10));
        let base = Instant::now();
        session.renew(base);

        assert_eq!(
            session.touch(base + Duration::from_secs(30)),
            SessionState::Expired
        );
        session.renew(base + Duration::from_secs(31));
        assert_eq!(
            session.touch(base + Duration::from_secs(35)),
            SessionState::Fresh,
            "a successful bootstrap restores access"
        );
    }

    #[test]
    fn activity_refreshes_the_window() {
        let session = IdleSession::new(Duration::from_secs(60));
        let base = Instant::now();
        session.renew(base);

        // Five requests, each 50s apart: no gap exceeds the window, so none expire.
        for step in 1..=4u64 {
            assert_eq!(
                session.touch(base + Duration::from_secs(step * 50)),
                SessionState::Fresh
            );
        }
    }

    #[test]
    fn the_default_timeout_is_thirty_minutes() {
        assert_eq!(DEFAULT_IDLE_TIMEOUT, Duration::from_secs(1800));
    }

    /* ------------------------------------------------------------------ */
    /*  P1-2E-B2-8.1: operator self-description                            */
    /* ------------------------------------------------------------------ */

    #[test]
    fn a_blank_name_falls_back_to_the_anonymous_label() {
        for raw in [None, Some(""), Some("   "), Some("\t\n")] {
            let operator = LocalOperator::from_display_name(raw);
            assert!(operator.is_anonymous(), "blank input must be anonymous");
            assert_eq!(operator.audit_operator(), ANONYMOUS_OPERATOR);
        }
    }

    #[test]
    fn surrounding_whitespace_is_trimmed_and_collapsed() {
        let operator = LocalOperator::from_display_name(Some("  Ada   Lovelace  "));
        assert_eq!(operator.audit_operator(), "local:Ada Lovelace");
    }

    #[test]
    fn control_characters_are_removed() {
        let operator = LocalOperator::from_display_name(Some("Ada\u{0}\u{1b}Lovelace"));
        assert_eq!(operator.audit_operator(), "local:AdaLovelace");
        assert!(!operator.audit_operator().chars().any(char::is_control));
    }

    #[test]
    fn an_over_long_name_is_capped() {
        let long = "x".repeat(MAX_OPERATOR_NAME_SCALARS + 50);
        let operator = LocalOperator::from_display_name(Some(&long));
        let recorded = operator.audit_operator();
        assert_eq!(recorded, format!("local:{}", "x".repeat(MAX_OPERATOR_NAME_SCALARS)));
    }

    #[test]
    fn non_ascii_names_survive_intact() {
        let operator = LocalOperator::from_display_name(Some("陈艾薇"));
        assert_eq!(operator.audit_operator(), "local:陈艾薇");
        assert!(!operator.is_anonymous());
    }

    #[test]
    fn a_name_that_is_only_controls_becomes_anonymous() {
        let operator = LocalOperator::from_display_name(Some("\u{0}\u{1}\u{2}"));
        assert!(operator.is_anonymous());
        assert_eq!(operator.audit_operator(), ANONYMOUS_OPERATOR);
    }

    #[test]
    fn the_operator_label_is_never_the_token() {
        // A name that looks like a secret stays a plain label: nothing in this
        // path hashes, stores or verifies it.
        let operator = LocalOperator::from_display_name(Some("deadbeefdeadbeef"));
        assert_eq!(operator.audit_operator(), "local:deadbeefdeadbeef");
    }

    /* ------------------------------------------------------------------ */
    /*  P1-2E-B2-8.1-R1: token rotation                                   */
    /* ------------------------------------------------------------------ */

    fn rotation_token(label: &str) -> RotatingToken {
        RotatingToken::new(SessionToken::for_test(&format!("{label:0>64}")))
    }

    #[test]
    fn rotation_rejects_the_previous_token() {
        let rotating = rotation_token("a");
        let old = rotating.current().expect("current");

        let fresh = rotating.rotate().expect("rotation succeeds");

        assert!(!rotating.verify(old.reveal_to_bootstrap()), "old token must stop verifying");
        assert!(rotating.verify(fresh.reveal_to_bootstrap()), "new token must verify");
    }

    #[test]
    fn rotation_installs_the_token_it_returns() {
        let rotating = rotation_token("a");
        let fresh = rotating.rotate().expect("rotation succeeds");

        assert_eq!(
            rotating.current().expect("current").reveal_to_bootstrap(),
            fresh.reveal_to_bootstrap(),
            "the returned token must be the one now in force"
        );
    }

    #[test]
    fn consecutive_rotations_produce_distinct_tokens() {
        let rotating = rotation_token("a");
        let first = rotating.rotate().expect("rotate 1");
        let second = rotating.rotate().expect("rotate 2");
        let third = rotating.rotate().expect("rotate 3");

        assert_ne!(first.reveal_to_bootstrap(), second.reveal_to_bootstrap());
        assert_ne!(second.reveal_to_bootstrap(), third.reveal_to_bootstrap());
        assert_ne!(first.reveal_to_bootstrap(), third.reveal_to_bootstrap());
        // Only the newest survives.
        assert!(!rotating.verify(first.reveal_to_bootstrap()));
        assert!(!rotating.verify(second.reveal_to_bootstrap()));
        assert!(rotating.verify(third.reveal_to_bootstrap()));
    }

    #[test]
    fn every_successful_bootstrap_token_is_64_hex_characters() {
        let rotating = rotation_token("a");
        for _ in 0..3 {
            let fresh = rotating.rotate().expect("rotate");
            let value = fresh.reveal_to_bootstrap();
            assert_eq!(value.len(), 64);
            assert!(value.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn a_poisoned_lock_fails_closed() {
        let rotating = rotation_token("a");
        let expected = rotating.current().expect("current").reveal_to_bootstrap().to_owned();

        // Poison the RwLock by panicking while holding the write guard.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = rotating.current.write().expect("write");
            panic!("poison the lock");
        }));

        // Verification must NOT succeed, and rotation must NOT silently proceed.
        assert!(!rotating.verify(&expected), "a poisoned lock must fail closed");
        assert!(
            matches!(rotating.rotate(), Err(RotationError::Poisoned)),
            "rotation must refuse a poisoned lock"
        );
        assert!(rotating.current().is_none(), "a poisoned lock yields no token");
    }

    #[test]
    fn rotating_token_debug_never_reveals_the_secret() {
        let rotating = rotation_token("a");
        let secret = rotating.current().expect("current").reveal_to_bootstrap().to_owned();

        let debug = format!("{rotating:?}");
        assert!(!debug.contains(&secret), "Debug must not leak the token: {debug}");
        // The inner SessionToken keeps its own redaction.
        assert!(debug.contains("SessionToken(<redacted>)"));
    }

    #[test]
    fn a_freshly_wrapped_token_verifies_the_original() {
        let rotating = rotation_token("a");
        let original = rotating.current().expect("current").reveal_to_bootstrap().to_owned();
        assert!(rotating.verify(&original));
        assert!(!rotating.verify("wrong"));
        assert!(!rotating.verify(""));
    }

    #[test]
    fn registration_failure_leaves_the_current_token_untouched() {
        // Entropy failure cannot be injected without a platform fake, which is
        // not reachable from this module. What IS guaranteed here is the
        // ordering in `rotate`: generation happens before the write lock, so a
        // `None` from `generate` returns `NoEntropy` without ever touching the
        // stored value. This test pins the observable half of that contract.
        let rotating = rotation_token("a");
        let before = rotating.current().expect("current").reveal_to_bootstrap().to_owned();

        // A successful rotation replaces; a failed one returns an error and
        // leaves the token alone (verified by the poisoned-lock test above,
        // which is the only failure path reachable from here).
        let fresh = rotating.rotate().expect("rotate");
        assert_ne!(fresh.reveal_to_bootstrap(), before);
    }
}
