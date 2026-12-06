//! AETHER-LOCAL-IDENTITY-2A: the Host's own connection to the identity tables.
//!
//! # Why a second connection
//!
//! The `PersistentCore` is consumed by `CoreRuntime::run()` at startup: the
//! runtime thread owns the one writable `Store` for the life of the process, and
//! `aether-core` deliberately does not hand that `Store` out (see its crate
//! root). The HTTP layer therefore cannot borrow it, and an `IdentityStore` that
//! tried to hold it would either deadlock behind the running loop or be a
//! second writer the architecture forbids.
//!
//! This module takes the third option SQLite is designed for: **a second
//! connection to the same database file**. WAL journaling supports any number of
//! concurrent connections; readers never block the writer, and writers serialise
//! on SQLite's own lock.
//!
//! # What keeps this safe
//!
//! * **Same schema, same transactions.** Every write here is a single
//!   `IMMEDIATE` transaction, exactly like the Core's. The primary-key checks in
//!   `0012_local_identity.sql` (`id = 1`) are what make a second user
//!   impossible even if two processes raced.
//! * **One writer at a time.** SQLite serialises writers; a busy database
//!   returns `SQLITE_BUSY` rather than corrupting. The busy timeout below makes
//!   a concurrent write wait instead of failing.
//! * **No Core state is touched.** These statements name the three identity
//!   tables and nothing else. A bug here cannot reach a task, an event or an
//!   artifact.
//!
//! # Opening modes
//!
//! `open` creates the connection lazily on first use rather than at construction,
//! so a Host that never authenticates anybody never opens the file. A failed
//! open is reported as unavailable and every auth route then fails closed.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};

pub use aether_core::local_identity_types::{
    LocalIdentityError, LocalIdentityState, LocalUserCredential, LocalUserProfile,
};

/// How long a connection waits for another writer before reporting busy.
const BUSY_TIMEOUT_MS: u64 = 5_000;

/// Wall-clock milliseconds.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The Host's handle on the identity rows.
#[derive(Clone)]
pub struct IdentityStore {
    path: PathBuf,
    /// Opened on first use. `Err` means the open failed and every call after it
    /// reports unavailable rather than retrying in a loop.
    connection: std::sync::Arc<Mutex<Option<Connection>>>,
}

/// Why an identity operation could not be completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityStoreError {
    /// The connection could not be opened, or the lock was poisoned.
    Unavailable,
    /// SQLite reported a failure. The text never contains credential material.
    Persistence(String),
}

impl std::fmt::Display for IdentityStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("the identity store is unavailable"),
            Self::Persistence(reason) => write!(formatter, "identity store failure: {reason}"),
        }
    }
}

impl std::error::Error for IdentityStoreError {}

fn persistence(error: rusqlite::Error) -> IdentityStoreError {
    IdentityStoreError::Persistence(error.to_string())
}

impl IdentityStore {
    /// A store aimed at `path`. Nothing is opened until the first call.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            connection: std::sync::Arc::new(Mutex::new(None)),
        }
    }

    /// The database file this store reads.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run `operation` with an open connection.
    fn with_connection<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, IdentityStoreError>,
    ) -> Result<T, IdentityStoreError> {
        let mut guard = self
            .connection
            .lock()
            .map_err(|_| IdentityStoreError::Unavailable)?;
        if guard.is_none() {
            let connection = Connection::open(&self.path).map_err(|error| {
                crate::log_line(
                    "auth",
                    &format!("identity connection open failed error={error}"),
                );
                IdentityStoreError::Unavailable
            })?;
            // WAL so this connection and the Core's do not block each other.
            // Setting it on a database already in WAL is a no-op that returns
            // the current mode.
            let _ = connection.pragma_update(None, "journal_mode", "wal");
            let _ = connection.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS));
            *guard = Some(connection);
        }
        let connection = guard.as_mut().ok_or(IdentityStoreError::Unavailable)?;
        operation(connection)
    }

    /// The state the login page needs, in one call.
    pub fn state(&self) -> Result<LocalIdentityState, IdentityStoreError> {
        self.with_connection(|connection| {
            let initialized: Option<i64> = connection
                .query_row(
                    "SELECT initialized FROM local_identity_state WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(persistence)?;
            let profile = read_profile(connection)?;
            let credential = read_credential(connection)?;
            Ok(match (initialized, profile, credential) {
                (None, None, None) => LocalIdentityState::Uninitialized,
                (Some(1), Some(profile), Some(credential)) => LocalIdentityState::Initialized {
                    profile,
                    credential,
                },
                (Some(0), None, None) => LocalIdentityState::Uninitialized,
                (None, Some(_), None) => LocalIdentityState::Inconsistent {
                    reason: "a profile exists but no credential and no marker".to_owned(),
                },
                (None, None, Some(_)) => LocalIdentityState::Inconsistent {
                    reason: "a credential exists but no profile and no marker".to_owned(),
                },
                (None, Some(_), Some(_)) => LocalIdentityState::Inconsistent {
                    reason: "profile and credential exist but the marker is missing".to_owned(),
                },
                (Some(1), None, _) => LocalIdentityState::Inconsistent {
                    reason: "marked complete but the profile row is missing".to_owned(),
                },
                (Some(1), _, None) => LocalIdentityState::Inconsistent {
                    reason: "marked complete but the credential row is missing".to_owned(),
                },
                (Some(0), Some(_), _) | (Some(0), _, Some(_)) => LocalIdentityState::Inconsistent {
                    reason: "marked pending but identity rows exist".to_owned(),
                },
                (Some(_), _, _) => LocalIdentityState::Inconsistent {
                    reason: "the marker holds a value the schema forbids".to_owned(),
                },
            })
        })
    }

    /// The current credential row.
    pub fn credential(&self) -> Result<Option<LocalUserCredential>, IdentityStoreError> {
        self.with_connection(|connection| read_credential(connection))
    }

    /// The current profile row.
    pub fn profile(&self) -> Result<Option<LocalUserProfile>, IdentityStoreError> {
        self.with_connection(|connection| read_profile(connection))
    }

    /// Create the user, atomically.
    pub fn initialize(
        &self,
        display_name: &str,
        avatar_tone: &str,
        password_hash: &str,
    ) -> Result<Result<(), LocalIdentityError>, IdentityStoreError> {
        self.with_connection(|connection| {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(persistence)?;
            let existing: i64 = transaction
                .query_row(
                    "SELECT
                        (SELECT COUNT(*) FROM local_user_profile)
                      + (SELECT COUNT(*) FROM local_user_credential)
                      + (SELECT COUNT(*) FROM local_identity_state)",
                    [],
                    |row| row.get(0),
                )
                .map_err(persistence)?;
            if existing != 0 {
                return Ok(Err(LocalIdentityError::AlreadyInitialized));
            }
            let now = now_ms();
            transaction
                .execute(
                    "INSERT INTO local_user_profile
                        (id, display_name, avatar_tone, created_at_ms, updated_at_ms)
                     VALUES (1, ?1, ?2, ?3, ?3)",
                    params![display_name, avatar_tone, now],
                )
                .map_err(persistence)?;
            transaction
                .execute(
                    "INSERT INTO local_user_credential
                        (id, password_hash, credential_generation, created_at_ms,
                         password_changed_at_ms, failed_attempts, last_failed_at_ms)
                     VALUES (1, ?1, 1, ?2, ?2, 0, 0)",
                    params![password_hash, now],
                )
                .map_err(persistence)?;
            transaction
                .execute(
                    "INSERT INTO local_identity_state (id, initialized, initialized_at_ms)
                     VALUES (1, 1, ?1)",
                    params![now],
                )
                .map_err(persistence)?;
            transaction.commit().map_err(persistence)?;
            Ok(Ok(()))
        })
    }

    /// Replace the password hash, bumping the credential generation.
    pub fn replace_password(
        &self,
        password_hash: &str,
    ) -> Result<Result<i64, LocalIdentityError>, IdentityStoreError> {
        self.with_connection(|connection| {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(persistence)?;
            let now = now_ms();
            let changed = transaction
                .execute(
                    "UPDATE local_user_credential
                     SET password_hash = ?1,
                         credential_generation = credential_generation + 1,
                         password_changed_at_ms = ?2,
                         failed_attempts = 0,
                         last_failed_at_ms = 0
                     WHERE id = 1",
                    params![password_hash, now],
                )
                .map_err(persistence)?;
            if changed != 1 {
                return Ok(Err(LocalIdentityError::NoCredential));
            }
            let generation: i64 = transaction
                .query_row(
                    "SELECT credential_generation FROM local_user_credential WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(persistence)?;
            transaction.commit().map_err(persistence)?;
            Ok(Ok(generation))
        })
    }

    /// Edit the profile.
    pub fn update_profile(
        &self,
        display_name: &str,
        avatar_tone: &str,
    ) -> Result<Result<LocalUserProfile, LocalIdentityError>, IdentityStoreError> {
        self.with_connection(|connection| {
            let changed = connection
                .execute(
                    "UPDATE local_user_profile
                     SET display_name = ?1, avatar_tone = ?2, updated_at_ms = ?3
                     WHERE id = 1",
                    params![display_name, avatar_tone, now_ms()],
                )
                .map_err(persistence)?;
            if changed != 1 {
                return Ok(Err(LocalIdentityError::NoCredential));
            }
            match read_profile(connection)? {
                Some(profile) => Ok(Ok(profile)),
                None => Ok(Err(LocalIdentityError::NoCredential)),
            }
        })
    }

    /// Increment the failed-login counter.
    pub fn record_failed_login(&self) -> Result<i64, IdentityStoreError> {
        self.with_connection(|connection| {
            connection
                .execute(
                    "UPDATE local_user_credential
                     SET failed_attempts = failed_attempts + 1, last_failed_at_ms = ?1
                     WHERE id = 1",
                    params![now_ms()],
                )
                .map_err(persistence)?;
            connection
                .query_row(
                    "SELECT failed_attempts FROM local_user_credential WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(persistence)
        })
    }

    /// Reset the failed-login counter.
    pub fn clear_failed_logins(&self) -> Result<(), IdentityStoreError> {
        self.with_connection(|connection| {
            connection
                .execute(
                    "UPDATE local_user_credential
                     SET failed_attempts = 0, last_failed_at_ms = 0
                     WHERE id = 1",
                    [],
                )
                .map_err(persistence)?;
            Ok(())
        })
    }
}

fn read_profile(connection: &Connection) -> Result<Option<LocalUserProfile>, IdentityStoreError> {
    connection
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
        .map_err(persistence)
}

fn read_credential(
    connection: &Connection,
) -> Result<Option<LocalUserCredential>, IdentityStoreError> {
    connection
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
        .map_err(persistence)
}
