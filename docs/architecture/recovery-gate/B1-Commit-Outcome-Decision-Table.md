# B1-5 — Commit Outcome Decision Table

Status: **PROPOSED DESIGN — no implementation**

The table is the normative mapping from observed evidence to classification.
Hard rules used to build it:

- **R-A** A `COMMIT` error is **never** automatically classified as
  `DefinitelyNotCommitted`.
- **R-B** No unverifiable error code maps to `DefinitelyNotCommitted`.
- **R-C** Classification requires the evidence listed; missing evidence ⇒
  `Unresolved`.
- **R-D** A fresh read-only "no row" only counts after termination proof
  (B1-4 §2.1, evidence R1 + R6).

Legend: `CN` = RecoveredCommitted, `NN` = RecoveredNotCommitted, `U` =
Unresolved, `Q` = quarantine required, `RC` = RecoveryConnection required.

---

## 1. Decision table

| # | Condition | Possible SQLite-level state | Store state | Retry? | Q | RC | CN | NN | U |
|---|---|---|---|---|---|---|---|---|---|
| 1 | `BEGIN IMMEDIATE` → `SQLITE_BUSY` | no transaction started; autocommit=1 | stays `Healthy` | yes (safe) | no | no | no | **yes** (`NotCommitted/Busy`) | no |
| 2 | `BEGIN IMMEDIATE` → `SQLITE_LOCKED` | no transaction started | `Healthy` | yes | no | no | no | yes | no |
| 3 | SQL mutation fails inside tx (autocommit still 0) | tx alive, partial in-tx state | `TransactionActive` → rollback path | after rollback | no | no | no | yes if rollback verified | if rollback fails |
| 4 | `ROLLBACK` succeeds; `is_autocommit()==true` | nothing persisted | `DefinitelyNotCommitted` → close | yes | no | no | no | **yes** | no |
| 5 | `ROLLBACK` fails / autocommit still 0 | tx may still be alive | `CommitOutcomeUnknown` → `Quarantined` | **no** | **yes** | **yes** | maybe | **no** | **yes unless proven** |
| 6 | `COMMIT` → `SQLITE_OK` and `is_autocommit()==true` | committed | `Committed` | n/a (replay by idempotency at app layer) | no | no | **yes (direct)** | no | no |
| 7 | `COMMIT` → `SQLITE_OK` but autocommit observation impossible | committed (unproven) | `CommitOutcomeUnknown` | no | yes | yes | yes if row present | no | yes |
| 8 | `COMMIT` → `SQLITE_BUSY` | **unknown**; SQLite may or may not have rolled back (`sqlite3.h:7007-7019`) | `CommitOutcomeUnknown` | no | yes | yes | if committed row visible | no | **yes** |
| 9 | `COMMIT` → `SQLITE_LOCKED` | unknown | `CommitOutcomeUnknown` | no | yes | yes | maybe | no | **yes** |
| 10 | `COMMIT` → `SQLITE_IOERR` | unknown | `CommitOutcomeUnknown` | no | yes | yes | maybe | no | **yes** |
| 11 | `COMMIT` → `SQLITE_FULL` | experiment E6: autocommit became 1 (auto-rollback observed once) | `CommitOutcomeUnknown` | no | yes | yes | maybe | **only if** termination + no-row proven | yes |
| 12 | `COMMIT` → `SQLITE_INTERRUPT` | unknown | `CommitOutcomeUnknown` | no | yes | yes | maybe | no | **yes** |
| 13 | `COMMIT` → `SQLITE_CORRUPT` | database may be unusable | `Quarantined` | no | yes | yes | no | **no** | **yes** (`RecoveryCorrupt`) |
| 14 | `COMMIT` → `SQLITE_NOTADB` | not a database | `Quarantined` | no | yes | yes | no | no | **yes** (`RecoveryIdentityMismatch`/`Corrupt`) |
| 15 | `Connection::close()` succeeds after `Committed` | closed, receipt | `Closed` → `Eligible (NormalClose)` (decision separate) | n/a | no | no | yes | no | no |
| 16 | `Connection::close()` fails | connection may still be live | `CloseFailed` → retry → `Quarantined` | retry close | yes | **no RC until closed** | no | no | **yes** |
| 17 | Process crash **before** COMMIT | uncommitted WAL frames lost on recovery | process gone | n/a | — | yes | if row present (impossible) | yes after termination proof | if unproven |
| 18 | Process crash **during** COMMIT | **unknown** | process gone | no | — | yes | if row present | **no** | **yes unless proven** |
| 19 | Process crash **after** COMMIT, before response | committed (durable in WAL) | process gone | no (replay only) | — | yes | **yes if row present** | no | yes if inconsistent |

### 1.1 Notes on specific rows

- Row 1/2 are the only cases where "BEGIN failed" is *definitive* — because a
  failed `BEGIN` cannot have started a transaction. `FACT`: experiment E2 showed
  autocommit stayed 1 after a busy `BEGIN IMMEDIATE`.
- Row 11 is deliberately **not** `NN`: E6 observed auto-rollback once, but the
  SQLite header explicitly requires state observation, and auto-rollback
  observation at the SQLite layer is not the same as Core-level termination
  proof. It becomes `NN` only through rows 4 + 15 + 18-evidence.
- Row 18 is the F-09 core scenario and remains `Unresolved` by default; this is
  intentional and correct.
- Row 19 is the existing replay path: `FACT`, test
  `commit_succeeded_but_response_lost_is_recovered_by_replay` covers it
  in-process.

---

## 2. Prohibited mappings (explicit)

| Prohibited | Why |
|---|---|
| `COMMIT` error ⇒ rollback succeeded | contradicts `sqlite3.h:7007-7019` |
| `SQLITE_FULL`/`SQLITE_IOERR` ⇒ `NN` from the error code alone | unknown state; needs observation |
| "no idempotency row" ⇒ `NN` while original tx alive | evidence R1 + R6 |
| "close returned OK" ⇒ transaction outcome | close auto-rolls-back silently (E4) |
| "Drop happened" ⇒ anything | Drop discards results (`transaction.rs:220-247`) |
| `application_id`/`system_id` match ⇒ correct database | not security identity |

---

## 3. Retry policy

| Classification | May the logical command be re-executed? |
|---|---|
| Row 1, 2, 4 (`NN` proven) | yes — safe, nothing persisted |
| Row 6, 7, 19 (`CN`) | **no re-execution** — replay the stored response |
| any `U` | **no** — permanently blocked pending resolution |

`FACT`: A0 already blocks replay after quarantine within one process
(`cf_08`/`cf_09`); the durable equivalent is B1-4 §6.

---

## 4. Cross-check with tests that exist today

| Table row | Existing evidence |
|---|---|
| 6 | `ej_01_state_event_outbox_commit_atomically` |
| 19 | `commit_succeeded_but_response_lost_is_recovered_by_replay` |
| 3/4 | `pre_commit_failure_rolls_back_business_state_and_marker` |
| 1/2 | `concurrent_writer_returns_busy_instead_of_overwriting` |
| 8-14 | `NOT TESTED` — requires injection seams (B1-6) |

---

## 5. Verdict

Decision table complete: **PASS (design)**, with rows 8-14 and 17-19 marked
`NOT TESTED` for execution evidence.
