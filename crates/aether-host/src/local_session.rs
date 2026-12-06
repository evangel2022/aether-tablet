//! AETHER-LOCAL-IDENTITY-1: the local login session.
//!
//! # The two credentials, and why they are not the same
//!
//! This process already had one token: [`crate::http_api::security::RotatingToken`],
//! 256 bits from the OS CSPRNG, minted when the Host starts and handed to the
//! webview by `POST /api/v1/bootstrap`. It answers "is the caller the page this
//! Host launched". It says nothing about *who is at the keyboard*.
//!
//! A local login session is a different question and a different object:
//!
//! | | bootstrap / API token | local login session |
//! |---|---|---|
//! | Answers | "is this the app's own webview" | "has the local user typed their password" |
//! | Issued by | Host at startup | Host, only after a password verifies |
//! | Lifetime | the process | an idle window, revoked on logout/change |
//! | Persisted | no | no |
//! | Stops a local script | no | no (see below) |
//! | Stops someone at the keyboard | no | **yes** |
//!
//! # What a local session can and cannot defend against
//!
//! It defends against a person in front of an unlocked machine using the app.
//! It does **not** defend against another process on the same machine: this Host
//! listens on loopback, and a process that can open a socket can also read any
//! file the user can read. Closing that gap would need OS-level caller
//! identification, which is a different (and much larger) design. What the
//! session does do is stop the *application* from rendering or acting for an
//! unauthenticated person, and stop a replayed token from a previous run.
//!
//! # Where sessions live
//!
//! In memory, in the Host, for the lifetime of the process. A session is
//! represented by an opaque 256-bit id that is never written to disk, never
//! logged, and never included in an error body. Restarting the Host therefore
//! invalidates every session, which is the required behaviour and falls out of
//! the design rather than needing a "clear on startup" step.
//!
//! # Revocation
//!
//! Rotation, not deletion, is the primitive: the store holds at most one live
//! session, so issuing a new one (login, or a password change that re-issues)
//! makes the previous id stop verifying at the same instant. That is what makes
//! "logout", "timeout", "app restart", "password changed" and "password reset"
//! all reduce to one operation, and it removes the race in which a revoke and a
//! concurrent request could each see a different answer.

use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// Default idle window for a login session.
///
/// # ASSUMPTION
///
/// The user has not chosen a session timeout. 30 minutes matches the existing
/// bearer idle window ([`crate::http_api::security::DEFAULT_IDLE_TIMEOUT`]) so
/// the app has one timeout behaviour rather than two, and is long enough that a
/// person working in the app is never interrupted.
pub const DEFAULT_LOGIN_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Why a session could not be created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// The OS CSPRNG was unavailable. Refusing to mint a guessable id.
    NoEntropy,
    /// A lock was poisoned by a panic elsewhere. Fail closed.
    Poisoned,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEntropy => formatter.write_str("could not obtain entropy for a session"),
            Self::Poisoned => formatter.write_str("the session store is unavailable"),
        }
    }
}

impl std::error::Error for SessionError {}

/// An opaque session identifier.
///
/// `Debug` is redacted so a stray `{:?}` in a log cannot print a live credential.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionId(String);

impl std::fmt::Debug for SessionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionId(<redacted>)")
    }
}

impl SessionId {
    /// Mint a new 256-bit identifier from the OS CSPRNG.
    fn generate() -> Option<Self> {
        let mut bytes = [0_u8; 32];
        getrandom::getrandom(&mut bytes).ok()?;
        let mut hex = String::with_capacity(64);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Some(Self(hex))
    }

    /// The wire value, for the one place that has to hand it to the caller.
    ///
    /// Deliberately not a `Display` impl: printing a session id must be an
    /// explicit act, not something a format string does by accident.
    #[must_use]
    pub fn reveal(&self) -> &str {
        &self.0
    }

    /// Build from a value a caller presented. Used only by verification.
    fn from_presented(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// What a session records about the user it belongs to.
///
/// The display name and avatar are copied in at login so the UI never has to
/// re-read the database on every render, and so a profile edit is visible
/// without a session restart (the session carries a snapshot; the caller may
/// deliberately refresh it, see [`LocalSessionStore::refresh_profile`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPrincipal {
    pub display_name: String,
    pub avatar_tone: String,
    /// The credential generation this session was issued under. A password
    /// change bumps the database's generation, and
    /// [`LocalSessionStore::verify`] compares the two, so an old session stops
    /// verifying even if its id were somehow still held.
    pub credential_generation: i64,
}

/// A live session.
#[derive(Debug)]
struct SessionRecord {
    principal: SessionPrincipal,
    issued_at: Instant,
    last_seen: Instant,
}

/// Why a presented session was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRejection {
    /// No session has been issued in this process.
    NotAuthenticated,
    /// The id does not match the live one.
    Unknown,
    /// The idle window elapsed.
    Expired,
    /// The credential generation moved on (a password change or reset).
    Superseded,
}

impl std::fmt::Display for SessionRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAuthenticated => formatter.write_str("not signed in"),
            Self::Unknown => formatter.write_str("that session is no longer valid"),
            Self::Expired => formatter.write_str("the session timed out"),
            Self::Superseded => formatter.write_str("the password was changed"),
        }
    }
}

/// The single live local login session.
#[derive(Debug)]
pub struct LocalSessionStore {
    /// `None` when nobody is signed in. Held behind an `RwLock` so verification
    /// (the common path) takes a read lock and every mutation takes the write
    /// lock, which is what makes revocation atomic with respect to a concurrent
    /// request rather than racing it.
    inner: RwLock<Option<(SessionId, SessionRecord)>>,
    idle_timeout: Duration,
    /// Serialises login so two concurrent logins cannot leave two live ids.
    login_lock: Mutex<()>,
}

impl LocalSessionStore {
    /// A store with no session and the default idle window.
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_LOGIN_IDLE_TIMEOUT)
    }

    /// A store with an explicit idle window, for tests.
    #[must_use]
    pub fn with_timeout(idle_timeout: Duration) -> Self {
        Self {
            inner: RwLock::new(None),
            idle_timeout,
            login_lock: Mutex::new(()),
        }
    }

    /// The idle window this store enforces.
    #[must_use]
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Start a session for `principal`, replacing any existing one.
    ///
    /// Replacing is deliberate: this process supports one local user, so a second
    /// login is the same person signing in again, and revoking the first id is
    /// the safe reading of that.
    ///
    /// # Errors
    ///
    /// [`SessionError::NoEntropy`] when the CSPRNG fails,
    /// [`SessionError::Poisoned`] when a previous panic left the lock unusable.
    pub fn login(&self, principal: SessionPrincipal) -> Result<SessionId, SessionError> {
        // Serialise: entropy generation happens before the write lock so a slow
        // RNG call never holds it, and the login lock keeps two logins from
        // interleaving their install.
        let _login = self.login_lock.lock().map_err(|_| SessionError::Poisoned)?;
        let id = SessionId::generate().ok_or(SessionError::NoEntropy)?;
        let now = Instant::now();
        let mut guard = self.inner.write().map_err(|_| SessionError::Poisoned)?;
        *guard = Some((
            id.clone(),
            SessionRecord {
                principal,
                issued_at: now,
                last_seen: now,
            },
        ));
        Ok(id)
    }

    /// Verify a presented id, refreshing its idle window on success.
    ///
    /// `credential_generation` is the generation the caller read from the
    /// database *before* calling; passing it in lets this method notice a
    /// password change that happened without a logout.
    #[must_use]
    pub fn verify(
        &self,
        presented: &str,
        credential_generation: i64,
        now: Instant,
    ) -> Result<SessionPrincipal, SessionRejection> {
        let mut guard = self.inner.write().map_err(|_| SessionRejection::NotAuthenticated)?;
        let Some((id, record)) = guard.as_mut() else {
            return Err(SessionRejection::NotAuthenticated);
        };
        if !constant_time_eq(id.reveal().as_bytes(), presented.as_bytes()) {
            return Err(SessionRejection::Unknown);
        }
        if record.principal.credential_generation != credential_generation {
            return Err(SessionRejection::Superseded);
        }
        if now.saturating_duration_since(record.last_seen) > self.idle_timeout {
            // An expired session stays expired: the caller must log in again.
            return Err(SessionRejection::Expired);
        }
        record.last_seen = now;
        Ok(record.principal.clone())
    }

    /// Verify a presented id for a *request*, without needing the database.
    ///
    /// AETHER-LOCAL-IDENTITY-2A-R1. [`Self::verify`] takes a credential
    /// generation read from the database, which is right for a login page that
    /// has just queried it. A per-request middleware check cannot afford that
    /// read on every call, so this verifies the id and the idle window only; the
    /// generation is already baked into the session at login and a password
    /// change replaces the session outright (see [`Self::logout`]).
    ///
    /// Refreshes the idle window on success, matching `verify`: a request that
    /// was served counts as activity.
    #[must_use]
    pub fn verify_request(&self, presented: &str, now: Instant) -> Result<SessionPrincipal, SessionRejection> {
        let mut guard = self.inner.write().map_err(|_| SessionRejection::NotAuthenticated)?;
        let Some((id, record)) = guard.as_mut() else {
            return Err(SessionRejection::NotAuthenticated);
        };
        if !constant_time_eq(id.reveal().as_bytes(), presented.as_bytes()) {
            return Err(SessionRejection::Unknown);
        }
        if now.saturating_duration_since(record.last_seen) > self.idle_timeout {
            return Err(SessionRejection::Expired);
        }
        record.last_seen = now;
        Ok(record.principal.clone())
    }

    /// Verify without refreshing the idle window.
    ///
    /// Used by a request path that is only *deciding* whether to answer, and must
    /// not extend a session the user is not actively using.
    #[must_use]
    pub fn verify_peek(&self, presented: &str, now: Instant) -> Result<SessionPrincipal, SessionRejection> {
        let guard = self.inner.read().map_err(|_| SessionRejection::NotAuthenticated)?;
        let Some((id, record)) = guard.as_ref() else {
            return Err(SessionRejection::NotAuthenticated);
        };
        if !constant_time_eq(id.reveal().as_bytes(), presented.as_bytes()) {
            return Err(SessionRejection::Unknown);
        }
        if now.saturating_duration_since(record.last_seen) > self.idle_timeout {
            return Err(SessionRejection::Expired);
        }
        Ok(record.principal.clone())
    }

    /// The current principal without refreshing the idle window.
    ///
    /// Used by read-only startup decisions ("should the window open logged in");
    /// it must not extend a session the user is not actually using.
    #[must_use]
    pub fn peek(&self, now: Instant) -> Option<SessionPrincipal> {
        let guard = self.inner.read().ok()?;
        let (_, record) = guard.as_ref()?;
        if now.saturating_duration_since(record.last_seen) > self.idle_timeout {
            return None;
        }
        Some(record.principal.clone())
    }

    /// End the session. Idempotent.
    pub fn logout(&self) {
        if let Ok(mut guard) = self.inner.write() {
            *guard = None;
        }
    }

    /// Replace the snapshot the session carries, keeping the same id.
    ///
    /// Used after a profile edit so the UI shows the new name immediately
    /// without forcing a re-login.
    pub fn refresh_profile(&self, principal: SessionPrincipal) -> bool {
        let Ok(mut guard) = self.inner.write() else {
            return false;
        };
        match guard.as_mut() {
            Some((_, record)) => {
                record.principal = principal;
                true
            }
            None => false,
        }
    }

    /// Whether anybody is signed in, without refreshing anything.
    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        self.inner.read().map(|guard| guard.is_some()).unwrap_or(false)
    }

    /// How long the live session has been idle, for diagnostics.
    #[must_use]
    pub fn idle_for(&self, now: Instant) -> Option<Duration> {
        let guard = self.inner.read().ok()?;
        let (_, record) = guard.as_ref()?;
        Some(now.saturating_duration_since(record.last_seen))
    }

    /// When the live session began, for diagnostics.
    #[must_use]
    pub fn issued_for(&self, now: Instant) -> Option<Duration> {
        let guard = self.inner.read().ok()?;
        let (_, record) = guard.as_ref()?;
        Some(now.saturating_duration_since(record.issued_at))
    }
}

impl Default for LocalSessionStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Compare two byte strings without an early exit.
///
/// Duplicated from `http_api::security` on purpose: that helper is private to the
/// HTTP layer, and making it public to reuse here would widen an API for a
/// four-line function. Keeping the two in step is covered by a test on each side.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Adapt a database profile into a session principal.
#[must_use]
pub fn principal_from(
    display_name: &str,
    avatar_tone: &str,
    credential_generation: i64,
) -> SessionPrincipal {
    SessionPrincipal {
        display_name: display_name.to_owned(),
        avatar_tone: avatar_tone.to_owned(),
        credential_generation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(generation: i64) -> SessionPrincipal {
        SessionPrincipal {
            display_name: "Local user".to_owned(),
            avatar_tone: "blue".to_owned(),
            credential_generation: generation,
        }
    }

    #[test]
    fn a_login_creates_a_verifiable_session() {
        let store = LocalSessionStore::new();
        assert!(!store.is_authenticated());
        let id = store.login(principal(1)).expect("login");
        let now = Instant::now();
        assert_eq!(
            store.verify(id.reveal(), 1, now),
            Ok(principal(1)),
            "the session must verify"
        );
        assert!(store.is_authenticated());
    }

    #[test]
    fn an_unknown_id_is_rejected() {
        let store = LocalSessionStore::new();
        let _id = store.login(principal(1)).expect("login");
        assert_eq!(
            store.verify("not-the-id", 1, Instant::now()),
            Err(SessionRejection::Unknown)
        );
    }

    #[test]
    fn before_any_login_everything_is_rejected() {
        let store = LocalSessionStore::new();
        assert_eq!(
            store.verify("anything", 1, Instant::now()),
            Err(SessionRejection::NotAuthenticated)
        );
    }

    #[test]
    fn logout_makes_the_id_stop_verifying() {
        let store = LocalSessionStore::new();
        let id = store.login(principal(1)).expect("login");
        store.logout();
        assert_eq!(
            store.verify(id.reveal(), 1, Instant::now()),
            Err(SessionRejection::NotAuthenticated)
        );
        assert!(!store.is_authenticated());
        // Idempotent.
        store.logout();
    }

    #[test]
    fn a_second_login_replaces_the_first() {
        let store = LocalSessionStore::new();
        let first = store.login(principal(1)).expect("first");
        let second = store.login(principal(1)).expect("second");
        assert_ne!(first.reveal(), second.reveal(), "ids must differ");
        assert_eq!(
            store.verify(first.reveal(), 1, Instant::now()),
            Err(SessionRejection::Unknown),
            "the replaced id must stop verifying"
        );
        assert!(store.verify(second.reveal(), 1, Instant::now()).is_ok());
    }

    #[test]
    fn an_idle_session_expires() {
        let store = LocalSessionStore::with_timeout(Duration::from_millis(50));
        let id = store.login(principal(1)).expect("login");
        let later = Instant::now() + Duration::from_millis(200);
        assert_eq!(
            store.verify(id.reveal(), 1, later),
            Err(SessionRejection::Expired)
        );
        // Expiry is not silently reversed by a later call that is also past the
        // deadline.
        let later_still = later + Duration::from_millis(200);
        assert_eq!(
            store.verify(id.reveal(), 1, later_still),
            Err(SessionRejection::Expired)
        );
    }

    #[test]
    fn activity_refreshes_the_idle_window() {
        let store = LocalSessionStore::with_timeout(Duration::from_millis(100));
        let id = store.login(principal(1)).expect("login");
        // Three touches, each inside the window, keep it alive well past the
        // original deadline.
        let mut now = Instant::now();
        for _ in 0..3 {
            now += Duration::from_millis(60);
            assert!(
                store.verify(id.reveal(), 1, now).is_ok(),
                "activity must extend the session"
            );
        }
    }

    #[test]
    fn a_credential_generation_bump_supersedes_the_session() {
        let store = LocalSessionStore::new();
        let id = store.login(principal(1)).expect("login");
        assert_eq!(
            store.verify(id.reveal(), 2, Instant::now()),
            Err(SessionRejection::Superseded),
            "a password change must invalidate the old session"
        );
    }

    #[test]
    fn peek_does_not_refresh_the_idle_window() {
        let store = LocalSessionStore::with_timeout(Duration::from_millis(100));
        let id = store.login(principal(1)).expect("login");
        let now = Instant::now() + Duration::from_millis(60);
        // Two peeks inside the window must not push the deadline out.
        assert!(store.peek(now).is_some());
        assert!(store.peek(now).is_some());
        let past = Instant::now() + Duration::from_millis(150);
        assert!(store.peek(past).is_none(), "peek must not extend the session");
        // And the real verification still sees the original deadline.
        assert_eq!(
            store.verify(id.reveal(), 1, past),
            Err(SessionRejection::Expired)
        );
    }

    #[test]
    fn a_profile_refresh_keeps_the_id() {
        let store = LocalSessionStore::new();
        let id = store.login(principal(1)).expect("login");
        let renamed = SessionPrincipal {
            display_name: "Renamed".to_owned(),
            avatar_tone: "rose".to_owned(),
            credential_generation: 1,
        };
        assert!(store.refresh_profile(renamed.clone()));
        let verified = store.verify(id.reveal(), 1, Instant::now()).expect("verify");
        assert_eq!(verified, renamed);
    }

    #[test]
    fn refreshing_without_a_session_reports_false() {
        let store = LocalSessionStore::new();
        assert!(!store.refresh_profile(principal(1)));
    }

    #[test]
    fn the_session_id_is_redacted_in_debug_output() {
        let store = LocalSessionStore::new();
        let id = store.login(principal(1)).expect("login");
        let text = format!("{id:?}");
        assert!(text.contains("<redacted>"));
        assert!(!text.contains(id.reveal()));
        // And the store's own Debug does not leak it either.
        assert!(!format!("{store:?}").contains(id.reveal()));
    }

    #[test]
    fn session_ids_are_long_and_distinct() {
        let a = SessionId::generate().expect("a");
        let b = SessionId::generate().expect("b");
        assert_eq!(a.reveal().len(), 64, "256 bits as hex");
        assert_ne!(a.reveal(), b.reveal());
    }

    #[test]
    fn constant_time_eq_agrees_with_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn presented_ids_are_compared_by_value_not_identity() {
        let store = LocalSessionStore::new();
        let id = store.login(principal(1)).expect("login");
        // A separately-allocated copy of the same bytes must verify.
        let copy = SessionId::from_presented(id.reveal());
        assert!(store.verify(copy.reveal(), 1, Instant::now()).is_ok());
    }
}
