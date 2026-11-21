# ADR-053 — Process-Scoped Writer Ownership and Store Quarantine

**Status:** ACCEPTED — architecture decision only; implementation NOT AUTHORIZED.
**Date:** 2026-11-21
**Accepted by:** CTO Full Technical Authority (P2.1-B4b-R1)
**Phase accepted:** P2.1-B4b-R1 Final Architecture Decision Reconciliation
**Supersedes (partial):** lock-release-timing clause of ADR-044
*Single-Instance Writer Ownership*. ADR-044 text is retained; its other
constraints continue via §2.3.
**Related:** ADR-001, ADR-005, ADR-013, ADR-014, ADR-042, ADR-043, ADR-045,
ADR-047, ADR-048, ADR-049, ADR-052.

> Acceptance is an architecture decision. It does **not** implement anything and
> does not make any invariant IMPLEMENTED or TESTED. Current code still releases
> the writer lock from `Store::close`
> (`crates/aether-core/src/core_loop/persistence/sqlite.rs:704-707`) and can
> release it through `Store` drop; B4c must change that under separate
> authorization.

---

## 1. Context

P2.1-B4b established that SQLite close observability cannot safely authorize
WriterLock release:

- `sqlite3OsClose` discards `xClose` (`sqlite3.c:27747-27752`);
  `sqlite3BtreeClose` and `sqlite3PagerClose` return `SQLITE_OK` regardless
  (`76212`, `63723`).
- `sqlite3_close_v2` may return `SQLITE_OK` while finalization is deferred
  (`190145-190154`, `190268-190279`; B2-B R3/R4/R5).
- ATTACH and main share `SQLITE_OPEN_MAIN_DB` (`192515-192516`,
  `126549-126550`; B2-B F01/R1).
- SHM is process-wide shared and its OS close results are discarded
  (`52615-52645`, `52861`, `52696`, `52701`; B2-B F04/F05).
- Per-file close evidence is feasible (B2-A F01–F09/F11) but connection-wide
  completeness is BLOCKED (B2-B).

The existing `Store` owns the final WriterLock and drops it on close success
(`sqlite.rs:77`, `704-707`), and the platform guard releases in `Drop`
(`aether-platform-api/src/lib.rs:17-19`;
`aether-platform-windows/src/lib.rs:48-57`). That makes the only writer
exclusion depend on evidence B4b could not prove.

**Decision:** separate WriterLock lifetime from SQLite connection and Store
lifetime. WriterLock lives as long as the Core process.

---

## 2. Decision

### 2.1 Writer ownership

1. The **Core process** is the final owner of the WriterLock for one System
   Database.
2. A process-level owner inside Core holds the sole final guard. It is not
   owned by `Store`, `sqlite3`, or a `rusqlite::Connection`.
3. `Store` holds only a non-owning `WriterLeaseView`/capability. It cannot
   clone, transfer, or release final ownership.
4. `Store::close()` must not release the final WriterLock.
5. `Store::drop()` must not release the final WriterLock.
6. Ordinary Store lifecycle and WriterLock lifecycle are fully separated.
7. The final WriterLock is released **only** by Core process termination, when
   Windows reclaims the process's HANDLE.

### 2.2 Final release condition and shutdown

The only final release condition is **Core process termination / OS handle
reclamation**. `SHUTTING_DOWN` does not release the lock.

Core shutdown semantics:

1. Enter irreversible `SHUTTING_DOWN`.
2. Reject new business commands.
3. Reject new Store creation.
4. Reject new Dispatch.
5. Complete allowed Store close, or quarantine.
6. Keep the process-level WriterLock held.
7. Terminate the Core process.
8. OS reclaims the WriterLock HANDLE.

If the process stays alive for diagnostics:

- the WriterLock remains held;
- business writes must not resume;
- creating a new Store must not restore business service;
- only explicitly authorized diagnostics and controlled shutdown are allowed.

"Shutdown started" must never be interpreted as permission to release the lock.

### 2.3 Non-conflicting ADR-044 constraints carried forward

The following ADR-044 constraints remain normative through this ADR:
exclusive OS handle on `<db>.aether-lock`, no `FILE_SHARE_DELETE`, failed
acquisition refuses a writable open, lock-file existence is not a lock, and
delete/replace while held must be blocked.

### 2.4 Store quarantine

A Store enters `Quarantined` when any of the following holds:

- SQLite close returned an error or an unprovable result;
- VFS close evidence is failed, missing, or contradictory;
- close diagnostic registry overflowed, failed allocation, or lost records;
- connection finalization is incomplete (statement/BLOB/backup/zombie);
- database identity, epoch, schema, or integrity evidence is insufficient;
- persistence lifecycle safety cannot be proven.

While quarantined:

1. business reads and writes are rejected;
2. no new Store in the same process may bypass the quarantine;
3. the process-level WriterLock remains held;
4. only diagnostics, controlled shutdown, and authorized recovery are allowed;
5. `Committed`/`DefinitelyNotCommitted` are not rewritten (ADR-047).

### 2.5 Process termination and restart

1. Windows reclaims process handles after normal or abnormal termination.
2. OS handle reclamation is not proof of SQLite consistency.
3. Process exit is not proof that an external operation did not execute.
4. A new Core must establish a new Core Epoch, verify writer ownership, verify
   database identity, verify schema/integrity prerequisites, and pass the
   Recovery Barrier before business writes resume.
5. Old in-memory receipts are not persistent recovery evidence.
6. No exactly-once claim is introduced.

### 2.6 SQLite fork scope

1. Same-handle identity evidence remains desirable diagnostic, not lock-release
   authority.
2. File Instance Generation remains diagnostic.
3. Per-file close diagnostics are optional.
4. Connection-wide Close Receipt is not a WriterLock release condition.
5. SHM connection association is not a production prerequisite.
6. No unbounded xClose coverage audit is required for B4c.

---

## 3. Mandatory invariants and status

Status: **ACCEPTED DESIGN** (decision), **DOCUMENTED**, **IMPLEMENTED**,
**TESTED**. Acceptance alone is never IMPLEMENTED/TESTED.

| # | Invariant | Decision status | Implementation status |
|---|---|---|---|
| 1 | Core Process owns WriterLock | ACCEPTED DESIGN | NOT IMPLEMENTED |
| 2 | Store close cannot release WriterLock | ACCEPTED DESIGN | CONTRADICTED by current code; NOT IMPLEMENTED |
| 3 | Quarantined Store cannot accept business commands | ACCEPTED DESIGN | Existing generic Store quarantine; B4b conditions not wired |
| 4 | Same-process Store recreation cannot bypass quarantine | ACCEPTED DESIGN | NOT IMPLEMENTED |
| 5 | New Core always receives a new Core Epoch | ACCEPTED DESIGN | Existing writable-open epoch bump; process-level Core semantics NOT TESTED |
| 6 | OS handle release is not database consistency proof | ACCEPTED / DOCUMENTED | No implementation needed |
| 7 | Process exit is not external non-execution proof | ACCEPTED / DOCUMENTED | No implementation needed |
| 8 | Recovery Barrier mandatory before business writes | ACCEPTED DESIGN | NOT IMPLEMENTED |
| 9 | No exactly-once claims | ACCEPTED / DOCUMENTED | ADR-008/036/047 unchanged |
| 10 | Unknown evidence fails closed | ACCEPTED DESIGN | Partial in Store quarantine; B4b evidence not wired |

---

## 4. Relationship to ADRs

| ADR | Relationship | Conflict |
|---|---|---|
| ADR-001 single Core process | Supports one process owner | No |
| ADR-005 single-writer | Preserved/strengthened | No |
| ADR-013 Core Loop sole committer | Unchanged | No |
| ADR-014 quarantine | Extended | No |
| ADR-042 Store lifecycle | Explicit close retained; lock ownership separated | No |
| ADR-043 identity evidence | Diagnostic/startup prerequisite, not release proof | No |
| **ADR-044 single-instance writer ownership** | Lock-release timing superseded; other constraints carried forward in §2.3 | **Partial supersession — see §5** |
| ADR-045 Core Epoch | Required at restart | No |
| ADR-047 commit/close independence | Retained | No |
| ADR-048 safe adapter | Process owner stays caller-safe | No |
| ADR-049/050/051 recovery authorization | Unchanged | No |
| ADR-052 historical proposal | No interaction | No |

---

## 5. Supersession record

**Scope of supersession:** only ADR-044's clause that the WriterLock is
"released after the close receipt". The remainder of ADR-044 (exclusive handle,
no share-delete, failed acquisition refuses writable open, lock-file existence
is not a lock) continues and is incorporated in §2.3.

**ADR-044 disposition:** `SUPERSEDED (partial)` in the canonical ADR index.
Its original text remains unchanged as historical record.

**Effective condition:** ADR-053 acceptance (2026-11-21, CTO authority, R1).
If ADR-053 were not accepted, this supersession would not be effective; it is
accepted, so the partial supersession is effective.

**Not superseded:** ADR-042, ADR-047, ADR-048, ADR-049–051, ADR-052; no
accepted ADR was rewritten.

---

## 6. Consequences

- WriterLock no longer depends on unprovable SQLite close evidence.
- Store can quarantine while the process keeps writer exclusion.
- B4c must add a process-level owner, borrowed lease, Core quarantine gate,
  irreversible shutdown state, and startup fencing.
- Cross-process crash tests are required; if the environment cannot kill a
  detached process, those tests are BLOCKED, not simulated-PASS.
- The decision does not stop non-cooperating external SQLite writers or
  same-user tampering; those remain controlled/limited by the risk register and
  deployment assumptions, not claimed solved.

---

## 7. Non-goals

No implementation; no Connection-wide registry/receipt; no Recovery Gate or
RecoveryConnection implementation; no claim of SQLite consistency after process
death; no exactly-once; no claim of complete close observability; no claim that a
lock file stops arbitrary third-party writers.

---

## 8. Acceptance

Accepted as architecture on 2026-11-21. Implementation remains unauthorized.
B4c may begin only under separate authorization and must implement the
invariants with test evidence; ADR acceptance is not implementation evidence.
