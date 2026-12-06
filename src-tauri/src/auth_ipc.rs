//! AETHER-LOCAL-IDENTITY-2B: Tauri authentication commands.
//!
//! # What these do
//!
//! The Tauri shell is the only component that can reach the Host before the
//! renderer has a bearer token, so the *login* calls live here: the renderer
//! asks Rust, Rust posts to the Host's `/api/v1/auth/*` routes over loopback,
//! and only a 200 comes back as success.
//!
//! # Where the session lives
//!
//! In this process, in [`AuthState`], behind a `Mutex`. It is **not** written to
//! `localStorage`, `sessionStorage`, IndexedDB, or any file; a page reload keeps
//! it only because the renderer lives inside this same process, and a Host
//! restart invalidates it because the Host forgets the session.
//!
//! # The tradeoff, stated plainly
//!
//! AETHER-LOCAL-IDENTITY-2A-R1 made `/api/v1/bootstrap` and every business route
//! require `X-Aether-Session`. The renderer issues those requests itself, so it
//! has to be able to send that header, which means the session id crosses the
//! IPC boundary. The alternative — a Rust-side HTTP proxy for every business
//! call — would keep the id entirely inside this process, but it would mean
//! rewriting the whole frontend request layer and moving protocol parsing out of
//! the renderer. Given that this is a single-user desktop app where the renderer
//! and the shell are the same trust domain (the renderer is served from a
//! loopback origin the Host allowlists), holding the id in renderer *memory* for
//! the life of the page is the smaller change with the same practical security:
//!
//! * The id is 256 bits from the OS CSPRNG and is compared in constant time.
//! * It never reaches disk, a URL, a log line, or an error body.
//! * Logout, timeout, password change, and Host restart all invalidate it, and
//!   the Host is the one that decides — the renderer cannot extend its own life.
//!
//! What this does *not* protect against is a compromised renderer. That is the
//! same exposure the bearer token already had, and closing it needs the full
//! proxy rewrite, which is a separate piece of work.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// The session id the renderer presents on business requests.
///
/// `Debug` is redacted so a stray `{:?}` cannot print it.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionId(String);

impl std::fmt::Debug for SessionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionId(<redacted>)")
    }
}

impl SessionId {
    /// The wire value, for the one place that hands it to the renderer.
    #[must_use]
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

/// The authentication state this process believes.
///
/// `session` is `None` until the Host confirms a login. Nothing here is derived
/// from what the renderer says.
#[derive(Debug, Default)]
pub struct AuthState {
    inner: Mutex<Option<SessionId>>,
}

impl AuthState {
    /// A state with nobody signed in.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a session the Host just issued.
    pub fn set(&self, session: String) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = Some(SessionId(session));
        }
    }

    /// The current session, if any.
    #[must_use]
    pub fn get(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|id| id.0.clone()))
    }

    /// Forget the session.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = None;
        }
    }

    /// Whether a session is held. Not an authority on whether the Host still
    /// accepts it: only the Host can answer that.
    #[must_use]
    pub fn is_signed_in(&self) -> bool {
        self.get().is_some()
    }
}

/// What `auth_get_state` reports to the renderer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStateView {
    /// Whether a local user exists on this machine.
    pub initialized: bool,
    /// Whether this process holds a session the Host has not yet refused.
    pub signed_in: bool,
    /// The display name, when `initialized`.
    pub display_name: Option<String>,
    /// The avatar tone token, when `initialized`.
    pub avatar_tone: Option<String>,
    /// The session id for the renderer to echo on business requests.
    ///
    /// Only present once a login has succeeded in this process. Absent means
    /// "not signed in", never "signed in but secret".
    pub session: Option<String>,
    /// A machine-readable reason the state could not be read, if that happened.
    pub problem: Option<String>,
}

/// The body `POST /api/v1/auth/state` and friends return.
#[derive(Debug, Deserialize)]
pub(crate) struct HostStateBody {
    #[serde(default)]
    pub initialized: bool,
    #[serde(default)]
    pub signed_in: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar_tone: Option<String>,
    #[serde(default)]
    pub inconsistent: bool,
}

/// The body `POST /api/v1/auth/login` returns on success.
#[derive(Debug, Deserialize)]
pub(crate) struct HostLoginBody {
    #[serde(default)]
    pub signed_in: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar_tone: Option<String>,
}

/// Build the request headers every auth call needs.
///
/// The Host allowlists one Origin and requires Fetch Metadata on mutations; the
/// renderer's own requests carry the same values, so the shell's do too.
pub(crate) fn auth_headers(extra_session: Option<&str>) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("Origin", crate::UI_ORIGIN.to_owned()),
        ("Sec-Fetch-Site", "same-origin".to_owned()),
        ("Sec-Fetch-Mode", "cors".to_owned()),
        ("Content-Type", "application/json".to_owned()),
    ];
    if let Some(session) = extra_session {
        headers.push(("X-Aether-Session", session.to_owned()));
    }
    headers
}

/// Issue one JSON request to the Host over loopback.
///
/// Reuses the same raw-socket shape as `probe_health`: there is no HTTP client
/// crate in this workspace, and one POST to a loopback port does not justify
/// adding one.
///
/// Returns `(status, body)`. A transport failure is an `Err` with a short
/// message; it never contains the request body, so a password cannot appear in
/// a diagnostic.
pub(crate) fn post_json(
    port: u16,
    path: &str,
    session: Option<&str>,
    body: &serde_json::Value,
) -> Result<(u16, serde_json::Value), String> {
    request_json("POST", port, path, session, body)
}

/// Issue one JSON request with an explicit method.
///
/// AETHER-LOCAL-IDENTITY-2B: `/api/v1/auth/state` and `/api/v1/auth/session`
/// are GET routes on the Host, so the shell cannot always use POST. Sending POST
/// to a GET route gets `NOT_FOUND`, which surfaced as "the identity service is
/// unavailable" on the first desktop run.
pub(crate) fn request_json(
    method: &str,
    port: u16,
    path: &str,
    session: Option<&str>,
    body: &serde_json::Value,
) -> Result<(u16, serde_json::Value), String> {
    use std::io::{Read as _, Write as _};
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(2))
        .map_err(|error| format!("connect failed: {error}"))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(15)));

    let payload = body.to_string();
    // A GET carries no body; sending `Content-Length: N` with an empty payload on
    // a GET would make the Host wait for bytes that never arrive.
    let has_body = method != "GET" && method != "HEAD";
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        crate::UI_ORIGIN,
        if has_body { payload.len() } else { 0 }
    );
    if let Some(session) = session {
        request = request.replacen(
            "Sec-Fetch-Mode: cors\r\n",
            &format!("Sec-Fetch-Mode: cors\r\nX-Aether-Session: {session}\r\n"),
            1,
        );
    }
    if has_body {
        request.push_str(&payload);
    }
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write failed: {error}"))?;

    let mut buffer = Vec::new();
    stream
        .read_to_end(&mut buffer)
        .map_err(|error| format!("read failed: {error}"))?;
    let text = String::from_utf8_lossy(&buffer);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| "malformed response".to_owned())?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("");
    let value = serde_json::from_str(body.trim()).unwrap_or(serde_json::Value::Null);
    Ok((status, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_state_is_signed_out() {
        let state = AuthState::new();
        assert!(!state.is_signed_in());
        assert!(state.get().is_none());
    }

    #[test]
    fn setting_and_clearing_a_session_round_trips() {
        let state = AuthState::new();
        state.set("abc123".to_owned());
        assert!(state.is_signed_in());
        assert_eq!(state.get().as_deref(), Some("abc123"));
        state.clear();
        assert!(!state.is_signed_in());
        assert!(state.get().is_none());
    }

    #[test]
    fn the_session_id_is_redacted_in_debug_output() {
        let id = SessionId("a-very-secret-session".to_owned());
        let text = format!("{id:?}");
        assert_eq!(text, "SessionId(<redacted>)");
        assert!(!text.contains("a-very-secret-session"));
    }

    #[test]
    fn auth_headers_carry_the_origin_and_fetch_metadata() {
        let headers = auth_headers(None);
        let names: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
        assert!(names.contains(&"Origin"));
        assert!(names.contains(&"Sec-Fetch-Site"));
        assert!(!names.contains(&"X-Aether-Session"));
    }

    #[test]
    fn auth_headers_include_the_session_when_given() {
        let headers = auth_headers(Some("sess-1"));
        let session = headers
            .iter()
            .find(|(name, _)| *name == "X-Aether-Session")
            .map(|(_, value)| value.as_str());
        assert_eq!(session, Some("sess-1"));
    }
}
