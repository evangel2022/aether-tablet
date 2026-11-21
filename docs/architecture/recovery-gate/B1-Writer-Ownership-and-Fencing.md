# B1-3 — Writer Ownership & Fencing Contract

Status: **PROPOSED DESIGN + FEASIBILITY EVIDENCE — no implementation**

---

## 1. Core distinction (non-negotiable)

```text
BEGIN IMMEDIATE  = SQLite write-transaction coordination
                 ≠ Core instance ownership
OS lock file present = filesystem state
                 ≠ lock acquisition
Core epoch       = durable fencing counter
                 ≠ proven unless verified INSIDE every write transaction
```

`FACT`: the current code has none of these. No lock, no mutex, no epoch table
(`FACT`: migrations 0001-0003 contain no `epoch`/`instance`/`lease` table; grep
for `LockFile|CreateMutex|epoch|fencing` in `crates/aether-core/src` returned
nothing).

---

## 2. Mechanism comparison

| Mechanism | Exclusion | Crash release | Survives delete/replace | Verdict |
|---|---|---|---|---|
| `BEGIN IMMEDIATE` | serializes writers only | yes | n/a | insufficient alone |
| Lock **file existence** | **no** | no (stale) | no | **rejected** |
| `LockFileEx` on `CreateFileW` handle (no share) | yes | **yes — OS releases on process death** | **yes — delete blocked while held (I5)** | **required component** |
| Named Mutex | yes (per session/machine) | yes (abandoned detectable) | yes | acceptable alternative |
| `sqlite3_file_control` lock | not portable, DB-specific | yes | — | not needed |
| Durable Core Epoch | fences stale writers that re-check | survives restart | yes | **required for fencing** |

### 2.1 Measured exclusion behavior

`FACT` — experiment I4 (`%TEMP%\aether-b1-exp`):

```text
feas.exe  lock      lockfile.lock   -> vol=... fileid=f043... LOCK_HELD
feas2.exe lock_try  lockfile.lock   -> second_lock_ok ... CreateFileW failed err=32 (ERROR_SHARING_VIOLATION)
```

`FACT` — experiment I5: `del /f /q lockdel.lock` while the owner holds the
exclusive handle fails with "the process cannot access the file because it is
being used by another process". ⇒ **The lock file cannot be deleted or replaced
while the lock is held.** This defeats the classic "delete the lock file ⇒ two
instances" attack when the handle is opened with `dwShareMode = FILE_SHARE_READ`.

`FACT` — experiment I2 shows a held handle with `FILE_SHARE_DELETE` **does** allow
deletion. Therefore the lock handle must **not** grant `FILE_SHARE_DELETE`.

---

## 3. Mandatory answers

### Q1. What is locked?
An OS file descriptor/handle for a dedicated lock file adjacent to the database:

```text
<db_path>.aether-lock
```

(or a Named Mutex named from a stable, non-path secret; path-derived names are
weaker because two paths can alias the same DB — see Q6).

### Q2. Held from when to when?
Acquired **before** `Store::open` (before any writable connection), released
**after** the close receipt. Never released between commands.

### Q3. Release on abnormal exit?
`FACT`: yes — the OS releases the handle when the process terminates (kernel
handle cleanup). Proven indirectly by I4/I5 semantics; process-crash release is
`NOT TESTED` in this environment (B0 noted `Process.Kill()` was denied without a
detached process).

### Q4. How does a new Core know whether an old Core is alive?
By **attempting** the exclusive open: if it succeeds, no live holder exists.

- `ERROR_SHARING_VIOLATION` (err 32) ⇒ a live process holds it ⇒ **refuse to
  start writable**.
- Success ⇒ the previous owner is gone (or never existed).

This is *not* the same as reading a PID from a file (a PID file can be stale and
is forgeable).

### Q5. How is an old Core prevented from continuing to write?
Two layers:

1. The old Core cannot reacquire the lock (it holds it until death; if it lost
   it, it must not write — enforced by the state machine).
2. **Durable epoch fencing**: every business write transaction verifies
   `expected_epoch == SELECT epoch FROM core_epoch` inside the same transaction.
   If the epoch advanced, the write aborts with `OwnershipLost`.

`FACT`: within one SQLite transaction, a `SELECT` + subsequent writes are
serialized by `BEGIN IMMEDIATE`, so the check cannot be raced by a competing
committed epoch bump — the competing actor must wait for the write lock.
This is the mechanism that makes epoch verification meaningful:

```sql
BEGIN IMMEDIATE;
SELECT epoch FROM core_epoch WHERE id = 1;      -- must equal my_epoch
UPDATE ...;                                     -- business mutations
COMMIT;
```

### Q6. How to avoid two instances from lock-file deletion/replacement?
`FACT` (I5): while the handle is held without `FILE_SHARE_DELETE`, the file
cannot be deleted. Additionally:

- use `FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM`,
- verify the lock file's own file identity (`FILE_ID_INFO`) after acquiring and
  abort if it changed,
- do **not** rely on existence checks.

Residual: an attacker with directory write permission can create a *different*
lock file at a *different* path if the DB is aliased. Mitigation: derive the
lock path from the resolved final path (I3) plus file identity, and refuse to
start if the DB's final path differs from the configured one unexpectedly.

### Q7. What happens when lock acquisition fails?
Core starts **read-only/degraded** or exits. Requirement: it must **never**
open a writable `Store`. Recommended: exit with a distinct code and a clear
message; read-only mode only if a product requirement exists.

### Q8. How does recovery take exclusive access?
Recovery is performed **in the same process that holds the lease** after the
close receipt, or by a process that acquired the lease after the previous owner
died. Recovery never runs while another live holder exists.

### Q9. How is the epoch verified inside each write transaction?
See Q5. Implementation: `CommandTransaction::apply()` first executes the epoch
check as part of the `BEGIN IMMEDIATE` transaction, and aborts with
`PersistenceError::OwnershipLost` on mismatch.

### Q10. How is "old epoch writes must fail" verified?
By construction: the epoch row is updated only in a transaction that owns the
write lock; any writer whose memoized epoch is lower will read the new value at
Q5's select and abort. `NOT TESTED` empirically — requires the writer-lease and
epoch implementation (B3/B6).

### 3.1 What the epoch does NOT do

- It does not stop a **third-party** process (not an Aether Core) from writing
  SQL directly. Only OS file ACLs / OS isolation could; out of scope.
- It does not replace SQLite's `BEGIN IMMEDIATE`.

---

## 4. Recommended contract (DESIGN)

```rust
pub(super) struct WriterLease {
    handle: OwnedLockHandle,       // OS-specific, from aether-win-platform
    identity: WriterLeaseIdentity, // lock file final path + file id
    epoch: CoreEpoch,
}

pub(super) struct CoreEpoch(u64);

impl Store {
    pub(super) fn open_with_lease(
        path: &Path,
        lease: WriterLease,
        identity: DatabaseIdentityEvidence,
    ) -> Result<Self, StoreOpenFailure>;
}
```

Invariants:

1. A writable `Store` cannot exist without a `WriterLease`.
2. `WriterLease` is not `Clone`; dropped only after close receipt.
3. `Store` records `lease.epoch`; every write tx verifies it.
4. `begin_command` fails with `OwnershipLost` if the epoch row differs.

---

## 5. Durable epoch storage (schema v4 — requires authorization)

```sql
CREATE TABLE core_epoch (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    owner_instance TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
```

Bump on every successful writable `Store` open (in its own transaction, before
migrations-dependent business work). Reading requires the write lock.

`OPEN`: whether the bump belongs to `open` or to a separate
`AcquireWriterEpoch` call; and whether a failed open must roll the epoch back.

---

## 6. Multi-user / multi-Core prerequisites

Only after these may multi-Core be considered:

1. P9 authenticated transport identity (not authorized);
2. OS-level per-database access control;
3. Epoch + lease merged into every write path (B3/B6);
4. Recovery ownership bound to authenticated identity;
5. Route D (VFS identity) for TOCTOU.

---

## 7. Verdict

| Item | Status |
|---|---|
| Single-instance strategy design | PASS |
| OS exclusion feasibility | PASS — I4/I5 executed |
| Crash release | `NOT TESTED` (could not force process kill in this audit; B0 L1) |
| Epoch fencing design | PASS (design); implementation NOT IMPLEMENTED |
| Feasible without lint/dependency change | **BLOCKED** |

**B3 Writer Ownership Implementation Readiness: BLOCKED** (requires
lint + dependency authorization; epoch requires schema v4 authorization).

---

## 8. B1.1 correction (supersedes the "all routes need FFI" claim)

`FACT` — a safe, dependency-free writer lock exists in stable Rust:

```rust
std::fs::OpenOptions::new()
    .read(true).write(true).create(true)
    .share_mode(0)               // Windows; safe method
    .open(lock_path)?;
```

Experiment `%TEMP%\aether-b1.1-exp\safe-lock` (caller `#![forbid(unsafe_code)]`)
exited 0 with:

```text
selftest_second=BLOCKED os=Some(32)
selftest_delete=BLOCKED os=Some(32)
selftest_after_kill=ACQUIRED
```

So cross-process exclusion, delete-while-held blocking and OS release on process
death are all achievable **without FFI, without a new dependency, and without
changing `unsafe_code = "forbid"`**.

Caveat for wrappers:

- `FACT` — `fs4` 1.1.0 (MIT OR Apache-2.0, rust 1.75, safe API) blocks a second
  process but with default share mode the lock file **was deletable**:
  `delete=DELETED_UNEXPECTED`. A safe wrapper must be combined with a
  no-share-mode open, or the exclusive handle alone is sufficient.
- `fd-lock` 4.0.4 (MIT OR Apache-2.0) safe API compiled; behavior not tested.

**Corrected split:**

- **B3a Writer Lock** — READY FOR AUTHORIZATION using safe std exclusive handle;
- **B3b Core Epoch** — still requires schema v4 authorization;
- no lint change needed for B3a.
