# Risk Acceptance Register — P2.1-B4b Process-Scoped Writer Ownership

**Status:** R1-REVISED — accompanies ADR-053 (ACCEPTED, architecture only). This register itself is NOT ACCEPTED.
**Date:** 2026-11-21
**Rule:** A BLOCKER must not be reclassified as ACCEPTED implicitly. Acceptance
requires an explicit human decision and, where applicable, a documented
deployment assumption.

Implementation status vocabulary: `NOT IMPLEMENTED`, `PARTIAL`, `IMPLEMENTED`,
`TESTED`, `BLOCKED`.

---

## Summary

| ID | Risk | Class | Implementation status |
|---|---|---|---|
| R-01 | Non-cooperating external SQLite writer | **BLOCKER** | NOT IMPLEMENTED |
| R-02 | Same-user tampering / hostile local actor | **BLOCKER** | NOT IMPLEMENTED |
| R-03 | Database identity/path replacement/TOCTOU | **BLOCKER** | PARTIAL (B4a evidence only) |
| R-04 | Process crash and SQLite recovery without Recovery Barrier | **BLOCKER** | NOT IMPLEMENTED |
| R-05 | Same-process Store recreation bypasses quarantine | **BLOCKER** | NOT IMPLEMENTED |
| R-06 | Startup epoch/identity/recovery fencing incomplete | **BLOCKER** | PARTIAL (epoch exists) |
| R-07 | Hidden SQLite close failure | MITIGATED (design) | NOT IMPLEMENTED |
| R-08 | Store Drop / close releases WriterLock | MITIGATED (design) | NOT IMPLEMENTED |
| R-09 | Process termination treated as consistency proof | MITIGATED (documented) | DOCUMENTED |
| R-10 | External operation outcome uncertainty | ACCEPTED | Existing boundary |
| R-11 | No exactly-once guarantee | ACCEPTED | Existing boundary |
| R-12 | WAL/SHM lifecycle detail | DEFERRED | AUDITED, not production prerequisite |
| R-13 | SQLite fork maintenance burden | DEFERRED | NOT REQUIRED |

No BLOCKER is listed as ACCEPTED. No MITIGATED item is claimed implemented.

---

## R-01 — Non-cooperating external SQLite writer

| Field | Content |
|---|---|
| Class | **BLOCKER** |
| Description | A process not using Aether's WriterLock (or a user running `sqlite3`) can open and write the System Database concurrently. A lock file/handle only excludes cooperating processes. |
| Evidence | B2-B F05/SHM; B1 Writer Ownership §Q7 notes the lock does not stop a third-party process; ADR-053 §7 non-goal. |
| Impact | Lost updates, corruption, invalid commit outcome, WriterLock not a global write authority. |
| Mitigation | Deployment must exclude non-cooperating writers; OS ACL/container isolation would be needed (not implemented/tested); detect external writes via epoch/identity/integrity evidence. |
| Residual risk | HIGH until threat model explicitly excludes arbitrary local writers or isolation is proven. |
| Reopen condition | Deployment model formally forbids external SQLite access AND access control is tested; or an isolation layer is implemented. |
| Implementation status | NOT IMPLEMENTED |

## R-02 — Same-user tampering / hostile local actor

| Field | Content |
|---|---|
| Class | **BLOCKER** |
| Description | Any process/actor with the same Windows user can replace the database, lock file, or evidence files; safe path APIs reduce but do not eliminate TOCTOU. |
| Evidence | B4a/B4b reports (actual SQLite handle identity unproven; TOCTOU OPEN); B2-B F01 identity association limits. |
| Impact | False identity acceptance, lock bypass, quarantine bypass, corrupted recovery decisions. |
| Mitigation | Startup identity verification, handle-bound evidence (future), ACL hardening (not Windows config change allowed here), explicit threat-model exclusion. |
| Residual risk | HIGH; not closed by process-scoped lock. |
| Reopen condition | Same-user threat model explicitly accepted or stronger OS isolation/handle binding proven. |
| Implementation status | NOT IMPLEMENTED |

## R-03 — Database identity / path replacement / TOCTOU

| Field | Content |
|---|---|
| Class | **BLOCKER** |
| Description | The path can be replaced or aliased between identity check and SQLite open; B4a did not prove actual SQLite handle identity, and B4b did not close TOCTOU. |
| Evidence | B2-B F01; B4a identity reports; B4b coverage audit. |
| Impact | Writer may open a different file than the one identity-checked. |
| Mitigation | Verify identity at startup, re-check under writer lock, retain handle-bound evidence as diagnostic, fail closed on mismatch. |
| Residual risk | HIGH until handle-bound identity is proven (or threat model excludes replacement). |
| Reopen condition | Actual-handle identity proven and tested, or threat model explicitly excludes path replacement. |
| Implementation status | PARTIAL (B4a evidence only; no production integration) |

## R-04 — Process crash and SQLite recovery without Recovery Barrier

| Field | Content |
|---|---|
| Class | **BLOCKER** |
| Description | A crash during write can leave committed/unknown/rolled-back state. Startup must not resume business writes without recovery barrier, epoch, identity, schema, and integrity checks. Overlay quarantine might be lost if only in memory. |
| Evidence | ADR-047/049; B2-B F06/F11; no `RecoveryBarrier` production source. |
| Impact | Unverified state accepted as healthy; duplicate or conflicting business actions. |
| Mitigation | Durable Core Epoch, startup recovery barrier, durable quarantine record, no replay without evidence. |
| Residual risk | HIGH; Recovery Barrier is not implemented. |
| Reopen condition | Recovery Barrier and crash tests implemented/accepted; cross-process crash harness available. |
| Implementation status | NOT IMPLEMENTED |

## R-05 — Same-process Store recreation bypasses quarantine

| Field | Content |
|---|---|
| Class | **BLOCKER** |
| Description | Existing Store quarantine is per instance. Code can drop a quarantined Store and open another Store/connection in the same process, bypassing isolation. |
| Evidence | `sqlite.rs` quarantine is instance state; no process-level quarantine gate found; B2-B F12 association gap. |
| Impact | Quarantine is ineffective for the process that detected the fault. |
| Mitigation | Process-level `QuarantineGate` owned by Core; Store open requires gate clearance; gate persists until explicit process shutdown/recovery authorization. |
| Residual risk | HIGH until implemented. |
| Reopen condition | Gate implemented with same-process re-open tests. |
| Implementation status | NOT IMPLEMENTED |

## R-06 — Startup epoch/identity/recovery fencing incomplete

| Field | Content |
|---|---|
| Class | **BLOCKER** |
| Description | Core Epoch exists but startup fencing across process restart is not proven; identity/recovery prerequisites are not wired into a single admission gate. |
| Evidence | `b3b_core_epoch_tests.rs:76-87` proves Store-open epochs; no process-level startup gate; no Recovery Barrier. |
| Impact | A new Core could admit business writes before ownership/identity/recovery is established. |
| Mitigation | Single startup admission sequence: lock -> epoch -> identity -> schema/integrity -> barrier -> writes. |
| Residual risk | HIGH. |
| Reopen condition | Startup fenced sequence implemented and tested, including crash restart. |
| Implementation status | PARTIAL (epoch only) |

## R-07 — Hidden SQLite close failure

| Field | Content |
|---|---|
| Class | MITIGATED (design) |
| Description | `xClose` failure is discarded by SQLite; Store may think close succeeded. |
| Evidence | B2-A F02/F04; B2-B F02/F13; `sqlite3.c:27747-27752`, `76212`, `63723`. |
| Impact | Under process-scoped ownership, lock no longer depends on close success; Store still quarantines on unproven evidence. |
| Mitigation | Never release process lock on close; quarantine on close failure/unknown; per-file diagnostics optional. |
| Residual risk | Medium: quarantine correctness depends on implementation, not on SQLite. |
| Reopen condition | If any future design uses close success as lock release, reopen as BLOCKER. |
| Implementation status | NOT IMPLEMENTED (design mitigation only) |

## R-08 — Store Drop / close releases WriterLock

| Field | Content |
|---|---|
| Class | MITIGATED (design) |
| Description | Current Store owns and drops the lock; Drop releases it implicitly, including failure paths. |
| Evidence | `sqlite.rs:77`, `704-707`, `716-736`; `WriterLockGuard` Drop. |
| Impact | Writer exclusion can be lost while persistence state is uncertain. |
| Mitigation | Process owner owns final guard; Store borrows non-owning lease; no Drop release. |
| Residual risk | Medium until code change lands and tests prove it. |
| Reopen condition | If Store regains ownership/release ability, reopen. |
| Implementation status | NOT IMPLEMENTED |

## R-09 — Process termination treated as consistency proof

| Field | Content |
|---|---|
| Class | MITIGATED (documented) |
| Description | OS releases handles at process death, but this says nothing about SQLite consistency or external operation execution. |
| Evidence | ADR-053 D3; ADR-031/047 retained; B1 noted crash release NOT TESTED. |
| Impact | False safety claim if interpreted as proof. |
| Mitigation | Invariants 6/7; new Core requires epoch/identity/recovery barrier; no such claim. |
| Residual risk | Low if invariants enforced; no implementation needed for the claim boundary. |
| Reopen condition | Any code path treats process exit as success/consistency proof. |
| Implementation status | DOCUMENTED |

## R-10 — External operation outcome uncertainty

| Field | Content |
|---|---|
| Class | ACCEPTED |
| Description | A committed external operation may have unknown external outcome; no exactly-once and no proof of non-execution. |
| Evidence | ADR-008, ADR-012, ADR-036, ADR-047; existing B1 contracts. |
| Impact | Duplicate/lost external effects possible under uncertainty. |
| Mitigation | Dispatch Gate/receipt/reconciliation contracts remain; conservative unknown outcomes. |
| Residual risk | Accepted semantic boundary; must never be represented as exact. |
| Reopen condition | Provider exactly-once/idempotency proof changes the model. |
| Implementation status | Existing design boundary; not modified here |

## R-11 — No exactly-once guarantee

| Field | Content |
|---|---|
| Class | ACCEPTED |
| Description | System provides at-least-once/uncertainty semantics, not exactly-once. |
| Evidence | ADR-008; ADR-036/037; ADR-047. |
| Impact | Business logic must tolerate duplicates/unknown. |
| Mitigation | Existing protocol/idempotency/outbox semantics. |
| Residual risk | Accepted. |
| Reopen condition | Never claimed otherwise. |
| Implementation status | Existing accepted architecture |

## R-12 — WAL / SHM lifecycle detail

| Field | Content |
|---|---|
| Class | DEFERRED |
| Description | SHM is shared/global and close results are discarded; WAL/SHM close cannot be per-connection proven. |
| Evidence | B2-B F04/F05; `sqlite3.c:52615-52645`, `52861`, `52696`, `52701`. |
| Impact | Not usable as a lock-release condition; residual diagnostic uncertainty. |
| Mitigation | Exclude SHM association from production prerequisites; process-scoped ownership; rely on SQLite recovery and startup barrier. |
| Residual risk | Medium, deferred. |
| Reopen condition | If SHM attribution becomes a production requirement. |
| Implementation status | AUDITED only; no implementation |

## R-13 — SQLite fork maintenance burden

| Field | Content |
|---|---|
| Class | DEFERRED |
| Description | Maintaining a patched SQLite fork for full close/identity observability is high-cost and security-sensitive. |
| Evidence | B1/B2-A/B2-B PoC; patched amalgamation 7 hunks; B2-B overall PARTIAL. |
| Impact | Upgrade/rebase risk if fork becomes production dependency. |
| Mitigation | ADR-053 D4: fork diagnostics optional, not a production prerequisite; no fork required for process ownership. |
| Residual risk | Low if scope remains diagnostic; high if promoted to production. |
| Reopen condition | Any proposal to ship a SQLite fork. |
| Implementation status | NOT REQUIRED |

---

## Acceptance rule

This register is **not accepted** by this document. A human reviewer must:

1. resolve each BLOCKER (fix, threat-model exclusion, or explicit acceptance);
2. confirm no BLOCKER is mislabeled ACCEPTED;
3. confirm implementation status matches actual code;
4. authorize the next phase separately.

---

## R1 Engineering Treatment (2026-11-21)

**Scope:** this section turns the six BLOCKERs into B4c engineering controls. It
does **not** mark them implemented, tested, or eliminated. They remain BLOCKERs
for a Production Recovery Gate claim. They do not block B4c **implementation
authorization**, because B4c is the phase that implements the controls.

No BLOCKER is reclassified ACCEPTED. No control is claimed implemented.

### B-01 / R-01 — External SQLite writer

| Field | Content |
|---|---|
| Threat | Any process using SQLite without Aether's lock writes the System DB concurrently. |
| Control | Process-scoped WriterLock excludes cooperating Aether Cores; Core Epoch and startup identity/evidence detect unexpected state; deployment assumption explicitly limits the threat model. No claim that the lock stops arbitrary `sqlite3`. |
| Acceptance | Automated: second cooperating Core cannot acquire; epoch mismatch/stale ownership rejected. Operational: deployment excludes non-cooperating writers; no automated proof. |
| Blocking scope | Blocks Production Recovery Gate safety claim. Does not block B4c implementation. If deployment assumption fails, B4c output is not production-safe. |
| Residual risk | HIGH — external writers remain unblocked. |
| Status | Control NOT IMPLEMENTED; risk still BLOCKER for production. |

### B-02 / R-02 — Same-user tampering

| Field | Content |
|---|---|
| Threat | A same-user process replaces DB/lock/evidence files or races path resolution. |
| Control | Startup identity/schema prerequisites, process lock, private DB directory/deployment ACL assumption (not implemented in B4c unless separately authorized), fail-closed on mismatch. No claim that ACLs or Rust types solve it. |
| Acceptance | Automated: identity mismatch fails startup; missing/replaced DB fails closed. Hostile same-user bypass is NOT testable/closed in B4c; must be an explicit deployment acceptance. |
| Blocking scope | Blocks Production Recovery Gate hostile-threat-model claim; does not block B4c implementation under a cooperative single-user assumption. |
| Residual risk | HIGH — same-user attacker not fully mitigated. |
| Status | Control NOT IMPLEMENTED; risk still BLOCKER for production. |

### B-03 / R-03 — Identity / TOCTOU

| Field | Content |
|---|---|
| Threat | DB path is replaced/aliased between identity check and SQLite open; actual SQLite handle identity remains unproven (B4a/B4b). |
| Control | Acquire process lock first; use `SQLITE_OPEN_PRIVATECACHE`; verify available startup identity evidence; fail closed on mismatch; do not claim TOCTOU closure. B4c must not invent handle binding. |
| Acceptance | Automated: path replacement detected when identity capability exists; if no safe identity API is available, the test is BLOCKED, not PASS. Startup refuses writable open on unverified identity when policy requires it. |
| Blocking scope | Production Recovery Gate identity claim remains blocked. B4c may implement a conservative startup check and must document residual TOCTOU. |
| Residual risk | HIGH — hostile path replacement not closed. |
| Status | Control NOT IMPLEMENTED; B4a evidence only. |

### B-04 / R-04 — Crash / Recovery

| Field | Content |
|---|---|
| Threat | Crash during write; unknown commit/rollback state; new Core could accept business writes without recovery. |
| Control | New Core Epoch, startup fencing, mandatory Recovery Barrier admission before business writes/Dispatch; no in-memory receipt reuse; unknown evidence fails closed. Full RecoveryConnection is not implemented in B4c. |
| Acceptance | Automated: simulated/real crash before/after commit; restart always enters barrier; no business write before barrier admission; no clean-close claim from process exit. |
| Blocking scope | Blocks Production Recovery Gate acceptance until RecoveryConnection/recovery evidence exists. B4c may implement barrier enforcement and conservative denial; it must not implement full recovery. |
| Residual risk | HIGH — unknown commit outcomes remain; B4c only blocks admission. |
| Status | Control NOT IMPLEMENTED; full recovery NOT AUTHORIZED. |

### B-05 / R-05 — Same-process quarantine bypass

| Field | Content |
|---|---|
| Threat | Drop quarantined Store and open a new Store/connection in same process to resume business. |
| Control | Process-level irreversible `CoreQuarantineGate`; Store open requires gate clearance; gate survives Store drop/recreation; no public reset. |
| Acceptance | Automated: quarantine a Store, attempt new Store => denied; gate state remains until process termination; no business read/write succeeds. |
| Blocking scope | Blocks production safety claim. B4c must implement this gate; it is a B4c exit criterion. |
| Residual risk | Medium after implementation; bypass via unsafe/internal code must be prevented by API visibility and checker/review. |
| Status | Control NOT IMPLEMENTED (B4c exit criterion). |

### B-06 / R-06 — Startup fencing

| Field | Content |
|---|---|
| Threat | New Core opens DB/writes before ownership, epoch, identity, schema/integrity, or recovery admission is established. |
| Control | Single ordered startup admission: lock -> Store private cache -> epoch -> identity/schema/integrity -> recovery barrier -> RUNNING. Failure keeps process non-business. |
| Acceptance | Automated: each prerequisite failure prevents RUNNING and business writes/Dispatch; ordering is asserted; stale epoch write rejected. |
| Blocking scope | Blocks production safety claim. B4c must implement and test this sequence. |
| Residual risk | Medium after implementation; depends on complete prerequisite coverage. |
| Status | Control NOT IMPLEMENTED (B4c exit criterion). |

### R1 disposition summary

| Risk | Class remains | B4c implementation blocker? | Production gate blocker? |
|---|---|---|---|
| B-01 external writer | BLOCKER | No | Yes |
| B-02 same-user | BLOCKER | No | Yes |
| B-03 identity/TOCTOU | BLOCKER | No (conservative controls only) | Yes |
| B-04 crash/recovery | BLOCKER | No | Yes |
| B-05 quarantine bypass | BLOCKER | No | Yes |
| B-06 startup fencing | BLOCKER | No | Yes |

B4c may be authorized to implement controls, but its output must not be presented
as Production Recovery Gate readiness while these rows remain BLOCKER.
