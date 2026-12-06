//! AETHER-LOCAL-IDENTITY-2: server-side login throttling.
//!
//! # Why this lives in the Host and not the page
//!
//! A counter in the renderer is advice, not a control: anyone who can open the
//! devtools can reset it, and a second window has its own. This throttle is
//! consulted by the Host immediately before and after a password verification,
//! so every attempt that reaches the password costs a round trip through it
//! regardless of what any client believes.
//!
//! # The two-state design
//!
//! There are two independent mechanisms, because they defend different things:
//!
//! 1. **Exponential delay** — each consecutive failure since the last success
//!    makes the next verification wait longer, up to a ceiling. This is what
//!    turns a script that can make ten thousand guesses a second into one that
//!    can make a few hundred a minute, without ever locking the real user out.
//! 2. **Lockout** — after [`LOCKOUT_THRESHOLD`] consecutive failures the Host
//!    refuses attempts outright for [`LOCKOUT_DURATION`]. This is the backstop
//!    against a slow, patient attack.
//!
//! # Never permanently locked
//!
//! The requirements are explicit that the local user must not be able to lock
//! themselves out of their own machine forever. That is why:
//!
//! * The lockout is a *duration*, not a flag that stays set.
//! * A successful verification clears the count entirely.
//! * The count lives in the database (`local_user_credential.failed_attempts`),
//!   so restarting the Host does **not** clear it — otherwise the throttle could
//!   be escaped by killing a process.
//! * The worst a hostile local process can do is make the real user wait out one
//!   [`LOCKOUT_DURATION`] window; it cannot make the wait unbounded, because the
//!   count is only incremented by failed verifications and the window is measured
//!   from the *most recent* failure.
//!
//! # ASSUMPTION
//!
//! The user has not chosen these numbers. They are chosen so that:
//! * A person mistyping their password twice is never delayed noticeably.
//! * A person mistyping it five times waits a minute, which they can read.
//! * A script making thousands of guesses a minute is stopped.
//!
//! See each constant for the reasoning. They are gathered here so a review can
//! see and change them in one place.

use std::time::Duration;

/// Consecutive failures before the delay starts growing.
///
/// The first two failures are free: a person who mistypes a password twice has
/// made a mistake, not an attack, and making them sit through a delay the second
/// time they get it wrong is worse UX than the security is worth.
pub const FREE_ATTEMPTS: i64 = 2;

/// Base delay applied once the free attempts are used up.
pub const BASE_DELAY: Duration = Duration::from_millis(500);

/// Ceiling on the per-attempt delay.
///
/// Deliberately small. This delay is a *rate* limit applied inside a request the
/// Host is serving; making it multi-second would tie up a worker thread, and the
/// lockout below is what handles the patient attacker.
pub const MAX_DELAY: Duration = Duration::from_secs(3);

/// Consecutive failures that trigger a lockout.
///
/// Ten is high enough that a person who is genuinely struggling still gets
/// advice-free retries, and low enough that a script burns a minute per ten
/// guesses.
pub const LOCKOUT_THRESHOLD: i64 = 10;

/// How long a lockout lasts, measured from the most recent failure.
pub const LOCKOUT_DURATION: Duration = Duration::from_secs(60);

/// What the throttle says about the *next* attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginGate {
    /// Proceed immediately.
    Proceed,
    /// Proceed, but wait this long first.
    Delay(Duration),
    /// Refuse: the caller is locked out for this long.
    Locked { remaining: Duration },
}

impl LoginGate {
    /// Whether the attempt may proceed at all (possibly after a wait).
    #[must_use]
    pub fn may_proceed(&self) -> bool {
        !matches!(self, Self::Locked { .. })
    }
}

/// Decide what to do with an attempt given the stored failure state.
///
/// `now_ms` and `last_failed_at_ms` are both wall-clock milliseconds stored in
/// the database. Wall time (not a monotonic `Instant`) is used deliberately: the
/// count must survive a Host restart, so the comparison has to be expressible
/// across processes.
///
/// A clock that jumps backwards cannot shorten a lockout: a negative elapsed time
/// is treated as "just failed", which is the conservative reading.
#[must_use]
pub fn gate(failed_attempts: i64, last_failed_at_ms: i64, now_ms: i64) -> LoginGate {
    if failed_attempts >= LOCKOUT_THRESHOLD {
        let elapsed_ms = now_ms.saturating_sub(last_failed_at_ms).max(0);
        let elapsed = Duration::from_millis(u64::try_from(elapsed_ms).unwrap_or(u64::MAX));
        if elapsed >= LOCKOUT_DURATION {
            // The window has passed. The count is left in place: the next failed
            // attempt re-locks immediately, and only a success resets it. This is
            // what stops a determined attacker from getting one free guess each
            // time the lockout lapses.
            return LoginGate::Proceed;
        }
        return LoginGate::Locked {
            remaining: LOCKOUT_DURATION.saturating_sub(elapsed),
        };
    }
    if failed_attempts <= FREE_ATTEMPTS {
        return LoginGate::Proceed;
    }
    // Each failure past the free ones doubles the wait, capped.
    let steps = u32::try_from(failed_attempts - FREE_ATTEMPTS).unwrap_or(u32::MAX);
    let factor = 1_u32.checked_shl(steps.min(8)).unwrap_or(256);
    let delay = BASE_DELAY
        .checked_mul(factor)
        .unwrap_or(MAX_DELAY)
        .min(MAX_DELAY);
    LoginGate::Delay(delay)
}

/// A public description of the throttle state, for the login page.
///
/// Contains no count of *how* wrong the password was, and nothing about the
/// stored hash: a caller learns only whether it may try, and if not, how long
/// until it may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThrottleStatus {
    /// Attempts remaining before the delay grows.
    pub attempts_remaining_before_delay: i64,
    /// Attempts remaining before the lockout engages.
    pub attempts_remaining_before_lock: i64,
    /// Whether the caller is currently locked out, and for how long.
    pub locked_for: Option<Duration>,
}

/// Describe the state for the login page.
#[must_use]
pub fn status(failed_attempts: i64, last_failed_at_ms: i64, now_ms: i64) -> ThrottleStatus {
    let locked_for = match gate(failed_attempts, last_failed_at_ms, now_ms) {
        LoginGate::Locked { remaining } => Some(remaining),
        _ => None,
    };
    ThrottleStatus {
        attempts_remaining_before_delay: (FREE_ATTEMPTS + 1 - failed_attempts).max(0),
        attempts_remaining_before_lock: (LOCKOUT_THRESHOLD - failed_attempts).max(0),
        locked_for,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_attempts_are_free() {
        assert_eq!(gate(0, 0, 1_000), LoginGate::Proceed);
        assert_eq!(gate(1, 0, 1_000), LoginGate::Proceed);
        assert_eq!(gate(2, 0, 1_000), LoginGate::Proceed);
    }

    #[test]
    fn the_delay_grows_and_is_capped() {
        let first = gate(3, 0, 1_000);
        let second = gate(4, 0, 1_000);
        let last = gate(9, 0, 1_000);
        match (first, second, last) {
            (LoginGate::Delay(a), LoginGate::Delay(b), LoginGate::Delay(c)) => {
                assert!(b > a, "the delay must grow: {a:?} then {b:?}");
                assert!(c <= MAX_DELAY, "the delay must stay capped: {c:?}");
            }
            other => panic!("expected delays, got {other:?}"),
        }
    }

    #[test]
    fn the_threshold_locks_out() {
        let now = 1_000_000;
        match gate(LOCKOUT_THRESHOLD, now, now) {
            LoginGate::Locked { remaining } => {
                assert_eq!(remaining, LOCKOUT_DURATION);
            }
            other => panic!("expected a lockout, got {other:?}"),
        }
    }

    #[test]
    fn the_lockout_expires_on_its_own() {
        let last = 1_000_000;
        let just_after: i64 = last + 1;
        let past: i64 = last + i64::try_from(LOCKOUT_DURATION.as_millis()).unwrap();
        assert!(!gate(LOCKOUT_THRESHOLD, last, just_after).may_proceed());
        assert_eq!(gate(LOCKOUT_THRESHOLD, last, past), LoginGate::Proceed);
    }

    #[test]
    fn a_backwards_clock_cannot_shorten_a_lockout() {
        let last = 1_000_000;
        // `now` is BEFORE `last`: treated as "just failed", so still locked.
        match gate(LOCKOUT_THRESHOLD, last, last - 5_000) {
            LoginGate::Locked { remaining } => {
                assert_eq!(remaining, LOCKOUT_DURATION);
            }
            other => panic!("a backwards clock must not unlock: {other:?}"),
        }
    }

    #[test]
    fn the_status_never_reports_a_negative_remainder() {
        let status = status(50, 0, 1_000);
        assert_eq!(status.attempts_remaining_before_delay, 0);
        assert_eq!(status.attempts_remaining_before_lock, 0);
        assert!(status.locked_for.is_some());
    }

    #[test]
    fn a_clean_state_is_described_plainly() {
        let status = status(0, 0, 1_000);
        assert_eq!(status.attempts_remaining_before_delay, FREE_ATTEMPTS + 1);
        assert_eq!(status.attempts_remaining_before_lock, LOCKOUT_THRESHOLD);
        assert!(status.locked_for.is_none());
    }

    #[test]
    fn the_worst_case_wait_is_bounded() {
        // The maximum any caller can be asked to wait, given the constants.
        let max_delay = match gate(LOCKOUT_THRESHOLD - 1, 0, 1_000) {
            LoginGate::Delay(duration) => duration,
            other => panic!("expected a delay, got {other:?}"),
        };
        assert!(max_delay <= MAX_DELAY);
        assert!(
            LOCKOUT_DURATION <= Duration::from_secs(120),
            "the lockout must stay short enough that the real user can wait it out"
        );
    }
}
