# B1-4 — RecoveryConnection Contract

Status: **PROPOSED DESIGN + FEASIBILITY EVIDENCE — no implementation**

---

## 1. Purpose

A `RecoveryConnection` answers exactly one question for one command:

> Is the logical command `(scope, idempotency_key)` durably committed, or
> provably not, in the correct database, under an exclusive Core?

It never writes, never migrates, never repairs.

---

## 2. Feasibility evidence (executed)

`%TEMP%\aether-b1-exp\feas_rust` (isolated temp Cargo project, pinned
`rusqlite =0.43.0`, target dir under `%TEMP%\aether-b1-exp-target`):

| ID | Check | Output | Verdict |
|---|---|---|---|
| R1 | uncommitted rows invisible to a separate read-only connection | `ro_sees_uncommitted_rows=0` | visibility isolation works |
| R2 | read-only write attempt rejected | `ro_write_attempt_is_err=true msg="attempt to write a readonly database"` | read-only enforcement works |
| R3 | read-only `PRAGMA user_version` / `application_id` readable | `readonly_user_version=0`, `readonly_application_id=0` | schema/marker readable without mutation |
| R4 | `PRAGMA foreign_keys` on a read-only connection | `ro_fk_before=1`, `ro_set_fk_ok=true`, `ro_fk_after=1` | FK pragma can be enabled read-only |
| R5 | autocommit inside a transaction / after rollback | `autocommit_inside_tx_via_deref=false`, `writer_autocommit_after_rollback=true` | usable as termination evidence |
| R6 | immediate-mode CHECK violation aborts statement, tx still open | `immediate_check_violation_is_err=true`, `autocommit_after_stmt_err_in_tx=false` | a failed statement does **not** close the tx |
| R7 | `PRAGMA journal_mode` on read-only connection | `readonly_journal_mode=delete` (on a non-WAL file) | note: journal mode is a per-file property; a WAL database reports `wal` |

### 2.1 Consequence of R1 + R6 — the central correctness rule

`FACT`-backed statement:

> **A read-only connection returning no idempotency row does NOT prove
> rollback** while the original writer transaction may still be active.

R1 proves an uncommitted row is invisible; R6 proves an erroring statement does
not end the transaction. Together: "no row visible" + "original tx alive" is a
normal, expected state — not evidence of non-commit. This is why the barrier
must have the termination proof of B1-1 before any no-row conclusion.

---

## 3. Construction preconditions (ALL required)

| # | Precondition | Source |
|---|---|---|
| P1 | Original writable Store is `Closed` with a close receipt | B1-1 §4.8 |
| P2 | Writer lease is held by this process (or the previous owner is proven dead) | B1-3 Q4 |
| P3 | Database identity evidence matches the pre-crash evidence | B1-2 |
| P4 | Schema `user_version` equals `CURRENT_SCHEMA_VERSION` (3) | `schema.rs:6` |
| P5 | Migration history validates against embedded checksums | `migrations.rs:146-197` |
| P6 | SQLite opened with `SQLITE_OPEN_READ_ONLY` and **no** `SQLITE_OPEN_CREATE` | `FACT`: rusqlite `OpenFlags` |
| P7 | No migration is executed, no pragma that writes, no VACUUM | design rule |
| P8 | Consistency snapshot: single `SELECT` inside one read transaction | design rule |

`FACT`: the current `Store::open_read_only` (`sqlite.rs:131-160`) already
satisfies P6, P7 in spirit, and validates P4/P5; it is the natural base for a
future `RecoveryConnection` and must be **split** so recovery cannot inherit
write-capable methods.

---

## 4. Result taxonomy (DESIGN)

```rust
pub(super) enum RecoveryOutcome {
    Committed(RecoveryCommitted),
    NotCommitted(RecoveryNotCommitted),
    Unresolved(RecoveryUnresolved),
    Corrupt(RecoveryCorrupt),
    IdentityMismatch(RecoveryIdentityMismatch),
    OwnershipLost(RecoveryOwnershipLost),
}
```

### 4.1 Evidence thresholds

| Outcome | Required evidence (ALL) |
|---|---|
| `RecoveryCommitted` | P1-P8; idempotency row exists; `status='committed'`; `scope` + `idempotency_key` + `command_identity` match; `request_fingerprint` recomputes equal with `fingerprint_version`=1 and `canonicalization_version`=1; `response_schema_version` supported; `committed_revision` ≤ observed `system_meta.revision`; no contradictory record |
| `RecoveryNotCommitted` | P1-P8; no idempotency row for `(scope,key)`; **and** termination proof (B1-1 close receipt + autocommit observation); **and** no other Core can commit (B1-3 lease + epoch) |
| `RecoveryUnresolved` | any precondition or evidence item missing; explicitly includes "no row **and** termination unproven" |
| `RecoveryCorrupt` | `quick_check`/`integrity_check` fails, or schema/history invalid, or `user_version` unexpected |
| `RecoveryIdentityMismatch` | P3 fails (volume/file id or logical uuid differs) |
| `RecoveryOwnershipLost` | P2 fails (lease unattainable or epoch changed) |

`FACT`: the versioned idempotency columns exist
(`FINGERPRINT_VERSION`, `CANONICALIZATION_VERSION`, `RESPONSE_SCHEMA_VERSION` in
`schema.rs:22-30`), so the `RecoveryCommitted` checks are implementable with
today's schema — no new columns needed for the committed path.

`OPEN`: the `NotCommitted` path needs durable termination evidence, which needs
schema v4.

---

## 5. Read operations permitted

Only these, each on a fresh read-only connection:

1. `PRAGMA user_version`
2. `PRAGMA application_id` (diagnostic only; never authorization)
3. `PRAGMA foreign_keys` (validation)
4. `PRAGMA quick_check`
5. `SELECT ... FROM system_meta`
6. `SELECT ... FROM schema_migrations`
7. `SELECT ... FROM command_idempotency WHERE scope=?1 AND idempotency_key=?2`
8. `SELECT COUNT(*)` sanity checks on `event_journal`, `event_outbox`

Forbidden: any `INSERT/UPDATE/DELETE`, any `VACUUM`, any migration, any
`application_id`/`user_version` write, any `ATTACH`, any session pragma that
persists.

---

## 6. Evidence record (DESIGN, schema v4)

```sql
CREATE TABLE recovery_evidence (
    recovery_id      TEXT PRIMARY KEY,
    scope            TEXT NOT NULL,
    idempotency_key  TEXT NOT NULL,
    outcome          TEXT NOT NULL,
    reason_code      TEXT NOT NULL,
    connection_generation INTEGER NOT NULL,
    core_epoch       INTEGER NOT NULL,
    volume_serial    INTEGER,
    file_id          BLOB,
    database_uuid    TEXT,
    observed_at_ms   INTEGER NOT NULL,
    detail_json      TEXT NOT NULL
);
```

Every recovery result must be written before the Core resumes business work, and
re-reading it must reproduce the same classification (idempotent recovery).

---

## 7. Replay prohibition

DESIGN invariant:

> If the outcome is `Unresolved`, the logical command may **not** be re-executed.
> The same `(scope, idempotency_key)` remains permanently blocked until an
> operator or a future verified path resolves it.

`FACT`: current A0 already blocks same-key reuse after a quarantine
(`cf_08`, `cf_09`), and `FACT`: the block is in-memory only and does not survive
process restart — the durable block above is new.

---

## 8. Verdict

| Item | Status |
|---|---|
| Read-only isolation feasible | PASS — R1/R2/R3/R4/R7 |
| Identity/ownership binding design | PASS (design) |
| Result taxonomy + thresholds | PASS (design) |
| Committed path implementable on current schema | PASS |
| NotCommitted path | **BLOCKED** — needs durable termination evidence (v4) |
| Replay prohibition durability | **BLOCKED** — needs v4 |

**B5 RecoveryConnection Implementation Readiness: BLOCKED** (depends on B1-3
lease + B1-2 identity + schema v4).
