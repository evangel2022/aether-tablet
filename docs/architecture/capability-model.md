# Capability Model

Status: design proposal. B1 has only capability request/decision wire DTOs; no
broker, grant store, revocation, or audit.

## 1. Core policy

**DECISION: default deny.** An Agent/App gets no operation merely because it
exists, is enabled, or declares a capability. A matching, active grant is
required at the time of the operation.

**FACT:** B1 `CapabilityRequest` carries `request_id`, free-text `principal`,
free-text `capability_id`, and optional `reason`. `CapabilityDecision` carries
`decision` (`granted`/`denied`/`prompt_required`), optional `reason`, and
optional `expires_at_ms`. It has no durable grant identity, scope, revocation,
or issuer. Unauthenticated `principal` is currently a wire string, not a verified
identity.

## 2. Four concepts, not one

| Concept | Meaning | Trust |
|---|---|---|
| `CapabilityDefinition` | Named operation and resource kind, constraints, default policy | Core-owned policy |
| `CapabilityRequest` | A principal asks for a capability/scope | Untrusted input |
| `CapabilityGrant` | Durable permission record with issuer, scope, expiry, status | Core-owned authority |
| `CapabilityDecision` | Wire result of one request | Projection of authority |

A declaration by an Agent is a **claim**, not a grant. A grant is not an OS
sandbox. A request DTO must never be used directly as authorization at
execution time.

## 3. Proposed grant record

Internal `CapabilityGrant`:

```text
grant_id              stable internal ID
principal_type        shell | agent | app | core
principal_id          stable identity, not untrusted free text
capability_id         definition ID
resource_scope        structured scope (path/resource pattern/action)
constraints           optional JSON, validated by definition
status                active | revoked | expired
issued_by             authenticated authority
issued_at
expires_at            optional UnixMillis
revision
```

`CapabilityDefinition`:

```text
capability_id
version
action/resource kind
default policy               deny unless explicitly granted
allowed principal types
scope schema
max duration
revocation semantics
```

**OPEN:** `CapabilityId` and `GrantId` should become validated internal ID types;
protocol v1 still uses free-text strings for capability_id/principal.

## 4. Request/decision flow

```mermaid
sequenceDiagram
    participant P as Principal (Shell/Agent/App)
    participant A as Protocol Adapter
    participant B as Capability Broker
    participant S as Store
    P->>A: CapabilityRequest(principal, capability_id, reason)
    A->>B: validated request
    B->>B: authenticate principal (not from raw string)
    B->>B: authorize issuer/policy
    alt policy grants / approval
        B->>S: BEGIN; create grant; audit; outbox; COMMIT
        B-->>P: CapabilityDecision(granted)
    else default deny
        B->>S: audit denial; outbox; COMMIT
        B-->>P: CapabilityDecision(denied)
    else human approval required
        B-->>P: CapabilityDecision(prompt_required)
    end
```

**DECISION:** A grant is not silently created from a decision DTO. The response
is a projection after the durable grant transaction commits (when granted).

**OPEN:** Human approval workflow and who is authorized to approve are product
security decisions; the first B2 slice should default-deny rather than invent an
approval UI.

## 5. Principal identity

**FACT:** Protocol v1 `principal` is a free-text string documented as `shell`,
`agent:<id>`, or `app:<id>`.

**DECISION:** The broker must bind a request to an authenticated connection
session/AgentInstance/AppInstance. It must not trust a client-supplied
`principal` alone, and it must not accept arbitrary principals. The connection
session is established by the future transport handshake; capability requests
are scoped to it.

**OPEN:** Exactly how Shell/Agent/App identities are authenticated on a local
Named Pipe is B2 transport/security work. Until then, the Core must not claim
that a free-text principal is a security identity.

## 6. Scope and expiry

- Scope is structured, not a plain capability name alone: action + resource
  kind + allowed values/pattern.
- Unknown/unparseable scope is denied, not ignored.
- Expiry uses `UnixMillis`; expired grants are inactive immediately at decision
  time.
- A grant's effective scope is the intersection of definition constraints,
  requested scope, and issuer policy.
- No wildcard is implicit; wildcard must be explicit and audited.
- Token/lease expiry alone does not prove all in-flight work stopped.

## 7. Revocation and in-flight operations

**DECISION:** Revocation is an explicit durable state change plus audit event.

- New operations are denied immediately after revocation commit.
- Already-running operations are signaled to cancel; the execution owner must
  stop cooperatively.
- Core cannot prove an external process stopped once capabilities were delegated
  to it; OS isolation/enforcement is future work.
- A late result from a revoked session is not silently accepted; it is
  quarantined/recorded as an audit event.
- Revocation is authorized and audited; no anonymous bulk revocation.

**OPEN:** Whether revocation must wait for in-flight cancellation or is
immediate-with-quarantine; default is immediate denial + cooperative cancel.

## 8. Audit

**DECISION:** Every grant, denial, prompt, revocation, and capability check that
controls a side effect writes an audit record with:

- request/correlation ID,
- principal/connection/instance identity,
- capability and scope,
- decision and reason,
- issuer/authority,
- timestamp,
- grant ID/version,
- outcome (allowed/denied/revoked).

Audit append is transactional with the controlled state change where practical.
Audit records are append-only; updates are corrections expressed as new records.
Tamper detection is future work (hash chain/DB file ACL), but plain mutable
audit rows are not acceptable for a production claim.

**OPEN:** Audit retention, export, and tamper evidence are future hardening; do
not claim tamper-proof audit in B2.

## 9. Capability broker vs OS isolation

**DECISION:** The Capability Broker is an application-level authorization
service. It is not a Windows sandbox.

- It can deny Core operations and record decisions.
- It cannot prove a process, App, or Agent is confined once it runs outside the
  Core.
- Future Agent/App Guest isolation must use Windows OS mechanisms (for example
  job objects/AppContainer/restricted tokens) under Host Integration.
- Do not equate a capability grant with a process token or sandbox.

**FACT:** B1 has no OS process execution or sandbox; there is nothing to
enforce.

## 10. Capability categories for B2

Start with a small, explicit set:

| Capability | Resource | Initial default |
|---|---|---|
| `system.snapshot.read` | system state | granted by handshake role |
| `task.submit` | task | granted to Shell connection |
| `task.control` | task | Shell; Agent may only its own session |
| `agent.register` | agent registry | Shell/administrator only |
| `app.launch` | app manifest | future Host Integration |
| `model.invoke` | future provider | denied by default until model runtime exists |
| `filesystem.write` | future artifact scope | denied by default |

**DECISION:** Simulated execution must not request or imply a real model
capability. The simulator provenance remains `simulated`.

## 11. Failure behavior

| Failure | Behavior |
|---|---|
| Capability store unavailable | deny new grants/checks; do not fail open |
| Expired grant | deny; audit expiry decision |
| Revoked grant | deny new; cancel active cooperatively; quarantine late result |
| Unknown principal | deny |
| Unknown capability/scope | deny |
| Audit write failure for a controlled side effect | roll back or refuse the side effect |
| Human approval unavailable | `prompt_required`/deny, never silent grant |

## 12. Test strategy

- Default deny for unknown principal/capability/scope.
- Grant scope intersection and expiry.
- Revocation before/after in-flight start.
- Duplicate request idempotency; no duplicate grant.
- Audit atomicity.
- Fail-closed store/audit errors.
- Explicit assertion that capability broker is not an OS isolation test.

## 13. Open questions

- **OPEN:** authenticated principal model for local IPC.
- **OPEN:** human approval UI/authority.
- **OPEN:** structured resource-scope schema (path patterns/domain allowlists).
- **OPEN:** audit tamper evidence and retention.
- **OPEN:** relationship between grants and future OS sandbox tokens.

---

## R1 revision — complete revocation lifecycle and fencing

> **R1 notice:** The Phase 0 default-deny model and OS-isolation boundary remain.
> This section supersedes the simplified Phase 0 statement that revocation only
> relies on cooperative cancellation.

### R1-03 — Authorization lifecycle

**DECISION:** Model these states explicitly:

```text
Requested → Granted → Active
     ↘ Denied
Granted/Active → Revoked
Granted/Active → Expired
Active → Revoked
```

| State | Meaning |
|---|---|
| `Requested` | principal asked; no effective authorization |
| `Granted` | durable grant issued, not yet active/usable |
| `Active` | grant valid now and within scope/expiry |
| `Revoked` | explicitly withdrawn; unusable |
| `Expired` | expired by time; unusable |
| `Denied` | request refused; no grant |

`Granted` may be used as an issuance state before activation; an implementation
may commit `Active` atomically if it has no activation step. The distinction is
kept so a future approval/activation workflow is explicit.

### R1-03 — Revocation procedure

**DECISION:** Revocation is a Core Loop transaction plus an execution-boundary
procedure, not a single status flag.

1. Core Loop atomically sets the grant `Revoked`, increments its grant version,
   writes audit/event/outbox, and commits.
2. Every capability use re-checks `status == Active`, scope, expiry, principal,
   and grant version; new uses fail closed.
3. Running execution attempts receive a cancellation/rescind command via the
   session manager/lease.
4. The Core verifies the instance stopped: heartbeat/lease cancellation
   acknowledgement or an explicit execution-owner stop receipt.
5. If the instance cannot be confirmed stopped, mark it `Quarantined`; stop
   accepting its results and prevent reassignment.
6. Reconcile any external side effects (query provider/receipt); do not accept a
   late result as normal success.
7. Persist complete audit: revoker, reason, grant version, affected attempts,
   external operation IDs, quarantine/reconciliation outcome, timestamps.

**DECISION:** The revocation transaction is atomic for the grant/audit, but the
physical execution may still be running. Do not claim the process terminated
just because the grant is revoked.

### R1-03 — Fencing token / grant version

**DECISION:** Each `CapabilityGrant` has:
- `grant_id`,
- `grant_version` (increments on grant, scope change, renewal, revocation),
- `issued_by`, scope, expiry, status.

Every ExecutionAttempt/ExternalOperation captures `(grant_id, grant_version)` at
authorization/dispatch. Before a dispatch, the Core checks the current version.
A stale version is denied. A result tagged with a stale version is not accepted
as normal success; it becomes late/orphan evidence for reconciliation.

**OPEN:** Whether grants also need an OS-level fencing token for future Host
Integration. Core fencing is logical, not a Windows process token.

### R1-03 — TOCTOU (time-of-check/time-of-use)

**DECISION:** Capability checks happen at two points:

1. command admission / session authorization;
2. immediately before the external dispatch marker is committed.

The unavoidable window after the final check remains:

- If revocation commits before the dispatch marker, the dispatch command is
  rejected; no new side effect.
- If revocation commits after dispatch, the attempt is not allowed to be
  considered normal success. It is cancelled/quarantined/reconciled; a late
  success is recorded as late evidence and requires explicit resolution.
- If an Agent holds an old authorization context, its `grant_version` is stale
  and fail-closed.
- For high-risk operations, a reservation/fencing handshake is required before
  dispatch; the external system may still not honor it.

**DECISION:** Fail closed when authorization validity cannot be proven. Do not
accept a delayed result merely because it arrives after a revoked session.

### R1-03 — Logical vs physical boundaries

| Boundary | What Core can do | What Core cannot claim |
|---|---|---|
| Logical revocation | deny/revoke grant, audit, cancel intent | external operation stopped |
| Execution cancellation | signal owner, stop accepting results | force OS process termination |
| Process termination | future Host Integration | Rust module boundary equals containment |
| OS permission revocation | future OS mechanism | Core grant is an OS token |
| External side effect | detect receipt/reconcile if provider supports | undo or guarantee exactly-once execution |

**FACT:** B1 has no process/OS sandbox execution; the current architecture
checker forbids platform/process APIs outside its explicit allowances. Any future
Host Integration capability must be separately reviewed.

### R1-03 — Quarantine

**DECISION:** Quarantine is a non-terminal-but-ineligible runtime state for an
instance/attempt whose authorization or side-effect outcome cannot be proven
safe. Effects:

- No new work/assignment.
- Existing results not accepted as normal success.
- Capability grant revoked/expired; new checks fail closed.
- External operations marked `ReconciliationRequired`.
- Audit and operator/human review required to resolve.
- OS-level termination is a future Host Integration action, not a Core claim.

### R1-03 — Audit requirements

Revocation/audit must include:

- grant identity/version, principal, scope, issuer;
- revocation reason/authority;
- affected tasks/sessions/attempts;
- cancellation acknowledgement or quarantine;
- external operation IDs, receipts/query results;
- late/orphan outcomes;
- time and provenance.

Audit is append-only where practical. Tamper evidence is future work and must not
be claimed as complete.

### SUPERSEDED

- Phase 0's statement that revocation "cooperatively cancels active operations"
  without quarantine/reconciliation is **SUPERSEDED** by the procedure above.
- Any interpretation that revocation forces immediate OS termination is
  **SUPERSEDED** and explicitly not claimed.

---

## R2 revision — Dispatch Gate and revocation race guarantees

> **R2 notice:** R1 added fencing versions and quarantine. R2-02 closes the
> dispatch race by separating authorization, dispatch permission, and actual
> external execution. Old R1 text remains; this section supersedes any claim that
> Core can stop every request after revocation.

### R2-02 — Race timeline

Consider:

```text
T1 Dispatcher observes capability valid
T2 Core Loop commits Dispatch Marker
T3 Core Loop commits Capability Revocation
T4 Dispatcher is about to send external request
T5 External request may or may not have been sent
```

The Core cannot retroactively remove a request already accepted by an external
system. Therefore the guarantee must be stated in terms of **new uses**,
**best-effort pre-send cancellation**, and **unknown outcome handling**.

### R2-02 — Dispatch Gate

**DECISION:** Introduce a local **Dispatch Gate** at the execution boundary. It
is not a second business-state writer and it is not an OS sandbox.

Responsibilities:

- Accept only a Core-loop-committed **Dispatch Permit**.
- Verify permit `(execution_attempt_id, grant_id, grant_version, fencing_token,
  lease_generation, dispatch_nonce)` before releasing an external request.
- Refuse to send if the permit was revoked/cancelled before send.
- At the last possible local instant, recheck the permit's validity.
- Never create a new business state; it can only consume a permit and report an
  attempted/not-attempted observation to the Core Loop.

Ordering with Core Loop:

1. Dispatcher requests permit through the Core Loop.
2. Core Loop, in one transaction, checks grant/version/scope, task/session
   eligibility, lease/fencing, and commits the Dispatch Permit/InProgress marker.
3. Dispatch gate receives the committed permit; revocation is also a Core Loop
   command.
4. If Revocation commits before the permit, no permit/dispatch.
5. If Permit commits before Revocation, the gate may attempt send; after revoke,
   the Core marks the attempt for cancellation/quarantine/reconciliation.

**DECISION:** The Dispatch Gate must not read a mutable `valid` flag and send
without a committed permit; otherwise a revocation racing between check and send
would have no enforceable local order.

### R2-02 — Fencing is enforced only at the execution boundary

| Boundary | What it can enforce |
|---|---|
| Core Loop | command order, grant version check, permit commit, denial of new permits |
| Dispatch Gate/local worker | reject stale permit/fencing token before send; best-effort cancel before send |
| Named Pipe/process boundary | OS authentication/termination if designed (future) |
| Provider with fencing support | provider checks token and rejects stale request |
| Provider with only idempotency key | deduplicates retries; does not revoke an already accepted request |
| Provider with neither | Core cannot prevent or detect an old-authorized in-flight request; outcome is uncertain |

**DECISION:** A fencing token is meaningful only where the actual execution
boundary or provider validates it. Holding a token in SQLite does not stop a
provider request.

### R2-02 — Provider capability matrix

| Provider support | Guarantee after revocation |
|---|---|
| Fencing token + idempotency | Best case: stale/non-current request rejected/deduped by provider; Core still records race/audit. |
| Idempotency key only | No new Core usage; retries with same key may be deduped; an already accepted request may still execute. |
| Neither | No guarantee for in-flight request; mark OutcomeUnknown; no blind retry; quarantine/manual reconciliation. |
| Unknown | Treat as neither; fail closed on new dispatch; require reconciliation. |

**DECISION:** If third-party fencing is unsupported, the Core must not claim it
can prevent all requests that already obtained an old authorization.

### R2-02 — Revocation race procedure

1. Core Loop atomically commits revocation + grant version increment + audit +
   outbox.
2. New capability checks fail closed (default deny).
3. Any uncommitted dispatch permit proposal is rejected.
4. Committed permits not yet sent: perform best-effort cancellation before send;
   the dispatch gate must refuse stale permit.
5. Committed permit possibly sent: mark attempt `OutcomeUnknown`/quarantine
   path; no success assumed.
6. If provider supports fencing/idempotency, query/reconcile with the same key.
7. If no provider support, do not retry; require external reconciliation or
   human action.
8. Record audit of the exact race outcome; never claim physical stop without
   execution-boundary evidence.

### R2-02 — Safety guarantees (exact wording)

- **Guaranteed:** after revocation commit, new Core authorization checks fail
  closed.
- **Best effort:** stop a not-yet-sent dispatch before the local call.
- **Unknown:** an in-flight/possibly-sent external request is marked
  `OutcomeUnknown`/`ReconciliationRequired`.
- **Not guaranteed:** remote provider did not execute or can be remotely
  cancelled; no exactly-once side effect.
- **Not available in Core:** OS-level process termination/sandbox; future Host
  Integration.

### R2-02 — DispatchGate decision

**DECISION:** A Dispatch Gate is required for the first external execution
implementation. It must be ordered after the Core Loop's committed permit and
before the external call. Without it, the design cannot claim even best-effort
pre-send cancellation.

**OPEN:** Exact API/threading model of the gate, provider SDK behavior, and
fencing header/field names require implementation review. The gate is a logical
boundary; it is not an OS security boundary.

---

## R2.1 revision — Dispatch Gate linearization and exact race cases

> **R2.1 notice:** R2 required a Dispatch Gate but did not state the
> linearization point and all visible cases precisely. This section clarifies
> them. It does not change the R2 guarantee that Core cannot remotely cancel an
> already accepted request.

### Definition

**DECISION:** **Gate acceptance** is the local authorization linearization point
for a dispatch. It means:

- the gate has validated the Core-committed permit against its local serialized
  revocation fence and fencing/lease values;
- the gate is now allowed to attempt the external send;
- it is **not** durable business authorization, not proof of send, and not proof
  of remote execution.

Ordering is through the gate's single local queue. A Core Loop revocation commit
is followed by a revocation fence enqueued in that queue. Core Loop commit order
and gate queue order are the local ordering authority; they do not create a
remote cancellation guarantee.

### Cases

#### A. Revocation commits before Gate accepts the permit

- Gate receives/observes the revocation fence before acceptance.
- Permit is stale (grant version/fencing/lease mismatch).
- **Reject the permit; do not dispatch.**
- No external side effect from this permit; audit the rejection.

#### B. Gate accepts the permit before revocation commits

- Gate acceptance precedes the revocation fence.
- **Dispatch may proceed.**
- Revocation cannot guarantee cancellation of an already accepted or sent
  request.
- If send status is not proven, mark `OutcomeUnknown` and reconcile.
- Do not claim remote cancellation.

#### C. Revocation commits while the external request is being sent

- There is no atomic cross-system transaction.
- External outcome may be success, failure, or unknown.
- **Persist `OutcomeUnknown`/`ReconciliationRequired`** with the attempt,
  operation, grant version, and fencing/lease identity.
- Do not retry blindly; query/reconcile or require human action.
- Do not claim that the Core stopped the remote work.

#### D. Provider supports fencing

- The provider validates a fencing token/version and rejects a stale request.
- This is a **provider-enforced** guarantee; Core must still record the local
  race and receipt.
- Local revocation/fencing in SQLite alone is insufficient; the actual execution
  boundary/provider must validate it.
- Even with provider fencing, do not claim exactly-once external execution unless
  the provider contract proves it.

#### E. Provider lacks fencing

- Provider may execute a request that already obtained an old authorization.
- Exact weaker guarantee:
  - new Core capability uses after revocation fail closed;
  - not-yet-sent local dispatch is rejected best-effort;
  - possibly sent work is `OutcomeUnknown`/reconciliation;
  - no blind retry; no remote cancellation claim;
  - duplicate external effects are possible.
- If the provider supports only an idempotency key, retries/reconciliation may
  dedupe; the key does not revoke an already accepted request.
- If neither fencing nor idempotency exists, manual reconciliation/quarantine is
  required.

### Non-elimination statement

**DECISION:** No design in this document eliminates every check/send/receipt
race. The best available guarantee is local linearization plus provider/OS
support; remote execution remains outside Core's unilateral control.

### Superseded wording

**SUPERSEDED:** Any R2 wording suggesting Gate acceptance itself proves the
external request stopped or that Core can retract an accepted remote request.

---

## R2.2 revision — Core Loop serialized dispatch acceptance

> **R2.2 notice:** R2.1 declared **Gate acceptance** a local authorization
> linearization point. That is insufficient when revocation commits in the Core
> Loop but the Gate has not received an asynchronous revocation notification.
> R2.2 **supersedes** the R2.1 local-linearization statement. The permit
> acceptance linearization point is now a durable Core Loop transaction. All
> earlier text is retained as history.

### The unresolved race

Assume:

1. Core Loop commits revocation with `grant_version = N+1`.
2. Gate has not received a revocation notification.
3. Gate receives an old `DispatchPermit` with `grant_version = N`.
4. Gate attempts local acceptance.

**FACT:** Asynchronous notification, a cached local fence, a database commit on
another process, or a mutex alone cannot prove that the Gate sees N+1 before it
accepts N. The R2.1 local Gate acceptance cannot close this gap.

### Revised design

**DECISION:** Permit acceptance is a **Core Loop serialized command**, not a
Gate-local decision:

1. Core Loop creates a **provisional** `DispatchPermit` with permit id,
   execution attempt, grant id/version, lease generation, fencing token, and
   expiry.
2. Gate submits `RequestDispatchAcceptance(acceptance_id, permit_id,
   permit_nonce, gate_generation)` to the Core Loop.
3. Core Loop, in one transaction, reads the current grant/lease/permit state and
   checks:
   - grant status is active;
   - grant version equals the permit's grant version;
   - permit has not expired/been consumed/revoked;
   - execution attempt/lease/gate generation is current;
   - no revocation order precedes this acceptance in the Core Loop.
4. Core Loop commits a durable `DispatchAcceptance` record (`accepted` or
   `rejected`) plus audit/outbox, then returns it.
5. Only after the durable accepted response may the Gate request
   `BeginDispatchSend` and send.
6. Before the external call, Core Loop commits a durable
   `DispatchSendStarted`/`InProgress` marker.
7. Gate sends only after that marker commits.

### Linearization argument

Define two Core Loop transactions:

```text
R = CommitRevocation(grant, N → N+1)
A = AcceptDispatch(permit with grant_version N)
```

Both are commands serialized by the one Core Loop/single writer, so commits have
a total order.

- **R before A:** A reads the committed revoked state/version N+1. It rejects the
  stale N permit and writes a durable rejection. No durable acceptance exists, so
  the Gate cannot dispatch. This is guaranteed even if notification is delayed.
- **A before R:** A commits a durable acceptance. R later cannot retroactively
  invalidate the accepted permit. Dispatch may proceed; Core cannot retract a
  remote request. The attempt becomes potentially in-flight/unknown on
  revocation; no remote-cancellation claim.

**Happens-before:** R's commit happens-before A's state read if R is earlier in
the Core Loop serialization; A's commit happens-before R's later command if A is
earlier. The Gate's local cache/notification order is irrelevant to authorization
because the Gate has no authority to accept a permit itself.

**No stale permit after revocation:** If R precedes A, A rejects; if A precedes
R, the permit was accepted before revocation and is allowed by linearization.
There is no third outcome in the Core Loop.

### Durable/provisional status

- `DispatchPermit` is **provisional**, not permission to send.
- `DispatchAcceptance(accepted)` is durable authorization to proceed to
  BeginSend under its recorded permit/gate/lease generation.
- `DispatchSendStarted` is a durable marker meaning a send may have begun.
- Acceptance is not proof of remote execution; a receipt is required for
  success.

### Safety guarantee

- **Guaranteed:** no stale permit is accepted after a revocation that precedes
  its acceptance in Core Loop commit order.
- **Guaranteed:** asynchronous revocation notification is not required for this
  ordering; acceptance checks committed state.
- **Not guaranteed:** an accepted-before-revocation request was not sent/executed.
- **Best effort:** pending not-yet-sent dispatches may be cancelled.
- **Unknown:** possibly sent work is `OutcomeUnknown`/`ReconciliationRequired`.

### Superseded

**SUPERSEDED:** R2.1's statement that Gate acceptance is the local authorization
linearization point. Gate local acceptance remains an execution/queue step but is
not the authorization linearization point. R2.2 Core Loop durable acceptance is
the linearization point.

---

## R2.3 revision — provisional acceptance and BeginSend recheck

> **R2.3 notice:** R2.2 treated `DispatchAcceptance(accepted)` as durable
> authorization. R2.3 selects **Option B**: acceptance is provisional authorization
> only. The actual local send authorization is a **BeginSend** Core Loop commit
> that rechecks current capability state. R2.2's "accepted is durable
> authorization" wording is **SUPERSEDED** for the send decision; the R2.2
> serialized-acceptance design remains the preflight.

### R2.3-01 — Option comparison

| Option | Meaning | Problem |
|---|---|---|
| A. Acceptance irrevocable until expiry | Once accepted, send may proceed regardless of later revocation | Contradicts revocation goal: accepted-but-unsent permit could send after revocation; only expiry limits it |
| **B. Acceptance provisional; BeginSend rechecks** | Acceptance records eligibility at that time; BeginSend performs a fresh Core Loop authorization immediately before send | Selected |

**DECISION:** Option B.

### Exact ordering

```text
T1 Core Loop commits provisional DispatchPermit
T2 Gate requests RequestDispatchAcceptance
T3 Core Loop commits DispatchAcceptance(provisional accepted/rejected)
T4 Gate requests BeginDispatchSend
T5 Core Loop transaction rechecks:
       grant status/version, permit identity, expiry,
       lease/gate generation, acceptance identity/attempt
T6 Core Loop commits BeginSend/SendStarted (local send authorization)
T7 Gate sends only after T6 commit
T8 receipt/outcome reconciliation through Core Loop
```

**DECISION:** Acceptance does not authorize an unconditional future send.
BeginSend is a Core Loop command; the Gate must never send directly from a
cached acceptance.

### Commit-order rules

- Revocation committed **before BeginSend**: BeginSend sees revoked
  status/version; rejects; no send.
- Revocation committed **after BeginSend**: BeginSend is the local send
  authorization boundary; send may proceed; external cancellation is not
  guaranteed; outcome may be unknown.
- Acceptance before revocation does **not** guarantee BeginSend after
  revocation; BeginSend rechecks and rejects.
- If BeginSend is rejected, no external send. If BeginSend commits, Core records
  the local uncertainty boundary even if the Gate later crashes.

### Durable meanings

| Record | Meaning |
|---|---|
| `DispatchPermit` | provisional; not send authority |
| `DispatchAcceptance(accepted)` | historical preflight eligibility at its commit time; **not current execution authority** |
| `BeginSend`/`SendStarted` commit | current/local send authorization boundary and uncertainty marker |
| `ExternalOperationReceipt` | evidence; absent after BeginSend means unknown |

### Security guarantee

- **Guaranteed:** revocation committed before BeginSend prevents that send.
- **Guaranteed:** a Gate cannot use a cached/stale acceptance to bypass BeginSend
  recheck.
- **Not guaranteed:** revocation after BeginSend can cancel an external request.
- **Not guaranteed:** acceptance history proves current validity.
- **No exactly-once external execution claim.**

### Superseded

**SUPERSEDED:** R2.2 wording that `DispatchAcceptance(accepted)` is durable
authorization to send without BeginSend recheck. Acceptance is provisional; the
BeginSend commit is the local send authorization boundary.

---

## R2.4 revision — Gate generation authority and fencing

> **R2.4 notice:** R2.3 defined BeginSend generation checks but did not define
> generation registration/activation/fencing. This section closes that gap.
> R2.3 provisional acceptance + BeginSend remains; R2.4 gives the generation
> authority a durable source and lifecycle.

### R2.4-01 — Authority model

**DECISION:** Core persists exactly one authoritative current Gate generation in
`system_meta`:

```text
gate_generation_counter    monotonic u64
active_gate_generation     nullable generation id
core_epoch                 increment on Core startup
```

Only the Core Loop may activate/fence a generation. Gate local caches,
notifications, and process-local counters are never authority.

### Lifecycle

```mermaid
stateDiagram-v2
    [*] --> Registered: RegisterGateInstance
    Registered --> Active: ActivateGateGeneration
    Active --> Fenced: ActivateGateGeneration(new) or RevokeGateGeneration
    Active --> Interrupted: Core restart
    Fenced --> [*]
    Interrupted --> [*]
    Registered --> Rejected: activation rejected
```

| State | Meaning |
|---|---|
| `registered` | Gate instance registered; no send authority |
| `active` | current authoritative generation |
| `fenced` | superseded/revoked; no new BeginSend |
| `interrupted` | invalidated by Core restart |
| `rejected` | activation failed |

### Commands

**DECISION:** Proposed internal commands:

1. `RegisterGateInstance(gate_instance_id, process_identity, connection_identity)`
   — durable registration; no authority.
2. `ActivateGateGeneration(gate_instance_id, expected_current_generation,
   activation_nonce)` — Core Loop transaction:
   - verify registered instance and expected current generation;
   - reject if another generation is active and still valid (unless an authorized
     `RevokeGateGeneration`/lease-expiry recovery path is used);
   - increment generation counter;
   - mark old active generation `fenced` (reason/revision);
   - insert new `active` generation;
   - update `system_meta.active_gate_generation`, append audit/outbox; commit.
3. `RevokeGateGeneration(generation, reason)` — mark fenced/revoked; existing
   SendStarted records remain; no new BeginSend.
4. `BeginDispatchSend` — checks generation/permit/acceptance/lease; commits
   SendAuthorization/SendStarted.
5. `QueryGateState` — read-only recovery query; no authority.

**DECISION:** Activation is durable and linearized by Core Loop commit. Two
simultaneous activations cannot both become active; Core serializes them and
rejects the loser.

### Multiple Gates

- Only one active generation at a time.
- A second activation while a live generation has a valid lease is rejected.
- After lease expiry, crash, or explicit authorized revoke, a new generation may
  activate.
- New Gate must register/activate; it cannot reuse old generation.
- Old Gate may remain alive; it is fenced for new BeginSend but its already
  committed SendStarted is not erased.

### Core restart

**DECISION:** On Core startup, increment `core_epoch` and mark the prior active
generation `interrupted`; `active_gate_generation` starts empty until a new Gate
activates. Existing `SendStarted`/receipt records remain:

- old generation cannot obtain new send authorization;
- old send-started is still potentially in-flight/unknown;
- new Gate must reconcile, not resend.

### Old/new concurrent cases

**A. Old Gate BeginSend commits before new generation activation:**
- Old BeginSend is valid for its old generation and commits SendStarted.
- Activation later fences old generation, but does not retroactively invalidate
  the committed send authorization.
- Old Gate may send; new Gate must not send the same attempt; receipt/unknown is
  reconciled. No exactly-once.

**B. New generation activation commits before old Gate BeginSend:**
- Old BeginSend transaction sees active generation mismatch; rejects.
- Old permit/acceptance becomes historical; no send.
- New Gate uses a new permit/acceptance for a new attempt if safe.

**C. BeginSend and activation concurrent:** Core Loop commit order decides;
there is no third state. Local Gate cache cannot change the transaction result.

### Fencing rules

- BeginSend must match `permit.gate_generation == active_gate_generation` and a
  valid gate instance/generation.
- After a new generation activates, old generation cannot obtain new BeginSend.
- A committed SendStarted from the old generation remains a potential external
  side effect; it must not be treated as not happened.
- Receipts from old generation are accepted as auditable evidence under the old
  send record; they do not authorize new sends.
- No exactly-once external execution claim.

---

## R2.5 revision — Gate identity binding and generation authentication

> **R2.5 notice:** R2.4 defined Gate generation authority but treated
> `gate_instance_id`/connection identity as inputs without fully defining how
> OS identity is verified. R2.5 closes that boundary. The generation remains the
> authority; OS identity authentication is a separate prerequisite.

### R2.5-01 — Identity layers

| Layer | Meaning | Who establishes | Durable? |
|---|---|---|---|
| OS user identity | Windows user SID | Windows OS | OS-verified at connect |
| Process identity | PID + process creation time + image path + token SID | Windows OS APIs | connection context, audited |
| Core connection identity | random connection_id/nonce + authenticated process context | Core | per-connection; not authority after disconnect |
| Gate instance identity | Core-issued `gate_instance_id` bound to verified process/connection | Core registration | durable registration record |
| Gate generation | monotonic generation under an instance | Core Loop activation | durable |
| Core epoch | increments on Core startup | Core | durable |

**DECISION:** `gate_instance_id` and connection IDs are **not authentication
credentials**. They are handles/audit identities. Core must verify the OS
process/user context on every registration/activation/BeginSend boundary.

### Registration and binding flow

```mermaid
sequenceDiagram
    participant G as Gate process
    participant P as Named Pipe
    participant C as Core
    G->>P: connect
    P->>C: connection accepted; OS client PID/token/SID query
    C->>C: verify user SID + process identity policy
    alt verification fails
        C-->>G: close; audit; fail closed
    else verified
        C->>C: create connection_id/nonce + connection context
        G->>C: RegisterGateInstance(declared id optional, proof/nonce)
        C->>C: ignore untrusted declared ID; issue Core gate_instance_id
        C->>C: persist registration bound to process identity/SID/connection
        C-->>G: gate_instance_id + registration token
        G->>C: ActivateGateGeneration(gate_instance_id, registration token, expected current)
        C->>C: validate connection/process/generation and commit active generation
        C-->>G: active generation + core_epoch
    end
```

**DECISION:**

- A client-supplied `gate_instance_id` is a declaration/audit hint only; Core
  generates/binds the authoritative instance identity after OS verification.
- Registration persists the verified process identity and connection binding.
- Activation is only allowed from the verified connection/process context.
- BeginSend must bind `(connection_id, gate_instance_id, gate_generation,
  core_epoch, lease_generation)` and be submitted on the authenticated
  connection.

### Required answers

1. **How does Gate register?** Connect → OS verification → Core-issued instance
   registration → activation.
2. **How does Core verify OS connection identity?** Query Windows client PID,
   process creation time, token SID, image path (exact APIs are implementation
   validation, not implemented here); require Core user SID and allowed process
   policy.
3. **Is client `gate_instance_id` trusted?** No; declaration only. Core-issued
   binding is authoritative.
4. **How prevent another process reusing a Gate ID?** IDs are not credentials;
   Core rechecks OS process identity/connection nonce. A different process with
   the same SID/ID fails binding.
5. **Same SID multiple processes?** Distinguish PID + creation time + image path
   + connection identity; process ID alone is insufficient.
6. **Gate restart?** New process/connection → new registration and generation;
   old instance/generation fenced; no ID reuse.
7. **Core restart?** Increment `core_epoch`; invalidate old connections/generations;
   Gate must reconnect, register, activate. Existing SendStarted remains evidence.
8. **Disconnect/reconnect/replacement?** Old connection context is invalid.
   Reconnect requires new registration/activation; old generation cannot
   BeginSend; old send-started remains unknown/reconciliation.
9. **Identity verification failure?** Close connection, persist audit, reject
   registration/activation/BeginSend; fail closed; no fallback to declared ID or
   local cache.

### Invariants

- `gate_instance_id` alone is never authentication.
- Generation does not replace OS identity authentication.
- Unverified process cannot activate generation.
- BeginSend is bound to verified connection + instance + generation + Core epoch.
- Old connection/generation cannot regain authority by reusing IDs.
- Same-user malware remains a threat; the Gate connection is not a sandbox.

**FACT:** No Windows identity/API implementation exists in this phase; exact APIs
and tests are OPEN.
