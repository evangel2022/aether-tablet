# Aether OS System Core Implementation Roadmap v1.0

Status: **PLANNING ONLY — NOT IMPLEMENTED**

Authority: [Architecture Baseline v1.0](BASELINE-v1.0.md), ADR-001–037.

This roadmap is a dependency-ordered plan. It does not authorize implementation.
Each phase requires its own audit, fixed Git baseline, explicit authorization,
tests/evidence, and acceptance review before the next phase starts.

## 1. Roadmap principles

**DESIGN APPROVED:**

- Build the smallest durable Core first; do not start transport, Agent execution,
  or UI integration before durability/transaction semantics are proven.
- One phase = one bounded change with executable acceptance evidence.
- No phase may introduce an architecture exception without an ADR and checker
  review.
- No phase may use mock/simulated behavior while claiming real AI execution.
- All external side effects remain behind explicit capability/dispatch/receipt
  boundaries.
- P9–P11 (transport identity, Gate identity, Dispatch Gate) must be
  independently buildable before Full IPC; Full IPC is not a prerequisite for
  Gate identity or Dispatch Gate.

## 2. Dependency graph

```mermaid
flowchart TD
    P1[P1 SQLite Persistence] --> P2[P2 Core Loop]
    P2 --> P3[P3 Journal/Outbox]
    P3 --> P4[P4 Snapshot/Replay]
    P2 --> P5[P5 Agent Registry]
    P5 --> P6[P6 Task/CommandSession]
    P6 --> P7[P7 Scheduler]
    P2 --> P8[P8 Capability Broker]
    P2 --> P9[P9 Transport Identity Foundation]
    P9 --> P10[P10 Gate Identity/Generation]
    P6 --> P11[P11 Dispatch Gate]
    P8 --> P11
    P10 --> P11
    P3 --> P12[P12 Receipt/Reconciliation]
    P6 --> P12
    P11 --> P12
    P4 --> P13[P13 Full Named Pipe IPC]
    P9 --> P13
    P10 --> P13
    P11 --> P13
    P12 --> P13
    P8 --> P13
    P13 --> P14[P14 React Shell Integration]
    P4 --> P14
    P14 --> P15[P15 OS Guest Isolation]
    P14 --> P16[P16 Tauri Host Integration]
```

**Dependency rule:** P13 consumes P9/P10/P11/P12/P4; P9/P10/P11 must not depend on
full request/response/event-stream IPC.

## 3. Phase summary

| Phase | Name | Primary output | Blocking prerequisite |
|---|---|---|---|
| P1 | SQLite Persistence | durable store + migrations | architecture approval |
| P2 | Core Loop | serialized command transaction | P1 |
| P3 | Event Journal/Outbox | atomic journal/outbox | P2 |
| P4 | Snapshot/Replay | replay floor/snapshot baseline | P3 |
| P5 | Agent Registry | definition/instance registry | P2 |
| P6 | Task/CommandSession | durable task/session/attempt states | P5 |
| P7 | Scheduler | eligibility/permits | P6 |
| P8 | Capability Broker | default-deny grants/revocation | P2 |
| P9 | Transport Identity Foundation | authenticated connection context | P2 + Windows design approval |
| P10 | Gate Identity/Generation | Core-authoritative Gate identity | P9 |
| P11 | Dispatch Gate | BeginSend/send uncertainty | P6/P8/P10 |
| P12 | Receipt/Reconciliation | evidence/reconciliation | P3/P6/P11 |
| P13 | Full Named Pipe IPC | request/response/event stream | P4/P9/P10/P11/P12 |
| P14 | React Shell Integration | runtime-validated Shell client | P13/P4 |
| P15 | OS Guest Isolation | OS-level isolation | P14 + Host Integration approval |
| P16 | Tauri Host Integration | B9 Host layer | B2 close + B9 approval |

## 4. P1 — SQLite Persistence (detailed)

### Goal

Add a durable SQLite adapter and versioned migrations behind a storage port.

### Prerequisites

- Architecture baseline approval.
- ADR-004, ADR-013, ADR-018, ADR-022, ADR-026.
- Decide/approve bundled `rusqlite`/`libsqlite3-sys`, Windows MSVC build, and
  per-file checker exceptions.

### Modification scope

- `crates/aether-core/src/persistence/**` (new).
- Core wiring only enough to expose a store port; no business modules.
- Architecture checker allowlist file(s) and tests (separate reviewed change).
- No UI/protocol changes.

### Interfaces

```text
Store::open(path, config) -> Result<Store, StoreError>
Store::begin_immediate() -> Transaction
Transaction::{aggregate_get/put, append_event, append_outbox,
              put_idempotency, commit/rollback}
Store::read_snapshot() -> committed read view
Store::migrate() -> Result<MigrationReport, MigrationError>
```

### Data structures / initial schema

- `schema_migrations` / `PRAGMA user_version`.
- `system_meta(system_id, core_version, protocol_version, revision,
  next_global_sequence, active_gate_generation, core_epoch)`
- Domain/task/session/attempt/event/outbox/idempotency tables required by later
  phases; create minimal stable foundations now, not speculative runtime logic.
- FK/unique constraints for IDs, request idempotency, event id, outbox.

### Database migration

- `0001_initial.sql`; forward-only migration runner; transaction-wrapped.
- Record schema version and SQLite version in `system_meta`.
- Backup before destructive migration; refuse unknown newer version.

### Normal-path tests

- open/create, migrate from empty, reopen/read/write, transaction commit.
- FK/unique/idempotency constraints.
- WAL read snapshot while writer active.

### Failure-injection tests

- crash/rollback at each transaction step;
- disk full/read-only file;
- corrupt DB/integrity check;
- migration failure; backup/restore;
- duplicate migration/version refusal.

### Security tests

- DB/file ACL restricted to user;
- no SQL string interpolation of untrusted input;
- no DB handle outside persistence module;
- architecture checker rejects fs outside exact persistence files.

### Acceptance commands (future; not executed in this phase)

```text
cargo test --manifest-path crates/Cargo.toml -p aether-core persistence
cargo clippy --manifest-path crates/Cargo.toml --workspace --all-targets --locked --offline
npm run arch:check
```

### Acceptance criteria

- Empty DB migrates and reopens deterministically.
- Committed state survives process restart; rollback leaves no state/sequence.
- No business module has DB access.
- Persistence checker exception is exact-file/API scoped.
- Failure injection evidence is attached.

### Rollback

- Stop Core; restore pre-migration backup; remove migration/version only in
  controlled test environment; no destructive rollback in production.
- Keep store feature isolated so Core can run without it during rollback.

### Out of scope

- Full event sourcing; scheduler/task logic; full IPC; external providers.

## 5. P2 — Core Loop (detailed)

### Goal

Implement the single-writer command transaction boundary and revision/idempotency.

### Prerequisites

P1 accepted; ADR-005/013/018/020.

### Modification scope

- `runtime/`, `application/`, `state/`, `persistence` integration.
- No transport/Shell code; internal command API only.

### Interfaces

```text
BusinessCommand { command_id, request_id, auth_context, expected_revision }
CommandResult { committed_revision, response_ref }
CoreLoop::submit(command) -> Result<...>
CoreLoop::run_until_shutdown()
```

### Data structures

- command envelope/queue;
- transaction record;
- aggregate revision;
- idempotency record keyed by command scope + request_id;
- committed response reference.

### Migration

- Add revision/idempotency/outbox columns/tables required by P2; versioned
  migration `0002_core_loop`.

### Normal tests

- serialized commands, revision increment, idempotent duplicate, stale revision,
  read-after-commit.

### Failure injection

- crash before/after state write, journal, outbox, idempotency, commit;
- lost response/retry;
- DB busy/lock timeout.

### Security tests

- no handler has DB handle;
- auth/authorization context required;
- fail closed on malformed command.

### Acceptance commands (future)

```text
cargo test --manifest-path crates/Cargo.toml -p aether-core core_loop
cargo clippy --manifest-path crates/Cargo.toml --workspace --all-targets --locked --offline
```

### Acceptance

- state+journal+outbox+idempotency commit atomically;
- rollback leaves no partial state/sequence;
- duplicate command returns stored result;
- no external call inside transaction.

### Rollback

- Revert Core Loop module/wiring; keep DB schema additive/backward compatible;
  restore DB only if migration not backward-compatible.

### Out of scope

- scheduler/registry semantics; IPC; external providers.

## 6. P3 — Event Journal / Outbox (detailed)

### Goal

Implement atomic journal/outbox sequence allocation and at-least-once publication
semantics.

### Prerequisites

P2 accepted; ADR-008/015/018.

### Modification scope

`events/`, persistence tables, outbox dispatcher; no Shell stream.

### Interfaces

```text
EventEnvelope { event_id, aggregate_type/id, sequence, global_sequence,
                event_version, at_ms, correlation/causation, provenance, payload }
Journal::append(tx, events)
Outbox::claim_batch/limit
Outbox::mark_published(event_id)
```

### Data structures

Events/outbox tables; sequence counters; dispatcher cursor/retry metadata.

### Migration

`0003_events_outbox`; FK from outbox to event; global sequence unique.

### Normal tests

- contiguous global/aggregate sequences;
- same transaction ordering;
- outbox retry/idempotent publication;
- event dedupe.

### Failure injection

- crash before/after journal/outbox commit;
- dispatcher crash/retry;
- duplicate delivery;
- sequence rollback.

### Security tests

- dispatcher cannot mutate business state;
- event payload validation/permission projection;
- bounded event size.

### Acceptance commands (future)

```text
cargo test --manifest-path crates/Cargo.toml -p aether-core events
cargo test --manifest-path crates/Cargo.toml -p aether-core persistence
```

### Acceptance

- journal/outbox commit with state atomically;
- no committed sequence gaps from rollback;
- outbox at-least-once with event-id dedupe; no exactly-once claim.

### Rollback

- Stop dispatcher; keep append-only journal; roll back new dispatcher schema only
  if backward-compatible; never delete already committed events.

### Out of scope

- Full IPC stream; snapshot compaction; UI event projection.

## 7. P4 — Snapshot / Replay (detailed)

### Goal

Implement authoritative snapshot boundaries and replay floor/resync logic.

### Prerequisites

P3 accepted; ADR-015/018/024.

### Modification scope

Snapshot builder/query, replay service, compaction floor metadata; internal only.

### Interfaces

```text
Snapshot { snapshot_id, global_sequence, state_revision, created_at,
           schema_version, protocol_version }
Replay::plan(last_seen) -> Replay | SnapshotRequired
Replay::read_after(last_seen, max) -> events
```

### Data structures

Snapshot metadata; journal floor; replay plan/error; retention cursor.

### Migration

`0004_snapshot_floor`; no destructive event deletion initially.

### Normal tests

- `last_seen == floor - 1` valid;
- `last_seen < floor - 1` snapshot;
- snapshot + replay boundary;
- empty/full compaction;
- multi-aggregate ordering.

### Failure injection

- gap/corruption → snapshot;
- compaction crash; floor/contiguity verification;
- snapshot read vs write race.

### Security tests

- replay reads only committed/authorized events;
- no event injection; no silent gap.

### Acceptance commands (future)

```text
cargo test --manifest-path crates/Cargo.toml -p aether-core replay
cargo test --manifest-path crates/Cargo.toml -p aether-core snapshot
```

### Acceptance

- replay never crosses a gap;
- snapshot at sequence N, replay from N+1;
- compaction preserves floor/continuity rules.

### Rollback

- Stop compaction; retain journal; restore floor/snapshot metadata from backup;
  replay remains disabled if inconsistent.

### Out of scope

- Shell subscription; protocol fields; long-term archive policy.

## 8. P5 — Agent Registry

**Goal:** Durable Agent definitions/instances, leases/recovery.
**Prereqs:** P2. **ADRs:** 003/012/035. **Modules:** agents/domain.
**Data:** agent, agent_instance, generation/lease. **Migration:** `0005_agents`.
**Normal tests:** register/activate/stop/crash/recover; unique IDs.
**Failure injection:** crash/heartbeat loss; duplicate registration.
**Security:** definition capability claims not grants; no execution.
**Acceptance commands (future):** `cargo test -p aether-core agent_registry`.
**Acceptance:** definitions survive instances; stale generation rejected; no
static-map-only registry. **Rollback:** disable registry reads/writes; additive
migration. **Out of scope:** process execution/OS isolation.

## 9. P6 — Task / CommandSession

**Goal:** Durable Task/CommandSession/ExecutionAttempt and dual control/effect
states.
**Prereqs:** P5. **ADRs:** 002/012/029/036. **Modules:** tasks/sessions.
**Data:** Task, Session, Attempt, ExternalOperation, cancellation/intent.
**Migration:** `0006_tasks_sessions_attempts`.
**Normal tests:** state transitions, cancel before/after BeginSend, unknown
outcome, idempotent duplicate, late receipt evidence.
**Failure:** Core/Agent crash, response loss, duplicate command.
**Security:** capability context; no external execution.
**Acceptance commands:** `cargo test -p aether-core task_session`.
**Acceptance:** control/effect independent; no completion from BeginSend.
**Rollback:** stop new task creation; keep terminal history. **Out of scope:**
scheduler/execution/provider calls.

## 10. P7 — Scheduler

**Goal:** Eligibility/permits/dependencies/quota/retry/recovery.
**Prereqs:** P6. **ADRs:** 009/012/036. **Modules:** scheduler/tasks/registry.
**Data:** eligibility queue, lease/permit proposal. **Migration:** `0007_scheduler`
if durable lease fields needed.
**Normal tests:** priority/fairness/deps/quota, OutcomeUnknown blocked.
**Failure:** restart rebuild, stale lease, duplicate permit.
**Security:** no DB writes; no execution.
**Acceptance command:** `cargo test -p aether-core scheduler`.
**Acceptance:** proposal only; no auto retry unknown. **Rollback:** stop
scheduler; tasks remain queued. **Out of scope:** distributed scheduling.

## 11. P8 — Capability Broker

**Goal:** Default-deny definitions/grants/revocation/audit/fencing.
**Prereqs:** P2. **ADRs:** 006/014/027/029/035. **Modules:** capabilities.
**Data:** definitions/grants/audit. **Migration:** `0008_capabilities`.
**Normal tests:** default deny/scope/expiry/revoke/version; audit.
**Failure:** store failure fail closed; duplicate request.
**Security:** revocation/fencing; no OS claim.
**Acceptance command:** `cargo test -p aether-core capabilities`.
**Acceptance:** no grant → deny; stale version denied. **Rollback:** disable new
grants/checks fail closed. **Out of scope:** OS sandbox.

## 12. P9 — Transport Identity Foundation

**Goal:** Minimal authenticated local connection context, without full IPC/Gate
generation.
**Prereqs:** P2 + Windows security design approval. **ADRs:** 021/035.
**Modules:** transport/windows identity foundation.
**Data:** connection context (connection_id, PID, creation time, SID, image
path, nonce).
**Migration:** `0009_transport_identity` only if durable audit needed.
**Normal tests:** DACL, remote client rejection, user/process verification,
connection lifecycle.
**Failure:** API failure/identity mismatch/connection replacement → fail closed.
**Security:** same-SID processes; Named Pipe is not a sandbox.
**Acceptance commands:** future Windows-specific integration tests; none executed.
**Acceptance:** verified connection context; no ID-only auth; no full IPC needed.
**Rollback:** disable transport listener; no business state. **Out of scope:**
request/response, event stream, Gate registration, Full IPC.
**Dependency fix:** P9 must not require P10/P11/P13.

## 13. P10 — Gate Identity / Generation

**Goal:** Gate registration, Core-issued instance ID, generation/epoch,
activation/revocation/recovery.
**Prereqs:** P9 + P1/P2. **ADRs:** 030/032/035. **Modules:** gate/registry.
**Data:** gate instance/generation/active generation/core epoch.
**Migration:** `0010_gate_identity`.
**Normal tests:** registration, activation, fencing, restart/reconnect, multiple
Gate serialization.
**Failure:** identity mismatch, duplicate activation, Core restart.
**Security:** OS binding distinct from generation; old generation cannot send.
**Acceptance commands:** `cargo test -p aether-core gate_identity`.
**Acceptance:** unique persistent active generation; no stale generation BeginSend.
**Rollback:** fence all generations; disable activation. **Out of scope:** full
IPC/event subscription; Gate local execution.

## 14. P11 — Dispatch Gate

**Goal:** Provisional acceptance, BeginSend recheck, SendStarted uncertainty.
**Prereqs:** P6/P8/P10. **ADRs:** 019/027/029/031. **Modules:** gate/sessions.
**Data:** permit/acceptance/send authorization. **Migration:** `0011_dispatch_gate`.
**Normal tests:** revocation before/after acceptance, BeginSend recheck, duplicate
acceptance, generation mismatch.
**Failure:** crash before/after BeginSend; acceptance response loss.
**Security:** no dispatch from cache; no remote cancellation claim.
**Acceptance command:** `cargo test -p aether-core dispatch_gate`.
**Acceptance:** accepted provisional, BeginSend local boundary, no exactly-once.
**Rollback:** revoke gate generation/fence permits; no send. **Out of scope:**
full IPC/provider integration.

## 15. P12 — Receipt / Reconciliation

**Goal:** Trusted receipts, late/contradictory evidence, explicit reconciliation.
**Prereqs:** P3/P6/P11. **ADRs:** 033/034/036/037. **Modules:** sessions/events.
**Data:** receipt/reconciliation/case. **Migration:** `0012_receipts_reconciliation`.
**Normal tests:** taxonomy, duplicate/contradictory, late receipt, query unavailable.
**Failure:** provider unavailable, receipt after revoke/cancel.
**Security:** trusted source/identity; no silent overwrite; audit.
**Acceptance command:** `cargo test -p aether-core receipts_reconciliation`.
**Acceptance:** unknown/partial blocked; reconciliation explicit; no exactly-once.
**Rollback:** disable automatic reconciliation; retain evidence. **Out of scope:**
provider-specific SDKs; full IPC.

## 16. P13 — Full Named Pipe IPC

**Goal:** Full request/response and event stream with reconnect/replay/quota/
timeout/backpressure.
**Prereqs:** P4/P9/P10/P11/P12/P8. **ADRs:** 007/016/020/021.
**Modules:** transport/protocol_adapter.
**Data:** transport envelope, connection session, replay cursor.
**Migration:** `0013_ipc_audit` if needed.
**Normal tests:** handshake, version fail closed, framing, request correlation,
event stream, replay/resync.
**Failure:** disconnect/reconnect, slow consumer, oversized message, timeout,
quota exhaustion, duplicate request.
**Security:** SID/process binding, replay prevention, no free-text principal.
**Acceptance commands:** future integration tests; no actual execution in this
phase.
**Acceptance:** at-least-once events, snapshot/replay, no exactly-once; bounded
resources. **Rollback:** close IPC endpoint; Core durable state remains.
**Out of scope:** UI, OS isolation.

## 17. P14 — React Shell Integration

**Goal:** Runtime-validated Shell client, snapshot/event projection, reconnect.
**Prereqs:** P13/P4. **ADRs:** 007/020/021. **Modules:** TypeScript core + Shell.
**Data:** parsed DTO/projections; no Core authority.
**Migration:** none.
**Normal tests:** handshake, schema/parser, replay/resync, no cast.
**Failure:** version mismatch, malformed frame, disconnect, stale snapshot.
**Security:** no untrusted principal; validation before state.
**Acceptance commands:** future TS/unit/E2E; not executed.
**Acceptance:** no `JSON.parse as T`; fail closed mismatch. **Rollback:** Shell
feature flag off. **Out of scope:** Tauri/OS integration.

## 18. P15 — OS Guest Isolation

**Goal:** Windows OS-level App/Agent isolation under Host Integration.
**Prereqs:** P14 + Host Integration approval. **ADRs:** 006/011/035.
**Modules:** future host_integration.
**Data:** OS isolation descriptors/tokens, not Core authorization shortcuts.
**Migration:** future.
**Normal/failure/security tests:** job/AppContainer/restricted token, process
termination, escape/capability tests.
**Acceptance:** OS-enforced isolation; Core grants are not sandbox proof.
**Rollback:** disable guest execution. **Out of scope:** B2 implementation.
**Status:** DEFERRED.

## 19. P16 — Tauri Host Integration

**Goal:** B9 Host Integration/shell responsibilities only.
**Prereqs:** B2 close + B9 approval. **ADRs:** 001/011.
**Modules:** future host integration.
**Data/migration:** future.
**Tests:** host lifecycle, security boundary, packaging.
**Acceptance:** Tauri not in Core; no Core dependency.
**Rollback:** remove host layer/feature flag.
**Out of scope:** B2 Core implementation.
**Status:** DEFERRED.

## 20. Phase gates

Every phase requires:

1. fixed Git baseline/audit;
2. explicit authorization;
3. implementation within declared scope;
4. normal/failure/security tests with actual evidence;
5. architecture checker update/review if boundary changes;
6. no unresolved critical defect;
7. human acceptance before next phase.

**FACT:** No implementation, migration, dependency installation, VM, or runtime
test was performed in this planning phase.
