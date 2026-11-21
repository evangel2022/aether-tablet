# Task Scheduler Design

Status: design proposal. No scheduler exists in B1.

## 1. Responsibility boundary

**DECISION:** The Scheduler decides **which Task may hold an execution permit**
and **which AgentInstance may receive it**. It does not execute models, write
files, spawn processes, or directly call a model provider.

Execution ownership belongs to:

- Command Session Manager (session lifecycle and result recording),
- a future Agent Runtime/worker (actual execution integration),
- Host Integration (future OS isolation/process management).

This separation prevents the scheduler from becoming a hidden executor.

## 2. Intake

Task Intake is a separate application-service step:

1. Runtime-validate the wire request.
2. Check session/handshake state and protocol version.
3. Check capability/policy authorization.
4. Validate prompt/size/rate/quota and agent availability.
5. Create Task, initial CommandSession, dependencies, idempotency record, and
   outbox event in one transaction.
6. Only a committed Task is considered `Queued`.

**DECISION:** Invalid or unauthorized intake never creates a Task. The error is
explicit; there is no "failed placeholder task" unless a future policy records
rejected requests as audit events without a Task.

## 3. Scheduler state and task state

The scheduler has a **work-item queue**, not a second task status domain.

```mermaid
stateDiagram-v2
    [*] --> Ineligible: Task committed
    Ineligible --> Ready: dependencies satisfied + agent capacity
    Ready --> Leased: execution permit/lease issued
    Leased --> Running: session owner acknowledges
    Running --> Waiting: session reports wait
    Waiting --> Running: wait resolved
    Leased --> Returned: owner fails before start
    Returned --> Ready: retryable
    Running --> Terminal: completed/failed/cancelled
    Waiting --> Terminal: terminal wait outcome
    Ineligible --> Cancelled: cancellation
    Ready --> Cancelled: cancellation
    Leased --> Cancelled: pre-start cancellation
    Running --> Cancelled: cooperative cancellation
    Terminal --> [*]
```

These are scheduler **eligibility** transitions; authoritative Task state is
owned by the application service and persisted (see
[Core State & Lifecycle](core-state-lifecycle.md)).

**DECISION:** A Task is eligible only when:

- Task state is `Queued`;
- all dependencies are satisfied and no dependency is terminally failed under
  the policy;
- an AgentInstance exists and is `active`;
- the instance has a free concurrency slot and the definition is enabled;
- resource quota/rate limit permits it;
- no cancellation is pending;
- the task is not already leased.

## 4. Dependency rules

- Edges are stored in `task_dependencies`, not inferred from timestamps.
- Cycle detection at creation; cycles are rejected before commit.
- Default edge: prerequisite must be `completed`.
- `on_failed` and `on_cancelled` behavior must be explicit; default is a
  dependent task remains blocked, not automatically failed.
- A missing referenced task is a validation error or a blocked dependency,
  never an implicit success.
- Dependency changes are state mutations with revision/audit events.

**OPEN:** whether the first B2 slice exposes dependency creation through the
protocol. Protocol v1 has no dependency fields.

## 5. Scheduling policy

### Priority

- Small integer priority; higher value first.
- Aging prevents indefinite starvation: after a bounded wait, a low-priority
  task's effective priority increases for selection.
- Priority cannot violate hard quotas or capability policy.

### Concurrency limits

- Per AgentInstance: default 1 active Task/session.
- Per Agent definition: configurable cap over instances.
- Per App/principal: future quota.
- Global execution limit: protects the Core and the delegated runtime.

### Resource quotas

- Count of active sessions.
- Prompt/output byte limits where applicable.
- Delegated runtime capacity labels are future work; do not invent a distributed
  quota system in B2.

### Retry

- Retry only for explicitly retryable failure classes (transient execution
  failure, interrupted session).
- Never retry validation, authorization, cancellation, or permanent input
  errors.
- Bounded attempts with backoff and jitter; record each attempt as a **new**
  CommandSession/RunId.
- Retry does not duplicate a Task; it adds an attempt.

### Timeout

- A session has a deadline; timeout is terminal for that attempt.
- Scheduler observes the lease and expires an unresponsive owner; it does not
  fabricate a completed result.
- Task-level retry policy may requeue after timeout.

### Cancellation

- Cancellation is accepted for non-terminal tasks.
- Queued task: remove eligibility and mark cancelled transactionally.
- Leased/running task: signal the session owner and mark cancellation intent;
  final state is cancelled only after owner acknowledgement or forced lease
  expiry.
- A cancelled Task does not become successful later.

### Fairness

- Round-robin/fair selection among ready tasks of equal effective priority,
  subject to quotas.
- Avoid head-of-line blocking: a dependency-blocked high-priority task must not
  starve ready lower-priority work.

## 6. Scheduler operation sequence

```mermaid
sequenceDiagram
    participant T as Task Intake
    participant DB as Store
    participant S as Scheduler
    participant R as Agent Registry
    participant C as Command Session Manager
    participant W as Execution Owner
    T->>DB: commit Task + Session + outbox
    S->>DB: scan eligible tasks
    S->>R: find active instance with capacity
    R-->>S: instance lease candidate
    S->>DB: BEGIN; task Ready→Scheduled; session lease; outbox; COMMIT
    S->>C: start session (run_id)
    C->>W: execution permit
    W-->>C: started/result
    C->>DB: terminal result + outbox
    S->>DB: release slot; next eligible task
```

**FACT:** B1 has no scheduler, lease, or AgentInstance. This is a target sequence.

## 7. Scheduler recovery

On Core restart:

1. Load durable tasks and dependencies.
2. Mark stale leases/AgentInstances interrupted.
3. Mark non-terminal sessions `interrupted`; never assume success.
4. Apply retry policy:
   - retryable: Task back to eligible with a new attempt;
   - non-retryable/exhausted: Task `failed` with explicit reason.
5. Rebuild in-memory eligibility queues from durable state.
6. Resume assignment only after outbox/recovery is ready.

No distributed scheduler, no leader election, and no multi-node leases in B2.

## 8. What the scheduler must not do

- Must not execute a prompt, call a model, spawn an OS process, or write result
  artifacts.
- Must not own a private copy of Task state.
- Must not publish external events that bypass the application transaction.
- Must not silently retry a permanently failed task.
- Must not cancel dependent tasks implicitly without an explicit policy decision.
- Must not claim real execution; B1/current data remains simulated until a real
  provider is implemented.

## 9. Test boundaries

- Pure tests for dependency/eligibility/priority/quota decisions.
- State-machine tests for lease, timeout, cancel, retry, stale lease.
- Crash/restart tests: queued task survives; running session becomes interrupted;
  retry creates a new RunId.
- Property tests: no Task has two active leases; no cycle; terminal state is
  immutable.
- Integration tests with a fake execution owner; no real model.

## 10. Open questions

- **OPEN:** default priority levels and aging threshold.
- **OPEN:** maximum attempts and backoff values.
- **OPEN:** per-definition concurrency above one requires capacity-leasing design.
- **OPEN:** whether Tasks can be reordered by users; if yes, a protocol command
  and revision check are required.
- **OPEN:** dependency semantics for cancellation/failure require product
  approval; default is blocked, not implicit cascade.

---

## R1 revision — scheduler as proposal source and reconciliation-aware eligibility

> **R1 notice:** The Phase 0 responsibility boundary remains valid, but any
> implication that Scheduler directly updates Task/session rows is
> **SUPERSEDED**. This section makes the proposal/commit split explicit and adds
> uncertain-outcome handling.

### R1-01 — Scheduler cannot commit business state

**DECISION:** Scheduler produces `ScheduleTask`, `ReleaseLease`,
`MarkTaskReady`, `RequestCancel`, and similar **internal commands/proposals**.
Only the Core Loop validates and commits them.

- Scheduler reads committed projection snapshots (tasks, dependencies, agent
  capacity, active leases).
- Scheduler does not open the database write handle and does not mutate
  aggregate rows.
- The Core Loop rechecks task state, revision, lease fencing token, capability
  grant validity, AgentInstance generation, and capacity under the transaction.
- A stale scheduler decision is rejected without side effects.

### R1-02 — Eligibility must respect uncertain external outcomes

**DECISION:** A Task is eligible only when all hold:

- Task state is durable `Queued`; not `ReconciliationRequired`, not
  `Quarantined`, not terminal.
- No active CommandSession/ExecutionAttempt is `InProgress`, `OutcomeUnknown`,
  or `ReconciliationRequired`.
- All dependencies are satisfied under their policy.
- AgentInstance is active with a valid lease generation and capacity.
- A valid, active capability grant exists for the operation (checked again at
  actual external dispatch).
- No revocation/cancellation intent is pending.
- The task revision matches the scheduler's expected revision or the proposal is
  refreshed.

**DECISION:** Scheduler must **never auto-retry** an `OutcomeUnknown` or
`ReconciliationRequired` execution. It waits for an explicit reconciliation
command/decision. This is how the scheduler avoids converting uncertainty into
duplicate external side effects.

### R1-02 — Lease/fencing model

Every assignment includes:

- `task_revision`,
- `agent_instance_id` and `instance_generation`,
- `lease_token`/fencing token,
- `execution_attempt_id`,
- `capability_grant_id` and `capability_grant_version`.

The execution owner may report a result only for the current lease/token. A late
result from a previous instance/lease is recorded as orphaned and requires
reconciliation; it cannot complete the Task.

### R1-02 — Scheduler state and reconciliation

```mermaid
stateDiagram-v2
    [*] --> Ineligible
    Ineligible --> Eligible: durable task Queued; deps/lease/capability valid
    Eligible --> Leased: Core commits assignment
    Leased --> Running: owner acknowledges lease
    Running --> Waiting: session wait
    Waiting --> Running: wait resolved
    Running --> Reconciliation: outcome unknown
    Waiting --> Reconciliation: outcome unknown
    Reconciliation --> Terminal: explicit reconciliation decision
    Running --> Terminal: receipt success/failure
    Waiting --> Terminal: terminal outcome
    Terminal --> [*]
```

The scheduler's `Reconciliation` is a view of the task state; it is not a second
authoritative state. It must not requeue or reassign until an explicit
reconciliation command changes the durable task state.

### R1-03 — Capability revocation interaction

- Assignment checks capability grants and records their version in the lease.
- If the grant is revoked before the execution owner starts, the Core Loop
  rejects/invalidates the lease.
- If revocation happens after an external dispatch marker, the attempt becomes
  cancellation/reconciliation/quarantine according to
  `capability-model.md` R1.
- Scheduler must not reassign a task with an unconfirmed terminated instance.

### R1 crash recovery

1. Stop scheduling; load durable tasks/dependencies.
2. Drop stale scheduler leases; increment/ignore old fencing generations.
3. Mark running/waiting sessions interrupted; determine whether an external
   dispatch marker exists.
4. For no dispatch marker: retry via a new CommandSession if policy permits.
5. For dispatch marker with no receipt: mark `OutcomeUnknown`/
   `ReconciliationRequired`; no automatic requeue.
6. Rebuild in-memory eligibility only for eligible durable tasks.
7. Resume after recovery/outbox readiness.

### SUPERSEDED

- Any Phase 0 wording that lets Scheduler write Task status directly is
  **SUPERSEDED** by the proposal/Core Loop commit path.
- Automatic retry after an unknown external outcome is **SUPERSEDED** by the
  explicit reconciliation gate above.
