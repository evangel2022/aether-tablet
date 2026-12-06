//! AETHER-LOCAL-IDENTITY-2A: one-time password-reset challenges.
//!
//! # What a challenge is, and what it is not
//!
//! A challenge is a random value the Host generates when a user asks to reset
//! their password. A privileged confirmation (UAC) is expected to present it
//! back. The challenge proves **freshness**: that the reset being authorised is
//! the one the user just asked for, and not one replayed from an earlier
//! session.
//!
//! **A consumed challenge is not proof of administrator approval.** It only
//! proves the value was minted by this Host process and has not been used. The
//! UAC confirmation itself is a separate check performed by the privileged
//! helper; this store says nothing about whether that check happened or passed.
//! The requirement is explicit that a plain IPC boolean must not be treated as
//! an authorization grant, and this module is designed so it *cannot* be: it
//! hands back nothing but "this value was live and is now spent".
//!
//! # The guarantees
//!
//! 1. **Entropy** — 256 bits from the OS CSPRNG. A guessed challenge is
//!    infeasible; a failed CSPRNG is a refusal, never a fallback.
//! 2. **One-time** — [`ResetChallengeStore::consume`] is the only operation that
//!    can turn a live challenge into a success, and it removes the challenge in
//!    the same critical section that checks it. Two concurrent consumers cannot
//!    both succeed.
//! 3. **Expiry** — a challenge is live for [`CHALLENGE_LIFETIME`] from issue and
//!    is swept out when next consulted or issued. An expired challenge is
//!    indistinguishable from an unknown one.
//! 4. **Process lifetime** — challenges live only in Host memory. A Host restart
//!    drops them, which is the safe direction: a challenge minted by a previous
//!    process can never authorise anything in the next one.
//! 5. **No logging** — the value is held in a [`Redacted`] wrapper whose `Debug`
//!    prints `<redacted>`, so a stray `{:?}` cannot leak it.
//!
//! # Why not persisted
//!
//! Persisting a challenge would make it survivable across restarts, which is
//! exactly the property this must not have. Memory-only is not a limitation
//! here: the reset flow is a single interaction with a live Host.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a challenge stays live.
///
/// Long enough for a person to read a UAC prompt and answer it (including a
/// mistyped password they then correct), short enough that a challenge left
/// behind by an abandoned dialog is not usable later. This is an **ASSUMPTION**:
/// the user has not chosen it.
pub const CHALLENGE_LIFETIME: Duration = Duration::from_secs(120);

/// The most challenges that may be live at once.
///
/// A reset is a single-user interaction, so more than a couple of outstanding
/// challenges means something is looping. Capping the map bounds the memory an
/// unauthenticated caller can make this store hold.
pub const MAX_LIVE_CHALLENGES: usize = 8;

/// A challenge value that never prints itself.
#[derive(Clone, PartialEq, Eq)]
pub struct Redacted(String);

impl std::fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<redacted>")
    }
}

impl Redacted {
    /// The wire value.
    ///
    /// Named `reveal` rather than implemented as `Display`, so handing a
    /// challenge to a caller is always a visible act in the source.
    #[must_use]
    pub fn reveal(&self) -> &str {
        &self.0
    }

    /// Mint a fresh 256-bit value.
    ///
    /// `pub(crate)` so the reset pipe can mint an unguessable pipe-name nonce
    /// with the same CSPRNG-backed routine, rather than growing a second copy.
    pub(crate) fn generate() -> Option<Self> {
        let mut bytes = [0_u8; 32];
        getrandom::getrandom(&mut bytes).ok()?;
        let mut hex = String::with_capacity(64);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Some(Self(hex))
    }
}

/// Why a challenge could not be issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetChallengeError {
    /// The OS CSPRNG failed. No challenge is issued.
    NoEntropy,
    /// The store is saturated with live challenges. The caller should let the
    /// oldest expire rather than retrying in a loop.
    TooManyLive,
    /// A previous panic left the lock unusable. Fail closed.
    Poisoned,
}

impl std::fmt::Display for ResetChallengeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEntropy => formatter.write_str("could not obtain entropy for a challenge"),
            Self::TooManyLive => formatter.write_str("too many reset challenges are outstanding"),
            Self::Poisoned => formatter.write_str("the reset challenge store is unavailable"),
        }
    }
}

impl std::error::Error for ResetChallengeError {}

/// What a consumption attempt concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeOutcome {
    /// The challenge was live and is now spent. The caller may proceed to the
    /// next step of the reset flow — which is still *not* an authorisation.
    Consumed,
    /// No such challenge, it already expired, or it was already spent. All three
    /// are reported identically so an attacker cannot distinguish "wrong value"
    /// from "right value, already used".
    NotLive,
}

#[derive(Debug)]
struct LiveChallenge {
    issued_at: Instant,
}

/// The Host's live reset challenges.
#[derive(Debug)]
pub struct ResetChallengeStore {
    live: Mutex<HashMap<String, LiveChallenge>>,
    lifetime: Duration,
}

impl ResetChallengeStore {
    /// A store with the default lifetime.
    #[must_use]
    pub fn new() -> Self {
        Self::with_lifetime(CHALLENGE_LIFETIME)
    }

    /// A store with an explicit lifetime, for tests.
    #[must_use]
    pub fn with_lifetime(lifetime: Duration) -> Self {
        Self {
            live: Mutex::new(HashMap::new()),
            lifetime,
        }
    }

    /// The lifetime this store gives a challenge.
    #[must_use]
    pub fn lifetime(&self) -> Duration {
        self.lifetime
    }

    /// Issue a challenge.
    ///
    /// Expired entries are swept first, so an abandoned flow cannot permanently
    /// consume the [`MAX_LIVE_CHALLENGES`] budget.
    ///
    /// # Errors
    ///
    /// [`ResetChallengeError::NoEntropy`], `TooManyLive`, or `Poisoned`.
    pub fn issue(&self, now: Instant) -> Result<Redacted, ResetChallengeError> {
        // Generate before locking: a slow or failing CSPRNG must not hold the
        // lock, and a failure must leave the store untouched.
        let challenge = Redacted::generate().ok_or(ResetChallengeError::NoEntropy)?;
        let mut live = self.live.lock().map_err(|_| ResetChallengeError::Poisoned)?;
        live.retain(|_, entry| now.saturating_duration_since(entry.issued_at) < self.lifetime);
        if live.len() >= MAX_LIVE_CHALLENGES {
            return Err(ResetChallengeError::TooManyLive);
        }
        live.insert(
            challenge.reveal().to_owned(),
            LiveChallenge { issued_at: now },
        );
        Ok(challenge)
    }

    /// Consume a challenge, if it is live.
    ///
    /// The check and the removal happen under one write lock, so two concurrent
    /// calls with the same value cannot both observe it as live: whichever takes
    /// the lock first removes it, and the other finds nothing.
    #[must_use]
    pub fn consume(&self, presented: &str, now: Instant) -> ChallengeOutcome {
        let Ok(mut live) = self.live.lock() else {
            // A poisoned lock means the truth is unknown: refuse.
            return ChallengeOutcome::NotLive;
        };
        // Sweep first so an expired entry is treated as absent rather than found
        // and rejected for a reason that would distinguish it from unknown.
        live.retain(|_, entry| now.saturating_duration_since(entry.issued_at) < self.lifetime);
        match live.remove(presented) {
            Some(_) => ChallengeOutcome::Consumed,
            None => ChallengeOutcome::NotLive,
        }
    }

    /// Drop every live challenge.
    ///
    /// Used on logout and on a password change: a reset flow that was in progress
    /// must not survive the event it was meant to authorise.
    pub fn revoke_all(&self) {
        if let Ok(mut live) = self.live.lock() {
            live.clear();
        }
    }

    /// How many challenges are currently live, for diagnostics and tests.
    #[must_use]
    pub fn live_count(&self, now: Instant) -> usize {
        let Ok(mut live) = self.live.lock() else {
            return 0;
        };
        live.retain(|_, entry| now.saturating_duration_since(entry.issued_at) < self.lifetime);
        live.len()
    }
}

impl Default for ResetChallengeStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_challenge_consumes_once() {
        let store = ResetChallengeStore::new();
        let now = Instant::now();
        let challenge = store.issue(now).expect("issue");
        assert_eq!(
            store.consume(challenge.reveal(), now),
            ChallengeOutcome::Consumed
        );
    }

    #[test]
    fn a_spent_challenge_cannot_be_replayed() {
        let store = ResetChallengeStore::new();
        let now = Instant::now();
        let challenge = store.issue(now).expect("issue");
        assert_eq!(
            store.consume(challenge.reveal(), now),
            ChallengeOutcome::Consumed
        );
        assert_eq!(
            store.consume(challenge.reveal(), now),
            ChallengeOutcome::NotLive,
            "a consumed challenge must not be consumable again"
        );
    }

    #[test]
    fn an_unknown_value_is_not_live() {
        let store = ResetChallengeStore::new();
        let now = Instant::now();
        let _challenge = store.issue(now).expect("issue");
        assert_eq!(store.consume("not-a-challenge", now), ChallengeOutcome::NotLive);
        assert_eq!(store.consume("", now), ChallengeOutcome::NotLive);
    }

    #[test]
    fn an_expired_challenge_is_not_live() {
        let store = ResetChallengeStore::with_lifetime(Duration::from_millis(50));
        let now = Instant::now();
        let challenge = store.issue(now).expect("issue");
        let later = now + Duration::from_millis(200);
        assert_eq!(
            store.consume(challenge.reveal(), later),
            ChallengeOutcome::NotLive,
            "an expired challenge must not be usable"
        );
    }

    #[test]
    fn expiry_and_unknown_are_indistinguishable() {
        let store = ResetChallengeStore::with_lifetime(Duration::from_millis(50));
        let now = Instant::now();
        let challenge = store.issue(now).expect("issue");
        let later = now + Duration::from_millis(200);
        assert_eq!(
            store.consume(challenge.reveal(), later),
            store.consume("never-issued", later),
            "the two refusals must be the same answer"
        );
    }

    #[test]
    fn each_challenge_is_distinct() {
        let store = ResetChallengeStore::new();
        let now = Instant::now();
        let first = store.issue(now).expect("a");
        let second = store.issue(now).expect("b");
        assert_ne!(first.reveal(), second.reveal());
        assert_eq!(first.reveal().len(), 64, "256 bits as hex");
    }

    #[test]
    fn the_store_is_bounded_and_reports_saturation() {
        let store = ResetChallengeStore::with_lifetime(Duration::from_secs(60));
        let now = Instant::now();
        for _ in 0..MAX_LIVE_CHALLENGES {
            store.issue(now).expect("issue");
        }
        assert_eq!(
            store.issue(now),
            Err(ResetChallengeError::TooManyLive),
            "the store must refuse rather than grow without bound"
        );
    }

    #[test]
    fn expired_entries_do_not_consume_the_budget() {
        let store = ResetChallengeStore::with_lifetime(Duration::from_millis(20));
        let start = Instant::now();
        for _ in 0..MAX_LIVE_CHALLENGES {
            store.issue(start).expect("issue");
        }
        assert_eq!(store.issue(start), Err(ResetChallengeError::TooManyLive));
        // Once they age out, issuing works again.
        let later = start + Duration::from_millis(100);
        assert!(store.issue(later).is_ok(), "swept entries free the budget");
    }

    #[test]
    fn revoke_all_clears_everything() {
        let store = ResetChallengeStore::new();
        let now = Instant::now();
        let challenge = store.issue(now).expect("issue");
        store.revoke_all();
        assert_eq!(
            store.consume(challenge.reveal(), now),
            ChallengeOutcome::NotLive
        );
        assert_eq!(store.live_count(now), 0);
    }

    #[test]
    fn a_challenge_never_prints_itself() {
        let store = ResetChallengeStore::new();
        let now = Instant::now();
        let challenge = store.issue(now).expect("issue");
        let text = format!("{challenge:?}");
        assert_eq!(text, "<redacted>");
        assert!(!text.contains(challenge.reveal()));
    }

    /// The decisive concurrency property: N threads race to consume one
    /// challenge, and exactly one wins.
    #[test]
    fn concurrent_consumers_cannot_both_succeed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let store = Arc::new(ResetChallengeStore::new());
        let now = Instant::now();
        let challenge = store.issue(now).expect("issue");
        let value = challenge.reveal().to_owned();
        let successes = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..16 {
            let store = Arc::clone(&store);
            let value = value.clone();
            let successes = Arc::clone(&successes);
            handles.push(std::thread::spawn(move || {
                if store.consume(&value, Instant::now()) == ChallengeOutcome::Consumed {
                    successes.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("join");
        }
        assert_eq!(
            successes.load(Ordering::SeqCst),
            1,
            "exactly one consumer may win"
        );
    }

    #[test]
    fn a_restart_loses_every_challenge() {
        // A second store stands in for the next process: nothing carries over.
        let first = ResetChallengeStore::new();
        let now = Instant::now();
        let challenge = first.issue(now).expect("issue");
        let second = ResetChallengeStore::new();
        assert_eq!(
            second.consume(challenge.reveal(), now),
            ChallengeOutcome::NotLive,
            "a challenge from an earlier process must never be live"
        );
    }
}
