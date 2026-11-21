# Agent Registry & Command Session Design

Status: design proposal. B1 has no Agent runtime, registry, or command session.

## 1. Definition, instance, and status are distinct

**DECISION:** Model these separately:

| Concept | Identity | Changes when | Persistence |
|---|---|---|---|
| Agent definition | `AgentId` | registration/policy/role change | durable |
| Agent instance | `AgentInstanceId` | process/activation generation starts/stops/crashes | durable record + volatile lease |
| Agent runtime status | status of that instance | heartbeat/execution transitions | instance row + event journal |

**FACT:** B1 `AgentSnapshot` has `agent_id`, `name`, `role`, `status`, and
`capability_ids`; it does not distinguish definition from instance. B1
`AgentStatus` values are idle/working/waiting/offline. There is no registry in
`aether-core`.

Do not use one mutable map from `agent_id` to status as the registry. The
definition must survive instance death; historical instances must remain
auditable.

## 2. Agent registry responsibilities

The registry owns:

- registration and validation of definitions;
- definition enable/disable/retire;
- creation and termination of instances;
- liveness leases and heartbeat bookkeeping;
- assignment eligibility queries for the scheduler;
- crash/recovery state transitions;
- registry events.

It does **not** own:

- Task state (Task/application service);
- scheduling decisions (Scheduler);
- command execution/results (Session Manager/execution owner);
- capability grants (Capability Broker).

## 3. Registry lifecycle

```mermaid
stateDiagram-v2
    [*] --> Registered: definition registered
    Registered --> Enabled: policy enabled
    Enabled --> Starting: instance requested
    Starting --> Active: instance ready
    Active --> Waiting: no work / lease idle
    Waiting --> Active: work assigned
    Active --> Stopping: controlled stop
    Waiting --> Stopping: controlled stop
    Active --> Crashed: heartbeat/lease lost
    Waiting --> Crashed: heartbeat/lease lost
    Stopping --> Stopped: clean termination
    Crashed --> Starting: recovery/restart creates new generation
    Enabled --> Disabled: policy disabled
    Disabled --> Enabled: policy re-enabled
    Enabled --> Retired: unregister
    Disabled --> Retired: unregister
    Retired --> [*]
```

Rules:

- A definition in `Retired` cannot create new instances.
- Disabling prevents new work but does not silently rewrite historical Tasks.
- A crashed instance is terminal; recovery creates a new generation with a new
  `AgentInstanceId`.
- Unregistration is refused while active instances/sessions reference it, unless
  a forced administrative path is explicitly authorized and audited.

## 4. Registration and startup

1. Validate `AgentId`, role/name, and declared capability ids.
2. Check definition schema/version and duplicate identity.
3. Persist definition and registration event atomically.
4. Start instance only after scheduler/registry readiness.
5. Instance sends/records a heartbeat/lease generation.
6. Registry marks instance `Active`; scheduler may assign work.
7. Instance capability grants are evaluated separately by Capability Broker.

**DECISION:** A definition can be registered without being enabled. Registration
does not grant any capability.

## 5. Agent instance concurrency and Task relationship

- One `AgentInstance` has a bounded execution slot count; default **1**.
- One Task has at most one active CommandSession and at most one assigned
  AgentInstance.
- Multiple AgentInstances may exist for the same definition; a single instance
  does not run multiple Tasks by default.
- Reassignment to another instance requires a new CommandSession/attempt.
- The registry answers eligibility questions; it does not reserve capacity in
  isolation. The scheduler owns the lease decision and commits it.

## 6. CommandSession lifecycle

A CommandSession is one attempt to execute a command for a Task. Its ID is the
B1 `RunId`.

```mermaid
stateDiagram-v2
    [*] --> Created: intake creates session
    Created --> Authorized: capability/policy pass
    Created --> Denied: authorization fails
    Authorized --> Running: execution owner acknowledges
    Running --> Waiting: wait for input/resource
    Waiting --> Running: wait resolved
    Running --> Completed: terminal success
    Running --> Failed: terminal execution failure
    Running --> TimedOut: deadline exceeded
    Running --> Cancelled: cancellation acknowledged
    Waiting --> Cancelled: cancellation acknowledged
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

- A session never transitions from a terminal state back to running.
- A retry is a new session with a new `RunId`.
- A task's `current_run_id` points to the latest session; historical sessions
  remain queryable internally.
- A session can be waiting without being terminal; the execution owner must
  eventually report a terminal outcome or be interrupted by lease expiry.

## 7. Command semantics

### Idempotency

**DECISION:** `request_id` is the idempotency key within a Shell session.
Persist `(client_session_id, request_id) → committed response/run_id`.

- Same key, same payload → return the committed response; no duplicate Task or
  second side effect.
- Same key, different payload → conflict/invalid request; never silently apply
  the new payload.
- Different key → new command; if it targets an existing Task, it is a
  continuation/attempt, not a duplicate.
- Idempotency lookup and side effects occur in one transaction.

### Duplicate delivery

At-least-once transport can deliver the same request twice. The adapter must
deduplicate at the command boundary, not rely on the execution owner.

### Cancellation

**DECISION:** Cancellation is a request, not an immediate state rewrite.

1. Persist cancellation intent/command event.
2. For queued/scheduled work, prevent start and mark cancelled.
3. For running work, signal the execution owner; wait for acknowledgement or
   lease expiry.
4. Record terminal `Cancelled` only when safe; if the owner cannot acknowledge,
   record `Cancelled` with a forced/uncertain execution note and quarantine any
   late result.
5. Late results after cancellation are ignored or recorded as orphaned audit
   events; they do not revive the Task.

### Timeout

- Every session has a deadline (policy or request).
- Expiry produces `TimedOut`; the execution owner is told to stop.
- A late successful result after timeout is not accepted as Task success; it is
  an orphan/late result requiring explicit policy.

### Process/Agent abnormal exit

- Registry detects lease loss; session becomes `Interrupted`.
- Task enters waiting/failed/requeue according to retry policy.
- No automatic success; no automatic duplicate execution without a new session.
- Capability grants tied to the instance are re-evaluated/revoked as appropriate.
- Emit failure/interruption events with provenance.

## 8. Result storage

- Store a bounded terminal result/reference per session.
- Large output belongs in a future artifact store; do not put unbounded blobs in
  task rows or event payloads.
- A result is committed atomically with terminal session state and outbox event.
- A duplicate result for an already terminal session is rejected/deduplicated.

## 9. Dependency directions

```text
Scheduler ──queries──> Agent Registry
Task/Application ──creates/updates──> CommandSession
CommandSession ──checks──> Capability Broker
Capability Broker ──does not depend on──> Scheduler
Agent Registry ──does not call──> Scheduler
```

No registry → scheduler callback cycle. Registry provides state/eligibility
queries; the scheduler submits the assignment command.

## 10. Crash/recovery details

- On Core restart, all non-terminal sessions from the previous Core generation
  are marked `Interrupted`.
- Instances with expired leases are `Crashed`; definitions remain registered.
- Scheduler rebuilds tasks; retry policy creates a new session when allowed.
- A stale execution owner must not be allowed to commit a result under an old
  instance/lease generation; include a generation/lease token in the execution
  protocol.
- **OPEN:** exact worker/process boundary and OS isolation are Host Integration
  work; Core only owns logical lease/generation tokens.

## 11. Open questions

- **OPEN:** Agent definition source of truth (built-in registry vs future package
  manifest) after B2.
- **OPEN:** instance heartbeat interval/lease duration.
- **OPEN:** whether an AgentInstance can host multiple Apps/commands; default is
  no for B2.
- **OPEN:** forced cancellation semantics when the execution owner is
  unresponsive.
- **OPEN:** result artifact storage and retention.

---

## R1 revision — execution attempts, external operations, and crash windows

> **R1 notice:** The Phase 0 definition/instance separation and session lifecycle
> remain. This section supersedes the simplified claim that a CommandSession
> alone models external execution, and adds explicit uncertainty/reconciliation.

### R1-02 — Revised identity hierarchy

**DECISION:**

```text
Task
  └─ CommandSession (RunId)
       └─ ExecutionAttempt (ExecutionAttemptId, one actual external operation)
            ├─ ExternalOperation (operation intent + idempotency key)
            └─ ExternalOperationReceipt (provider evidence)
```

- `CommandSession` is the logical lineage for a command; `RunId` remains its
  public identity.
- `ExecutionAttempt` is the unit of an actual dispatch/attempt. It has a durable
  identity and a fencing/lease token.
- `ExternalOperation` records the side-effect intent, provider kind, request
  fingerprint, whether the provider supports idempotency keys, and the grant
  version used.
- `ExternalOperationReceipt` is required evidence for `Succeeded`/`Failed`.
- `IdempotencyKey` is scoped, not assumed globally sufficient.

### R1-02 — Outcomes and state rules

`ExecutionAttempt` outcome is one of `NotStarted`, `InProgress`, `Succeeded`,
`Failed`, `OutcomeUnknown`, `ReconciliationRequired` (see
`core-state-lifecycle.md` R1).

Rules:

- A dispatch marker and an external-operation intent are committed **before** the
  external call; no DB transaction is held open during the call.
- Any attempt with a dispatch marker and no receipt becomes
  `OutcomeUnknown`/`ReconciliationRequired` after recovery.
- `Succeeded` without a receipt is invalid.
- `Failed` is only used when a trustworthy failure receipt exists; ambiguous
  failure is `OutcomeUnknown`.
- A late result is recorded as an orphan/late receipt; it cannot silently complete
  a cancelled/revoked/quarantined attempt.
- No automatic retry after an ambiguous outcome; retry requires explicit
  reconciliation and, when available, the same provider idempotency key.

### R1-02 — Crash-window matrix

| Window | Recovery observation | Auto retry | Same key | Query external | Manual action | Duplicate side effect risk |
|---|---|---|---|---|---|---|
| **A. Core crash before external operation** | Attempt `NotStarted`, or dispatch marker absent | Yes, policy permitting | Yes, external operation key | No | No | No |
| **A'. Dispatch marker committed, no call known** | `InProgress`, no receipt | No blind retry | Only if provider supports | Yes/reconcile | If unqueryable | Possible |
| **B. Crash while external operation is running** | `InProgress`, no receipt | No | Only with provider idempotency | Yes | If unqueryable | Possible |
| **C. External success, result not persisted** | `InProgress`/`OutcomeUnknown` | No | Query/reconcile first | Yes | If no query path | Possible |
| **D. External failure, response lost** | `OutcomeUnknown` | Only after reconciliation | Same key if supported | Yes | If unqueryable | Possible |
| **E. Core committed success, Shell response lost** | Idempotency record + committed state | No re-execution | Same request key returns stored response | No | None | No |
| **E. Shell received success but cache lost** | Snapshot/event baseline | No re-execution | N/A | No | Resync UI | No |

### R1-02 — Three kinds of idempotency

| Layer | Key | What it guarantees | What it does not guarantee |
|---|---|---|---|
| Request deduplication | connection identity + `request_id` | Duplicate transport delivery does not create a second command. | External call safety. |
| Command idempotency | command scope + `request_id` | One committed Core command outcome; retry gets stored response. | Provider-side execution. |
| External side-effect idempotency | `ExternalOperationId` + provider key if supported | Provider-dependent at-most-once/effect dedupe. | Exactly-once when provider has no key/unsupported semantics. |

**DECISION:** Do not claim internal idempotency records guarantee third-party
exactly-once execution. Without provider idempotency, conservative recovery is
query/reconcile or human action; no blind retry.

### R1-02 — CommandSession and ExecutionAttempt relationship

- A CommandSession may have one active ExecutionAttempt for its current external
  operation; a subsequent attempt requires the prior attempt to be terminal or
  reconciliation-approved.
- Retries within a safe operation may be new ExecutionAttempts under the same
  CommandSession and external operation key; never concurrent duplicates.
- A reconciliation attempt may query a provider without producing a new side
  effect; its type must be explicit.
- The Session Manager owns lifecycle bookkeeping; the execution owner performs
  the external call; both report through Core Loop commands.

### R1-03 — Revocation interaction

- A revoked grant invalidates new dispatches.
- A dispatch already marked `InProgress` cannot be assumed stopped; it enters
  cancellation/quarantine/reconciliation.
- The ExecutionAttempt records the grant version/fencing token used. A result
  from a stale context is not accepted as normal success.
- The Session Manager may logically cancel, but cannot claim the external
  operation physically stopped.

### R1 recovery order for the registry/session

1. Mark stale AgentInstances/leases interrupted; never reuse old generation.
2. Load non-terminal CommandSessions/ExecutionAttempts.
3. For each attempt: inspect dispatch marker and receipt.
4. No dispatch marker: retry policy may create a new attempt.
5. Dispatch marker without receipt: `OutcomeUnknown` →
   `ReconciliationRequired`; no scheduler retry.
6. Emit failure/interruption/reconciliation events with provenance.
7. Only after reconciliation decision can the Task return to `Queued` (new
   session) or terminal state.

### SUPERSEDED

- Phase 0's session-only model did not represent external execution uncertainty;
  that model is **SUPERSEDED** by ExecutionAttempt/ExternalOperation/Receipt.
- Any claim that a timeout or missing response is equivalent to a failure is
  **SUPERSEDED**.

---

## R2.1 revision — Dispatch Gate acceptance and execution uncertainty

> **R2.1 notice:** This clarifies how Gate acceptance relates to
> ExecutionAttempt/OutcomeUnknown. It does not add runtime code.

### ExecutionAttempt boundary

**DECISION:** A durable `ExecutionAttempt`/dispatch marker is committed by the
Core Loop before Gate acceptance. Gate acceptance is a local queue decision, not
a durable business state and not remote execution.

- **A. Revocation before Gate acceptance:** stale permit is rejected; attempt
  becomes `Cancelled`/denied before send (no external side effect assumed).
- **B. Gate acceptance before revocation:** dispatch may proceed; attempt may be
  `InProgress`; revocation cannot retract it; result may become unknown.
- **C. Revocation during send:** attempt becomes `OutcomeUnknown` →
  `ReconciliationRequired`; persist evidence and do not claim remote stop.
- **D. Provider fencing:** stale token may be rejected by provider; local token
  persistence alone is not enforcement.
- **E. No provider fencing:** weaker guarantee; possible old-authorized external
  effect; no blind retry; quarantine/reconcile.

**DECISION:** A late receipt for a revoked/cancelled attempt is recorded as
late/orphan evidence; it is not accepted as normal Task success without explicit
reconciliation. A blind retry of an `OutcomeUnknown` attempt is prohibited.

### State mapping

- No send attempted + gate reject → attempt `NotStarted`/`Cancelled` (terminal
  session outcome; Task may be retried only by policy/new attempt).
- Gate accepted + send possible → `InProgress`.
- No receipt after dispatch → `OutcomeUnknown`/`ReconciliationRequired`.
- Receipt success/failure → terminal with evidence only if not compromised by
  revocation/late policy.

See [capability-model.md](capability-model.md) R2.1 for the exact A–E cases.

---

## R2.2 revision — serialized dispatch acceptance and send recovery

> **R2.2 notice:** R2.1's local Gate linearization is **SUPERSEDED** by the
> Core Loop durable acceptance in `capability-model.md` R2.2. This section
> defines how ExecutionAttempt/session recovery uses that durable record.

### Durable dispatch records

**DECISION:** Add three logical records (table names are illustrative):

```text
dispatch_permits
  permit_id, execution_attempt_id, grant_id, grant_version,
  lease_generation, fencing_token, gate_generation,
  status: provisional | accepted | rejected | consumed | expired,
  expires_at, revision

dispatch_acceptances
  acceptance_id, permit_id, gate_generation,
  status: accepted | rejected,
  accepted_at, accepted_revision, reason

dispatch_sends
  send_id, permit_id, acceptance_id,
  status: not_started | started | receipt_recorded,
  started_at, provider_operation_ref, receipt_id
```

`dispatch_permits` is provisional; only a durable `dispatch_acceptances`
accepted row authorizes `BeginDispatchSend`. A `dispatch_sends(started)` marker
must commit before the external call.

### Acceptance/provisional ordering

1. Core creates provisional permit.
2. Gate submits acceptance request.
3. Core Loop transaction checks current grant/version/lease/permit and commits
   `accepted` or `rejected`.
4. Gate must not send unless it has the durable accepted response.
5. Gate submits `BeginDispatchSend`; Core commits `send_started`.
6. Gate sends; receipt/outcome comes back through the Core Loop.

**DECISION:** The Gate may not treat a provisional permit, a local cache, or a
notification as authorization.

### Acceptance request identity and duplicates

**DECISION:** Acceptance identity is `acceptance_id` bound to:

- `permit_id` and `permit_nonce`,
- `execution_attempt_id`,
- `gate_generation`/lease generation,
- grant id/version.

Duplicate acceptance delivery returns the stored durable result. A second
accepted request for the same permit does not create a second acceptance.
Acceptance is bound to the internal Gate/lease generation, not to a Shell
free-text principal.

### Crash/recovery cases

| Case | Durable observation | Session/attempt behavior | Retry |
|---|---|---|---|
| Core crashes before acceptance commit | No acceptance | No send authorized | Retry acceptance if permit/grant still valid; it is a new command attempt |
| Core crashes after acceptance commit | Accepted durable | No send-started marker necessarily; revalidate | Gate may resubmit same acceptance; stored accepted returned; BeginSend only if no send-started |
| Gate crashes after acceptance, before BeginSend | Accepted, no send-started | No known send | Safe to resume BeginSend once, subject to permit/lease; no external side effect known |
| Gate crashes after BeginSend commit, before/during send | Accepted + send-started, no receipt | `InProgress`/`OutcomeUnknown` | No blind retry; reconcile/provider query |
| Gate crashes during send | Send-started, no receipt | `OutcomeUnknown` → `ReconciliationRequired` | No blind retry; use provider idempotency/fencing or manual |
| Revocation commits while send in progress | Accepted before revocation; send may exist | Cannot retract; record race/reconcile | No remote cancellation claim |
| Acceptance response lost | Durable acceptance unknown to Gate; no send allowed before response | Gate must not send | Resubmit same acceptance id; Core returns stored result |
| Gate reconnect/stale permit | Old gate generation; permit may be stale | Core rejects old generation/permit; old accepted-but-unsent needs recovery | New permit/acceptance; no reuse of old authority |

**DECISION:** If `dispatch_sends` has `started` and no receipt, the attempt is
`OutcomeUnknown`/`ReconciliationRequired`; it is never automatically marked
success or blindly retried.

### Acceptance response lost

- Gate must not send until it receives a durable `accepted` response.
- On lost response, Gate retries the same acceptance ID; Core returns stored
  accepted/rejected result without creating a second acceptance.
- If the Gate had already sent before receiving acceptance, that is a protocol
  violation; cannot be repaired, must be treated as unknown and audited.

### Send-started and never-sent distinction

**DECISION:** If no `dispatch_sends(started)` exists, no send is known to have
been attempted; a retry/resume may be safe. If `started` exists, send may have
occurred; no blind retry without provider idempotency/reconciliation. This is
the explicit distinction between "never sent" and "uncertain send."

### Outcome persistence

- `OutcomeUnknown`/`ReconciliationRequired` are persisted by the Core Loop as
  attempt/session state plus event/outbox records.
- A late receipt after cancellation/revocation is recorded as late/orphan
  evidence; it does not become normal success without reconciliation.
- No exactly-once external execution is claimed.

### Superseded

**SUPERSEDED:** R2.1's local Gate acceptance as authorization linearization;
R2.2 Core Loop acceptance is authoritative. R2.1's send/outcome uncertainty
model remains, now tied to durable acceptance/send records.

---

## R2.3 revision — Gate generations, BeginSend, and SendStarted

> **R2.3 notice:** R2.2's accepted row being sufficient to authorize
> `BeginDispatchSend` is **SUPERSEDED** by R2.3 Option B. Acceptance is
> provisional; BeginSend rechecks current authority and is the local send
> authorization boundary.

### R2.3-02 — Identity and generation model

**DECISION:**

| Identity | Scope | Purpose |
|---|---|---|
| `gate_instance_id` | one Gate process/start lifetime | audit/process identity |
| `gate_generation` | monotonically increasing per Gate start/reconnect | fencing old Gate authority |
| `acceptance_id` | unique per (`permit_id`, `gate_generation`, request) | idempotent preflight |
| `send_authorization_id` | unique per (`acceptance_id`, `BeginSend` attempt) | current local send authorization |
| `permit_id` | provisional grant/attempt/lease binding | avoid stale or duplicate dispatch |

- Acceptance is bound to permit, execution attempt, gate generation, lease
  generation, and grant version.
- BeginSend revalidates all of them plus current grant status/version.
- A new Gate generation requires a new permit/acceptance/send authorization; it
  cannot reuse old-generation authority.

### Reconnect/crash scenario requested

```text
Core commits Acceptance
        ↓
Acceptance response lost
        ↓
Gate crashes
        ↓
new Gate generation starts
```

Required new-Gate sequence:

1. Query durable Core state for the execution attempt, permit, acceptances,
   send authorizations, and receipts.
2. Identify that an old-generation Acceptance exists (historical record).
3. Identify whether a BeginSend/SendStarted commit exists.
4. **Reject direct reuse of the old acceptance/execution authority.**
5. If no BeginSend exists and the attempt is still eligible: obtain a **new**
   permit/acceptance for the new generation, then BeginSend. The old acceptance
   remains audit history.
6. If BeginSend/SendStarted exists: do not send; mark
   `OutcomeUnknown`/`ReconciliationRequired`; reconcile.
7. Never send from a cached old acceptance or old gate generation.

**DECISION:** Historical acceptance is not current execution authority. Only a
BeginSend commit for the current gate generation/lease authorizes that Gate to
send.

### Old-generation permit handling

- Old permit: rejected for new send; no reuse.
- Old acceptance: retained as history; not authority.
- Old SendStarted: outcome uncertainty boundary; no new send.
- New permit/acceptance must be created under a new gate generation when safe.
- If the old permit expired, no send; policy decides retry as new attempt.

### Duplicate acceptance/BeginSend

**DECISION:**

- Duplicate acceptance with the same `acceptance_id` returns the stored result;
  no second acceptance.
- A duplicate acceptance with a different ID for the same permit is rejected or
  treated as already accepted without creating a new authority.
- Duplicate BeginSend with the same `send_authorization_id` returns the stored
  result. If the stored result is `started` and the sender cannot prove this is
  the original Gate that received the commit response, it must not send; treat
  as unknown/reconcile.
- A duplicate command delivery cannot create a second external dispatch
  authorization.

### R2.3-03 — SendStarted semantics

**DECISION:** `BeginSend`/`SendStarted` is committed **before** external
dispatch. It means:

- the system has entered a state in which external execution may have occurred;
- it does **not** prove bytes were sent;
- it does **not** prove provider receipt;
- it does **not** prove provider execution;
- absence of a receipt after this marker is `OutcomeUnknown` unless reliable
  provider evidence resolves it;
- no blind retry after this boundary unless provider idempotency/reconciliation
  explicitly makes a retry safe.

### Crash outcomes

| Crash point | Meaning | Recovery |
|---|---|---|
| **A. Before BeginSend commit** | No local send authorization; no known external side effect | Can obtain new permit/acceptance if eligible; no blind send |
| **B. After BeginSend commit, before external send** | Marker says may have occurred; bytes may not be sent | No blind retry; `OutcomeUnknown`/`ReconciliationRequired`; provider query/human if needed |
| **C. During external send** | Outcome unknown | No blind retry; reconcile; possible duplicate if retried |
| **D. Provider executes but receipt lost** | Outcome unknown | Query/reconcile; evidence required |
| **E. Receipt arrives late/after revocation** | Late/orphan evidence | Audit; not normal success; reconcile |

**DECISION:** `BeginSend` commit is not Task/session success. A Task is never
marked successful solely because BeginSend committed.

### State consistency table

| State/record | Allowed transition | Scheduler behavior |
|---|---|---|
| Attempt `NotStarted` / provisional acceptance | → rejection, or new permit; no send | May retry as new attempt if eligible |
| Acceptance provisional | → BeginSend requested/rejected; historical | Not success; no automatic send |
| `BeginSend` committed / `InProgress` | → receipt success/failure; or OutcomeUnknown | No automatic retry |
| No receipt after BeginSend | → `OutcomeUnknown` → `ReconciliationRequired` | Not eligible; no scheduler retry |
| Receipt success/failure | → terminal with evidence | Terminal |
| Receipt late after cancel/revoke | → late/orphan evidence | No Task success without reconciliation |
| Duplicate command | → stored idempotent result | No second dispatch |
| Task | never `completed` solely from BeginSend | only receipt/reconciliation terminal evidence |

### R2.3 cross-record rules

- A Task may be running/waiting while an attempt has only provisional
  acceptance; success requires a receipt.
- A CommandSession does not become successful from acceptance or BeginSend.
- An ExecutionAttempt without receipt after BeginSend is unknown, not failed.
- Reconciliation is an explicit state transition; late receipt is auditable.
- Duplicate command delivery cannot create a second BeginSend authorization.

### Superseded

**SUPERSEDED:** R2.2 "accepted but no send-started → resume BeginSend once under
the same acceptance" for a new Gate generation. R2.3 requires a new
permit/acceptance for a new generation; old acceptance is historical. For the
same live Gate generation before any send marker, a new BeginSend may be
requested only after Core revalidation.

---

## R2.4 revision — Gate generations, receipt taxonomy, and reconciliation

> **R2.4 notice:** R2.3 defined BeginSend and SendStarted; this section adds
> Gate generation lifecycle, trustworthy receipt classes, and formal
> reconciliation. R2.3 BeginSend remains the local send authorization boundary.

### R2.4-01 — Gate generation state

| Entity/state | Allowed transitions |
|---|---|
| `GateInstance` registered | → active via activation; → rejected |
| `GateGeneration active` | → fenced by new activation or revoke; → interrupted by Core restart |
| `GateGeneration fenced/interrupted` | terminal for new sends; receipts remain auditable |
| `DispatchPermit provisional` | → accepted preflight/rejected/expired; never directly send authority |
| `DispatchAcceptance provisional` | → historical; not current authority after generation change |
| `SendAuthorization/SendStarted` | absent → started (durable `dispatch_sends`); never erased by generation change |

- Core is the sole authority for current generation.
- New generation activation is a Core Loop transaction.
- Old Gate after activation cannot obtain new BeginSend.
- Old SendStarted remains potentially in-flight; new Gate must not treat it as
  not occurred.

### R2.4-02 — Receipt outcome taxonomy

**DECISION:** Receipts carry one of:

| Receipt outcome | Meaning | Safe auto-retry? |
|---|---|---|
| `ConfirmedSucceeded` | Trusted evidence provider completed the operation/effects | No |
| `ConfirmedNotExecuted` | Trusted evidence operation was not executed/accepted; no side effect | Only under explicit retry prerequisites |
| `ConfirmedFailedWithNoSideEffect` | Trusted evidence failure occurred before any side effect | Only under explicit retry prerequisites |
| `PartiallyExecuted` | Evidence of some side effect(s), but not full success | **No ordinary retry**; reconcile/compensate/manual |
| `OutcomeUnknown` | Insufficient/ambiguous evidence | No |
| `ContradictoryEvidence` | Multiple trusted sources conflict | No; formal reconciliation |

**DECISION:** Generic provider error/timeout/disconnect is **not** proof of
`ConfirmedNotExecuted` or `ConfirmedFailedWithNoSideEffect`; absent explicit
provider no-side-effect semantics, it is `OutcomeUnknown`.

### Receipt trust and binding

A receipt is durable evidence, not a state override. It includes:

```text
receipt_id, provider_receipt_id, provider/operation identity,
external_operation_id, execution_attempt_id, send_authorization_id,
gate_generation, receipt class, raw evidence reference/hash,
source/verification method, received_at, provider_at
```

**DECISION:** Only receipts from a configured/authenticated provider channel or
a reviewed trusted source (e.g. provider query after reconciliation, or an
authorized operator decision) may confirm outcomes. A Gate-side claim is not
automatically trusted; it is audit evidence.

Receipts associate with `ExternalOperation`, `ExecutionAttempt`, `CommandSession`,
and Task. Late/old-generation receipts may be associated for audit/reconciliation
but do not authorize new send.

### Duplicate/contradictory receipts

- Same `receipt_id`/provider receipt ID: idempotent; return stored record, no
  duplicate event/state.
- Different receipts that agree: combine evidence without duplicate effects.
- Different contradictory trusted receipts: set `ContradictoryEvidence` and
  `ReconciliationRequired`; preserve all records; no automatic overwrite/retry.
- Receipts never silently overwrite a committed terminal state; late receipt is
  audit evidence, and any state correction is an explicit reconciliation
  transition.

### R2.4-03 — Reconciliation state machine

```mermaid
stateDiagram-v2
    [*] --> NotRequired
    NotRequired --> Required: no receipt after SendStarted / partial / contradictory / late or revoked
    Required --> InProgress: start read-only query/manual review
    InProgress --> ResolvedSucceeded: trusted evidence success
    InProgress --> ResolvedNotExecuted: trusted evidence no execution
    InProgress --> ResolvedFailedNoSideEffect: trusted evidence failure without effects
    InProgress --> ResolvedPartiallyExecuted: trusted evidence of partial effects
    InProgress --> UnresolvedOutcomeUnknown: insufficient/provider unavailable
    InProgress --> Quarantined: unsafe/unresolvable; manual/OS action future
    Required --> Quarantined: cannot safely proceed
    ResolvedSucceeded --> [*]
    ResolvedNotExecuted --> [*]
    ResolvedFailedNoSideEffect --> [*]
    ResolvedPartiallyExecuted --> [*]
    UnresolvedOutcomeUnknown --> Required: new evidence/query later
    Quarantined --> [*]
```

**DECISION:** Reconciliation is a formal, auditable Core Loop state transition,
not an implicit retry. It:

- queries only; never issues a duplicate external operation;
- preserves late/orphan receipts as evidence;
- may confirm success/failure/no-effect/partial or remain unknown/quarantined;
- records actor (if human), rationale, time, evidence, and decision;
- links to the original ExternalOperation/ExecutionAttempt;
- changes Task/Session state only through explicit reconciliation policy.

### Reconciliation cases

| Case | Initial state | Required action | Possible result |
|---|---|---|---|
| BeginSend committed, no receipt | `ReconciliationRequired` | provider query/receipt lookup; no blind retry | confirmed success/failure/partial/unknown |
| Provider success, receipt lost | `OutcomeUnknown` | query/reconcile | `ConfirmedSucceeded` if trusted |
| Provider failure, response lost | `OutcomeUnknown` | query/reconcile | confirmed failure/no-effect or unknown |
| Receipt after capability revocation | late/orphan | audit + reconcile; no normal success | resolved/unknown/quarantine |
| Receipt after Task/Session cancel | late/orphan | audit + reconcile; cancellation does not erase external effect | resolved/cancelled-with-effect/unknown |
| Receipt from old Gate generation | old-generation evidence | audit under old send record; new Gate cannot send | resolved/unknown |
| Duplicate receipt | idempotent | return stored receipt | no duplicate transition |
| Contradictory receipts | contradictory | preserve all; human/reconcile | unresolved/quarantine or operator decision |
| Provider has no query | unknown | manual/human/quarantine | unresolved/quarantined |
| Provider query long unavailable | unknown | retain unknown; no retry | unresolved; scheduler blocked |

**DECISION:** If evidence is insufficient, keep `OutcomeUnknown` /
`ReconciliationRequired`; do not convert to failure or success. Reconciliation
does not create a new external operation.

### R2.4-04 — Cross-state invariants

- Task `completed` only after trusted success evidence/reconciliation; never
  solely from BeginSend.
- CommandSession `failed` must not hide `PartiallyExecuted`/unknown effects;
  partial execution uses reconciliation state.
- Cancel after BeginSend does not prove no external effect; cancellation records
  possible side effect and may require reconciliation.
- Capability revocation after BeginSend can coexist with an in-flight external
  operation; it cannot claim remote cancellation.
- Old Gate receipts are auditable evidence; new Gate cannot use them as send
  authority.
- OutcomeUnknown/ReconciliationRequired are not eligible for automatic Scheduler
  retry or recovery re-execution.
- Duplicate command delivery cannot create a second external dispatch.
- No exactly-once external execution.

### R2.4 state transition matrix (summary)

| Entity | State | Allowed next states |
|---|---|---|
| Task | submitted/validated | queued / rejected |
| Task | queued | scheduled / cancelled |
| Task | scheduled/running/waiting | completed / failed / cancelled / reconciliation required |
| Task | reconciliation required | completed / failed / quarantined / queued (explicit retry) |
| CommandSession | created/authorized | executing / denied |
| CommandSession | executing/waiting | completed / failed / outcome unknown / cancelled / interrupted |
| CommandSession | outcome unknown | reconciliation required |
| CommandSession | reconciliation required | completed / failed / quarantined |
| ExecutionAttempt | not started/provisional | send authorized / rejected |
| ExecutionAttempt | send authorized/in progress | succeeded / failed / outcome unknown / cancelled |
| ExecutionAttempt | outcome unknown | reconciliation required |
| ExecutionAttempt | reconciliation required | succeeded / failed / partially executed / quarantined |
| ExternalOperation | intent | dispatched / receipt recorded / unknown |
| DispatchPermit | provisional | rejected/expired/consumed by acceptance |
| DispatchAcceptance | provisional | historical accepted/rejected |
| SendAuthorization | absent | started → receipt recorded / unknown |
| GateGeneration | registered | active / rejected |
| GateGeneration | active | fenced / interrupted |
| Receipt | recorded | verified / contradictory / late |
| Reconciliation | not required | required → in progress → resolved/unresolved/quarantined |

No state may be marked success solely from a permit, acceptance, or BeginSend.

---

## R2.5 revision — Task lifecycle vs external-operation outcome

> **R2.5 notice:** R2.4 had separate Task/attempt/receipt state, but cancellation
> and external outcome were still at risk of being conflated. R2.5 makes them
> independent dimensions. Task control outcome never proves external effect
> outcome, and vice versa.

### R2.5-02 — Independent state dimensions

| Dimension | States/examples | Owner | Meaning |
|---|---|---|---|
| Task lifecycle | submitted/queued/running/waiting/completed/failed/cancelled/reconciliation-required/quarantined | Task aggregate | User/business work control |
| CommandSession | created/authorized/executing/waiting/completed/failed/cancelled/outcome-unknown/interrupted | Session | Logical execution lineage |
| ExecutionAttempt | not-started/send-authorized/in-progress/succeeded/failed/outcome-unknown/reconciliation-required/cancelled/quarantined | Attempt | One send/attempt |
| ExternalOperation outcome | NotStarted/ConfirmedSucceeded/ConfirmedNotExecuted/ConfirmedFailedNoSideEffect/PartiallyExecuted/OutcomeUnknown/ContradictoryEvidence | ExternalOperation/Receipt | Provider-side effects evidence |
| Reconciliation | not-required/required/in-progress/resolved-*/unresolved/quarantined | Reconciliation | Evidence resolution workflow |

**DECISION:** These are not a single enum. Task `cancelled` does **not** mean
ExternalOperation did not execute. ExternalOperation `succeeded` does **not**
automatically make Task `completed`.

### Cancellation and external outcome matrix

| Scenario | Task lifecycle | External outcome | Result |
|---|---|---|---|
| 1. Cancel before BeginSend | Cancel accepted; cancelled/no send | NotStarted/no authorized send | No external effect; audit |
| 2. BeginSend before Cancel | Cancel accepted; cancelled/reconciliation flag | SendStarted; may execute | External outcome independent; no claim of stop |
| 3. Cancel then provider succeeds | cancelled | ConfirmedSucceeded | Keep user cancellation fact; external success audited; explicit policy decides whether result is surfaced/attached |
| 4. Cancel then provider fails unknown | cancelled | OutcomeUnknown or PartiallyExecuted | Do not claim no effect; reconcile; no auto retry |
| 5. Cancel then late receipt | cancelled | Late/orphan evidence | Audit + reconciliation; never silently revive Task |
| 6. Task cancelled, ExternalOperation confirmed success | cancelled | ConfirmedSucceeded | Two facts coexist; no auto un-cancel; operator/business policy may attach result |
| 7. Task completed, contradictory evidence later | completed (previous evidence) | ContradictoryEvidence/OutcomeUnknown | Record/audit; explicit reconciliation may reopen/correct; no silent overwrite |
| 8. Agent crash, provider still executing | running/waiting/reconciliation required | SendStarted/OutcomeUnknown | No success; reconcile; external may continue; OS termination not claimed |

### State transition matrix (control vs external effect)

| Control state | Allowed external effect states | Constraint |
|---|---|---|
| Cancel before BeginSend | NotStarted/ConfirmedNotExecuted | BeginSend transaction rejects after cancel |
| Cancel after BeginSend | SendStarted/PartiallyExecuted/OutcomeUnknown/Confirmed* | Cancellation does not erase possible effect |
| Task completed | ConfirmedSucceeded (normal) | Later contradictory evidence triggers audit/reconciliation; no silent overwrite |
| Task failed | ConfirmedFailedNoSideEffect/PartiallyExecuted/Unknown | Partial/unknown cannot be ordinary failure retry |
| Task reconciliation-required | any unresolved effect | Scheduler blocked; explicit reconciliation |
| Task cancelled | any external effect | User cancellation remains fact; no auto completion/retry |
| CommandSession terminal | external effect may differ | Do not collapse dimensions |

### Required sequence sketches

```mermaid
sequenceDiagram
    participant U as User
    participant C as Core
    participant G as Gate
    participant P as Provider
    U->>C: Cancel Task
    C->>C: commit cancel; BeginSend now rejects
    G->>C: BeginSend
    C-->>G: reject (cancelled)
    Note over G,P: No external send
```

```mermaid
sequenceDiagram
    participant G as Gate
    participant C as Core
    participant P as Provider
    participant U as User
    G->>C: BeginSend
    C->>C: commit SendStarted
    U->>C: Cancel Task
    C->>C: cancellation fact; external effect unknown
    G->>P: external request
    P-->>G: success/late receipt
    G->>C: receipt evidence
    C->>C: Task cancelled + ExternalOperation succeeded; audit/reconcile
```

```mermaid
sequenceDiagram
    participant C as Core
    participant R as Reconciliation
    participant P as Provider
    C->>C: Task completed with earlier receipt
    P-->>R: contradictory/late trusted evidence
    R->>C: append evidence; ReconciliationRequired
    alt evidence sufficient
        C->>C: explicit reopen/correct transition with audit
    else insufficient
        C->>C: keep completed + contradiction audit; no silent overwrite
    end
```

### Invariants

- Task cancelled ≠ external operation not executed.
- External success ≠ Task completed automatically.
- Late receipt never silently revives a cancelled/completed Task.
- Reconciliation preserves cancellation fact; no erasure.
- Business policy must explicitly decide how cancelled tasks with external success/
  partial effects are surfaced.
- Task control and external outcome are separately auditable.
