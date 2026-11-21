# Core State & Lifecycle

Status: design proposal. This document defines ownership, revisioning, and the
task/command lifecycle. The B1 `Core` currently owns only empty vectors and
implements three read/lifecycle-independent methods.

## 1. Authoritative state ownership

**DECISION:** The Core owns all authoritative runtime state. The Shell is a
projection/cache, never a second source of truth.

| State | Authority | Shell cache allowed? | Shell may mutate? |
|---|---|---|---|
| System revision / Core instance | Core only | yes, read-only | No |
| Agent definitions/instances | Core only | yes | No |
| App definitions/instances | Core only | yes | No |
| Tasks/dependencies | Core only | yes | No |
| Command sessions | Core only | yes, filtered | No |
| Capability definitions/grants | Core only | read filtered view | No |
| Event journal/outbox | Core only | event stream projection | No |
| UI window placement / open windows | Shell | Shell | Yes, Shell-owned |
| Theme/language/UI preferences | Shell | Shell | Yes, Shell-owned |

**FACT:** B1 `get_snapshot` clones the Core's own state and never reads from
React. The Browser UI is currently entirely local/demo data.

## 2. Single-writer state model

All mutations follow one path:

```text
external command / scheduler tick
        ↓ (bounded queue)
Application Service handler
        ↓ validate + authorize + load aggregate
Core Runtime Loop (single logical writer)
        ↓ one database transaction
State transition + revision increment + event/outbox append
        ↓ commit
Response and committed external event projection
```

No module is allowed to hold a mutable authoritative state copy. A projection
cache must carry the revision from which it was built.

**DECISION:** The application service is the only composition point that may
coordinate multiple aggregates. Domain transition functions are pure and return
a new state or an explicit error; persistence is a port, not a hidden global.

## 3. Revision and optimistic concurrency

- `system.revision: u64` increments once per committed mutation transaction.
- Each aggregate has its own `revision`; aggregate revision and global revision
  can be compared but are not interchangeable.
- A read returns `(state, revision)` from one committed transaction.
- A write that requires a caller's expected version rejects a stale revision
  with a non-retryable conflict at the API boundary; it never last-write-wins.
- **FACT:** Protocol v1 `SnapshotResponse` has no revision field. The internal
  runtime still uses revision; exposing it to the Shell is an additive protocol
  decision.
- **DECISION:** Rollback on validation/authorization/transition failure. Do not
  increment revision if no state change is committed.

```mermaid
sequenceDiagram
    participant C as Client
    participant H as Handler
    participant L as Core Loop
    participant DB as SQLite
    C->>H: mutate request (request_id, optional expected_revision)
    H->>H: runtime-validate + authorize
    H->>L: Submit(command)
    L->>DB: BEGIN IMMEDIATE
    L->>DB: SELECT aggregate revision
    alt stale expected_revision
        L->>DB: ROLLBACK
        L-->>C: conflict / stale revision
    else valid
        L->>DB: UPDATE/INSERT aggregates
        L->>DB: INSERT event + outbox, revision++
        L->>DB: COMMIT
        L-->>C: committed result
    end
```

## 4. Task lifecycle

**DECISION:** Use the following internal Task states. Intake-only states are
allowed to be transient, but all durable state is explicit.

```mermaid
stateDiagram-v2
    [*] --> Submitted: command received
    Submitted --> Validated: intake validation passes
    Submitted --> Rejected: invalid / unauthorized
    Validated --> Queued: Task+Session committed
    Queued --> Scheduled: permit granted
    Scheduled --> Running: execution starts
    Running --> Waiting: dependency/input/resource wait
    Waiting --> Running: wait resolved
    Running --> Completed: successful terminal result
    Running --> Failed: terminal execution failure
    Waiting --> Failed: terminal wait failure
    Queued --> Cancelled: cancellation accepted
    Scheduled --> Cancelled: cancellation before start
    Running --> Cancelled: cooperative cancel
    Waiting --> Cancelled: cancel while waiting
    Failed --> Queued: retry policy + new attempt
    Completed --> [*]
    Failed --> [*]
    Cancelled --> [*]

    Rejected --> [*]
```

State semantics:

| Internal state | Meaning | Durable? | Wire `TaskStatus` projection |
|---|---|---|---|
| `Submitted` | Accepted from adapter, not yet validated | Usually only in the transaction | none until committed |
| `Validated` | Intake checks passed | Usually only in the transaction | none until committed |
| `Queued` | Durable, waiting for dependency/permit | yes | `queued` |
| `Scheduled` | A permit/lease has been assigned | yes | `queued` (running starts later) |
| `Running` | An active CommandSession is executing | yes | `running` |
| `Waiting` | Active session is waiting for input/resource | yes | `running` or `review` only if human review is explicitly projected |
| `Completed` | Terminal success | yes | `completed` |
| `Failed` | Terminal failure | yes | `failed` |
| `Cancelled` | Terminal cancellation | yes | `cancelled` |

**OPEN:** Protocol v1 has no `waiting`/`review` detail field. The runtime must
not invent a new wire enum without a protocol decision. Until then, a waiting
task is projected as `running` with an internal reason, and human-review cases
use `review` only when they genuinely require review.

### Transition guards

- `Submitted → Validated`: prompt/ID checks, capability/policy check, size and
  quota checks.
- `Validated → Queued`: Task, initial CommandSession, dependencies, and outbox
  event committed atomically; no active duplicate request.
- `Queued → Scheduled`: scheduler has a ready dependency set, an AgentInstance
  capacity slot, and quota.
- `Scheduled → Running`: session manager acquires the execution permit; the
  session is not considered running until the execution owner acknowledges.
- `Running → Waiting`: only the active session may request a wait; wait reason
  and deadline are recorded.
- `Running/Waiting → Completed/Failed`: terminal transition is idempotent and
  writes exactly one terminal outcome.
- `Failed → Queued`: retry policy allows another attempt; a new CommandSession
  and new RunId are required.
- Cancellation is accepted only in non-terminal states; terminal states are
  immutable except for audit annotations.

## 5. CommandSession lifecycle

```mermaid
stateDiagram-v2
    [*] --> Created
    Created --> Authorized: capability + policy granted
    Created --> Denied: capability/policy denied
    Authorized --> Running: execution owner acknowledges
    Running --> Waiting: external wait
    Waiting --> Running: wait resolved
    Running --> Completed: terminal success
    Running --> Failed: execution failure
    Running --> TimedOut: deadline exceeded
    Running --> Cancelled: cancel accepted
    Waiting --> Cancelled: cancel accepted
    Waiting --> TimedOut: deadline exceeded
    Authorized --> Interrupted: Core/Agent restart
    Running --> Interrupted: Core/Agent crash
    Waiting --> Interrupted: Core/Agent crash
    Completed --> [*]
    Failed --> [*]
    TimedOut --> [*]
    Cancelled --> [*]
    Interrupted --> [*]
    Denied --> [*]
```

Rules:

- `RunId` identifies a session; it is never reused.
- A failed/interrupted attempt cannot transition back to running; a retry is a
  new session.
- `Completed`, `Failed`, `TimedOut`, `Cancelled`, `Interrupted`, and `Denied`
  are terminal.
- Timeout is a specific failure kind; it is not silently converted to success.
- Cancellation is cooperative: Core marks intent, asks the execution owner to
  stop, then records the terminal result.

## 6. Command path and idempotency

**FACT:** Protocol v1 uses `RequestId` for each request and
`CommandResponse.run_id` to identify a command's run. It has no explicit
idempotency record today.

**DECISION:** Persist an idempotency record keyed by `(client_session, request_id)`
before applying the command. A repeated identical request returns the previously
committed response. A repeated request with different content returns
`invalid_request`/conflict, not a second execution.

```mermaid
sequenceDiagram
    participant S as Shell
    participant A as Adapter
    participant H as Handler
    participant DB as Store
    S->>A: CommandRequest(request_id=X)
    A->>H: typed command
    H->>DB: lookup idempotency (session,X)
    alt already completed
        DB-->>H: stored CommandResponse
        H-->>S: same response
    else new
        H->>DB: BEGIN; validate; create Task/Session; idempotency; outbox
        H->>DB: COMMIT
        H-->>S: CommandResponse(run_id)
    end
```

## 7. Snapshot/read consistency

- `getSnapshot` reads a committed state view in one transaction; it must not mix
  two revisions.
- The snapshot includes only durable, authorized projections.
- Shell caches must be keyed by Core instance and internal revision if exposed.
- Events are the only incremental update mechanism; a Shell must not infer a
  missing mutation from a later event sequence gap.
- **OPEN:** Revision and event sequence fields in the wire snapshot are not part
  of protocol v1. Until a protocol decision exists, the Shell should reconnect
  with a full snapshot after an event gap.

## 8. Lifecycle of the Core itself

```mermaid
stateDiagram-v2
    [*] --> Initializing
    Initializing --> Recovering: store/schema opened
    Recovering --> Ready: outbox/scheduler reconciliation complete
    Ready --> Draining: shutdown or fatal fault
    Draining --> Stopped: current transaction finished, transport closed
    Recovering --> Failed: unrecoverable migration/store error
    Failed --> [*]
    Stopped --> [*]
```

- No client command is accepted before `Ready`.
- A fatal persistence error moves to `Draining`/`Failed`; it must not keep
  returning success.
- A restart is a new Core instance/generation; stale leases are invalidated.

## 9. Open protocol implications

- **OPEN:** expose `revision`/`snapshot_revision` and `waiting_reason` as
  optional additive fields, or keep them internal and require snapshot resync.
- **OPEN:** cancellation, retry, and task-control requests have no protocol
  method/request DTO in v1.
- **OPEN:** how to represent a Task ID in `CommandResponse`/`RunEvent`; v1 only
  carries `run_id`, so the Shell must correlate through snapshot until an
  additive field is approved.

## See also

- [Runtime Domain Model](runtime-domain-model.md)
- [Persistence & Recovery](persistence-recovery.md)
- [Event Bus Semantics](event-bus-semantics.md)
- [ADR-005 Single-writer state](adr.md)

---

## R1 revision — authoritative commit and uncertain outcomes

> **R1 notice:** Phase 0 content is preserved. This section supersedes any
> earlier statement that a module other than the Core Loop can commit business
> state, and extends the earlier state machines with reconciliation states.
> See `system-core-runtime-architecture.md` R1 for the 11-step transaction.

### R1-01 — State authority after the refinement

**FACT:** Phase 0 stated "single writer" but also allowed an Application Service
and Persistence to participate in writes without an explicit commit boundary.

**DECISION:** Authoritative business state is the committed database state.
The Core Loop is the only committer. The Application Service returns a pure
transition plan; Persistence is a transaction adapter called only by the loop.
Scheduler, Registry, Session Manager, Capability Broker, and Event Bus never
commit business rows.

Consequences:

- Every state transition below is part of one Core Loop transaction with its
  Runtime Event, Outbox row, and Idempotency Record.
- A module may hold a derived read projection only with a revision. It must
  discard or refresh it after a failed/stale read.
- A Scheduler decision is a proposal; the loop revalidates and commits it.
- A read snapshot is taken from a committed read transaction; no dirty reads.
- `SUPERSEDED`: the earlier notion that a service module can persist its own
  aggregate state.

### R1-02 — Task, CommandSession, and ExecutionAttempt

**DECISION:** Add `ExecutionAttempt` as the unit of an actual external-operation
attempt. The identity hierarchy is:

```text
Task (durable work)
  └─ CommandSession (RunId; one logical command/execution lineage)
       └─ ExecutionAttempt (internal attempt identity; one external operation)
            ├─ ExternalOperation (intent/request)
            └─ ExternalOperationReceipt (evidence/result)
```

- A Task may have multiple CommandSessions over time (retry/recovery).
- A CommandSession may have multiple ExecutionAttempts only for reconciliation
  or safe idempotent retry; it must not create concurrent attempts for the same
  external operation.
- `RunId` remains the CommandSession public identity (B1 `CommandResponse.run_id`).
- `ExecutionAttemptId` is internal and never reused.
- `ExternalOperationId` identifies one side-effect intent; it is immutable.
- An `IdempotencyKey` is recorded with its scope, not assumed to be globally
  sufficient.

### R1-02 — Execution outcome model

**DECISION:** Every ExecutionAttempt records one of:

| Outcome | Meaning | May auto-retry? |
|---|---|---|
| `NotStarted` | No external call is known to have occurred | Yes, with same external operation key, if the operation is safely retryable. |
| `InProgress` | Dispatch marker committed; external call may be active | No blind retry; reconcile/await lease/status. |
| `Succeeded` | A receipt proves external success | No retry; project terminal success. |
| `Failed` | A receipt proves external failure | Retry only under policy and only if safe. |
| `OutcomeUnknown` | A call may have reached the external system, but no trustworthy receipt exists | No automatic retry; reconciliation required. |
| `ReconciliationRequired` | Unknown/late/contradictory evidence requires external query or human decision | No automatic retry until resolved. |

`Failed` after a trustworthy receipt is different from `OutcomeUnknown` after a
timeout. Never collapse them.

### R1-02 — Revised Task state machine

```mermaid
stateDiagram-v2
    [*] --> Submitted
    Submitted --> Validated
    Validated --> Queued
    Queued --> Scheduled
    Scheduled --> Running
    Running --> Waiting
    Waiting --> Running
    Running --> Completed
    Running --> Failed: terminal failure / retries exhausted
    Running --> Queued: retryable failure, new CommandSession
    Waiting --> Failed: terminal failure / retries exhausted
    Waiting --> Queued: retryable failure, new CommandSession
    Running --> ReconciliationRequired: external outcome unknown
    Waiting --> ReconciliationRequired: external outcome unknown
    ReconciliationRequired --> Running: reconciled to continue
    ReconciliationRequired --> Completed: reconciled success
    ReconciliationRequired --> Failed: reconciled failure / abandoned
    ReconciliationRequired --> Quarantined: unsafe/unknown external effect
    Quarantined --> Failed: manual resolution
    Running --> Cancelled
    Waiting --> Cancelled
    Queued --> Cancelled
    Scheduled --> Cancelled
    Completed --> [*]
    Failed --> [*]
    Cancelled --> [*]
    Quarantined --> [*]
```

**DECISION:** Task `Failed` is terminal **after retry exhaustion or a
non-retryable failure**. A retryable session/attempt failure returns the Task to
`Queued` and a retry creates a **new CommandSession/ExecutionAttempt**; the Task
does not enter `Failed` for every failed attempt. The earlier Phase 0
`Failed → Queued` line is **SUPERSEDED** by this distinction. CommandSession
`Failed` is terminal for that session; it is not a Task terminal state.

**DECISION:** `ReconciliationRequired` and `Quarantined` are internal task
states. Protocol v1 has no status for them; until an additive protocol decision
exists, they must not be silently reported as `completed`. A read projection may
map `ReconciliationRequired` to `running` with an internal reason, or `review` if
human review is genuinely required; this is an **OPEN** wire-detail gap.

**DECISION:** Scheduler is not allowed to select a Task in
`ReconciliationRequired`/`Quarantined` or an attempt in `OutcomeUnknown` for a
new execution. It waits for an explicit reconciliation command.

### R1-02 — Revised CommandSession state machine

```mermaid
stateDiagram-v2
    [*] --> Created
    Created --> Authorized
    Created --> Denied
    Authorized --> Executing
    Executing --> Waiting
    Waiting --> Executing
    Executing --> Completed: receipt success
    Executing --> Failed: receipt failure
    Executing --> OutcomeUnknown: crash/timeout/no receipt
    Waiting --> OutcomeUnknown: lease lost
    OutcomeUnknown --> ReconciliationRequired: recovery
    ReconciliationRequired --> Completed: reconciliation proves success
    ReconciliationRequired --> Failed: reconciliation proves failure
    ReconciliationRequired --> Quarantined: cannot prove safe outcome
    Executing --> Cancelled
    Waiting --> Cancelled
    Executing --> Interrupted: Core/Agent crash
    Waiting --> Interrupted: Core/Agent crash
    Interrupted --> ReconciliationRequired: if external dispatch may exist
    Completed --> [*]
    Failed --> [*]
    Cancelled --> [*]
    Quarantined --> [*]
    Denied --> [*]
```

- `OutcomeUnknown` is an active/recovery fact, not a terminal success.
- `Interrupted` without external dispatch may be retried as a new attempt.
- `Interrupted` after an external dispatch marker becomes
  `ReconciliationRequired`, never an automatic retry.
- Late results after cancellation/revocation are not accepted as normal success;
  they are recorded as late/orphaned receipts and require reconciliation.

### R1-02 — Commit/response ambiguity

**DECISION:** A command is considered committed when the transaction commits,
not when the Shell receives a response. The committed Idempotency Record and
snapshot/event journal are the recovery path for a lost response:

- Same authenticated connection + same `request_id` → stored response.
- New connection → authoritative snapshot/event replay; never execute a second
  side effect just because the response was lost.
- A client cannot prove non-execution by a missing response.

### R1 cross-module invariants

1. Every task/session/attempt mutation is committed by the Core Loop only.
2. A Task has at most one non-terminal CommandSession.
3. A CommandSession has at most one non-terminal ExecutionAttempt for the same
   external operation; no concurrent duplicate attempt.
4. `Succeeded` requires a persisted ExternalOperationReceipt.
5. `OutcomeUnknown`/`ReconciliationRequired` cannot be silently converted to
   success by timeout or scheduler retry.
6. Capability revocation can move a running attempt to cancellation or
   quarantine; late success is not accepted without audit/reconciliation.
7. Snapshot reads expose only committed state; no dirty read.
