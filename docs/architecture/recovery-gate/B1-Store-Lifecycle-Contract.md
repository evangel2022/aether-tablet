# B1-1 — Store Lifecycle Contract (Corrected)

Status: **PROPOSED DESIGN — no implementation**
Supersedes the state model in the earlier B1 draft of this file.
Companion correction record: `B1.1-State-Model-Correction.md`.

Evidence markers: `FACT` (verified in source/experiments), `DESIGN` (this
contract), `ASSUMPTION`, `OPEN`, `NOT TESTED`.

---

## 1. Root problem

`FACT` — the current `Store` (`sqlite.rs:28-41`) has no explicit close, no typed
lifecycle, and only an in-memory boolean quarantine. `FACT` —
`rusqlite::Transaction::commit()` consumes the guard; on error the returned value
is dropped, `finish_()` attempts rollback, and the rollback result is discarded
(`rusqlite-0.43.0/src/transaction.rs:187-201, 220-247`). `FACT` —
`Connection` Drop ignores close errors
(`rusqlite-0.43.0/src/inner_connection.rs:412-417`).

**Therefore Drop is never a close receipt and never a rollback proof.**
`FACT` — `sqlite3.h:7007-7019` says the only way to learn whether SQLite
auto-rolled-back after an error is `sqlite3_get_autocommit`.

---

## 2. Four separate state domains

The B1 draft incorrectly mixed lifecycle, transaction, commit outcome and
recovery decision into one enum. They are now **four independent enums**.

### A. Store Lifecycle (memory only)

```rust
enum StoreLifecycle {
    Opening,
    Open,             // connection configured, migrated, schema validated
    Quarantined,      // no business operations; close/diagnostics only
    Closing,
    Closed,
    CloseFailed,
}
```

- `Opening` — open/configure/migrate/validate in progress.
- `Open` — validated and business-usable (transaction state decides idle/active).
- `Quarantined` — fail-closed after uncertainty.
- `Closing` — explicit close in progress.
- `Closed` — close receipt exists; connection released.
- `CloseFailed` — close returned an error; **connection is retained**.

`RecoveryEligibility` is **not** a Store state; it is a Layer 1 recovery gate
state (domain D1). It permits evidence collection only, not a decision or
execution authorization.

### B. Transaction State (memory only)

```rust
enum TransactionState {
    Idle,
    Active,              // BEGIN IMMEDIATE succeeded
    CommitRequested,     // COMMIT invoked; no more statements
    Finalized,           // transaction object gone; connection state observed
    TerminationUnknown,  // object gone, but termination/outcome unproven
}
```

- `Finalized` requires an observed connection state (`is_autocommit() == true`).
- `TerminationUnknown` requires quarantine.
- A Store may be `Quarantined` while its transaction state is
  `TerminationUnknown`.

### C. Commit Outcome (transaction-scoped; independent of close)

```rust
enum CommitOutcome {
    NotStarted,             // BEGIN failed / no COMMIT attempted
    DefinitelyNotCommitted, // explicit evidence; no commit could have occurred
    Committed,              // COMMIT ok + autocommit true
    OutcomeUnknown,         // any uncertainty
}
```

Rules:

1. `Committed` requires **exactly two** conditions:
   - `COMMIT` returned `SQLITE_OK`;
   - `is_autocommit() == true` observed after COMMIT.
2. **A later close failure MUST NOT change `Committed` to another value.** Commit
   outcome and connection lifecycle are independent facts. Close failure only
   changes `StoreLifecycle` to `CloseFailed` and resource ownership.
3. `COMMIT` returned `SQLITE_OK` but `is_autocommit() == false` is a
   contradiction: `OutcomeUnknown`, lifecycle `Quarantined`.
4. `COMMIT` error + `is_autocommit() == true` is **not** sufficient for
   `DefinitelyNotCommitted`; it is `OutcomeUnknown`. `autocommit == true` proves
   the transaction is not currently active, not that a commit did not occur.
5. `COMMIT` error + `is_autocommit() == false` is `OutcomeUnknown`; the
   transaction may still be active and capable of committing. Never retry the
   original `COMMIT` and never rely on `Drop` to terminate it.
6. `DefinitelyNotCommitted` requires explicit evidence: a verified `ROLLBACK`
   before any `COMMIT` request, and observed `is_autocommit() == true`; or an
   independently proven non-commit. No error code may be mapped here.
7. `NotStarted` is an in-process observation only (e.g. `BEGIN IMMEDIATE`
   returns BUSY/LOCKED with autocommit true — `FACT` experiment E2). It is not a
   durable post-crash conclusion.
8. `TransactionTerminationEvidence` is a **separate evidence object**, not a
   `CommitOutcome` value and not a `StoreLifecycle` value. See
   `B1.2-Commit-Outcome-Contract.md`.

### D. Recovery Decision (computed result; persistence policy is separate)

```rust
enum RecoveryEligibility {
    NotEligible,
    Eligible,
}

enum RecoveryDecision {
    NotRequired,
    RecoveredCommitted,
    RecoveredNotCommitted,
    Unresolved,
    Quarantined,
}
```

- `RecoveryEligibility::Eligible` permits evidence collection only; it is **not**
  a decision and not an execution authorization.
- `RecoveryDecision` is computed by an **independent Recovery Gate**, never by
  `Store` itself.
- A `RecoveryDecision` is a **calculation result**, not evidence, and not an
  execution permit (`B1.2.3-Recovery-Execution-Authorization-Contract.md`).
- It is **not automatically durable**. Persistence, if required, is an explicit
  audited policy implemented through `RecoveryAuditRecord`
  (`B1.2-Recovery-Evidence-and-Audit-Contract.md`).
- `Unresolved` blocks replay **for the current recovery session** unless a
  durable audit/block record was explicitly written; the B1.2 contract states
  this policy boundary rather than assuming durability.
- `Quarantined` as a recovery decision means the gate refuses to conclude; it
  does not duplicate the Store lifecycle state.

---

## 3. Persistence classification

| Domain | In-memory only | Durable |
|---|---|---|
| A Store Lifecycle | all states | `Closed` receipt only if a recovery policy records it |
| B Transaction State | all states | none |
| C Commit Outcome | all states at transaction time | only if a recovery policy records evidence |
| D Recovery Decision | computed result | **not by default**; optional `RecoveryAuditRecord` if policy requires |
| Evidence | produced during observation | optional audit only; evidence itself is not a state |

`FACT`: current migrations 0001-0003 contain no recovery/epoch/evidence table.
Any durable recovery evidence or audit requires a future schema decision; it is
not part of B2.

---

## 4. Legal transitions

### A. Lifecycle

```text
Opening -> Open        (open/configure/migrate/validate ok)
Opening -> Closed      (open failed; nothing held — no Store value returned)
Open -> Quarantined    (unknown commit, integrity failure, close doubt)
                       // if a known CommitOutcome already exists, it is preserved;
                       // quarantine does not rewrite Committed/DefinitelyNotCommitted
Quarantined -> Closing
Open -> Closing        (only when transaction Idle/Finalized)
CloseFailed -> Closing (retry)
Closing -> Closed      (close receipt)
Closing -> CloseFailed (close error; connection retained)
```

Forbidden: `Closed -> Open`, `Quarantined -> Open`, any state -> any business
write from `Quarantined`/`Closing`/`Closed`/`CloseFailed`.

### B. Transaction

```text
Idle -> Active                (BEGIN IMMEDIATE ok)
Idle -> Idle                  (BEGIN BUSY/LOCKED, autocommit=true)
Active -> CommitRequested
Active -> Finalized           (verified ROLLBACK)
CommitRequested -> Finalized  (COMMIT ok + autocommit true)
CommitRequested -> TerminationUnknown (COMMIT error/observation impossible)
TerminationUnknown -> (no further transaction; quarantine)
```

A transaction cannot return from `Finalized` to active.

### C. Commit outcome vs transaction

| Transaction final state | Allowed outcome |
|---|---|
| `Finalized` after verified rollback, no COMMIT request | `DefinitelyNotCommitted` |
| `Finalized` after COMMIT ok + autocommit true | `Committed` |
| `Finalized` after COMMIT error + autocommit observed | `OutcomeUnknown` |
| `TerminationUnknown` | `OutcomeUnknown` |
| `Idle` after BEGIN failure | `NotStarted` |

`CommitOutcome` is established only at finalization; it is **unset** while
`TransactionState` is `Active` or `CommitRequested`. It is not `NotStarted` in
those states.

`StoreLifecycle` and `CommitOutcome` are independent. Legal established
combinations include:

```text
(Open,        NotStarted)               + B Idle
(Open,        DefNotCommitted)          + B Finalized
(Open,        Committed)                + B Finalized
(Quarantined, OutcomeUnknown)           + B Finalized | TerminationUnknown
(Quarantined, Committed)                + B Finalized   // post-commit integrity failure
(Quarantined, DefNotCommitted)          + B Finalized   // post-rollback integrity failure
(Closing,     Committed | DefNotCommitted | NotStarted | OutcomeUnknown)
(Closed,      Committed | DefNotCommitted | NotStarted | OutcomeUnknown)
(CloseFailed, Committed | DefNotCommitted | NotStarted | OutcomeUnknown)
```

`Committed + Closed` is the normal terminal path. `Committed + Quarantined` is
allowed only when quarantine was caused by a **later integrity/identity
failure**; it never means the commit is unknown.

Illegal combinations:

```text
(Opening, any CommitOutcome)
(Open, OutcomeUnknown)                  // unknown forces quarantine
(Active | CommitRequested, any established CommitOutcome)
(Committed | DefNotCommitted | NotStarted, TerminationUnknown)
```

### D. Recovery decision transitions

```text
RecoveryEligibility: NotEligible -> Eligible -> EvidenceCollection
RecoveryDecision: NotRequired | RecoveredCommitted | RecoveredNotCommitted
                  | Unresolved | Quarantined
Eligible -> RecoveredCommitted
Eligible -> RecoveredNotCommitted
Eligible -> Unresolved
Eligible -> Quarantined
Unresolved -> (operator/future verified path only; no automatic retry)
```

---

## 5. COMMIT handling cases

| Case | CommitOutcome | StoreLifecycle |
|---|---|---|
| COMMIT ok, autocommit true, close ok | `Committed` | `Closed` |
| COMMIT ok, autocommit true, close fails later | **`Committed`** | `CloseFailed` |
| COMMIT ok, autocommit false | `OutcomeUnknown` | `Quarantined` |
| COMMIT error, autocommit true | `OutcomeUnknown` | `Quarantined` |
| COMMIT error, autocommit false | `OutcomeUnknown` | `Quarantined` |
| BEGIN BUSY/LOCKED, autocommit true | `NotStarted` | `Open` |
| Verified ROLLBACK before COMMIT request | `DefinitelyNotCommitted` | `Open` |
| Rollback failure | `OutcomeUnknown` | `Quarantined` |
| Unable to prove termination | `OutcomeUnknown` | `Quarantined` |
| Close failure with no transaction | outcome unchanged | `CloseFailed` |
| Close failure after unknown outcome | `OutcomeUnknown` | `CloseFailed` |

**Hard rule:** close failure never rewrites a `Committed` outcome. It only moves
the lifecycle to `CloseFailed` and keeps the connection/error owned by the
Store. A `Committed` outcome is therefore compatible with `CloseFailed`; the two
facts are independent.

---
## 6. Close API (DESIGN)

```rust
pub(super) struct CloseReceipt {
    pub(super) generation: ConnectionGeneration,
    pub(super) transaction_state: ObservedTxnState, // Idle/Active/CommitRequested/Finalized/Unknown
    pub(super) commit_outcome: CommitOutcome,       // independent snapshot
    pub(super) closed_at_ms: u64,
}

pub(super) enum CloseFailure {
    ActiveTransaction,
    TransactionTerminationUnknown,
    Sqlite(rusqlite::Error),
}

impl Store {
    /// Consumes the Store. On error the Store is returned so the caller can
    /// quarantine/retry. On success the connection is released.
    pub(super) fn close(self) -> Result<CloseReceipt, (Self, CloseFailure)>;
}
```

- `close()` takes `self`; no use-after-close.
- On `Connection::close()` error, return `(Self, CloseFailure)`; state
  `CloseFailed`; connection retained.
- A successful `CloseReceipt` is the only path to **normal-close, in-process**
  recovery eligibility. It is not usable by a new process after a crash; the
  abnormal-exit path uses independent cross-process termination evidence
  (`B1.2.2-Recovery-Eligibility-Lifecycle-Contract.md`).
- `CloseFailure::ActiveTransaction`/`TerminationUnknown` must not be silently
  converted into a successful seal.
- `CloseFailure` does not alter `CommitOutcome`; it is lifecycle/resource
  information only.
- B2 does **not** include database identity or writer ownership in
  `CloseReceipt`; those are later-stage evidence (`B1.2-B2-Final-Implementation-Contract.md`).

---

## 7. Misuse prevention

1. typed lifecycle + transaction state checked in every method;
2. write methods obtainable only through the command transaction guard;
3. no `&Connection` accessor; no raw handle;
4. `Quarantined`/`Closing`/`Closed` reject all SQL-backed reads/writes except
   narrow diagnostics;
5. Drop is only resource release; never a receipt;
6. recovery gate and Store are separate; Store never computes
   `RecoveredCommitted/RecoveredNotCommitted`.

---

## 8. Post-process-crash reality

`FACT`: in-memory states are lost. After a crash the only evidence is:

- SQLite WAL/main-file state;
- durable `user_version`/`schema_migrations`;
- potentially committed idempotency row;
- no Store lifecycle/transaction/commit-outcome memory.

Therefore all final decisions after restart must be made by the Recovery Gate
from evidence available after restart (SQLite state plus any explicitly recorded
audit), never by restoring a memory enum. Evidence and audit are separate
contracts (`B1.2-Recovery-Evidence-and-Audit-Contract.md`).

---

## 9. Verdict

Store lifecycle contract corrected: **PASS (design)**.
Implementation remains **NOT IMPLEMENTED** and B2 is **NOT AUTHORIZED**.
