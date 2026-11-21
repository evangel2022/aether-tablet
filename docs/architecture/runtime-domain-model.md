# Runtime Domain Model

Status: design proposal. This document describes proposed runtime entities; the
B1 Rust crates currently contain only the subset called out as FACT.

## 1. Modeling principle

**DECISION:** Use a small set of explicit, separately named concepts rather than
overloading one "agent/task" record. Keep definition, durable work, execution
attempt, authorization, and audit event distinct.

**FACT:** B1 already has validated ID newtypes (`TaskId`, `AgentId`, `AppId`,
`RunId`, `RequestId`, `EventId`), strict `RuntimeProvenance`, and the wire DTOs
`TaskSnapshot`, `AgentSnapshot`, `AppManifest`, `CapabilityRequest`,
`CapabilityDecision`, and `RunEvent` (`crates/aether-domain`,
`crates/aether-protocol/src/dto.rs`). It has no runtime instance records,
dependencies, grants, persistence, scheduler, or command-session type.

## 2. Entity catalogue

| Entity | Identity | Owner / relationship | Persistence | Why it must exist |
|---|---|---|---|---|
| `System` | internal `SystemId` (new) | Singleton Core instance | Durable metadata | Distinguishes a Core boot/installation from the OS and owns global revision/version. |
| `Agent` (definition) | `AgentId` (B1) | Registered by Core | Durable | Stable identity, role, declared capabilities, enabled policy. Must not change when an instance starts or crashes. |
| `AgentInstance` | `AgentInstanceId` (new internal ID) | One definition; 0..1 active command session by default | Durable record + volatile heartbeat | Represents a concrete activation/process/worker generation; crash recovery needs a generation identity. |
| `App` (definition) | `AppId` (B1) | Installed manifest | Durable | Immutable installed metadata/window sizing; `AppManifest` is the B1 projection. |
| `AppInstance` | `AppInstanceId` (future internal ID) | One App definition | Durable/future | Runtime running/stopped state is not the same as a static manifest. B1 has no instance entity. |
| `Task` | `TaskId` (B1) | System; assigned at most one `AgentInstance` at a time | Durable | User-visible durable unit of work and target of lifecycle/recovery. |
| `TaskDependency` | `(task_id, depends_on_task_id, kind)` | Between Tasks | Durable | Scheduling prerequisite without inventing implicit ordering or a second scheduler. |
| `CommandSession` | `RunId` (B1) identity in B2 | One Task; one AgentInstance when executing | Durable | One execution/command attempt. This is the natural owner of `RunEvent.run_id` and transient execution state. |
| `Capability` (definition) | internal stable `CapabilityId` (B1 uses string today) | Registered policy | Durable | Named permission/operation definition; not a grant. |
| `CapabilityGrant` | `CapabilityGrantId` (new internal ID) | Principal + capability + resource scope | Durable | Actual authorization with expiry/revocation; cannot be represented by a request/decision DTO alone. |
| `RuntimeEvent` | `EventId` (B1) | Aggregate/event journal | Durable outbox/journal | Auditable envelope for state changes and future external events. |
| `RuntimeProvenance` | value object, no identity | Attached to task/session/event | Embedded durable value | Product invariant distinguishing simulation from real model execution. |

### Additional value/decision types

- `CapabilityRequest` and `CapabilityDecision` are wire-level request/result
  values, not the grant itself.
- `RuntimeProvenance` remains the B1 strict value object:
  `{kind, provider_id, model_id?}`; `model` requires `model_id`, `simulated`
  forbids it, `provider_id` is non-empty.
- `TaskStatus`, `AgentStatus`, `AppStatus` remain B1 wire enums; the runtime may
  have richer internal states but must project to the frozen enum.

## 3. Entity relationships

```mermaid
erDiagram
    SYSTEM ||--o{ AGENT : registers
    SYSTEM ||--o{ APP : installs
    SYSTEM ||--o{ TASK : owns
    SYSTEM ||--o{ RUNTIME_EVENT : journals
    AGENT ||--o{ AGENT_INSTANCE : activates
    AGENT ||--o{ TASK : assigned_definition
    AGENT_INSTANCE ||--o{ COMMAND_SESSION : executes
    APP ||--o{ APP_INSTANCE : runs
    TASK ||--o{ TASK_DEPENDENCY : depends
    TASK ||--o{ COMMAND_SESSION : attempts
    COMMAND_SESSION ||--o{ RUNTIME_EVENT : emits
    TASK ||--o{ RUNTIME_EVENT : emits
    AGENT_INSTANCE ||--o{ CAPABILITY_GRANT : holds
    CAPABILITY ||--o{ CAPABILITY_GRANT : grants
    COMMAND_SESSION ||--o{ CAPABILITY_GRANT : uses

    SYSTEM {
      string system_id
      u64 revision
    }
    AGENT {
      string agent_id
      string name
      string role
      bool enabled
    }
    AGENT_INSTANCE {
      string instance_id
      string agent_id
      string status
      timestamp heartbeat
    }
    TASK {
      string task_id
      string current_run_id
      string status
      int priority
      int attempt
    }
    TASK_DEPENDENCY {
      string task_id
      string depends_on
      string kind
    }
    COMMAND_SESSION {
      string run_id
      string task_id
      string agent_instance_id
      string status
    }
    CAPABILITY_GRANT {
      string grant_id
      string principal
      string capability_id
      string scope
      timestamp expires_at
      string status
    }
    RUNTIME_EVENT {
      string event_id
      string aggregate_id
      int sequence
      int event_version
    }
```

## 4. Required design answers

### Q1. Are Agent Definition and Agent Instance separate?

**DECISION: Yes.** `Agent` defines stable metadata, role, declared capabilities,
and enablement. `AgentInstance` represents one activation generation of that
definition with a lease/heartbeat and runtime status.

Consequences:

- A crash terminates an instance; it does not delete the definition.
- A restart creates a new instance generation; stale instance records are marked
  interrupted, not reused.
- A definition may have multiple instances, but the B2 demo default is one
  active instance per definition.

### Q2. What is the relationship between Task and CommandSession?

**DECISION:** A `Task` is the durable work item. A `CommandSession` is **one
attempt to execute/advance** that work for one command request. `RunId` is the
session identity in B2, matching `CommandResponse.run_id` and
`RunEvent.run_id`.

- Task 1 → 0..N CommandSessions.
- At most one CommandSession for a Task may be non-terminal at a time.
- A CommandSession belongs to exactly one Task (creating the Task if this is the
  initial command).
- A Task belongs to at most one AgentInstance at a time; reassignment requires
  a new session.

This avoids treating a retry as a new Task and avoids inventing a second
"Run" entity that the current protocol already calls `run_id`.

### Q3. Can one Task have multiple CommandSessions?

**DECISION: Yes, but not concurrently in the initial B2 policy.** Retry,
recovery, or an explicit continuation creates a new session with a new
`RunId`; prior sessions are retained for audit. The first B2 implementation
allows exactly one active session per Task.

### Q4. Can one Agent run multiple Tasks concurrently?

**DECISION:** Per `AgentInstance`, the default concurrency limit is 1 active
Task/session. The scheduler may run different instances of the same definition
concurrently. The limit is configuration/policy, not a domain truth.

This keeps the first Agent runtime deterministic and avoids pretending that one
synthetic Agent is a parallel worker pool. A future capacity lease can raise the
limit only after the scheduler and execution model support it.

### Q5. Is App a static manifest or a runtime instance?

**DECISION: Both concepts, separate.** `AppManifest` is an installed immutable
definition (B1 wire type). `AppInstance` is a runtime activation with
start/stop/crash state. B1 has only the manifest and `AppStatus` is not yet used
by a runtime.

### Q6. Is Capability a declaration, an authorization, or an execution object?

**DECISION:** Separate four things:

1. **CapabilityDefinition** — named operation/scope policy.
2. **CapabilityRequest** — a principal asks for a capability.
3. **CapabilityGrant** — the durable authorization decision with scope and
   expiry.
4. **CapabilityDecision** — the wire-facing result of one request
   (`granted` / `denied` / `prompt_required`).

A capability is not an execution object. A grant does not by itself start an
Agent, spawn a process, or guarantee OS isolation. It only allows the Core to
accept an operation; actual OS-level enforcement is a future Host Integration
concern.

### Q7. What happens after an Agent crashes?

**DECISION:**

1. Detect loss of heartbeat/lease or an explicit execution failure.
2. Mark the AgentInstance `crashed` (new generation required).
3. Mark its active CommandSession `failed` or `interrupted`; never
   `completed`.
4. The Task enters `waiting` or `failed` according to retry policy; never
   silently succeeds.
5. If retry is allowed, requeue the Task and create a **new** session/attempt
   with a new `RunId`; do not reuse the failed session ID.
6. Revoke/expire instance-scoped grants or re-evaluate them for the new
   instance; audit the crash.
7. Emit a durable event with provenance and failure reason.

## 5. Entity details and invariants

### System

- Singleton per Core instance; `system_id` is not a protocol ID in v1.
- Owns the global monotonic revision and the durable database identity.
- Lifecycle: `initializing → running → draining → stopped`; `recovering` is a
  startup-only substate.

### Agent definition

- `AgentId` is stable and trimmed/non-empty (B1).
- Fields: name, role, declared capability ids, enabled, definition revision.
- Disable prevents new assignments; it does not rewrite historical tasks.
- Deletion is a soft retire, not physical deletion while references exist.

### AgentInstance

- `AgentInstanceId` is unique per activation; not exposed in v1.
- State: `starting`, `active`, `waiting`, `stopping`, `stopped`, `crashed`.
- Heartbeat/lease is volatile; durable row records generation and terminal state.
- At most one `active` instance may execute a given Task at a time.
- A stale heartbeat is not proof of death; the scheduler must use lease expiry
  plus idempotent recovery.

### App definition / instance

- `AppManifest` is immutable installed metadata: app id, name, icon id, window
  dimensions.
- `AppInstance` is future runtime state; it has no B1 wire fields. Do not
  overload window dimensions as runtime status.
- App launch/stop will be a Host Integration concern; Core may own desired
  state, not the OS window handle.

### Task

- Durable, user-visible work item.
- Fields: task id, current/last run id, agent definition id, title, status,
  priority, attempt, dependencies, provenance, created/updated time, revision.
- At most one active CommandSession.
- A Task may exist without an active session (queued/waiting/failed/completed).
- Task deletion is soft-cancel/archive; terminal tasks remain auditable.

### TaskDependency

- Directed edge `task → depends_on_task`; kinds: completion dependency
  (`on_completed`), optional failure dependency (`on_failed`), and future
  artifact dependency.
- Cycle detection is mandatory on creation.
- A missing/failed prerequisite blocks scheduling; cancellation policy must be
  explicit (default: dependent Task remains waiting).
- B1 protocol has no dependency fields; this is internal until a protocol
  extension is approved.

### CommandSession

- Identity is `RunId`; belongs to one Task.
- Fields: task id, agent instance id, request id (idempotency), attempt,
  status, started/ended times, cancellation reason, error, provenance, result
  reference.
- It does not own an OS process directly; a future execution adapter receives
  an execution permit and reports outcomes.
- Result storage may be a reference to a durable artifact/terminal outcome; do
  not put unbounded output into a single row.

### Capability definition / grant

- Definition: id, action, resource kind, default policy, constraints.
- Grant: principal, capability, scope, issued by, expiry, status, revision.
- Grant is durable; request/decision DTOs are not the source of truth.
- Revocation is durable and audited.

### RuntimeEvent

- Internal envelope plus payload; see [Event Bus Semantics](event-bus-semantics.md).
- It is not the same as the B1 `RunEvent` wire payload, although a projection
  maps to `RunEvent` for the future Shell stream.
- Persisted events are append-only; correction is a new event, not mutation.

### RuntimeProvenance

- Strict value object from B1; all Tasks, CommandSessions, and RuntimeEvents
  must carry it.
- Simulated execution remains explicitly simulated even after retries or
  recovery.
- The runtime must never synthesize a `model` provenance without a real
  provider/model execution result.

## 6. Concurrency rules

1. Every aggregate row has a monotonically increasing `revision`.
2. One Core loop performs all mutations under a transaction; no module writes
   aggregate rows directly.
3. Cross-aggregate changes are one application transaction where the invariant
   requires it (Task + CommandSession + Outbox, for example).
4. Optimistic concurrency is expressed by aggregate revision, not by blindly
   overwriting a row.
5. Client command idempotency is keyed by `request_id`; duplicate requests return
   the same result or a conflict, never a second side effect.
6. Reads are from committed state; a read during a write sees the previous
   revision, never a partially applied aggregate.

## 7. Persistence requirements by entity

| Entity | Must persist | Can be rebuilt | Notes |
|---|---|---|---|
| System metadata | yes | no | Schema/system id/version. |
| Agent definition | yes | no | Configuration/installation source. |
| AgentInstance | yes | no (current generation) | Terminal history/audit. |
| App definition | yes | maybe from install source | B1 manifest source. |
| AppInstance | future | maybe | Desired state must be durable; OS handles are not. |
| Task | yes | no | User-visible durable work. |
| TaskDependency | yes | no | Scheduling correctness. |
| CommandSession | yes | no | Recovery/idempotency/audit. |
| CapabilityGrant | yes | no | Authorization must survive restart. |
| RuntimeEvent | yes | outbox projection | Append-only audit/stream. |
| RuntimeProvenance | embedded | no | Never inferred after the fact. |

## 8. Open questions

- **OPEN:** Should `AgentInstanceId` and `TaskDependency` be exposed in a future
  protocol version? v1 has no fields for them.
- **OPEN:** What is the maximum Agent concurrency per definition/instance? Start
  with one; capacity leases are future work.
- **OPEN:** Are Task attempts unlimited, or bounded by policy? Default should be
  bounded with explicit failure.
- **OPEN:** Does a cancelled Task with dependencies automatically cancel
  dependents, or do dependents remain blocked for human action? Default:
  blocked, explicitly surfaced.

---

## R1 revision — execution attempts and side-effect evidence

> **R1 notice:** The Phase 0 entity catalogue is retained. This section adds the
> entities required by R1-02; the Phase 0 statement that a CommandSession alone
> models an external execution attempt is **SUPERSEDED**.

### R1-02 — Additional entities

| Entity | Identity | Relationship | Persistence | Why needed |
|---|---|---|---|---|
| `ExecutionAttempt` | internal `ExecutionAttemptId` | one CommandSession; one external operation attempt | durable | Separates a logical session from an actual dispatch and its uncertain outcome. |
| `ExternalOperation` | internal `ExternalOperationId` | one ExecutionAttempt; provider/operation intent | durable | Records intent, request fingerprint, idempotency capability, and grant version before a side effect. |
| `ExternalOperationReceipt` | internal receipt ID | one ExternalOperation | durable | Evidence for `Succeeded`/`Failed`; absence after dispatch means unknown. |
| `IdempotencyKey` | scoped key value | request/command/external scopes | durable record | Prevents accidental duplicate commands; never claimed as third-party exactly-once. |

`AgentInstance` is the execution owner generation; `CommandSession` remains the
`RunId` lineage; `ExecutionAttempt` is the unit that can be
`OutcomeUnknown`/`ReconciliationRequired`.

### R1-02 — Revised relationships

```mermaid
erDiagram
    TASK ||--o{ COMMAND_SESSION : attempts
    COMMAND_SESSION ||--o{ EXECUTION_ATTEMPT : dispatches
    EXECUTION_ATTEMPT ||--|| EXTERNAL_OPERATION : requests
    EXTERNAL_OPERATION ||--o{ EXTERNAL_OPERATION_RECEIPT : yields
    EXECUTION_ATTEMPT }o--|| AGENT_INSTANCE : leased_to
    EXECUTION_ATTEMPT }o--|| CAPABILITY_GRANT : authorized_by
    TASK ||--o{ TASK_DEPENDENCY : depends
    TASK ||--o{ RUNTIME_EVENT : emits
    COMMAND_SESSION ||--o{ RUNTIME_EVENT : emits
    EXECUTION_ATTEMPT ||--o{ RUNTIME_EVENT : emits
```

### R1-02 — ExecutionAttempt fields

```text
attempt_id                internal stable ID
command_session_id        RunId of parent CommandSession
task_id                   durable Task
external_operation_id     intent ID
attempt_no                1..N for safe retries/reconciliation
outcome                   NotStarted | InProgress | Succeeded | Failed |
                          OutcomeUnknown | ReconciliationRequired
dispatch_marker_at         null until dispatch marker committed
receipt_id                 null unless evidence exists
agent_instance_id          owner generation
lease_token/fencing_token  validity of owner
capability_grant_id        authorization used
capability_grant_version   fencing snapshot
revision
```

**DECISION:** `Succeeded` requires a persisted receipt. A missing response after
a dispatch marker is `OutcomeUnknown`, not `Failed`, and never auto-retried.

### R1-02 — CommandSession revised state

CommandSession states are extended with `Executing`, `OutcomeUnknown`,
`ReconciliationRequired`, and `Quarantined` (see
`core-state-lifecycle.md` R1). A CommandSession can have multiple
ExecutionAttempts only when the previous attempt is terminal or explicitly
reconciled; no concurrent attempts for one external operation.

### R1-02 — ExternalOperation requirements

- Records provider kind, request fingerprint, whether provider idempotency is
  supported, and the idempotency key actually used.
- Records the capability grant/version and AgentInstance/lease generation used.
- Has no side effect during schema/intent persistence; dispatch happens only after
  the marker transaction commits.
- A receipt is append-only evidence; correction is a new audit event, not
  mutation of historical evidence.

### R1-03 — Grant fencing fields

CapabilityGrant adds `grant_version`/fencing token. An ExecutionAttempt records
the version; use after revocation/stale version is fail-closed. See
`capability-model.md` R1.

### R1 task/session outcome projection

- Internal `OutcomeUnknown`/`ReconciliationRequired` must not be projected as
  `completed`.
- Until protocol v1 gets optional detail fields, a waiting/reconciliation task may
  be projected conservatively as `running` or `review`; never as success.
- **OPEN:** protocol representation of uncertainty and task identity.

### SUPERSEDED

- Phase 0's single-attempt CommandSession model is **SUPERSEDED** by the
  ExecutionAttempt/ExternalOperation/Receipt hierarchy.
- Any claim that an idempotency record guarantees external exactly-once execution
  is **SUPERSEDED** and must not be reintroduced.
