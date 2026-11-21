# B1-7 — Implementation Roadmap

Status: **PROPOSED — no implementation authorized**

---

## 1. Dependency graph

```text
B2 Store Lifecycle ──────────────┬──► B6 Commit Outcome Recovery ──► B7 ──► B8
   │                             │            ▲
   ├──► B5 RecoveryConnection ───┘            │
   │        ▲                                 │
   │        └──── B4 Database Identity ───────┤
   │        └──── B3 Writer Ownership ────────┘
   │
   └──► (independent, no schema)  B2a quarantine typing
```

Topological order with no cycles: **B2 → B3 → B4 → B5 → B6 → B7 → B8**.

Rationale for not putting B4/B3 later: B5 cannot satisfy precondition P2/P3
without them; B6 cannot classify without B5.

---

## 2. Stage specifications

### B2 — Store Lifecycle

| Item | Detail |
|---|---|
| Files | `persistence/sqlite.rs`, `persistence/mod.rs`, `persistence/error.rs`, new `persistence/store_state.rs` |
| New deps | none |
| Migration | none |
| Lint decision | none |
| Safety impact | internal only; must keep A0 green |
| Prerequisites | none |
| Tests | unit tests for every transition; `close` receipt and failure; autocommit observation; rollback-result capture |
| Acceptance | LC-1..LC-9 of B1-1 §7 |
| Rollback | delete new module, revert sqlite.rs |
| Authorization | **NOT** required (internal, no schema, no deps) |

### B2a — Typed quarantine (can be folded into B2)

Same as B2; listed separately only to make the slice verifiable in isolation.

### B3 — Writer Ownership

| Item | Detail |
|---|---|
| Files | new `aether-win-platform` crate (or `persistence/writer_lock.rs`), `crates/Cargo.toml`, `crates/Cargo.lock`, new migration `0004_core_epoch.sql`, `migrations.rs` |
| New deps | Windows API crate **or** FFI |
| Migration | **YES (v4, epoch table)** |
| Lint decision | **YES** if FFI inside `aether-core`; NO if a separate crate owns `unsafe` |
| Safety impact | process exclusivity; risk of deadlock if lock ordering wrong |
| Prerequisites | human approval for dependency + migration |
| Tests | FI-8, FI-9, FI-15; lock exclusion (I4-style); delete-while-held (I5-style) |
| Acceptance | no writable Store without lease; epoch verified in every tx; old epoch write fails |
| Rollback | drop crate + migration (DB stays at v3 ⇒ requires forward-only handling) |
| Authorization | **REQUIRED** |

### B4 — Database Identity

| Item | Detail |
|---|---|
| Files | new `aether-win-platform` identity module; `persistence/identity.rs` |
| New deps | Windows API crate or FFI |
| Migration | no (logical `database_uuid` would need v4 — optional) |
| Lint decision | **YES** unless separate crate |
| Safety impact | evidence only; must never authorize |
| Prerequisites | B3 crate (shared FFI home) |
| Tests | I1/I2/I3 equivalents; FI-10/11/12 |
| Acceptance | identity mismatch ⇒ `RecoveryIdentityMismatch`; TOCTOU documented |
| Rollback | remove module |
| Authorization | **REQUIRED** |

### B5 — RecoveryConnection

| Item | Detail |
|---|---|
| Files | new `persistence/recovery_connection.rs`; refactor `open_read_only` |
| New deps | none |
| Migration | none for committed path |
| Lint decision | none |
| Safety impact | must be read-only; no pragma writes |
| Prerequisites | B2, B3, B4 |
| Tests | R1-R7 analogues; preconditions P1-P8; outcome taxonomy |
| Acceptance | B1-4 §4 thresholds met |
| Rollback | remove module |
| Authorization | **REQUIRED** (depends on B3/B4) |

### B6 — Commit Outcome Recovery

| Item | Detail |
|---|---|
| Files | new `persistence/recovery.rs`; `migrations/0004_*` (recovery_evidence) |
| New deps | none |
| Migration | **YES (v4 evidence + no-row blocking)** |
| Lint decision | none |
| Safety impact | decides CN/NN; wrong classification = data loss |
| Prerequisites | B5; B1-5 decision table implemented exactly |
| Tests | every row 1-19; replay prohibition durability |
| Acceptance | B1-5 rows satisfied; `U` blocks replay durably |
| Rollback | high risk — evidence table must remain readable |
| Authorization | **REQUIRED** |

### B7 — Fault Injection & Regression

| Item | Detail |
|---|---|
| Files | `fault_helper.rs`, `run-fault-verification.ps1`, test VFS module |
| New deps | none (test-only) |
| Migration | no |
| Lint decision | **YES** if test VFS requires FFI |
| Safety impact | test-only |
| Prerequisites | B6 |
| Tests | FI-1..FI-15, B0 F1-F5 |
| Acceptance | F-09 closable only with real evidence |
| Rollback | test-only |
| Authorization | **REQUIRED** |

### B8 — Recovery Gate Acceptance

| Item | Detail |
|---|---|
| Files | docs only |
| New deps | none |
| Migration | no |
| Lint decision | none |
| Safety impact | n/a |
| Prerequisites | B7 evidence |
| Tests | full regression + independent read-only audit |
| Acceptance | independent audit PASS |
| Rollback | n/a |
| Authorization | **REQUIRED** (acceptance decision) |

---

## 3. Dependency justification

| Edge | Why |
|---|---|
| B3 → B4 | share the FFI adapter crate; identity alone cannot fence |
| B4 → B5 | recovery must prove it reads the right file |
| B2 → B5 | recovery needs the close receipt |
| B3 → B5 | recovery needs exclusive ownership |
| B5 → B6 | classification consumes recovery reads |
| B6 → B7 | fault tests assert classification |
| B7 → B8 | acceptance needs evidence |

---

## 4. What can start now

Only **B2** (internal, no schema, no dependency, no lint change). Everything else
needs explicit authorization.

---

## 5. Verdict

Roadmap is acyclic and dependency-consistent: **PASS (design)**.
**4 of 7 stages BLOCKED on authorization.**

---

## 6. B1.1 correction

The B1 dependency graph is superseded by `B1.1-Implementation-Roadmap.md`.
Corrected readiness:

- **B2** — READY for separate authorization (no deps/schema/lint);
- **B3a writer lock** — READY for separate authorization (safe std exclusive
  handle; executed);
- **B3b Core Epoch** — blocked on schema v4 authorization;
- **B4a file identity evidence** — ready for dependency authorization
  (`file-id` 0.2.3 safe API);
- **B4b handle binding / TOCTOU** — BLOCKED (VFS / unsafe / product decision);
- **B5+** — not ready.

B2 remains **NOT AUTHORIZED**.
