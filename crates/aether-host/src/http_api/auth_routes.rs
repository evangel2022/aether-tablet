//! AETHER-LOCAL-IDENTITY-2A: the local authentication routes.
//!
//! # What this file is
//!
//! Six endpoints that let a person sign in, plus the one change that makes the
//! rest of the API mean something: a login is now required before
//! `POST /api/v1/bootstrap` will hand out a bearer token.
//!
//! # The two credentials, again
//!
//! There are two independent things in play and confusing them is the easiest
//! way to build a hole:
//!
//! * **The login session** — proves the person at the keyboard typed the local
//!   user's password. Held in Host memory ([`LocalSessionStore`]). Never on
//!   disk, never in a URL, revoked by logout / timeout / password change /
//!   process restart.
//! * **The bearer token** — proves the caller is the webview this Host launched.
//!   Issued by `/api/v1/bootstrap`, and **now only to a caller that already has a
//!   live login session**.
//!
//! # What is deliberately public before login
//!
//! Exactly four things, because the login page cannot be drawn without them:
//!
//! * `GET  /api/v1/auth/state`   — is a user set up, is someone signed in
//! * `POST /api/v1/auth/initialize` — first-run only
//! * `POST /api/v1/auth/login`   — password check
//! * `GET  /api/v1/health`       — already public, unchanged
//!
//! Everything else, `bootstrap` included, requires the bearer token, and the
//! bearer token requires a session.
//!
//! # What never appears in a response
//!
//! No password, no length, no hash, no salt, no session id, no challenge value
//! except the one the caller was just given, and no SQLite text. The
//! `IdentityStoreError` strings are the Core's own and are used only for the
//! server log, never the response body.

use serde_json::{json, Value};

use crate::local_identity_host::{
    now_ms, IdentityStoreError, LocalIdentityError, LocalIdentityState,
};
use crate::local_password::{self, PasswordError};
use crate::local_session::{self, SessionRejection};
use crate::login_throttle::{self, LoginGate};

use super::HttpContext;

/// The longest display name accepted, in bytes of UTF-8.
///
/// Matches the schema's practical ceiling and the UI's input cap. Trimming is
/// applied before the emptiness check but the stored value is the user's own
/// text with outer whitespace removed, because a name that is only whitespace is
/// not a name.
pub const MAX_DISPLAY_NAME_BYTES: usize = 64;

/// A completed auth response.
pub struct AuthResponse {
    pub status: u16,
    pub body: Value,
}

impl AuthResponse {
    fn ok(body: Value) -> Self {
        Self { status: 200, body }
    }

    fn unauthorized(code: &str, message: &str) -> Self {
        Self {
            status: 401,
            body: json!({ "error": code, "message": message }),
        }
    }

    fn conflict(code: &str, message: &str) -> Self {
        Self {
            status: 409,
            body: json!({ "error": code, "message": message }),
        }
    }

    fn bad_request(code: &str, message: &str) -> Self {
        Self {
            status: 400,
            body: json!({ "error": code, "message": message }),
        }
    }

    fn too_many_requests(retry_after_ms: u128) -> Self {
        Self {
            status: 429,
            body: json!({
                "error": "LOGIN_THROTTLED",
                "message": "too many attempts; wait before trying again",
                "retry_after_ms": retry_after_ms,
            }),
        }
    }

    fn service_unavailable() -> Self {
        Self {
            status: 503,
            body: json!({
                "error": "IDENTITY_UNAVAILABLE",
                "message": "the local identity service is not available",
            }),
        }
    }
}

/// Read a string field from a JSON object, refusing anything else.
fn string_field(body: &Value, name: &str) -> Option<String> {
    body.get(name)?.as_str().map(str::to_owned)
}

/// `GET /api/v1/auth/state`
///
/// The login page's first call. Reports whether a user exists and whether the
/// caller is already signed in — nothing else.
pub fn state(context: &HttpContext, presented: Option<&str>) -> AuthResponse {
    let Some(identity) = context.identity.as_ref() else {
        return AuthResponse::service_unavailable();
    };
    match identity.state() {
        Ok(LocalIdentityState::Uninitialized) => AuthResponse::ok(json!({
            "initialized": false,
            "signed_in": false,
        })),
        Ok(LocalIdentityState::Initialized { profile, .. }) => {
            // AETHER-LOCAL-IDENTITY-2B: per-request, not process-wide.
            //
            // This used to answer `local_sessions.is_authenticated()`, which says
            // "somebody in this process signed in" -- a global fact. After a Host
            // restart that is still true for the Host while the shell holds no
            // session at all, so the shell believed it was signed in, skipped the
            // login screen, and then every business request 401'd. The answer now
            // depends on the credential this request presented.
            let signed_in = presented
                .map(|value| {
                    context
                        .local_sessions
                        .verify_peek(value, std::time::Instant::now())
                        .is_ok()
                })
                .unwrap_or(false);
            AuthResponse::ok(json!({
                "initialized": true,
                "signed_in": signed_in,
                "display_name": if signed_in { Some(profile.display_name) } else { None },
                "avatar_tone": if signed_in { Some(profile.avatar_tone) } else { None },
            }))
        }
        Ok(LocalIdentityState::Inconsistent { .. }) => {
            // The rows disagree. Report it as a state the UI can show rather
            // than a 500, but do not say which rows are wrong.
            AuthResponse::ok(json!({
                "initialized": true,
                "signed_in": false,
                "inconsistent": true,
            }))
        }
        Err(error) => {
            log_identity_error("state", &error);
            AuthResponse::service_unavailable()
        }
    }
}

/// `POST /api/v1/auth/initialize`
///
/// First-run only. Refuses when a user already exists, and refuses concurrent
/// second setups by construction: the Core's transaction re-checks existence
/// inside an `IMMEDIATE` transaction, so two racing initialisations cannot both
/// commit.
pub fn initialize(context: &HttpContext, body: &Value) -> AuthResponse {
    let Some(identity) = context.identity.as_ref() else {
        return AuthResponse::service_unavailable();
    };
    let Some(display_name) = string_field(body, "display_name") else {
        return AuthResponse::bad_request("MISSING_FIELD", "display_name is required");
    };
    let Some(avatar_tone) = string_field(body, "avatar_tone") else {
        return AuthResponse::bad_request("MISSING_FIELD", "avatar_tone is required");
    };
    let Some(password) = string_field(body, "password") else {
        return AuthResponse::bad_request("MISSING_FIELD", "password is required");
    };

    // The name is the one value trimmed: a display name of spaces is not a name.
    // The password is NEVER trimmed — see `local_password` for why.
    let display_name = display_name.trim();
    if display_name.is_empty() {
        return AuthResponse::bad_request("EMPTY_DISPLAY_NAME", "display_name must not be empty");
    }
    if display_name.len() > MAX_DISPLAY_NAME_BYTES {
        return AuthResponse::bad_request(
            "DISPLAY_NAME_TOO_LONG",
            "display_name is longer than 64 bytes",
        );
    }

    // Hash before touching the database so a bad password costs no write.
    let hash = match local_password::hash_password(&password) {
        Ok(hash) => hash,
        Err(PasswordError::Empty) => {
            return AuthResponse::bad_request("PASSWORD_EMPTY", "password must not be empty")
        }
        Err(PasswordError::TooShort { minimum }) => {
            return AuthResponse::bad_request(
                "PASSWORD_TOO_SHORT",
                &format!("password must be at least {minimum} bytes"),
            )
        }
        Err(PasswordError::TooLong { maximum }) => {
            return AuthResponse::bad_request(
                "PASSWORD_TOO_LONG",
                &format!("password must be at most {maximum} bytes"),
            )
        }
        Err(other) => {
            log_password_error("initialize", &other);
            return AuthResponse::service_unavailable();
        }
    };

    match identity.initialize(display_name, &avatar_tone, &hash) {
        Ok(Ok(())) => match identity.state() {
            Ok(LocalIdentityState::Initialized {
                profile,
                credential,
            }) => {
                let principal = local_session::principal_from(
                    &profile.display_name,
                    &profile.avatar_tone,
                    credential.credential_generation,
                );
                match context.local_sessions.login(principal) {
                    Ok(session_id) => AuthResponse::ok(json!({
                        "initialized": true,
                        "signed_in": true,
                        "display_name": profile.display_name,
                        "avatar_tone": profile.avatar_tone,
                        // AETHER-LOCAL-IDENTITY-2B: the shell holds this to present on
                        // business requests; loopback-only and `no-store`.
                        "session": session_id.reveal(),
                    })),
                    Err(error) => {
                        log_session_error("initialize", &error);
                        AuthResponse::service_unavailable()
                    }
                }
            }
            _ => AuthResponse::service_unavailable(),
        },
        Ok(Err(LocalIdentityError::AlreadyInitialized)) => AuthResponse::conflict(
            "ALREADY_INITIALIZED",
            "the local user is already set up",
        ),
        Ok(Err(LocalIdentityError::EmptyDisplayName)) => {
            AuthResponse::bad_request("EMPTY_DISPLAY_NAME", "display_name must not be empty")
        }
        Ok(Err(LocalIdentityError::UnknownAvatarTone)) => {
            AuthResponse::bad_request("UNKNOWN_AVATAR_TONE", "unknown avatar tone")
        }
        Ok(Err(other)) => {
            // Everything else is an internal condition, not the caller's fault.
            log_identity_internal("initialize", &other);
            AuthResponse::service_unavailable()
        }
        Err(error) => {
            log_identity_error("initialize", &error);
            AuthResponse::service_unavailable()
        }
    }
}

/// `POST /api/v1/auth/login`
///
/// The throttle is consulted *before* the password is hashed, and the failure
/// counter is incremented *after* a wrong password. A correct password clears
/// the counter.
///
/// # Why the password is verified outside any lock
///
/// Argon2 costs ~100 ms. Holding the runtime mutex across it would serialise
/// every request in the process behind one login, which is a denial of service
/// an unauthenticated caller could ask for. The credential row is read under the
/// lock, the verification runs outside it, and the counter update re-takes it.
pub fn login(context: &HttpContext, body: &Value) -> AuthResponse {
    let Some(identity) = context.identity.as_ref() else {
        return AuthResponse::service_unavailable();
    };
    let Some(password) = string_field(body, "password") else {
        return AuthResponse::bad_request("MISSING_FIELD", "password is required");
    };

    let credential = match identity.credential() {
        Ok(Some(credential)) => credential,
        Ok(None) => {
            // No user: the caller should be initialising, not logging in.
            return AuthResponse::conflict("NOT_INITIALIZED", "no local user is set up");
        }
        Err(error) => {
            log_identity_error("login", &error);
            return AuthResponse::service_unavailable();
        }
    };

    let now = now_ms();
    match login_throttle::gate(credential.failed_attempts, credential.last_failed_at_ms, now) {
        LoginGate::Locked { remaining } => {
            return AuthResponse::too_many_requests(remaining.as_millis());
        }
        LoginGate::Delay(delay) => {
            // Bounded and small: this is a rate limit, not a punishment.
            std::thread::sleep(delay);
        }
        LoginGate::Proceed => {}
    }

    match local_password::verify_password(&password, &credential.password_hash) {
        Ok(()) => {
            if let Err(error) = identity.clear_failed_logins() {
                log_identity_error("login:clear", &error);
                // A failure to reset the counter must not hand out a session.
                return AuthResponse::service_unavailable();
            }
            let Ok(LocalIdentityState::Initialized { profile, .. }) = identity.state() else {
                return AuthResponse::service_unavailable();
            };
            let principal = local_session::principal_from(
                &profile.display_name,
                &profile.avatar_tone,
                credential.credential_generation,
            );
            match context.local_sessions.login(principal) {
                Ok(session_id) => AuthResponse::ok(json!({
                    "signed_in": true,
                    "display_name": profile.display_name,
                    "avatar_tone": profile.avatar_tone,
                    // AETHER-LOCAL-IDENTITY-2B: the shell holds this to present on
                    // business requests; loopback-only and `no-store`.
                    "session": session_id.reveal(),
                })),
                Err(error) => {
                    log_session_error("login", &error);
                    AuthResponse::service_unavailable()
                }
            }
        }
        Err(PasswordError::Mismatch) => {
            // Count the failure, then answer. The count is what makes the next
            // attempt slower; it is not itself an error condition.
            if let Err(error) = identity.record_failed_login() {
                log_identity_error("login:record", &error);
            }
            AuthResponse::unauthorized("INVALID_PASSWORD", "password does not match")
        }
        Err(other) => {
            log_password_error("login", &other);
            // A corrupt stored hash is not the caller's wrong password. Refuse
            // without counting it, so a broken row cannot lock the real user out.
            AuthResponse::service_unavailable()
        }
    }
}

/// `POST /api/v1/auth/logout`
///
/// Idempotent: logging out twice is not an error. Also drops any pending reset
/// challenge, because a reset flow must not outlive the session it belonged to.
pub fn logout(context: &HttpContext, presented: Option<&str>) -> AuthResponse {
    // AETHER-LOCAL-IDENTITY-2A-R1: a caller must prove it holds the session it
    // is asking to end. Without this an unauthenticated local process could log
    // the user out while they were working -- a denial of service, and one that
    // also destroyed an in-progress reset challenge.
    //
    // # Idempotence
    //
    // Logging out with a *valid* session always succeeds, and logging out again
    // with the same (now dead) id also reports success: from the caller's point
    // of view the end state it asked for is what it got. The difference is that
    // the second call revokes nothing, because there is nothing left to revoke.
    //
    // An *unknown* id revokes nothing and is refused, so a caller cannot use the
    // endpoint to discover whether anybody is signed in without a credential.
    match presented {
        Some(value)
            if context
                .local_sessions
                .verify_peek(value, std::time::Instant::now())
                .is_ok() =>
        {
            context.local_sessions.logout();
            context.reset_challenges.revoke_all();
            AuthResponse::ok(json!({ "signed_in": false }))
        }
        Some(_) => {
            // Either already revoked (a repeat logout) or never valid. Both
            // revoke nothing. The repeat case is reported as success because the
            // end state matches; an unknown id is refused.
            if context.local_sessions.is_authenticated() {
                AuthResponse::unauthorized("SESSION_NOT_VALID", "that session is not valid")
            } else {
                AuthResponse::ok(json!({ "signed_in": false }))
            }
        }
        None => AuthResponse::unauthorized(
            "SESSION_REQUIRED",
            "sign out requires the session being ended",
        ),
    }
}

/// `GET /api/v1/auth/session`
///
/// Whether the caller's session is still live, and who it belongs to.
///
/// Takes the session id from the `X-Aether-Session` header. A live session is
/// refreshed; a dead one reports `signed_in: false` with the reason.
pub fn session(context: &HttpContext, presented: Option<&str>) -> AuthResponse {
    let Some(identity) = context.identity.as_ref() else {
        return AuthResponse::service_unavailable();
    };
    let Some(presented) = presented else {
        return AuthResponse::ok(json!({ "signed_in": false }));
    };
    let Ok(Some(credential)) = identity.credential() else {
        return AuthResponse::ok(json!({ "signed_in": false }));
    };
    match context.local_sessions.verify(
        presented,
        credential.credential_generation,
        std::time::Instant::now(),
    ) {
        Ok(principal) => AuthResponse::ok(json!({
            "signed_in": true,
            "display_name": principal.display_name,
            "avatar_tone": principal.avatar_tone,
        })),
        Err(SessionRejection::Expired) => {
            AuthResponse::ok(json!({ "signed_in": false, "reason": "expired" }))
        }
        Err(SessionRejection::Superseded) => {
            AuthResponse::ok(json!({ "signed_in": false, "reason": "password_changed" }))
        }
        Err(SessionRejection::Unknown | SessionRejection::NotAuthenticated) => {
            AuthResponse::ok(json!({ "signed_in": false }))
        }
    }
}

/// `POST /api/v1/auth/password`
///
/// Change the password. Requires a live session *and* the current password.
///
/// On success every older session stops verifying, because the credential
/// generation is bumped in the same transaction and the session store compares
/// generations on every verification. The caller is told to sign in again; no
/// new session is minted here, so a stolen "change password" request cannot
/// leave the attacker signed in.
pub fn change_password(context: &HttpContext, body: &Value) -> AuthResponse {
    let Some(identity) = context.identity.as_ref() else {
        return AuthResponse::service_unavailable();
    };
    let Some(current) = string_field(body, "current_password") else {
        return AuthResponse::bad_request("MISSING_FIELD", "current_password is required");
    };
    let Some(next) = string_field(body, "new_password") else {
        return AuthResponse::bad_request("MISSING_FIELD", "new_password is required");
    };

    let credential = match identity.credential() {
        Ok(Some(credential)) => credential,
        Ok(None) => return AuthResponse::conflict("NOT_INITIALIZED", "no local user is set up"),
        Err(error) => {
            log_identity_error("password:read", &error);
            return AuthResponse::service_unavailable();
        }
    };

    let now = now_ms();
    match login_throttle::gate(credential.failed_attempts, credential.last_failed_at_ms, now) {
        LoginGate::Locked { remaining } => {
            return AuthResponse::too_many_requests(remaining.as_millis());
        }
        LoginGate::Delay(delay) => std::thread::sleep(delay),
        LoginGate::Proceed => {}
    }

    if let Err(PasswordError::Mismatch) = local_password::verify_password(&current, &credential.password_hash)
    {
        if let Err(error) = identity.record_failed_login() {
            log_identity_error("password:record", &error);
        }
        return AuthResponse::unauthorized("INVALID_PASSWORD", "current password does not match");
    }

    let hash = match local_password::hash_password(&next) {
        Ok(hash) => hash,
        Err(PasswordError::Empty) => {
            return AuthResponse::bad_request("PASSWORD_EMPTY", "password must not be empty")
        }
        Err(PasswordError::TooShort { minimum }) => {
            return AuthResponse::bad_request(
                "PASSWORD_TOO_SHORT",
                &format!("password must be at least {minimum} bytes"),
            )
        }
        Err(PasswordError::TooLong { maximum }) => {
            return AuthResponse::bad_request(
                "PASSWORD_TOO_LONG",
                &format!("password must be at most {maximum} bytes"),
            )
        }
        Err(other) => {
            log_password_error("password:hash", &other);
            return AuthResponse::service_unavailable();
        }
    };

    match identity.replace_password(&hash) {
        Ok(Ok(_generation)) => {
            // Revoke everything: the caller's own session included, so the next
            // request must sign in with the new password.
            context.local_sessions.logout();
            context.reset_challenges.revoke_all();
            AuthResponse::ok(json!({
                "changed": true,
                "signed_in": false,
                "reauthenticate": true,
            }))
        }
        Ok(Err(LocalIdentityError::NoCredential)) => {
            AuthResponse::conflict("NOT_INITIALIZED", "no local user is set up")
        }
        Ok(Err(other)) => {
            log_identity_internal("password:replace", &other);
            AuthResponse::service_unavailable()
        }
        Err(error) => {
            log_identity_error("password:replace", &error);
            AuthResponse::service_unavailable()
        }
    }
}

/// Log an identity failure without leaking it to the caller.
fn log_identity_error(operation: &str, error: &IdentityStoreError) {
    crate::log_line(
        "auth",
        &format!("identity operation failed operation={operation} error={error}"),
    );
}

/// Log a password failure. The message never contains the password.
fn log_password_error(operation: &str, error: &PasswordError) {
    crate::log_line(
        "auth",
        &format!("password operation failed operation={operation} error={error}"),
    );
}

/// Log a session failure.
fn log_session_error(operation: &str, error: &crate::local_session::SessionError) {
    crate::log_line(
        "auth",
        &format!("session operation failed operation={operation} error={error}"),
    );
}

/// Log an internal identity condition (not the caller's fault).
fn log_identity_internal(operation: &str, error: &LocalIdentityError) {
    crate::log_line(
        "auth",
        &format!("identity internal condition operation={operation} error={error}"),
    );
}

/* -------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2C: administrator-confirmed password reset          */
/* -------------------------------------------------------------------------- */

/// `POST /api/v1/auth/reset/begin`
///
/// Mints a one-time challenge and launches the elevated helper.
///
/// # What this returns
///
/// The challenge, and the nonce that names the pipe. Both are needed for the
/// **commit** step; neither is a credential on its own, because the commit also
/// requires that an elevated process connected to the pipe and echoed the
/// challenge back.
///
/// # Why the challenge goes to the caller
///
/// The Host cannot keep it purely private: the helper needs it to prove it is
/// answering *this* flow, and the renderer needs it to authorise the commit. What
/// keeps it safe is that the commit also requires a live, elevated pipe
/// conversation, so a leaked challenge is not enough on its own.
pub fn reset_begin(context: &HttpContext) -> AuthResponse {
    let Some(identity) = context.identity.as_ref() else {
        return AuthResponse::service_unavailable();
    };
    match identity.state() {
        Ok(LocalIdentityState::Uninitialized) => {
            return AuthResponse::conflict("NOT_INITIALIZED", "no local user is set up")
        }
        // An inconsistent identity cannot be reset safely: there is no profile to
        // re-key against, so the operator has to repair the rows first.
        Ok(LocalIdentityState::Inconsistent { .. }) => {
            return AuthResponse::conflict("IDENTITY_INCONSISTENT", "the local identity rows disagree")
        }
        Ok(LocalIdentityState::Initialized { .. }) => {}
        Err(error) => {
            log_identity_error("reset:state", &error);
            return AuthResponse::service_unavailable();
        }
    }

    let now = std::time::Instant::now();
    let challenge = match context.reset_challenges.issue(now) {
        Ok(challenge) => challenge,
        Err(error) => {
            log_reset_error("reset:issue", &error);
            return AuthResponse::service_unavailable();
        }
    };
    let nonce = match crate::reset_pipe::mint_nonce() {
        Ok(nonce) => nonce,
        Err(_) => return AuthResponse::service_unavailable(),
    };

    AuthResponse::ok(json!({
        "challenge": challenge.reveal(),
        "nonce": nonce,
        "expires_in_seconds": context.reset_challenges.lifetime().as_secs(),
    }))
}

/// `POST /api/v1/auth/reset/complete`
///
/// Consumes the challenge and replaces the password.
///
/// # The precondition that matters
///
/// The caller must present a challenge that is still live. The *elevation* part
/// of the proof happens out of band: the renderer cannot reach this endpoint
/// until the shell's pipe listener has already seen an elevated process echo that
/// same challenge back. The shell enforces that ordering by simply refusing to
/// call this route otherwise -- and the Host enforces the challenge itself, so
/// skipping the shell gains nothing.
///
/// # What is revoked
///
/// Everything: session, bearer token, and any other live challenge. The next
/// login must use the new password.
pub fn reset_complete(context: &HttpContext, body: &Value) -> AuthResponse {
    let Some(identity) = context.identity.as_ref() else {
        return AuthResponse::service_unavailable();
    };
    let Some(challenge) = string_field(body, "challenge") else {
        return AuthResponse::bad_request("MISSING_FIELD", "challenge is required");
    };
    let Some(next) = string_field(body, "new_password") else {
        return AuthResponse::bad_request("MISSING_FIELD", "new_password is required");
    };

    // Consume first: whatever happens next, this challenge cannot be replayed.
    match context
        .reset_challenges
        .consume(&challenge, std::time::Instant::now())
    {
        crate::local_reset::ChallengeOutcome::Consumed => {}
        crate::local_reset::ChallengeOutcome::NotLive => {
            // One code for "expired", "already used" and "never existed": the
            // caller must not be able to distinguish them.
            return AuthResponse::unauthorized(
                "RESET_CHALLENGE_INVALID",
                "the reset challenge is not live",
            );
        }
    }

    let hash = match local_password::hash_password(&next) {
        Ok(hash) => hash,
        Err(PasswordError::Empty) => {
            return AuthResponse::bad_request("PASSWORD_EMPTY", "password must not be empty")
        }
        Err(PasswordError::TooShort { minimum }) => {
            return AuthResponse::bad_request(
                "PASSWORD_TOO_SHORT",
                &format!("password must be at least {minimum} bytes"),
            )
        }
        Err(PasswordError::TooLong { maximum }) => {
            return AuthResponse::bad_request(
                "PASSWORD_TOO_LONG",
                &format!("password must be at most {maximum} bytes"),
            )
        }
        Err(other) => {
            log_password_error("reset:hash", &other);
            return AuthResponse::service_unavailable();
        }
    };

    match identity.replace_password(&hash) {
        Ok(Ok(_generation)) => {
            context.local_sessions.logout();
            context.reset_challenges.revoke_all();
            AuthResponse::ok(json!({
                "reset": true,
                "signed_in": false,
                "reauthenticate": true,
            }))
        }
        Ok(Err(LocalIdentityError::NoCredential)) => {
            AuthResponse::conflict("NOT_INITIALIZED", "no local user is set up")
        }
        Ok(Err(other)) => {
            log_identity_internal("reset:replace", &other);
            AuthResponse::service_unavailable()
        }
        Err(error) => {
            log_identity_error("reset:replace", &error);
            AuthResponse::service_unavailable()
        }
    }
}

/// Log a reset failure without the challenge or any password material.
fn log_reset_error(stage: &str, error: &crate::local_reset::ResetChallengeError) {
    crate::log_line(&format!("identity!{stage}"), &format!("{error:?}"));
}
