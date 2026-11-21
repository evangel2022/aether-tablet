# Persistence & Recovery Design

Status: design proposal. No persistence code exists in B1.

## 1. Requirements

The runtime must survive a Core crash, process restart, and controlled shell
disconnect without silently losing committed task, command, capability, or
audit state. It must also keep B1's no-`std::fs`/no-`std::net` architecture
guard meaningful: persistence is an explicit future exception, not a general
permission for every module.

**FACT:** B1 Core state is empty and in-memory. B1 has no database dependency,
migration code, durable event store, or startup recovery. The architecture
checker currently forbids `std::fs` outside the schema exporter and forbids
network/process APIs (`scripts/check-architecture-boundaries.mjs`).

## 2. Options considered

| Option | Atomicity | Crash recovery | Query/read model | Event replay | Migration | Windows deployment | Complexity |
|---|---|---|---|---|---|---|---|
| In-memory only | Per request only | None | Easy | None | N/A | Easy | Lowest |
| SQLite as authoritative store | Transactions, WAL | Strong (committed transactions survive) | SQL indexes | No by itself | Versioned, mature | Bundled SQLite or system DLL | Moderate |
| Append-only event log | Append transactions | Good if fsync/rotation correct | Poor without projections | Excellent | Hard | Manual file lifecycle | High |
| Snapshot + event log | Snapshot + append | Good | Snapshot rebuild | Good | Snapshot format migrations | Manual | High |
| SQLite + event/outbox journal | Same SQL transaction for state + journal | Strong, one storage engine | SQL | Audit/outbox replay; not full rebuild | SQL schema + event versions | Same as SQLite | Moderate, bounded |

**DECISION:** Use **SQLite as the authoritative state store plus a transactional
event journal/outbox table in the same database**. Do not implement full event
sourcing in B2.

Why:

- Task/command/capability state is naturally relational and queried by the
  Shell snapshot and scheduler; SQL tables and indexes are simpler than a custom
  append-only store plus projections.
- A single transaction can update aggregate rows, append the event envelope,
  append the external outbox row, and increment revision atomically.
- Event sourcing would require projection rebuilds, event versioning of every
  aggregate, and a much larger recovery test surface before a product needs it.
- The event journal remains available for audit and future replay, without
  making replay the source of truth.

**OPEN:** SQLite access crate (`rusqlite` with bundled SQLite versus a system
library) and Windows packaging strategy must be selected in implementation
review. This document does not add a dependency.

## 3. Store layout (proposed)

```text
sqlite database
├─ system_meta(system_id, schema_version, core_version, protocol_version, revision)
├─ agents(agent_id PK, definition_json, enabled, revision)
├─ agent_instances(instance_id PK, agent_id, generation, status, started_at, ended_at)
├─ apps(app_id PK, manifest_json, enabled)
├─ app_instances(instance_id PK, app_id, status, ...)          # future
├─ tasks(task_id PK, current_run_id, agent_id, status, priority,
│        attempt, provenance_json, created_at, updated_at, revision)
├─ task_dependencies(task_id, depends_on_task_id, kind, state)
├─ command_sessions(run_id PK, task_id, agent_instance_id,
│        request_id, attempt, status, started_at, ended_at,
│        error_json, provenance_json, revision,
│        UNIQUE(client_session_id, request_id))
├─ capability_definitions(capability_id PK, definition_json, revision)
├─ capability_grants(grant_id PK, principal, capability_id, scope,
│        status, issued_at, expires_at, revoked_at, revision)
├─ capability_audit(audit_id PK, ...)
├─ events(event_id PK, aggregate_type, aggregate_id, sequence,
│        global_sequence, event_version, at_ms, correlation_id,
│        causation_id, provenance_json, payload_json)
└─ outbox(outbox_id PK, event_id, status, attempts, next_attempt_at)
```

All IDs are strings matching the validated B1 newtypes where applicable.
Internal IDs (`AgentInstanceId`, `CapabilityGrantId`, app instance IDs) are
future domain types and are not part of protocol v1.

## 4. Transaction boundaries

**DECISION:** One application command that mutates state uses one SQLite
transaction and must be idempotent at the request level.

A typical command transaction:

```text
BEGIN IMMEDIATE
  check idempotency (client_session_id, request_id)
  load aggregates and expected revisions
  validate authorization/capability policy
  apply pure domain transition
  UPDATE/INSERT aggregate rows (revision++)
  INSERT runtime event row(s) with global/aggregate sequence
  INSERT outbox rows pointing at the events
  INSERT idempotency response if this is an external command
  UPDATE system_meta.revision
COMMIT
```

Rules:

- No external success response before `COMMIT`.
- No direct event publication before `COMMIT`.
- If the event journal insert fails, the state mutation rolls back.
- If the outbox insert fails, the state mutation and event insert roll back.
- Read-only queries use a separate read transaction/snapshot; they never mutate
  revision.

## 5. Event ID and sequence

**DECISION:**

- `EventId` is a globally unique string generated by the Core (UUID/ULID choice
  is implementation detail; IDs remain opaque to v1 clients).
- `sequence` is monotonic per aggregate (task/session/agent/grant).
- `global_sequence` is monotonic across the committed journal and is used for
  stream ordering/outbox recovery.
- `event_version` is the payload schema version, separate from protocol version.
- Events are appended, never updated. A correction is a new event.
- The B1 `EventId` newtype already requires a non-empty trimmed string.

## 6. Snapshot/event consistency

- Authoritative snapshots are derived from committed SQLite state in one read
  transaction; there is no separate snapshot file to reconcile.
- The event journal and state rows are committed in the same transaction, so a
  committed snapshot never contains a state whose event was not journaled.
- External shell events are published from outbox rows after commit. The
  consumer may receive a duplicate; it must de-duplicate by `event_id`.
- **OPEN:** Protocol v1 `SnapshotResponse` has no revision/sequence. The Shell
  must either resync on a gap or a future additive field must expose the
  revision. Do not silently patch a cached object.

## 7. Failure behavior

| Failure | Detection | State handling | Recovery | Possible data loss | User action |
|---|---|---|---|---|---|
| Core process crash | process exit, missing heartbeat | Uncommitted transaction rolls back; committed state survives | restart, recover sessions/outbox, resync clients | Uncommitted command only; no acknowledged success lost | Reconnect/resync |
| SQLite write failure | error on begin/write/commit | transaction rollback; command returns `internal`/not accepted | retry only if error classified retryable; otherwise degraded | none for rolled-back command | Usually none for retryable; operator if persistent |
| Disk full | SQLite I/O error / free-space probe | stop accepting mutating commands; keep read-only if possible | free space, restart/recover | Uncommitted state only; acknowledged committed state should survive | Operator intervention |
| Corrupt DB / failed integrity check | startup integrity check | do not serve authoritative writes | restore backup/repair procedure | Possible loss since last backup | Operator intervention |
| Migration failure | schema version/transaction error | abort startup, do not partially migrate | restore backup or apply corrective migration | Depends on migration transaction/backup | Operator intervention |
| Outbox dispatcher crash | no published sequence progress | rows remain pending | retry idempotently; dedupe by event id | no durable event loss | none |
| Slow Shell | queue high-water mark | do not block Core; disconnect or mark resync required | new connection + snapshot | no durable state loss; UI may miss incremental events | resync |

**DECISION:** Never report a task/command as successful before its transaction
commits. A crash after `COMMIT` but before the response may cause the client to
retry; `request_id` idempotency returns the committed result.

## 8. Restart recovery order

```mermaid
flowchart TD
    A[Open SQLite exclusive] --> B[Check integrity & schema version]
    B -->|unknown newer / failure| X[Refuse ready; report failure]
    B --> C[Recover migration/transaction state]
    C --> D[Mark stale AgentInstances interrupted]
    D --> E[Mark non-terminal CommandSessions interrupted]
    E --> F[Rebuild scheduler from durable tasks/dependencies]
    F --> G[Load pending outbox]
    G --> H[Start Core loop]
    H --> I[Publish outbox after ready]
    I --> J[Accept transport after ready]
```

**DECISION:** Recovery never assumes an interrupted running task succeeded.
It either retries under policy with a new CommandSession or marks the Task
failed/needs-user-action.

## 9. Migration strategy

- Use SQLite `user_version` or a dedicated migration table.
- Migrations are ordered, forward-only, and executed in a transaction when
  SQLite permits; do not partially apply.
- Before a destructive migration, take a verified backup and record the
  pre-migration schema version.
- Unknown newer schema: refuse to start authoritative mode; never down-convert.
- Every migration has a rollback/restore note, even if rollback is restore-only.
- Event payload `event_version` and protocol `PROTOCOL_VERSION` are separate;
  migrations must not silently change the wire DTO contract.

**OPEN:** Backup retention and user-visible recovery UI are future Host
Integration concerns; Core should expose a clear startup failure instead of
pretending recovery succeeded.

## 10. Security and architecture boundary

**DECISION:** Persistence is implemented behind one Storage port owned by the
Core; only that adapter may touch the database file. Source modules that need
data go through the application service/repository interfaces.

- Database file permissions must be restricted to the user running Core.
- SQL queries use bound parameters; no string interpolation of untrusted input.
- The database path and backup path are configuration, validated at startup.
- The future architecture checker must permit a **narrow, explicit persistence
  module exception** for its storage dependency; it must not globally allow
  filesystem/process access. This is a required implementation-phase ADR.
- SQLite is not a security boundary against a compromised Core process.

## 11. Test strategy

- Transaction commit/rollback tests, including outbox and idempotency rows.
- Crash-point tests: after state write, after journal write, after outbox write,
  before/after commit.
- Restart recovery tests: interrupted sessions, pending outbox, scheduler rebuild.
- Disk-full and read-only filesystem fault injection.
- Migration from each supported schema version and refusal of unknown versions.
- Duplicate `request_id` / different-payload conflict.
- Concurrent read snapshot consistency while a write commits.

## 12. Open questions

- **OPEN:** bundled SQLite versus system SQLite and the Windows deployment
  impact; choose before adding the dependency.
- **OPEN:** `FULL` versus `NORMAL` synchronous durability after measured
  performance.
- **OPEN:** event journal retention/compaction policy; retain audit longer than
  outbox.
- **OPEN:** whether a future event replay can rebuild all state; B2 deliberately
  does not promise full event sourcing.

---

## R1 revision — transaction ownership, side-effect records, and sequence

> **R1 notice:** The Phase 0 comparison and SQLite/outbox decision are retained.
> This section supersedes any earlier implication that the Application Service
> or another module can open/write the database, and adds the durable execution
> attempt/external-operation records needed for uncertain outcomes.

### R1-01 — Persistence is a transaction adapter only

**DECISION:** `Persistence` exposes a transaction API used **only by the Core
Loop**. It has no domain policy and no independent command handlers.

- Application Service: no database handle; returns a transition plan.
- Scheduler/Registry/Session Manager/Capability Broker: emit internal commands;
  no direct SQL.
- Event Bus/Outbox dispatcher: may update **outbox delivery metadata** only; it
  must never update business aggregate tables.
- Core Loop: the single caller of `BEGIN`/`COMMIT` for business state.

`BEGIN IMMEDIATE` is used to serialize the write transaction as defense in depth;
the queue/loop is the logical single writer. Read-only queries use a separate
read transaction and never see uncommitted rows.

### R1-02 — Additional tables for uncertain external effects

Add to the Phase 0 layout:

```text
execution_attempts(
  attempt_id PK, command_session_id, task_id,
  external_operation_id, attempt_no,
  status Outcome enum, outcome_evidence,
  dispatch_marker_at, ended_at, lease_token,
  capability_grant_id, capability_grant_version,
  revision
)
external_operations(
  operation_id PK, attempt_id, provider_kind,
  request_fingerprint, idempotency_key,
  supports_provider_idempotency, status, created_at
)
external_operation_receipts(
  receipt_id PK, operation_id, provider_receipt_id,
  outcome, evidence_json, received_at
)
idempotency_records(
  scope, key, request_fingerprint, response_json,
  run_id, committed_revision, created_at,
  PRIMARY KEY(scope, key)
)
```

**DECISION:** The external operation intent, execution attempt, dispatch marker,
and receipt are all durable. A receipt is required for `Succeeded`; absence of a
receipt after dispatch makes the outcome unknown, not successful.

### R1-02 — External-call transaction choreography

**DECISION:** Never hold a SQLite transaction open across a network/process
external call.

1. Transaction A commits Task, CommandSession, ExecutionAttempt
   (`NotStarted`), ExternalOperation intent, Idempotency Record.
2. Transaction B commits the attempt's `InProgress` dispatch marker **before**
   the external call.
3. The external call occurs outside any DB transaction.
4. Transaction C, through the Core Loop, stores the receipt and terminal/
   reconciled outcome; this also writes events/outbox.

If the Core crashes at any point, recovery consults the last committed marker
and receipt. A dispatch marker without a receipt becomes
`OutcomeUnknown`/`ReconciliationRequired`, never a silent retry.

### R1-02 — Idempotency scopes

**DECISION:** Keep three scopes distinct:

| Scope | Key | Guarantees |
|---|---|---|
| Transport/request deduplication | authenticated connection + `request_id` | Duplicate delivery returns the same command result. |
| Command idempotency | command scope + `request_id` | Core commits one command outcome and replays the stored response. |
| External side-effect idempotency | `ExternalOperationId` + provider idempotency key if supported | At best provider-dependent; not guaranteed by Core. |

An internal Idempotency Record **cannot** guarantee exactly-once execution in a
third-party system. If the provider does not support an idempotency key, the
conservative policy is: do not automatically retry after an ambiguous outcome;
reconcile/query or require human action.

### R1-04 — Sequence allocation inside the commit

**DECISION:** Allocate sequences inside the Core Loop transaction:

- `system_meta.next_global_sequence` is advanced by the number of events in the
  transaction; events receive a contiguous global range in deterministic order
  (event ordinal in the transaction).
- Each aggregate has `next_aggregate_sequence`; events for that aggregate receive
  contiguous aggregate sequences in the same transaction.
- Rollback rolls back the counters: no committed sequence is consumed by a
  rolled-back transaction.
- No committed gaps are produced by rollback. Compaction/retention may remove
  old journal rows; the surviving sequence range and floor are explicit, not
  silently renumbered.
- Multiple aggregates in one transaction share one global range; aggregate
  sequences remain independent. Consumers must use global sequence for total
  journal order and aggregate sequence for aggregate-local order.

The journal and outbox receive the same `event_id`/sequence values in the same
transaction.

### R1-02 — Crash-window recovery summary

| Window | Durable observation | Automatic retry? | Same idempotency key? | Query external? | User action? | Duplicate side effect? |
|---|---|---|---|---|---|---|
| A. Before external call | Attempt `NotStarted` or dispatch marker absent | Yes, if operation is retryable | Yes, external operation key | No | No | No |
| A'. Dispatch marker committed, call maybe not made | `InProgress`, no receipt | No blind retry | Reuse same key only if provider supports | Yes | If no reconciliation API | Possible if provider not idempotent |
| B. During external call / Core crash | `InProgress`/no receipt | No | Only with provider semantics | Yes | If unqueryable | Possible |
| C. External success, no persisted receipt | `InProgress`/`OutcomeUnknown` | No | Query/reconcile first | Yes | If no receipt/query | Possible |
| D. External failure, response lost | `OutcomeUnknown` | Only after reconciliation | Same key if supported | Yes | If unqueryable | Possible |
| E. Committed success, Shell response lost | Idempotency record + committed state | No re-execution | Same request key returns stored result | No | None | No |

### R1 recovery ordering after a crash

1. Open/verify SQLite and schema version.
2. Roll back any uncommitted write transaction.
3. Mark stale AgentInstances/leases interrupted.
4. Mark non-terminal CommandSessions `Interrupted`.
5. For any attempt with a committed dispatch marker and no receipt:
   `OutcomeUnknown` → `ReconciliationRequired`.
6. Rebuild scheduler eligibility; do **not** enqueue reconciliation-required
   tasks.
7. Recover pending outbox/journal and publish only after ready.
8. Accept transport only after authoritative state is coherent.

### R1 failure semantics

- Transaction failure: full rollback; no sequence advance; explicit error.
- Commit success but response lost: state+idempotency committed; retry replays;
  snapshot/events recover the Shell.
- Database commit result unknown (e.g., connection loss at commit): query the
  authoritative store by idempotency key/transaction marker; if still unknown,
  enter recovery/retry with the same key; never assume success or failure.
- External side effect result unknown: follow the crash-window table; never
  convert to success from a missing response.
- Disk full/migration failure: fail startup/command, no partial authoritative
  state; operator intervention if persistent.

### SUPERSEDED

- Any Phase 0 description allowing the Application Service to call the store
  directly is **SUPERSEDED** by the Core Loop commit boundary.
- Any Phase 0 implication that outbox publication can occur before commit is
  **SUPERSEDED**.

---

## R2 revision — SQLite selection, durability and deployment

> **R2 notice:** Phase 0 proposed SQLite and R1 added transaction/sequence detail.
> This section records the R2-05 technical decision. It does **not** add a
> dependency or build/test SQLite. Actual Windows build evidence remains OPEN.

### R2-01 — Sequence allocation is part of the transaction

**DECISION:** The SQLite transaction itself updates
`system_meta.next_global_sequence` and per-aggregate sequence counters. There is
no in-memory sequence allocator and no non-transactional rowid sequence:

```text
BEGIN IMMEDIATE
  UPDATE system_meta SET next_global_sequence = next_global_sequence + :n
  UPDATE aggregate_sequence SET next_sequence = ...   -- per aggregate
  write aggregate rows
  INSERT events(global_sequence, aggregate_sequence, ...)
  INSERT outbox(event_id, global_sequence, ...)
  INSERT idempotency record
COMMIT
```

Rollback rolls back both the event rows and counters. Only committed events are
part of continuity; no permanent committed gap is produced by a rollback. See
[event-bus-semantics.md](event-bus-semantics.md) R2 for the complete contract.

### R2-05 — Candidate comparison

| Candidate | Execution model | Fit with single-writer loop | Windows/MSVC/build | Pros | Cons |
|---|---|---|---|---|---|
| `rusqlite` + `libsqlite3-sys` (bundled) | Synchronous | Excellent: direct transaction API in the Core Loop; no async runtime | Bundled C SQLite compiled into the binary; MSVC toolchain required; **not actually built in this design phase** | Small API, deterministic SQLite version, WAL/backup/migration control, matches single thread | Blocking calls; C build step; binary size |
| `sqlx` SQLite | Async/`Tokio`-oriented; SQLite driver has internal worker/connection behavior | Usable but adds async transaction/runtime complexity around a deliberate synchronous single-writer loop | Rust-only async stack plus SQLite; Windows build not tested here | Async I/O, migration tooling, compile-time query checks (optional) | Unnecessary runtime; async transaction semantics complicate a serialized loop; more dependencies |
| System SQLite via a dynamic library | Synchronous FFI | Good, but version is host-dependent | Requires installed SQLite DLL/version; deployment reproducibility risk | Smaller binary | Version drift, DLL discovery/ACL, upgrade compatibility |
| Embedded/custom KV or full event sourcing | Varies | Overkill for relational task/session/quota queries | Custom storage/migration burden | Tailored | Too much implementation/recovery risk for B2 |

### R2-05 — Decision

**DECISION:** Use **`rusqlite` with the bundled SQLite feature** (via
`libsqlite3-sys` bundled) for the first implementation, not `sqlx`, and not a
system DLL.

Why:

- The Core Loop is intentionally synchronous single-writer; blocking SQLite
  calls fit better than introducing an async runtime/transaction model.
- Bundled SQLite gives a reproducible SQLite version across developer and
  release builds.
- SQLite WAL/backup/migration APIs are directly available under explicit
  control.
- No ORM/additional query language is required.

**OPEN:** Actual `cargo build`/MSVC test, binary-size measurement, and C
toolchain availability on target Windows machines have not been verified in
this design phase. Do not claim they are tested.

### Recommended database settings (proposal)

| Setting | Decision | Reason |
|---|---|---|
| `journal_mode` | `WAL` | Concurrent read snapshot while writer works. |
| `synchronous` | `FULL` for committed command durability; revisit NORMAL after measurement | A local Core must not acknowledge a lost commit. |
| `foreign_keys` | `ON` | Referential integrity for tasks/sessions/grants. |
| `busy_timeout` | finite, e.g. 5000 ms | Single process; avoid infinite blocking. |
| `wal_autocheckpoint` | bounded, with explicit checkpoint at shutdown/backup | Bound WAL growth. |
| `integrity_check` | at startup/backup recovery | Detect corruption; fail closed. |
| `user_version`/migration table | explicit migration | No implicit schema mutation. |

### Transaction API design

**DECISION:** A storage adapter exposes only:

- `begin_immediate() -> Transaction`,
- transactional repository calls for aggregate/repository operations,
- `append_events_and_outbox(...)`,
- `put_idempotency(...)`,
- `commit()` / rollback-on-drop.

The Core Loop owns the call sequence; no handler/module receives a `Connection`.
Read snapshots use a separate read-only connection/read transaction. The
outbox dispatcher may update delivery metadata only, never aggregate tables.

### File location, WAL and backup (future recommendation)

- Proposed location: `%LOCALAPPDATA%\AetherOS\Core\state.sqlite3` (not implemented
  in B1; no directory created in this phase).
- Restrict file/directory ACL to the running user; do not store secrets in the
  DB.
- Use SQLite backup API or a checkpointed copy; verify `integrity_check` and
  restore only while Core is stopped.
- WAL: retain `.sqlite3-wal`/`.sqlite3-shm` with the DB; never copy only the main
  file while Core is live.
- Backup retention and user-facing restore are future Host Integration; Core must
  fail closed if startup integrity/version checks fail.

### Migration and failure policy

- Forward-only, versioned migrations; unknown newer `user_version` refuses
  startup.
- Take/verify a backup before destructive migration; abort on failure; no partial
  upgrade.
- On migration/corruption failure: do not serve authoritative writes; expose a
  recoverable startup error; operator/user intervention.
- On disk full: reject mutating commands, no false success; retain read-only
  operation only if safe.
- Pin the bundled SQLite version through Cargo.lock; record `sqlite_version()` in
  `system_meta` for diagnostics. Do not silently switch to system SQLite.

### R2 verification required before dependency approval

- **OPEN:** Windows MSVC build with bundled SQLite.
- **OPEN:** WAL + FULL durability crash tests, disk-full and corruption tests.
- **OPEN:** backup/restore and migration failure tests.
- **OPEN:** dependency/license review and binary-size budget.

---

## R2.1 revision — replay floor and snapshot boundary

> **R2.1 notice:** This clarifies the persistence-side boundary used by the event
> replay matrix. It does not alter the SQLite/sequence decision.

### Persistence invariants

**DECISION:** Persistence exposes a committed boundary:

```text
journal_last_sequence   = MAX(global_sequence) in committed journal
journal_floor_sequence  = lowest retained global_sequence
                          (if no retained event: journal_last_sequence + 1)
snapshot_global_sequence = last event reflected in the snapshot
```

A snapshot is valid for replay only when its `snapshot_global_sequence` is not
older than the replay floor boundary:

- `snapshot_global_sequence < journal_floor_sequence - 1` → too old; take a new
  snapshot.
- `snapshot_global_sequence == journal_floor_sequence - 1` → replay from
  `snapshot_global_sequence + 1 == journal_floor_sequence` is valid.
- `snapshot_global_sequence >= journal_floor_sequence` → replay from `+1` if the
  retained range is contiguous.

If the journal is empty (`last=0, floor=1` before any event), `last_seen=0` is a
valid empty replay boundary; a fresh client still receives an initial snapshot.

### Compaction safety

- Compaction advances the floor only after all events below the new floor are
  outside the supported replay/audit requirement.
- It never deletes an interior range; a missing interior sequence is corruption
  and forces snapshot recovery.
- After complete compaction, `floor = last + 1`; the minimum no-snapshot
  `last_seen` is `floor - 1 = last`.
- Snapshot creation and compaction are ordered through the Core Loop; a snapshot
  cannot claim a global sequence newer than its committed state read.
- Startup validates `floor <= last+1`, no interior gaps in the retained range,
  and snapshot/floor compatibility before accepting replay.

**SUPERSEDED:** Any R2 wording that used "last_seen >= floor" as the only replay
validity condition; the exact boundary is in `event-bus-semantics.md` R2.1.

---

## R2.2 revision — durable dispatch acceptance/send records

> **R2.2 notice:** R2.1's local Gate acceptance is **SUPERSEDED**. Persistence
> now records the Core Loop acceptance and send-start boundary.

### Additional tables

```text
dispatch_permits(
  permit_id PK, execution_attempt_id, grant_id, grant_version,
  lease_generation, fencing_token, gate_generation,
  status, expires_at, revision
)
dispatch_acceptances(
  acceptance_id PK, permit_id, gate_generation,
  status accepted|rejected, accepted_revision, reason, created_at,
  UNIQUE(permit_id, gate_generation)
)
dispatch_sends(
  send_id PK, permit_id, acceptance_id,
  status not_started|started|receipt_recorded,
  started_at, provider_operation_ref, receipt_id, revision
)
```

### Transaction boundaries

1. Create provisional `dispatch_permits`.
2. `AcceptDispatch` command transaction: check current grant/version/lease/permit;
   insert `dispatch_acceptances`; audit/outbox; commit.
3. `BeginDispatchSend` command transaction: verify accepted acceptance and
   current lease; insert/transition `dispatch_sends(started)`; commit.
4. External send after the send-started commit.
5. Receipt/outcome transaction through Core Loop.

**DECISION:** No external send before `dispatch_acceptances(accepted)` and
`dispatch_sends(started)` are committed. No database transaction is held across
the external call.

### Recovery invariants

- No acceptance record: no authorized send; retry acceptance only if valid.
- Accepted but no send-started: no send known; resume BeginSend once under the
  same acceptance/generation.
- Send-started without receipt: `OutcomeUnknown`/`ReconciliationRequired`; no
  blind retry.
- Acceptance response lost: duplicate acceptance id returns stored result; no
  second acceptance.
- Stale gate generation/permit after reconnect: reject; new permit/acceptance
  required.
- Revocation after acceptance: accepted decision durable; dispatch may be
  in-flight; reconcile; no remote cancellation claim.

**OPEN:** Exact table names/columns and crash-test implementation are future.
No SQLite code is implemented in this phase.

---

## R2.3 revision — provisional acceptance, BeginSend, and recovery records

> **R2.3 notice:** R2.2 accepted-row-as-authority is **SUPERSEDED**. Acceptance
> remains a historical/provisional preflight record; BeginSend is current
> execution authority.

### Revised logical records

```text
dispatch_permits(
  permit_id PK, execution_attempt_id, grant_id, grant_version,
  lease_generation, fencing_token, gate_generation,
  status provisional|rejected|expired|consumed,
  expires_at, revision
)
dispatch_acceptances(
  acceptance_id PK, permit_id, gate_generation,
  status provisional_accepted|rejected,
  accepted_revision, reason, created_at,
  UNIQUE(permit_id, gate_generation)
)
dispatch_sends(
  send_authorization_id PK, permit_id, acceptance_id,
  gate_generation, status started|receipt_recorded,
  started_at, provider_operation_ref, receipt_id, revision
)
```

`dispatch_acceptances(status=provisional_accepted)` is not current send
authority after a generation change or revocation. `dispatch_sends(status=started)`
is the local send authorization/uncertainty boundary.

### BeginSend transaction

```text
BEGIN IMMEDIATE
  load permit + acceptance + attempt + grant + lease
  require permit/gate generation current, acceptance provisional,
          grant active/version match, not expired, no revocation order
  if invalid: rollback/reject; no send
  insert/transition dispatch_sends(status=started)
  append event/outbox/audit
COMMIT
```

Only after commit may Gate send. A transaction rollback means no BeginSend
authorization and no external send.

### Recovery

- Provisional acceptance but no BeginSend: not send authority; new gate
  generation must obtain a new permit/acceptance; old acceptance is history.
- BeginSend started but no receipt: unknown/reconciliation; no blind retry.
- Duplicate BeginSend: same ID returns stored result; a caller that cannot prove
  it is the original live Gate must not send on an already-started result.
- Revocation before BeginSend: transaction rejects.
- Revocation after BeginSend: send may happen; reconcile; no remote cancellation
  claim.
- No exactly-once.

**SUPERSEDED:** R2.2 "accepted but no send-started → resume under same
acceptance" for a new Gate generation. New generation requires new
permit/acceptance; same live generation may BeginSend after revalidation.

---

## R2.4 revision — Gate generation, receipt, and reconciliation records

> **R2.4 notice:** Adds durable records for gate authority, receipt evidence, and
> formal reconciliation. No SQLite code is implemented.

### Additional tables

```text
gate_instances(
  gate_instance_id PK, process_identity, status registered|retired,
  registered_at, revision
)
gate_generations(
  gate_generation PK, gate_instance_id, status registered|active|fenced|interrupted|rejected,
  activated_revision, fenced_reason, created_at
)
system_meta(
  ..., gate_generation_counter, active_gate_generation, core_epoch
)
receipts(
  receipt_id PK, provider_receipt_id, external_operation_id,
  execution_attempt_id, send_authorization_id, gate_generation,
  receipt_class, trust/source, evidence_hash, received_at, provider_at,
  status recorded|verified|contradictory|late, revision
)
reconciliations(
  reconciliation_id PK, external_operation_id, execution_attempt_id,
  state not_required|required|in_progress|resolved_succeeded|resolved_not_executed|
        resolved_failed_no_side_effect|resolved_partially_executed|
        unresolved_outcome_unknown|quarantined,
  actor, rationale, evidence_ref, decided_at, revision
)
```

### Transactions

- Gate activation: Core Loop single transaction (counter, old fenced, new active,
  system_meta, audit/outbox), durable commit.
- BeginSend: verifies current generation/instance/lease/permit/acceptance; commits
  SendStarted; no send before commit.
- Receipt ingestion: validates trusted source/identity and idempotency; appends
  immutable receipt evidence; duplicate returns existing; conflicting evidence
  becomes contradictory/reconciliation, not overwrite.
- Reconciliation: explicit Core Loop transition with evidence/actor/rationale;
  may resolve or leave unknown; never issues a duplicate external operation.
- Old-generation receipt: accepted as late/orphan evidence linked to old
  send; no new send authority.
- No exactly-once external execution.

### Recovery invariants

- Active generation is read from committed system_meta; old fenced/interrupted
  generations cannot BeginSend.
- SendStarted from old generation remains potentially in-flight; never erased.
- Receipt after gate generation change is evidence; reconcile.
- OutcomeUnknown/ReconciliationRequired blocks ordinary scheduler retry.
- Receipts do not silently overwrite terminal states; reconciliation is explicit.

---

## R2.5 revision — provider contracts and identity/cancellation records

### Provider contract table

```text
provider_contracts(
  contract_id PK, provider_id, operation_type,
  provider_contract_version, key_scope, retention_period,
  duplicate_same_payload, duplicate_different_payload,
  query_capability, result_consistency,
  last_verified_at, status verified|invalidated,
  reviewer, evidence_ref, revision
)
```

**DECISION:** `idempotency_records`/external operation rows reference the exact
`contract_id`/version used. A contract invalidation/version change does not
retroactively grant retry safety; unresolved operations remain
OutcomeUnknown/ReconciliationRequired. Provider idempotency is never recorded as
Core exactly-once.

### Task/external outcome records

- Task cancellation/control records are separate from ExternalOperation outcome/
  receipt/reconciliation records.
- A cancelled Task may have a confirmed external success/partial/unknown effect
  in the same audit transaction; the records must preserve both facts and never
  imply cancellation stopped external execution.
- Late receipts link to the original attempt/operation, not to a new Task
  lifecycle event.
- No silent state overwrite; reconciliation explicit.

**SUPERSEDED:** The earlier `external_operations.supports_provider_idempotency`
boolean is insufficient. R2.5 replaces it with a reviewed
`provider_contract_id`/contract version and the full Provider Capability Contract
fields (scope, retention, payload fingerprint, duplicate behavior, query,
consistency). A boolean "supports idempotency" must not be used to authorize retry.
