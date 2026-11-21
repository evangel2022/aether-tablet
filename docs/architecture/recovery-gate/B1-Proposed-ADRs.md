# B1 — Proposed ADRs (ADR-042 to ADR-047)

> **B1.3.1 numbering notice:** the proposal in this file titled
> “ADR-047 — Commit Outcome Decision Table and Replay Prohibition” is
> **renumbered ADR-052** for governance traceability. Canonical ADR-047 is
> “Commit Outcome and Store Close Semantics” in
> `B1.2-Proposed-ADR-Finalization.md`. The original text below is preserved
> unchanged as historical proposal content. See
> `P2.1-B1.3.1-ADR-Proposal-Index.md`.

Status: **ALL PROPOSED — none ACCEPTED, none implemented**

`FACT`: `docs/architecture/adr.md` currently ends at **ADR-037**. The records
below continue the sequence without renumbering or editing any existing record.

| Proposed ID | Title | Relationship to existing ADRs |
|---|---|---|
| ADR-042 | Store Lifecycle and Explicit Close | amends ADR-039 P2.0.3 amendment (Store Lifecycle) — extends, does not supersede |
| ADR-043 | Windows Database Identity Evidence | extends ADR-022 (SQLite selection); amends ADR-010/026 checker allowlist only if a new crate is added |
| ADR-044 | Single-Instance Writer Ownership | extends ADR-005 (single writer) and ADR-013 (sole committer) |
| ADR-045 | Durable Core Epoch and In-Write Fencing | extends ADR-030/ADR-032 (gate generation authority/fencing) to the persistence layer |
| ADR-046 | RecoveryConnection Read-Only Boundary | extends ADR-039 recovery barrier |
| ADR-047 | Commit Outcome Decision Table and Replay Prohibition | extends ADR-033 (receipt outcome taxonomy) to DB commit outcomes |

No existing ADR is to be modified. If accepted, an amendment note must be added
to `adr.md`'s index table in a future authorized documentation phase.

---

## ADR-042 — Store Lifecycle and Explicit Close

**Status:** Proposed

**Context:** Today `Store` (`sqlite.rs:28-41`) has no explicit close; `Drop`
discards close errors (`rusqlite-0.43.0/src/inner_connection.rs:412-417`), and
rusqlite's `Transaction::commit` discards the rollback result on error
(`transaction.rs:187-247`). Transaction termination is therefore unprovable.

**Decision:** `Store` becomes an explicit typed state machine (`Opening`,
`Open`, `Quarantined`, `Closing`, `Closed`, `CloseFailed`) with `close(self) ->
Result<CloseReceipt, (Self, CloseFailure)>`. `Committed` requires both
`COMMIT` rc=OK **and** `is_autocommit()==true`. Drop is never a close receipt.
`RecoveryEligibility` is **not** a Store lifecycle state; it is Layer 1 with
NormalClose and AbnormalExit paths. `RecoveryDecision` (Layer 2) and
`RecoveryExecutionAuthorization` (Layer 3) are separate (B1.2.3).

**Consequences:** more code and more tests; removes an entire class of
"assumed rollback" reasoning. Requires B2 before any recovery work.

---

## ADR-043 — Windows Database Identity Evidence

**Status:** Proposed

**Context:** Path identity is not file identity (feasibility I1/I2: recreation at
the same path yields a different `FILE_ID_INFO`). `application_id` and
`system_id` are writable/copyable and are not security identities.

**Decision:** Database identity is evidenced by `FILE_ID_INFO` (volume serial +
128-bit file id) captured from a handle, plus a Core-written logical
`database_uuid`; it is classified as **evidence**, never as authorization.
Residual TOCTOU is documented and only closes with a custom VFS.

**Consequences:** requires FFI/adapter crate; introduces a documented residual
risk under the single-user threat model.

---

## ADR-044 — Single-Instance Writer Ownership

**Status:** Proposed

**Context:** `BEGIN IMMEDIATE` serializes writers but does not establish that
only one legitimate Core exists.

**Decision:** A writable `Store` requires an OS-held exclusive handle on
`<db>.aether-lock` (no `FILE_SHARE_DELETE`), acquired before open and released
after the close receipt. Failed acquisition ⇒ no writable open. Lock-file
existence is explicitly not a lock.

**Consequences:** requires FFI/adapter crate; proven exclusion and
delete-while-held behavior (I4/I5).

---

## ADR-045 — Durable Core Epoch and In-Write Fencing

**Status:** Proposed

**Context:** An OS lock is released on process death, but a stale writer that
reappears after a restart must still be fenced. Startup-only epoch checks are
insufficient.

**Decision:** A durable `core_epoch` row is bumped on each successful writable
open; **every** business write transaction verifies the memoized epoch inside its
`BEGIN IMMEDIATE` transaction and aborts with `OwnershipLost` on mismatch.

**Consequences:** schema v4; small per-commit cost; replaces any startup-only
check.

---

## ADR-046 — RecoveryConnection Read-Only Boundary

**Status:** Proposed

**Context:** Recovery must not mutate or migrate, and must not infer rollback
from absence of a row while the original transaction may be live (feasibility
R1 + R6).

**Decision:** `RecoveryConnection` is a distinct type: read-only flags, no
`CREATE`, no migrations, no pragma writes, fixed permitted read operations, and
it can only be constructed after a close receipt + writer lease + identity match.
Outcomes: `RecoveryCommitted`, `RecoveryNotCommitted`, `RecoveryUnresolved`,
`RecoveryCorrupt`, `RecoveryIdentityMismatch`, `RecoveryOwnershipLost`.

**Consequences:** new module; needs B2/B3/B4.

---

## ADR-047 — Commit Outcome Decision Table and Replay Prohibition

**Status:** Proposed

**Context:** B0 established that a COMMIT error cannot be mapped to rollback;
`sqlite3.h:7007-7019` requires state observation.

**Decision:** The normative mapping in
`B1-Commit-Outcome-Decision-Table.md` governs. A `COMMIT` error never yields
`DEFINITELY_NOT_COMMITTED` from the code alone; unverifiable cases are
`Unresolved` and **permanently block replay** of that logical command (durable
record).

**Consequences:** adds durable `recovery_evidence`; operators may see more
`Unresolved` outcomes — accepted, because the alternative is silent data loss or
double execution.

---

## Governance notes

- All six are **PROPOSED only**; none is ACCEPTED in this phase.
- None edits or supersedes an existing record.
- ADR-010 / ADR-023 / ADR-026 (checker allowlist) may require an **amendment**
  if a new workspace crate is added; that amendment is not drafted here because
  the crate decision is not yet authorized.

---

## B1.1 correction notice

`FACT` — the B1 text above overstates two points:

1. ADR-043 says identity work requires caller `unsafe`. Safe wrappers
   (`file-id` 0.2.3, `same-file` 1.0.6) compile under
   `#![forbid(unsafe_code)]` and distinguish file identity. They do not bind to
   SQLite's actual handle.
2. ADR-044 says an OS lock requires FFI. A safe std `OpenOptionsExt::share_mode(0)`
   exclusive handle provides cross-process exclusion, deletion blocking and
   crash release, verified in `%TEMP%\aether-b1.1-exp\safe-lock`.

Corrected proposals and new ADR-048 are in `B1.1-Proposed-ADR-Updates.md`. All
remain **PROPOSED**.
