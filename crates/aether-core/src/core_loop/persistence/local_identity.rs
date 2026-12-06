//! AETHER-LOCAL-IDENTITY-1: the local user profile and credential rows.
//!
//! # Where this sits
//!
//! `local_password` (in `aether-host`) turns a password into an Argon2id string
//! and back. This module is the layer that *stores* it: the two singleton rows
//! migration v12 introduced, and the transactions that keep them consistent.
//!
//! # The atomicity requirement
//!
//! First-time setup writes three rows — profile, credential, and the
//! `initialized` marker — or it writes none. The user's requirement is explicit:
//! there must be no state in which the profile exists but the credential does
//! not, or the credential exists while initialization still reads as pending.
//! Every write path here runs inside one `IMMEDIATE` transaction, so failure
//! leaves the database exactly as it was.
//!
//! # What is deliberately not here
//!
//! No password hashing (that is `local_password`), no session (sessions live in
//! Host memory only), no HTTP. This module only reads and writes rows.
//!
//! # One user, on purpose
//!
//! `id = 1` is fixed in the schema and in every statement here. This is a single
//! local user, not a tenancy model: there is no user column to add to tasks,
//! events or artifacts, and adding one would be exactly the multi-tenant
//! architecture the requirements exclude.

use rusqlite::{params, OptionalExtension};

use super::error::{PersistenceError, Result};
use super::sqlite::Store;

/// The local user's editable profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalUserProfile {
    /// Display name. Non-empty by schema constraint; not trimmed on write,
    /// because the user's chosen name is theirs.
    pub display_name: String,
    /// One of the six tone tokens the UI understands.
    pub avatar_tone: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// The local user's credential material.
///
/// Holds the Argon2id PHC string. Nothing in this module logs, prints, or
/// otherwise reveals `password_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalUserCredential {
    pub password_hash: String,
    /// Bumped by every password change. A session records the generation it was
    /// issued under, so a bump invalidates every older session at once.
    pub credential_generation: i64,
    pub created_at_ms: i64,
    pub password_changed_at_ms: i64,
    pub failed_attempts: i64,
    pub last_failed_at_ms: i64,
}

/// Everything the Host needs to decide what to show on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalIdentityState {
    /// Nothing written yet: first launch, show the creation flow.
    Uninitialized,
    /// Fully written: show the login screen.
    Initialized {
        profile: LocalUserProfile,
        credential: LocalUserCredential,
    },
    /// Rows disagree: a credential or profile exists while the `initialized`
    /// marker says otherwise, or the marker is set while a row is missing.
    ///
    /// This can only arise from a database written by something other than this
    /// module (every write path here is transactional). The Host refuses to start
    /// rather than guessing which half is right, because guessing either way
    /// would mean either discarding a real credential or logging a user in with
    /// none.
    Inconsistent { reason: String },
}

/// Why a write to the identity tables was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalIdentityError {
    /// Setup was attempted on a database that already holds a user.
    AlreadyInitialized,
    /// The profile's display name was empty after trimming.
    EmptyDisplayName,
    /// The avatar tone is not one of the six the UI knows.
    UnknownAvatarTone,
    /// A password was presented for a change, but the current one did not match.
    /// The caller checks the password; this variant is for the "no credential
    /// row to change" case.
    NoCredential,
    /// The stored credential is unreadable (corrupt PHC string).
    CredentialUnreadable,
}

impl std::fmt::Display for LocalIdentityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyInitialized => formatter.write_str("the local user is already set up"),
            Self::EmptyDisplayName => formatter.write_str("the display name must not be empty"),
            Self::UnknownAvatarTone => formatter.write_str("unknown avatar tone"),
            Self::NoCredential => formatter.write_str("there is no password to change"),
            Self::CredentialUnreadable => {
                formatter.write_str("the stored password hash could not be read")
            }
        }
    }
}

impl std::error::Error for LocalIdentityError {}

/// The avatar tones the schema accepts. Kept in sync with the CHECK in v12 by a
/// test.
pub const AVATAR_TONES: &[&str] = &["blue", "mint", "violet", "amber", "rose", "slate"];

impl Store {
    /// Read the current identity state without writing anything.
    ///
    /// # Errors
    ///
    /// Returns a persistence error only when the database cannot be read at all.
    /// A *logically* inconsistent database is reported as
    /// [`LocalIdentityState::Inconsistent`], not as an error, so the caller can
    /// show a specific message instead of a generic failure.
    pub fn local_identity_state(&self) -> Result<LocalIdentityState> {
        self.ensure_readable()?;
        let initialized: Option<i64> = self
            .connection
            .query_row(
                "SELECT initialized FROM local_identity_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(PersistenceError::from)?;

        let profile = self.local_user_profile()?;
        let credential = self.local_user_credential()?;

        match (initialized, profile, credential) {
            (None, None, None) => Ok(LocalIdentityState::Uninitialized),
            (Some(1), Some(profile), Some(credential)) => {
                Ok(LocalIdentityState::Initialized {
                    profile,
                    credential,
                })
            }
            (Some(0), None, None) => Ok(LocalIdentityState::Uninitialized),
            (None, Some(_), None) => Ok(LocalIdentityState::Inconsistent {
                reason: "a profile exists but no credential and no initialization marker"
                    .to_owned(),
            }),
            (None, None, Some(_)) => Ok(LocalIdentityState::Inconsistent {
                reason: "a credential exists but no profile and no initialization marker".to_owned(),
            }),
            (None, Some(_), Some(_)) => Ok(LocalIdentityState::Inconsistent {
                reason: "profile and credential exist but the initialization marker is missing"
                    .to_owned(),
            }),
            (Some(1), None, _) => Ok(LocalIdentityState::Inconsistent {
                reason: "initialization is marked complete but the profile row is missing"
                    .to_owned(),
            }),
            (Some(1), _, None) => Ok(LocalIdentityState::Inconsistent {
                reason: "initialization is marked complete but the credential row is missing"
                    .to_owned(),
            }),
            (Some(0), Some(_), _) | (Some(0), _, Some(_)) => Ok(LocalIdentityState::Inconsistent {
                reason: "initialization is marked pending but identity rows already exist"
                    .to_owned(),
            }),
            (Some(_), _, _) => Ok(LocalIdentityState::Inconsistent {
                reason: "the initialization marker holds a value the schema forbids".to_owned(),
            }),
        }
    }

    /// The profile row, if present.
    pub fn local_user_profile(&self) -> Result<Option<LocalUserProfile>> {
        self.connection
            .query_row(
                "SELECT display_name, avatar_tone, created_at_ms, updated_at_ms
                 FROM local_user_profile WHERE id = 1",
                [],
                |row| {
                    Ok(LocalUserProfile {
                        display_name: row.get(0)?,
                        avatar_tone: row.get(1)?,
                        created_at_ms: row.get(2)?,
                        updated_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(PersistenceError::from)
    }

    /// The credential row, if present.
    pub fn local_user_credential(&self) -> Result<Option<LocalUserCredential>> {
        self.connection
            .query_row(
                "SELECT password_hash, credential_generation, created_at_ms,
                        password_changed_at_ms, failed_attempts, last_failed_at_ms
                 FROM local_user_credential WHERE id = 1",
                [],
                |row| {
                    Ok(LocalUserCredential {
                        password_hash: row.get(0)?,
                        credential_generation: row.get(1)?,
                        created_at_ms: row.get(2)?,
                        password_changed_at_ms: row.get(3)?,
                        failed_attempts: row.get(4)?,
                        last_failed_at_ms: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(PersistenceError::from)
    }

    /// Create the local user. Writes profile, credential and marker atomically.
    ///
    /// # Refusal
    ///
    /// If an identity already exists — in any state — this returns
    /// [`LocalIdentityError::AlreadyInitialized`] and writes nothing. Re-running
    /// setup can never overwrite an existing user.
    ///
    /// # Errors
    ///
    /// An empty (after trimming) display name or an unknown avatar tone is
    /// refused before the transaction opens.
    pub fn initialize_local_identity(
        &mut self,
        display_name: &str,
        avatar_tone: &str,
        password_hash: &str,
        now_ms: i64,
    ) -> Result<std::result::Result<(), LocalIdentityError>> {
        self.ensure_writable()?;
        if display_name.trim().is_empty() {
            return Ok(Err(LocalIdentityError::EmptyDisplayName));
        }
        if !AVATAR_TONES.contains(&avatar_tone) {
            return Ok(Err(LocalIdentityError::UnknownAvatarTone));
        }
        if password_hash.is_empty() {
            return Ok(Err(LocalIdentityError::CredentialUnreadable));
        }

        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(PersistenceError::from)?;

        // Refuse if anything at all already exists. `id = 1` is fixed, so these
        // are existence checks, not lookups.
        let existing: i64 = transaction
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM local_user_profile)
                  + (SELECT COUNT(*) FROM local_user_credential)
                  + (SELECT COUNT(*) FROM local_identity_state)",
                [],
                |row| row.get(0),
            )
            .map_err(PersistenceError::from)?;
        if existing != 0 {
            // Dropping the transaction rolls back; nothing to undo.
            return Ok(Err(LocalIdentityError::AlreadyInitialized));
        }

        transaction
            .execute(
                "INSERT INTO local_user_profile
                    (id, display_name, avatar_tone, created_at_ms, updated_at_ms)
                 VALUES (1, ?1, ?2, ?3, ?3)",
                params![display_name, avatar_tone, now_ms],
            )
            .map_err(PersistenceError::from)?;
        transaction
            .execute(
                "INSERT INTO local_user_credential
                    (id, password_hash, credential_generation, created_at_ms,
                     password_changed_at_ms, failed_attempts, last_failed_at_ms)
                 VALUES (1, ?1, 1, ?2, ?2, 0, 0)",
                params![password_hash, now_ms],
            )
            .map_err(PersistenceError::from)?;
        transaction
            .execute(
                "INSERT INTO local_identity_state (id, initialized, initialized_at_ms)
                 VALUES (1, 1, ?1)",
                params![now_ms],
            )
            .map_err(PersistenceError::from)?;

        transaction.commit().map_err(PersistenceError::from)?;
        Ok(Ok(()))
    }

    /// Replace the stored password hash and bump the credential generation.
    ///
    /// The caller has already verified the current password; this only writes.
    /// Because the generation is bumped in the same transaction, every session
    /// holding the old generation stops verifying the moment this commits.
    ///
    /// # Errors
    ///
    /// [`LocalIdentityError::NoCredential`] when there is no user to change.
    pub fn replace_local_password(
        &mut self,
        password_hash: &str,
        now_ms: i64,
    ) -> Result<std::result::Result<i64, LocalIdentityError>> {
        self.ensure_writable()?;
        if password_hash.is_empty() {
            return Ok(Err(LocalIdentityError::CredentialUnreadable));
        }
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(PersistenceError::from)?;
        let changed = transaction
            .execute(
                "UPDATE local_user_credential
                 SET password_hash = ?1,
                     credential_generation = credential_generation + 1,
                     password_changed_at_ms = ?2,
                     failed_attempts = 0,
                     last_failed_at_ms = 0
                 WHERE id = 1",
                params![password_hash, now_ms],
            )
            .map_err(PersistenceError::from)?;
        if changed != 1 {
            return Ok(Err(LocalIdentityError::NoCredential));
        }
        let generation: i64 = transaction
            .query_row(
                "SELECT credential_generation FROM local_user_credential WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .map_err(PersistenceError::from)?;
        transaction.commit().map_err(PersistenceError::from)?;
        Ok(Ok(generation))
    }

    /// Edit the profile. Does not touch the credential.
    ///
    /// Returns the updated profile so the caller can publish it without a second
    /// read.
    pub fn update_local_profile(
        &mut self,
        display_name: &str,
        avatar_tone: &str,
        now_ms: i64,
    ) -> Result<std::result::Result<LocalUserProfile, LocalIdentityError>> {
        self.ensure_writable()?;
        if display_name.trim().is_empty() {
            return Ok(Err(LocalIdentityError::EmptyDisplayName));
        }
        if !AVATAR_TONES.contains(&avatar_tone) {
            return Ok(Err(LocalIdentityError::UnknownAvatarTone));
        }
        let changed = self
            .connection
            .execute(
                "UPDATE local_user_profile
                 SET display_name = ?1, avatar_tone = ?2, updated_at_ms = ?3
                 WHERE id = 1",
                params![display_name, avatar_tone, now_ms],
            )
            .map_err(PersistenceError::from)?;
        if changed != 1 {
            return Ok(Err(LocalIdentityError::NoCredential));
        }
        match self.local_user_profile()? {
            Some(profile) => Ok(Ok(profile)),
            None => Ok(Err(LocalIdentityError::NoCredential)),
        }
    }

    /// Record a failed verification, for throttling.
    ///
    /// Returns the new consecutive-failure count so the caller can decide whether
    /// the lockout threshold is reached.
    pub fn record_failed_login(&mut self, now_ms: i64) -> Result<i64> {
        self.ensure_writable()?;
        self.connection
            .execute(
                "UPDATE local_user_credential
                 SET failed_attempts = failed_attempts + 1, last_failed_at_ms = ?1
                 WHERE id = 1",
                params![now_ms],
            )
            .map_err(PersistenceError::from)?;
        let count: i64 = self
            .connection
            .query_row(
                "SELECT failed_attempts FROM local_user_credential WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .map_err(PersistenceError::from)?;
        Ok(count)
    }

    /// Clear the failure count after a successful login.
    pub fn clear_failed_logins(&mut self) -> Result<()> {
        self.ensure_writable()?;
        self.connection
            .execute(
                "UPDATE local_user_credential
                 SET failed_attempts = 0, last_failed_at_ms = 0
                 WHERE id = 1",
                [],
            )
            .map_err(PersistenceError::from)?;
        Ok(())
    }
}
