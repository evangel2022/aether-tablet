# B1-6 — Failure Injection Plan

Status: **PROPOSED PLAN — nothing implemented, nothing executed in this phase
beyond the B0/B1 feasibility experiments**

---

## 1. Real-VS-fake rule (normative)

| Allowed | Forbidden |
|---|---|
| Real SQLite error produced by SQLite (e.g. `max_page_count` → `SQLITE_FULL`) | fabricating a `rusqlite::Error` value |
| Real OS failure (process kill, ACL denial, disk quota) | simulating a "crash" by returning early |
| Reviewed `#[cfg(test)]` seam that only *observes/coordinates* | a seam that *replaces* the SQLite return code |
| Custom VFS that really fails `xWrite`/`xSync` | intercepting and rewriting results in the Rust layer |

Consequence: `simulate_commit_unknown` and `panic_after_mutations`
(`FACT`: `sqlite.rs:172-183`) remain **state-machine-injection only** and may
never be cited as F-09 evidence.

---

## 2. Existing infrastructure (FACT)

- `crates/aether-core/src/core_loop/persistence/fault_helper.rs` — test-only
  child process with modes `seed`, `init`, `summary`, `open`, `write`,
  `pre_commit`, `post_commit`, `migration_before`, `migration_after`, `replay`,
  `conflict`, `idem_same`, `idem_different`, `alloc`, `writer_hold`,
  `writer_hold_commit`, `writer_busy`, `read`, `backup`, `backup_active`,
  `restore`, `restore_expect_fail`.
- `tools/persistence-fault-tests/run-fault-verification.ps1` — driver that owns
  file corruption, permissions and process termination, all under `%TEMP%`.

Gaps: no COMMIT-error induction, no commit-crash sync point, no dual-Core
coordination, no lock/epoch scenario.

---

## 3. Scenario plan

Legend for "class":

- **V** = verifiable with SQLite VFS or a controlled test hook (in-process)
- **W** = requires Windows native process/filesystem experiment
- **X** = not reliably testable in the current environment

| ID | Scenario | Class | Mechanism | Determinism | Elevation |
|---|---|---|---|---|---|
| FI-1 | COMMIT BUSY | **V** | second connection holds WAL write lock with `busy_timeout=0`; first commits | medium | no |
| FI-2 | COMMIT IOERR | **V** | custom test VFS returning `SQLITE_IOERR` from `xSync` | high | no |
| FI-3 | COMMIT FULL | **V** | `PRAGMA max_page_count` (proven in B0 E6) | high | no |
| FI-4 | ROLLBACK failure | **V** | test VFS failing `xSync` during rollback; or close during rollback | medium | no |
| FI-5 | Connection close failure | **V** (SQLite-proven, E5) | leave an unfinalized statement; assert `SQLITE_BUSY` | high | no |
| FI-6 | Original Core process crash | **W** | driver starts helper detached (`Start-Process` without `-NoNewWindow`), waits for `SYNC_PRE_COMMIT`, calls `Stop-Process -Force` | high | no — **but B0 L1 showed kill was denied in the same console; detached start is required** |
| FI-7 | Crash **during** COMMIT | **W / X** | needs a new `SYNC_COMMIT_ENTERED` seam before `COMMIT` + immediate kill | medium | no (seam is a `cfg(test)` source change) |
| FI-8 | Dual Core concurrent start | **W** | two helpers race for the writer lease | medium | no |
| FI-9 | Old Core resumes writing | **W** | helper A holds lease; helper B (simulating "old") attempts write | high | no |
| FI-10 | Database file replacement | **W** | delete/recreate file while closed (proven identity change: I1) | high | no |
| FI-11 | File ID change | **W** | same as FI-10; assert identity mismatch | high | no |
| FI-12 | Database clone | **W** | copy file to a second path, open both | high | no |
| FI-13 | WAL recovery | **W** | kill process with non-empty `-wal`, reopen | medium | no |
| FI-14 | File replacement during recovery read | **X/W** | race a rename against an open read-only handle | low | no |
| FI-15 | Core epoch mismatch | **V** | bump epoch row between prepare and commit | high | no |

---

## 4. Per-scenario evidence requirements

| ID | Evidence |
|---|---|
| FI-1 | COMMIT rc, `is_autocommit()` after, RecoveryOutcome |
| FI-2 | injected rc code, autocommit, store state, recovery outcome |
| FI-3 | rc=13 observed (E6), autocommit, recovery outcome |
| FI-4 | rollback rc, autocommit, quarantine record |
| FI-5 | close rc=5, store `CloseFailed`, retry result |
| FI-6 | exit code, `-wal` size, reopen row counts, recovery outcome |
| FI-7 | as FI-6 plus timing window logs |
| FI-8 | second instance outcome (must refuse writable) |
| FI-9 | write rejected with `OwnershipLost` |
| FI-10/11 | identity evidence differs, recovery = `IdentityMismatch` |
| FI-12 | both DBs open; recovery on clone must not claim the original's outcome |
| FI-13 | rows after reopen; no partial state |
| FI-14 | documented as `NOT TESTED` if indistinguishable |
| FI-15 | epoch select ≠ expected ⇒ `OwnershipLost` |

---

## 5. Blockers

1. **Test VFS for IOERR** — requires FFI (`sqlite3_vfs`); blocked by
   `unsafe_code = "forbid"`.
2. **`SYNC_COMMIT_ENTERED` seam** — requires a `cfg(test)` source change
   (not authorized in B1).
3. **Detached process crash** — must start the helper without console
   inheritance; B0 attempt failed with "Access is denied".
4. **Dual-Core / epoch scenarios** — require B3 implementation first.
5. **ACL scenarios (B0 F3/F4)** — require ACL modification; still `NOT TESTED`
   and not covered by this plan's scope.

---

## 6. Acceptance rule

No F-09 scenario may be marked PASS unless:

- the fault was produced by SQLite or the OS (not by a fabricated code), and
- the observed `Store` state and `RecoveryOutcome` match B1-5, and
- the evidence artifact path + exact command + exit code are recorded.

---

## 7. Verdict

| Item | Status |
|---|---|
| Plan completeness | PASS (15 scenarios + 5 B0 F-scenarios covered) |
| Executability today | **FAIL** — 3 of 15 require lint/source authorization; 1 requires detached-process tooling |
| Executed in B1 | 0 (only B0 feasibility experiments) |

**B7 Fault Injection Readiness: BLOCKED.**
