//! Process-scoped writer ownership and non-owning Store leases (B4c).
//!
//! The final guard is owned by `ProcessWriterOwner`. A `WriterLeaseView`
//! borrows the owner through an `Arc` and has no release path by itself.
//! Dropping a Store therefore cannot release the final lock while a Core/owner
//! keeps the owner alive.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aether_platform_api::{PlatformError, PlatformProvider, WriterLockGuard};

static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

/// Final, process-scoped owner of the WriterLock.
///
/// There is deliberately no public release method. The OS guard is released
/// only when the last `Arc<ProcessWriterOwner>` is dropped (normally process
/// termination) or when the owner is explicitly discarded by test infrastructure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaseError {
    AlreadyLeased,
}

#[derive(Debug)]
pub(crate) struct ProcessWriterOwner {
    owner_id: u64,
    writer_lock: Mutex<Box<dyn WriterLockGuard>>,
    lock_path: PathBuf,
    store_open: Mutex<bool>,
}

impl ProcessWriterOwner {
    /// Acquire the writer lock and create its process-level owner.
    pub(crate) fn acquire(
        platform: &dyn PlatformProvider,
        database_path: &Path,
    ) -> Result<Arc<Self>, PlatformError> {
        let writer_lock = platform.acquire_writer_lock(database_path)?;
        Ok(Arc::new(Self {
            owner_id: NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed),
            lock_path: writer_lock.lock_path().to_path_buf(),
            writer_lock: Mutex::new(writer_lock),
            store_open: Mutex::new(false),
        }))
    }

    /// The unique process-local owner identity.
    pub(crate) fn owner_id(&self) -> u64 {
        self.owner_id
    }

    /// Exact lock path held by this owner.
    pub(crate) fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Create a non-owning lease bound to this owner incarnation.
    ///
    /// At most one Store may hold a lease at a time (B4c private-cache
    /// decision). Failure is explicit and fail-closed.
    pub(crate) fn try_lease(self: &Arc<Self>) -> Result<WriterLeaseView, LeaseError> {
        let mut open = self.store_open.lock().expect("process owner poisoned");
        if *open {
            return Err(LeaseError::AlreadyLeased);
        }
        *open = true;
        Ok(WriterLeaseView {
            owner: Arc::clone(self),
            owner_id: self.owner_id,
        })
    }
}

/// Non-owning Store lease. It intentionally exposes no release method.
pub(crate) struct WriterLeaseView {
    owner: Arc<ProcessWriterOwner>,
    owner_id: u64,
}

impl WriterLeaseView {
    pub(crate) fn owner_id(&self) -> u64 {
        self.owner_id
    }

    pub(crate) fn lock_path(&self) -> &Path {
        self.owner.lock_path()
    }

    pub(crate) fn belongs_to(&self, owner: &ProcessWriterOwner) -> bool {
        self.owner_id == owner.owner_id()
    }
}

impl Drop for WriterLeaseView {
    fn drop(&mut self) {
        let mut open = self
            .owner
            .store_open
            .lock()
            .expect("process owner poisoned");
        *open = false;
    }
}

impl fmt::Debug for WriterLeaseView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WriterLeaseView")
            .field("owner_id", &self.owner_id)
            .field("lock_path", &self.lock_path())
            .finish()
    }
}

/// P1-1F-R3: keeps the process writer lock alive for as long as it is held.
///
/// # Why this exists
///
/// `RuntimeLoop` has no custom `Drop`, so Rust destroys its fields in
/// declaration order. `core: PersistentCore` is declared first and owns the last
/// `Arc<ProcessWriterOwner>`, so the OS writer lock would be released *before*
/// the `worker` field is touched. A worker thread still executing an external
/// request would then outlive its own write authority, and a second Host could
/// acquire the lock during that window (proved by the P1-1F-R2 test
/// `r2a_owner_release_versus_running_worker`).
///
/// The fix is that the worker thread itself holds a guard. The OS lock is only
/// released when the last strong `Arc` drops, so while the worker thread is alive
/// the lock stays held — regardless of when the `RuntimeLoop` was destroyed.
///
/// # What it is not
///
/// * **Not a second owner.** [`ProcessWriterOwner::acquire`] still fails while a
///   guard lives, because the OS lock is still held. The guard never calls
///   `acquire`; it holds the *same* owner the Core already took.
/// * **Not a database permission.** No `Store`, no `Connection`, no write API,
///   no lease is exposed or granted.
/// * **No release method.** Only dropping it releases the reference; there is no
///   way to force-release early.
///
/// It is `Send` (it holds only an `Arc`), so it can be moved into the worker
/// thread closure, which is exactly where it must live.
pub(crate) struct ProcessWriterOwnerGuard {
    /// The single responsibility of this type: keep the owner (and therefore the
    /// OS lock) alive. Dropped naturally when the holding thread exits.
    owner: Arc<ProcessWriterOwner>,
}

impl ProcessWriterOwnerGuard {
    /// Take a guard over an already-acquired owner.
    ///
    /// Construction is crate-internal and takes the *existing* `Arc`; it never
    /// acquires a new lock.
    pub(crate) fn new(owner: Arc<ProcessWriterOwner>) -> Self {
        Self { owner }
    }
}

impl fmt::Debug for ProcessWriterOwnerGuard {
    /// Deliberately reports only the owner identity. The `Arc` is an
    /// implementation detail and the guard grants no capability to print.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessWriterOwnerGuard")
            .field("owner_id", &self.owner.owner_id())
            .finish_non_exhaustive()
    }
}
