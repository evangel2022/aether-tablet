# Aether OS System Core Architecture Baseline v1.0

Status: **DESIGN APPROVED — NOT IMPLEMENTED**

Baseline authority: P2.0-B2 Final Architecture Review (PASS)

Freeze date: 2026-11-20

This document freezes the B2 Phase 0 architecture design. It does not claim any
runtime implementation. Every decision below is a design approval, not a code or
test result. Changes require a new ADR and explicit human approval.

## 1. Product and system boundary

**DESIGN APPROVED:**

Aether OS is a local AI-native desktop experience with:

- a **Rust System Core** process that owns durable runtime state;
- a **React 19 + TypeScript Desktop Shell** that renders UI and validates
  cross-process messages at runtime;
- future Python/model ecosystem integration outside the Core security boundary;
- no Tauri integration in B2 (deferred to B9 Host Integration);
- no real AI/Agent execution in the current product; existing Shell activity is
  simulated/demo data.

**NOT IMPLEMENTED:** Core runtime state, IPC, persistence, scheduler, external
model calls, Agent/App process execution, and Host Integration.

## 2. High-level architecture

```mermaid
flowchart LR
    Shell["React Desktop Shell\nfuture transport client"] -. future IPC .-> Transport
    subgraph Core["Rust System Core process"]
        Transport["Transport Adapter\n(auth + protocol)"]
        Adapter["Protocol Adapter\nvalidation only"]
        App["Application Service\npure prepare/validate"]
        Loop["Core Loop\nsole business committer"]
        State["State transitions"]
        Store["SQLite Store"]
        Journal["Event Journal + Outbox"]
        Scheduler["Scheduler\npermit proposals"]
        Registry["Agent Registry"]
        Sessions["Session/Attempt Manager"]
        Capability["Capability Broker"]
        Gate["Dispatch Gate"]
        Reconcile["Receipt + Reconciliation"]
    end
    Provider["External Provider"]
    Mesh["Future Host Integration"]
    Adapter --> App --> Loop
    Loop --> State
    Loop --> Store
    Loop --> Journal
    Scheduler -. commands .-> Loop
    Registry -. commands .-> Loop
    Sessions -. commands .-> Loop
    Capability -. commands .-> Loop
    Loop --> Gate
    Gate --> Provider
    Journal -. events/replay .-> Transport
    Mesh -. future OS isolation .-> Provider
```

**FACT:** B1 currently implements only a headless Core with `hello`, `ping`, and
`get_snapshot`; no IPC, persistence, scheduler, event bus, or execution.

## 3. Rust System Core boundary

**DESIGN APPROVED:**

- One Core process; modular monolith; no per-Agent/App process model in B2.
- `aether-domain`: pure validated domain values.
- `aether-protocol`: wire DTOs and schema only; no transport/runtime.
- `aether-core`: runtime modules and the future Core Loop.
- Core has no React/DOM/browser/Tauri dependency.
- Filesystem/network/platform access is restricted to exact reviewed adapter
  files, never directory-wide or crate-wide.

**NOT IMPLEMENTED:** The modules shown above are targets, not source files.

## 4. React Desktop Shell boundary

**DESIGN APPROVED:**

- React Shell renders UI and owns UI-only state (windows, appearance, locale).
- Shell may cache projections but never mutates Core authoritative state.
- Every cross-process message must pass runtime schema + semantic parser; a
  TypeScript cast is not validation.
- Protocol version mismatch fails closed; no fallback.
- UI view models are projections, not Core authority.

**NOT IMPLEMENTED:** IPC client, event subscription, real Core data integration.
The existing UI remains demo/local.

## 5. Core Loop single-writer principle

**DESIGN APPROVED:**

- The Core Loop is the **only business-state committer**.
- Application Service prepares pure transition plans; it has no database handle.
- Persistence is a transaction adapter called only by the Core Loop.
- Scheduler, Registry, Session Manager, Capability Broker, and Event Bus cannot
  write business state directly.
- One transaction covers business state + journal + outbox + idempotency + revision.
- No external operation runs inside a database transaction.
- Reads use committed read transactions/snapshots; no dirty reads.
- Stale expected revisions are rejected; no last-write-wins.

## 6. Persistence

**DESIGN APPROVED:**

- SQLite (rusqlite bundled; exact Windows build verification remains OPEN).
- WAL; `synchronous=FULL` for committed command durability initially.
- Deterministic versioned migrations; forward-only; backup before destructive
  migration.
- Authoritative relational state plus append-only journal/outbox in the same DB.
- Explicit global/aggregate sequence counters allocated in the Core transaction.
- Crash recovery marks interrupted sessions/attempts and reconciles pending
  outbox; no success assumption.
- DB path/file ACL and backup/restore policy are design targets; not implemented.

**NOT IMPLEMENTED:** No SQLite dependency, schema, migration, or DB file exists.

## 7. Domain model

**DESIGN APPROVED:**

Core entities:

- System
- Agent Definition / Agent Instance
- App Manifest / App Instance (runtime deferred)
- Task
- TaskDependency
- CommandSession (`RunId`)
- ExecutionAttempt
- ExternalOperation
- ExternalOperationReceipt
- Capability / CapabilityGrant
- RuntimeEvent
- RuntimeProvenance

Validated domain values from B1 are preserved:

- non-empty trimmed IDs;
- strict `RuntimeProvenance` (simulated/model rules, no explicit model null);
- JavaScript-safe `UnixMillis`;
- stable B1 wire status enums.

**FACT:** B1 domain types exist. B2 runtime entities (instances, sessions,
attempts, grants, receipts) are design-only.

## 8. Task / Session / Attempt / ExternalOperation

**DESIGN APPROVED:**

```text
Task
 └─ CommandSession (RunId)
     └─ ExecutionAttempt
         ├─ ExternalOperation
         └─ ExternalOperationReceipt
```

- Task is durable business work.
- CommandSession is one execution lineage/attempt; `RunId`.
- ExecutionAttempt is one actual dispatch attempt.
- ExternalOperation records intent/fingerprint/idempotency contract.
- Receipt is immutable evidence.
- Task control state, execution state, external outcome, and reconciliation are
  **independent dimensions**.
- Task cancelled does not imply external non-execution.
- External success does not automatically complete a cancelled Task.
- OutcomeUnknown blocks ordinary scheduler retry.
- Partial execution requires reconciliation; late receipts are auditable evidence.

## 9. Scheduler

**DESIGN APPROVED:**

- Scheduler assigns execution permits/eligibility; it does not execute models or
  spawn processes.
- Dependencies, priority, quotas, concurrency, timeout, cancellation, retry
  policy, fairness, and recovery are defined.
- It cannot write business state; it submits internal commands to Core Loop.
- OutcomeUnknown/ReconciliationRequired are not eligible for ordinary retry.
- No distributed scheduler in B2.

## 10. Capability Broker

**DESIGN APPROVED:**

- Default deny.
- Definition / request / grant / decision / revocation / audit are distinct.
- Grants are scoped, versioned/fenced, expiring, revocable.
- Every actual capability use checks current status/version; revoked/stale context
  fails closed.
- Revocation denies new uses and best-effort cancels/handles in-flight work.
- Capability checks are application authorization, **not OS isolation**.
- Same-user malicious processes are not contained by a capability grant.

## 11. Dispatch Gate

**DESIGN APPROVED:**

- DispatchPermit is provisional.
- DispatchAcceptance is provisional preflight; it does not independently
  authorize a future send.
- `BeginSend` is a Core Loop command that rechecks current grant/version, permit,
  expiry, acceptance, lease/generation, and Core epoch.
- BeginSend commit is the local send authorization boundary.
- `SendStarted` is an uncertainty boundary; it does not prove bytes sent,
  provider receipt, or execution.
- No receipt after SendStarted → OutcomeUnknown/ReconciliationRequired.
- Revocation before BeginSend rejects; revocation after BeginSend cannot
  guarantee remote cancellation.
- No exactly-once external execution claim.

## 12. Gate identity and generation

**DESIGN APPROVED:**

- Gate OS identity authentication is distinct from Core generation fencing.
- Windows user SID and process identity are verified at connection/registration.
- Client-supplied Gate IDs are declarations, not credentials.
- Core issues/binds Gate instance identity.
- Core persists a single authoritative active Gate generation and `core_epoch`.
- Only Core Loop activation changes the active generation.
- New generation fences old generation for new sends.
- Existing/committed SendStarted from an old generation remains uncertain
  evidence; it is never treated as not happened.
- OS identity verification APIs and Named Pipe security implementation remain
  OPEN.

## 13. Receipt and reconciliation

**DESIGN APPROVED:**

Receipt classes:

```text
ConfirmedSucceeded
ConfirmedNotExecuted
ConfirmedFailedWithNoSideEffect
PartiallyExecuted
OutcomeUnknown
ContradictoryEvidence
```

- Generic errors/timeouts/disconnects are not proof of no side effect.
- Only trusted provider/authenticated/reviewed evidence confirms outcomes.
- Duplicate receipts are idempotent; contradictory receipts are preserved.
- Late receipts are audit evidence, never silent state overwrites.
- Reconciliation is an explicit, auditable state machine; it may resolve or
  remain unknown.
- OutcomeUnknown/ReconciliationRequired block ordinary retry.
- Partial execution cannot use ordinary retry.
- No exactly-once claim.

## 14. IPC and Protocol v1

**DESIGN APPROVED:**

- Protocol v1 remains the current baseline; no silent schema changes.
- Four layers: Protocol Payload, Transport Envelope, Runtime Event, Shell
  Projection.
- Wire format future: 4-byte little-endian length + UTF-8 JSON; Named Pipe
  transport; exact hello/protocol version handshake.
- Compatible optional v1 extensions require schema/generator/parser/fixture
  updates and old/new tests; breaking semantics require a new protocol version.
- Event delivery is at-least-once with `event_id` dedupe; no exactly-once.
- Replay floor uses `last_seen == floor - 1` as valid boundary; older requires a
  snapshot; interior gap/corruption forces snapshot.
- Named Pipe is a transport, not a sandbox.

**NOT IMPLEMENTED:** No Named Pipe server/client, JSON envelope, event stream,
or runtime parser integration exists.

## 15. Security boundary

**DESIGN APPROVED:**

- Core capability checks are not an OS sandbox.
- Named Pipe user/process verification is not process containment.
- OS-level App/Agent Guest isolation is deferred to Host Integration.
- No Hyper-V/VM/OS config changes in this baseline.
- Provider idempotency/fencing are provider-specific; no exactly-once.
- File ACLs, SQL query binding, bounded messages/timeouts/quotas, fail-closed
  identity, and immutable audit evidence are requirements, not current code.

## 16. Deferred decisions

**DEFERRED:**

- App runtime registry/launch and AppInstance lifecycle.
- React Shell integration details (future after IPC).
- OS-level App/Agent isolation.
- Tauri Host Integration (B9).
- Exact Protocol additive field list/method set.
- Provider-specific query/fencing APIs and contracts.
- Named Pipe Windows API selection/review.
- User-facing reconciliation/approval UX.
- SQLite backup retention/restore UX.

## 17. Dependency-order correction: Transport → Gate → Dispatch → Full IPC

**DESIGN APPROVED:** Eliminate the apparent Named Pipe ↔ Gate Identity cycle by
staging four layers.

| Stage | Scope | Depends on | Does **not** depend on |
|---|---|---|---|
| **T1 Transport Identity Foundation** | Named Pipe DACL, client PID, token SID, remote-client rejection, connection lifecycle, minimal authenticated connection context | Windows transport design | Gate registration, full request/response, event stream |
| **T2 Gate Identity** | Registration, Core-issued instance ID, generation, Core epoch, activation/revocation/recovery | T1 + P1/P2 persistence/Core Loop | Full IPC/event stream |
| **T3 Dispatch Gate** | Provisional acceptance, BeginSend, SendStarted, OutcomeUnknown | T2 + Task/session/capability | Full IPC |
| **T4 Full IPC** | Request/response, event stream, reconnect/replay, quota/timeout/backpressure | T1/T2/T3 + journal/replay | Need not be a prerequisite of T2/T3 |

The Gate identity layer uses only the minimal authenticated connection context
from T1; it does not require the full Shell protocol/event stream. Full IPC
consumes the established identity/dispatch layers and replay, not vice versa.

## 18. ADR-001–037 index

**FACT:** ADR-001 through ADR-037 are present, unique, continuous, and each has a
status. Historical/superseded decisions are retained.

| ADR | Subject | Status |
|---|---|---|
| 001 | Single Core process/modular monolith | Approved design |
| 002 | Task/CommandSession/RunId | Approved; extended by 012/017/036 |
| 003 | Agent definition/instance | Approved |
| 004 | SQLite + journal/outbox | Approved; implementation selected by 022 |
| 005 | Single-writer/revision | Approved; clarified by 013 |
| 006 | Default-deny capability / OS isolation | Approved; extended by 014/019/027/029/035 |
| 007 | Protocol v1 freeze / transport envelope | Approved; refined by 016/020 |
| 008 | At-least-once events / no exactly-once | Approved; refined by 015/018/024 |
| 009 | Scheduler permits only | Approved; extended by 012/036 |
| 010 | Checker exceptions narrow | Approved; extended by 023/026 |
| 011 | App manifest vs instance | Approved; App runtime deferred |
| 012 | ExecutionAttempt/uncertainty | Approved |
| 013 | Core Loop sole committer | Approved |
| 014 | Capability revocation/fencing/quarantine | Approved; refined by R2.2–R2.5 |
| 015 | Sequence/replay/snapshot/compaction | Approved; refined by 018/024 |
| 016 | Four-layer protocol boundary | Approved; refined by 020 |
| 017 | Idempotency scopes | Approved; extended by 033/037 |
| 018 | Unified transactional sequence | Approved |
| 019 | Dispatch Gate/revocation race | Partially superseded by 027/029; remote-cancel caution remains |
| 020 | Protocol v1/v2 hybrid | Approved |
| 021 | Named Pipe security | Approved design; implementation OPEN |
| 022 | SQLite selection | Approved design; Windows build OPEN |
| 023 | Minimal checker allowlist | Approved; directory wording refined by 026 |
| 024 | Replay floor boundary | Approved |
| 025 | Dispatch Gate local linearization | Superseded by 027 |
| 026 | Checker per-file/API authorization | Approved |
| 027 | Core Loop serialized dispatch acceptance | Approved preflight; provisional by 029 |
| 028 | Durable dispatch acceptance/send recovery | Approved; refined by 030 |
| 029 | Provisional acceptance + BeginSend recheck | Approved |
| 030 | Gate generation/recovery | Approved |
| 031 | SendStarted uncertainty boundary | Approved |
| 032 | Gate generation authority/fencing | Approved |
| 033 | Receipt taxonomy/trust | Approved |
| 034 | Formal reconciliation | Approved |
| 035 | Gate OS identity binding | Approved |
| 036 | Task lifecycle vs ExternalOperation outcome | Approved |
| 037 | Provider idempotency contract | Approved |

## 19. Known limitations

- No B2 runtime implementation, no tests of runtime behavior.
- Windows MSVC/SQLite build not verified.
- Named Pipe/SID/process APIs and security not implemented/tested.
- Architecture checker per-file/API exception not implemented.
- Event/replay/compaction only designed, not implemented.
- Provider contracts/fencing/query APIs not verified.
- OS Guest isolation and Tauri Host Integration deferred.
- App runtime/App Registry deferred.
- Shell integration deferred.
- Protocol optional-field/method extension list remains OPEN.
- Current UI is simulated/demo; no real AI execution.

## 20. Explicitly unimplemented capabilities

The following are **NOT IMPLEMENTED** and must not be described as working:

- SQLite persistence/migrations
- Core Loop transaction service
- Event Journal/Outbox
- Snapshot/replay service
- Agent runtime/registry execution
- Task/CommandSession runtime
- Scheduler
- Capability Broker
- Dispatch Gate/BeginSend
- Gate identity/generation
- Receipt ingestion/reconciliation
- Named Pipe IPC
- Event subscription
- React Shell Core integration
- OS Guest sandbox
- Tauri Host Integration
- Real model/provider execution

## 21. Change control

Any change to this baseline requires:

1. a new ADR or an explicit supersession amendment;
2. preservation of historical reports;
3. an implementation-phase audit/approval;
4. separate code authorization.

This document is a **design baseline**, not a runtime implementation approval.
