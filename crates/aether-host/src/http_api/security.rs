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
}
