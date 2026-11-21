# Architecture Decision Records

Status: all records are **PROPOSED** for B2 Phase 0 review. None is implemented.

The B1 foundation is already closed and is treated as accepted baseline. These
ADRs govern the B2 runtime design.

---

## ADR-001 — Single Core process, modular monolith

**Status:** Proposed  
**Context:** B1 is one headless Rust binary; the product has no current need for
distributed scheduling or one process per Agent/App.  
**Decision:** Keep one System Core process and a modular monolith inside
`aether-core` for B2. Isolation of untrusted Agents/Apps is deferred to Windows
OS mechanisms/Host Integration.  
**Consequences:** Simpler transactions and event ordering; no independent
subsystem scaling; module boundaries enforced by design/review/checker, not
microservice boundaries. Do not split crates/processes merely for symmetry.

---

## ADR-002 — Task, CommandSession, and RunId

**Status:** Proposed  
**Context:** B1 has `TaskSnapshot` with `task_id` and `run_id`, and
`CommandResponse` returns `run_id`; it has no command-session entity.  
**Decision:** A Task is durable work. A CommandSession is one execution attempt
identified by `RunId`. Task 1→0..N sessions; only one active session per Task in
initial B2. Retry/recovery creates a new session, never reuses a RunId.  
**Consequences:** Clean retry/audit semantics; protocol v1 carries `run_id` but
not `task_id` in command responses, so the Shell correlates via snapshot until
an additive field is approved. No separate "Run" entity is introduced.

---

## ADR-003 — Agent definition and Agent instance are separate

**Status:** Proposed  
**Context:** B1 `AgentSnapshot` is a flat record with `agent_id` and status; it
cannot represent activation generations or crash recovery.  
**Decision:** `AgentId` defines stable metadata/role/declared capabilities.
`AgentInstanceId` identifies one runtime activation generation. Crashes invalidate
the instance, not the definition. Default concurrency per instance is one active
Task.  
**Consequences:** Registry is not a static map; crash recovery creates a new
generation; internal `AgentInstanceId` is not exposed in protocol v1.

---

## ADR-004 — SQLite with transactional event journal/outbox

**Status:** Proposed  
**Context:** Need atomic durable task/command/capability/audit state, crash
recovery, and future external events without overengineering full event sourcing.  
**Decision:** Use SQLite as the authoritative relational store plus an append-only
events table and outbox in the same transaction. State is authoritative; event
log is audit/outbox, not the sole source of truth.  
**Consequences:** Strong local transactions and query model; SQLite schema
migrations and file lifecycle are required; not a distributed database; full
event replay/rebuild is not promised in B2. Exact SQLite crate/packaging is OPEN.

---

## ADR-005 — Single-writer state and revision

**Status:** Proposed  
**Context:** Multiple modules sharing mutable maps would create split-brain state
and stale writes.  
**Decision:** One Core loop is the only authoritative state writer. Mutations go
through bounded commands and a transaction; global/aggregate revisions increment
on commit. Non-writer modules own derived projections only.  
**Consequences:** Serialization and queue latency are accepted for a local
desktop Core; stale expected revisions are rejected, never last-write-wins.

---

## ADR-006 — Default-deny capability model; OS isolation is separate

**Status:** Proposed  
**Context:** B1 only has capability request/decision wire values; no grants or
policy engine. The product must not imply that Core permissions equal sandboxing.  
**Decision:** Capability definition, request, grant, and decision are separate.
All operations default-deny unless a matching active grant exists. Revocation is
durable/audited and active operations are cooperatively cancelled. Capability
checks are application authorization, not OS isolation; future Agent/App
isolation uses Windows mechanisms under Host Integration.  
**Consequences:** Extra grant/audit state; no claim of secure containment in B2;
authenticated principal model is OPEN.

---

## ADR-007 — Freeze protocol v1 in Phase 0; design transport envelope separately

**Status:** Proposed  
**Context:** B1 protocol v1 is frozen and passing cross-language tests. B2 runtime
needs event streams, correlation, and potentially task identity fields not in v1.  
**Decision:** Do not change or bump protocol v1 in this design phase. The B2
transport envelope/framing and any additive optional fields require a separate
protocol review/ADR before implementation. Internal runtime IDs/sequences remain
internal until approved. Do not fake missing protocol fields.  
**Consequences:** Initial B2 can use existing DTOs where possible; Shell may need
snapshot correlation/resync; cancellation/control/task-id extensions are OPEN and
must not be silently implemented.

---

## ADR-008 — At-least-once external events, no exactly-once claim

**Status:** Proposed  
**Context:** Durable outbox with retries naturally allows duplicates; exactly-once
end-to-end delivery cannot be proven without consumer transactions/acks.  
**Decision:** Use at-least-once outbox delivery, event-id de-duplication, bounded
consumer queues, and snapshot/resync on gaps/overflow. Never claim exactly-once.  
**Consequences:** Shell must be idempotent for event application; slow/disconnected
consumers resync; Core never blocks state on a slow socket.

---

## ADR-009 — Scheduler assigns execution permits only

**Status:** Proposed  
**Context:** A scheduler that also calls models/processes becomes an untestable
executor and blurs capability/OS boundaries.  
**Decision:** Scheduler decides eligibility/lease and assigns an AgentInstance
slot. Command Session Manager and a future execution owner perform execution and
report results as commands. Scheduler does not spawn processes or call providers.  
**Consequences:** Clean testability and policy separation; execution/agent runtime
must be designed separately; scheduler recovery depends on durable session state.

---

## ADR-010 — Architecture checker exceptions are narrow and reviewed

**Status:** Proposed  
**Context:** Current checker correctly forbids fs/net/process/platform APIs in
Core. B2 persistence and future IPC need controlled access.  
**Decision:** Any future fs/net/windows access must live in a dedicated, named
adapter with an explicit checker exception and tests. Global allowlisting is
forbidden. Dependency closure and AST rules remain mandatory.  
**Consequences:** Checker must evolve before persistence/transport implementation;
build/CI review must verify exception scope; no module may silently gain fs/net.

---

## ADR-011 — Static App manifest and App instance are distinct

**Status:** Proposed  
**Context:** B1 `AppManifest` is static metadata; there is no runtime App state.
Overloading it would mix install metadata with running/stopped state.  
**Decision:** Keep `AppManifest` as immutable installed definition. Add
`AppInstance`/`AppInstanceId` only when a real Host Integration launch exists.
Core may own desired App state; OS handles are not Core state.  
**Consequences:** Protocol v1 has no AppInstance fields; future app controls need
protocol review; B2 must not imply apps are running.

---

## ADR index and open review points

| ADR | Subject | Blocking B2 implementation? |
|---|---|---|
| ADR-001 | Modular monolith | No |
| ADR-002 | Task/CommandSession | No; protocol task_id exposure OPEN |
| ADR-003 | Agent definition/instance | No; internal only |
| ADR-004 | SQLite + journal/outbox | Yes after review; dependency choice OPEN |
| ADR-005 | Single writer/revision | No |
| ADR-006 | Default-deny capability | No; authenticated principal OPEN |
| ADR-007 | Protocol freeze | Yes before any wire change; no change in Phase 0 |
| ADR-008 | At-least-once events | No |
| ADR-009 | Scheduler permits only | No |
| ADR-010 | Checker exceptions | Yes before fs/IPC implementation |
| ADR-011 | App manifest/instance | No; future |

**FACT:** No ADR in this document is implemented; no code was changed.

---

## R1 revision history and new ADRs

> **R1 notice:** ADR-001 through ADR-011 above are retained verbatim as Phase 0
> history. The following records revise or extend them. Where an older ADR
> conflicts with an R1 ADR, the R1 record takes precedence. This preserves the
> decision trail instead of rewriting history.

### Revision map

| Phase 0 ADR | R1 change | Status |
|---|---|---|
| ADR-002 Task/CommandSession/RunId | Extended by ADR-012 and ADR-017 | **Partially superseded** (Phase 0 text retained) |
| ADR-004 SQLite + journal/outbox | Transaction boundary and replay semantics extended by ADR-013/ADR-015 | Extended |
| ADR-005 Single-writer/revision | Clarified by ADR-013 | **Partially superseded** (commit ownership wording) |
| ADR-006 Default-deny capability | Extended by ADR-014 | Extended |
| ADR-007 Protocol freeze | Refined by ADR-016 | **Partially superseded** (four-layer boundary) |
| ADR-008 At-least-once events | Extended by ADR-015 | Extended |
| ADR-009 Scheduler permits only | Extended by ADR-012 (unknown outcomes) | Extended |
| ADR-010 Checker exceptions | Unchanged; implementation detail still OPEN | Active |

---

## ADR-012 — ExecutionAttempt, ExternalOperation, and uncertain outcomes

**Status:** Proposed R1  
**Context:** A CommandSession alone cannot distinguish "not called", "call may be
running", "succeeded but receipt lost", and "failed response lost". Treating a
missing response as failure or retrying blindly can duplicate an external side
effect.  
**Decision:** Add ExecutionAttempt (actual dispatch unit), ExternalOperation
(intent + idempotency capability), and ExternalOperationReceipt (evidence).
Outcomes are `NotStarted`, `InProgress`, `Succeeded`, `Failed`, `OutcomeUnknown`,
`ReconciliationRequired`. A dispatch marker is committed before any external
call; a missing receipt after dispatch is unknown, never success/failure.
OutcomeUnknown/ReconciliationRequired are not scheduler-eligible and are never
auto-retried without reconciliation.  
**Consequences:** More durable state and recovery paths; no exactly-once claim;
conservative behavior for providers without idempotency keys; scheduler must
explicitly respect reconciliation states.  
**Supersedes:** The simplified single-attempt model in ADR-002's Phase 0 text;
ADR-002 remains historical.

---

## ADR-013 — Core Loop is the sole persistence committer

**Status:** Proposed R1  
**Context:** Phase 0 said both "single writer" and that Application/Persistence
write, leaving a bypass path for Scheduler/Registry/Broker.  
**Decision:** Only the Core Loop calls the Persistence transaction adapter and
commits business state, journal, outbox, and idempotency records. Application
Service prepares pure transition plans. Scheduler/Registry/Session
Manager/Capability Broker submit internal commands. Event Bus may update only
outbox delivery metadata. All commands use the 11-step transaction in
`system-core-runtime-architecture.md` R1.  
**Consequences:** A clear no-bypass boundary; queue serialization; persistence has
no domain policy; read-only snapshots use a read transaction; a lost response is
recovered by idempotency/snapshot.  
**Supersedes:** Phase 0 ambiguity in ADR-005 and any implied
`Application → Store` write.

---

## ADR-014 — Capability revocation uses versions/fencing and quarantine

**Status:** Proposed R1  
**Context:** Cooperative cancellation alone cannot prove an external operation
stopped, and an old grant context can race with revocation.  
**Decision:** Capability lifecycle is Requested/Granted/Active/Revoked/Expired/
Denied. Grants have a version/fencing token. Revocation is an atomic Core Loop
transaction (grant + audit + outbox), denies new uses, requests cancellation,
verifies stop, quarantines unconfirmed instances, reconciles external effects,
and audits. Every use checks grant/version/status; stale versions fail closed.
Late results after revocation are not accepted as normal success. Core checks are
not OS isolation.  
**Consequences:** Revocation can leave work in Quarantined/ReconciliationRequired;
physical termination remains a future Host Integration concern; more audit state.

---

## ADR-015 — Journal sequence, replay, snapshot, compaction

**Status:** Proposed R1  
**Context:** Phase 0 did not fully define sequence allocation, replay floor,
snapshot identity, or compaction safety.  
**Decision:** Global sequence is a contiguous transactionally allocated journal
order; aggregate sequence is per-aggregate. Rollback does not consume committed
sequences; no committed gaps; compaction moves an explicit floor and never
renumbers. Snapshot carries snapshot_id/global_sequence/state_revision/created_at/
schema_version and represents one committed transaction boundary. Replay after a
last-seen sequence; if below the floor or gapped, send a snapshot instead.
Compaction is crash-safe, retains audit/replay requirements, and never deletes
needed boundaries. At-least-once delivery remains; event_id dedupe; no exactly-once
claim.  
**Consequences:** More retention/compaction state; slow consumers must resync;
protocol v1 needs future snapshot/replay metadata exposure.

---

## ADR-016 — Four-layer protocol boundary

**Status:** Proposed R1  
**Context:** Business payloads, transport correlation, runtime events, and UI
projections were described in one mixed layer.  
**Decision:** Keep four layers: Protocol Payload (business DTO), Transport
Envelope (message/frame/replay metadata), Runtime Event (internal journal/domain
event), Shell Projection (UI model). A field belongs to one layer or is explicitly
projected. Necessary business identity (for example task_id) must not be hidden
only in transport metadata; it needs a protocol payload decision. Transport
metadata includes message correlation/replay watermarks, not business authority.
Protocol v1 remains frozen in this phase.  
**Consequences:** Explicit protocol gaps; additive optional fields or a future
version must be reviewed; no silent protocol change.

---

## ADR-017 — Separate request, command, and external idempotency

**Status:** Proposed R1  
**Context:** One "idempotency key" was overloaded across transport retries, Core
commands, and third-party side effects.  
**Decision:** Request deduplication uses authenticated connection/request id;
command idempotency uses a durable Core record and stored response; external
side-effect idempotency uses ExternalOperationKey plus provider support. Only the
first two are Core guarantees. Provider exactly-once is never claimed; providers
without idempotency keys use reconcile/manual policy rather than blind retry.  
**Consequences:** Additional scoped records; conservative external retries;
duplicate external effects remain possible when the provider cannot deduplicate.

---

## R1 ADR index

| ADR | Subject | Status |
|---|---|---|
| ADR-012 | ExecutionAttempt/external uncertainty | Proposed R1 |
| ADR-013 | Sole Core Loop commit boundary | Proposed R1 |
| ADR-014 | Capability fencing/revocation/quarantine | Proposed R1 |
| ADR-015 | Sequence/replay/snapshot/compaction | Proposed R1 |
| ADR-016 | Four-layer protocol boundary | Proposed R1 |
| ADR-017 | Idempotency scopes | Proposed R1 |

**FACT:** All R1 records are design proposals. No runtime implementation was
added.

---

## R2 decision records and revision map

> **R2 notice:** All Phase 0 and R1 ADR text remains above for history. These
> records close the R2 decisions. An R2 record takes precedence where an older
> record conflicts, but the historical decision is retained.

| Older ADR | R2 relationship |
|---|---|
| ADR-004 SQLite | Extended by ADR-022 (selection/durability) |
| ADR-006 capability | Extended by ADR-019 (dispatch race) |
| ADR-010 checker exceptions | Extended by ADR-023 (minimal allowlist) |
| ADR-014 revocation | Refined by ADR-019 |
| ADR-015 sequence/replay | Refined by ADR-018 |
| ADR-016 protocol layers | Refined by ADR-020 |

### ADR-018 — Unified transactional sequence semantics

**Status:** Proposed R2  
**Context:** R1 sequence text could be read as allowing in-memory counters or
different rollback rules for global and aggregate sequences.  
**Decision:** Both global and aggregate sequences are allocated by explicit
counters updated in the same SQLite transaction as state/events. Rollback rolls
back counters; only committed events participate in continuity; committed global
ranges are contiguous, aggregate ranges are contiguous per aggregate; compaction
uses an explicit floor. Multi-aggregate transactions use deterministic event
ordinal order for one contiguous global range. No non-transactional counter or
SQLite rowid is a business sequence.  
**Consequences:** No permanent committed holes from rollback; no sequence reuse
after commit; compaction/replay discontinuity uses snapshot floor; implementation
needs crash tests.  
**Supersedes:** Any R1 wording implying non-transactional allocation; the
R1 historical text is retained in this file.

### ADR-019 — Dispatch Gate and revocation race boundary

**Status:** Proposed R2  
**Context:** Capability revocation can race with an external request; a Core
transaction alone cannot retract a request already sent.  
**Decision:** Add a local Dispatch Gate that accepts only a Core-loop-committed
Dispatch Permit with grant version/fencing token/lease generation. Revocation is
a Core Loop command; if it commits before the permit, no dispatch; if after, the
gate makes a last pre-send check and the attempt becomes unknown/quarantined/
reconciliation. Provider-side fencing/idempotency is required for stronger
guarantees; Core does not claim remote cancellation.  
**Consequences:** Exact safety guarantee is "new uses denied, best-effort
pre-send cancellation, unknown outcomes reconciled." Dispatch Gate is a logical
execution boundary, not an OS sandbox.

### ADR-020 — Protocol v1/v2 hybrid compatibility policy

**Status:** Proposed R2  
**Context:** Current non-provenance schemas/validators are open and Rust ignores
unknown DTO fields, but `RuntimeProvenance` is closed; handshake is exact and
there is no negotiation. Optional fields are not automatically semantically
compatible.  
**Decision:** Keep protocol v1 baseline. Use existing `HelloResponse.capabilities`
for feature advertisement. Permit additive optional fields only for open DTOs
when old readers ignore them and new readers tolerate absence, with schema/
generator/parser/fixture updates and bidirectional compatibility tests. Use a new
protocol version for required/breaking/closed semantic changes. No schema change
in this phase.  
**Consequences:** No silent v1 mutation; feature-gated new behavior; old/new
hybrid compatibility is tested, not assumed; missing feature => fail closed for
required behavior.

### ADR-021 — Named Pipe security design

**Status:** Proposed R2  
**Context:** Local transport is needed eventually, but Named Pipe access is not a
sandbox and same-user attackers are in scope.  
**Decision:** Use a user-specific pipe name and restrictive DACL (current-user
SID), reject remote clients, verify OS client context, bind requests to an
authenticated Core connection session, never trust free-text `principal`, enforce
size/timeout/connection quotas, and bind request idempotency to the authenticated
connection. Separate Windows user/process identity from Aether Shell/Agent/App
and runtime capability identities.  
**Consequences:** Named Pipe is only a transport; same-user malware may still
access allowed endpoints, so future OS isolation remains necessary. Exact
SDDL/API and actual Windows tests are OPEN.

### ADR-022 — SQLite implementation selection

**Status:** Proposed R2  
**Context:** Need a relational, transactional store matching a synchronous
single-writer loop; no dependency has been added or built.  
**Decision:** Use `rusqlite` with bundled SQLite (`libsqlite3-sys` bundled), not
`sqlx`/system SQLite for the first implementation. Use WAL, FULL synchronous
for committed command durability initially, migrations via user_version,
backup/integrity checks, and restricted file ACL.  
**Consequences:** C build toolchain/binary size and actual MSVC build are OPEN;
no claim of tested Windows build in this design. `sqlx` is rejected for
unnecessary async complexity around a serialized loop; system SQLite is rejected
for version drift.

### ADR-023 — Minimal Architecture Checker allowlist

**Status:** Proposed R2  
**Context:** Future persistence/transport need fs/windows APIs while current
checker correctly forbids them globally.  
**Decision:** Permit only exact future paths: persistence module for SQLite/fs;
future transport/windows module for Named Pipe/Windows APIs; future Host
Integration for process/windows; existing exporter/core-bin exceptions remain.
Never allow the whole Core crate. Enforce AST path checks, module-path gating,
dependency review, and negative tests; no global flag.  
**Consequences:** Checker implementation and tests are required before adding
SQLite/Named Pipe code; exact allowlist syntax is OPEN.

**FACT:** ADR-018…023 are design decisions only; none is implemented.

---

## R2.1 decision clarifications

> These ADRs clarify R2 boundaries; they do not change R2's core decisions.

### ADR-024 — Replay floor boundary

**Status:** Proposed R2.1  
**Decision:** `journal_floor_sequence` is the lowest retained event; empty/full
compaction sets it to `last + 1`. A client with `last_seen == floor - 1` may
replay from floor; `last_seen < floor - 1` requires a snapshot; interior
gap/corruption requires a snapshot; compaction advances the boundary but never
renumbers or creates an interior gap. R2 transactional sequence allocation is
unchanged.  
**Supersedes:** R2 wording requiring `last_seen >= floor`; boundary correction
only.

### ADR-025 — Dispatch Gate local linearization

**Status:** Proposed R2.1  
**Decision:** Gate acceptance is the local serialized authorization
linearization point after a Core-committed permit and before external send. It is
not durable business state and not proof of remote execution. Revocation fence
before acceptance → reject/no dispatch; acceptance before revocation → dispatch
may proceed and revocation cannot retract an accepted/sent request; race during
send → OutcomeUnknown/reconciliation; provider fencing may enforce remote
rejection, but local token persistence is insufficient; provider lacking fencing
has weaker guarantees and no blind retry. No design eliminates every check/send
race.  
**Supersedes:** R2 wording that could imply Gate acceptance proves remote stop.

### ADR-026 — Checker exceptions require file/API authorization

**Status:** Proposed R2.1  
**Decision:** Candidate directory ≠ authorization. Every future fs/process/net/
Windows exception requires an exact authorized source file, allowed API category,
reviewed dependency, and positive/negative tests. No wildcard/directory/crate-
wide/global exception. Existing exporter/core-bin exceptions remain file-scoped.
Checker implementation and syntax remain OPEN.  
**Supersedes:** Any R2 interpretation that persistence/transport directory
membership automatically authorizes API access.

---

## R2.2 decision records

> **R2.2 notice:** ADR-025's local Gate linearization is partially superseded by
> ADR-027. Historical text remains.

### ADR-027 — Core Loop serialized dispatch acceptance

**Status:** Proposed R2.2  
**Context:** R2.1's local Gate acceptance could accept a stale N permit after a
revocation N+1 committed in Core Loop but before asynchronous notification
reached the Gate. A local mutex/cache cannot prove cross-process durable order.  
**Decision:** Permit acceptance is a Core Loop command/transaction. The Gate
submits `RequestDispatchAcceptance`; Core checks current grant/status/version,
permit, lease, and gate generation; commits a durable accepted/rejected record;
only a durable accepted result may proceed to `BeginDispatchSend`. Revocation and
acceptance have a total commit order in the single-writer loop:
R-before-A rejects stale permit; A-before-R may dispatch and cannot be
retroactively cancelled. Gate local acceptance is not the authorization
linearization point.  
**Consequences:** Extra local round trip; durable acceptance records; no
authorization from async notification/local cache; accepted-before-revocation
requests may still execute remotely; no exactly-once claim.  
**Supersedes:** R2.1 ADR-025's "Gate acceptance is the local authorization
linearization point" portion. ADR-025's remote-cancellation caution remains.

### ADR-028 — Durable dispatch acceptance/send recovery

**Status:** Proposed R2.2  
**Context:** Need to distinguish never-sent from possibly-sent and recover from
acceptance/send crashes without duplicate dispatch.  
**Decision:** Durable `dispatch_permits` (provisional), `dispatch_acceptances`,
and `dispatch_sends` records. Acceptance has identity `acceptance_id` and
idempotent duplicate handling; `BeginDispatchSend` commits a send-started marker
before external send. No acceptance → no send; accepted but no send-started →
safe resume; send-started without receipt → OutcomeUnknown/ReconciliationRequired
and no blind retry. Acceptance/send is bound to attempt/lease/gate generation,
not a free-text principal.  
**Consequences:** More state and crash tests; no exactly-once; provider
idempotency/fencing still required for stronger external guarantees.

**FACT:** ADR-027/028 are design-only; no Dispatch Gate or persistence code
exists.

---

## R2.3 decision records

> **R2.3 notice:** ADR-027/028 remain, but their acceptance-as-send-authority
> wording is partially superseded by ADR-029/030/031. Historical text retained.

### ADR-029 — Provisional acceptance and BeginSend recheck

**Status:** Proposed R2.3  
**Context:** R2.2 acceptance could remain valid until expiry and authorize a
send after later revocation. The desired policy is to recheck at the last local
send boundary.  
**Decision:** Option B. `DispatchAcceptance(provisional_accepted)` records only
preflight eligibility at its commit time. The Gate must request
`BeginDispatchSend`; Core Loop rechecks current grant status/version, permit
identity/expiry, acceptance, attempt, lease and gate generation; only a committed
BeginSend/SendStarted authorizes that Gate to send. Revocation before BeginSend
rejects; BeginSend before revocation establishes local send authorization but
does not guarantee remote cancellation.  
**Consequences:** Extra round trip; acceptance is historical, not current
authority; accepted-but-unsent can be blocked by later revocation via BeginSend
recheck; no exactly-once claim.  
**Supersedes:** R2.2 wording that accepted acceptance itself is durable send
authorization. ADR-027's serialized acceptance preflight remains.

### ADR-030 — Gate generation and recovery

**Status:** Proposed R2.3  
**Context:** A Core acceptance response can be lost, the Gate can crash, and a
new Gate can start; old acceptance must not become reusable execution authority.  
**Decision:** Gate instance/generation is explicit; acceptance and BeginSend are
bound to gate generation/lease. A new generation must query durable state, treat
old acceptance as history, reject old permits/authority, obtain a new
permit/acceptance when no BeginSend exists, and reconcile if BeginSend exists.
Historical acceptance is not current execution authority.  
**Consequences:** More state/recovery complexity; no stale authority reuse;
duplicate acceptance idempotent but not new-generational authority.

### ADR-031 — SendStarted is an uncertainty boundary, not execution proof

**Status:** Proposed R2.3  
**Context:** A durable marker before external dispatch cannot prove bytes,
receipt, or execution, but must prevent silent success/duplicate retry.  
**Decision:** `BeginSend` commits `SendStarted` before external dispatch. It means
external execution may have occurred; it does not prove bytes/provider receipt/
execution. Missing receipt after it is OutcomeUnknown/ReconciliationRequired; no
blind retry unless provider idempotency/reconciliation makes it safe. Crash
before BeginSend is not send authority; crash after BeginSend is uncertain.  
**Consequences:** Conservative availability; some sends may be unknown even if
bytes were not sent; no exactly-once claim; late receipts are audited.

**FACT:** ADR-029…031 are design-only; no runtime implementation.

### R2.3 revision map for earlier dispatch ADRs

- **ADR-028 refinement:** "accepted but no send-started → safe resume" applies
  only to the same live Gate generation after Core revalidation. A new Gate
  generation must obtain a new permit/acceptance; old acceptance is historical.
- **ADR-027 preserved:** serialized Core Loop acceptance remains the preflight;
  R2.3 adds the BeginSend recheck before send.
- **ADR-025/026 unchanged** in their remaining scope.

---

## R2.4 decision records

> **R2.4 notice:** ADR-001…031 remain. New records close gate generation,
> receipt taxonomy, and reconciliation.

### ADR-032 — Gate generation authority and fencing

**Status:** Proposed R2.4  
**Context:** R2.3 required BeginSend generation checks but did not define
registration, activation, persistence, multiple Gates, Core restart, or old/new
concurrency.  
**Decision:** Core persists one authoritative active gate generation and a
monotonic counter/core epoch. `RegisterGateInstance`, `ActivateGateGeneration`,
`RevokeGateGeneration`, and `BeginDispatchSend` are Core Loop commands.
Activation is a durable transaction that fences the previous generation.
Multiple activations serialize; only one active. Core restart marks the old active
generation interrupted; SendStarted persists. BeginSend requires
permit.gate_generation == active generation and valid gate instance/lease. Old
BeginSend before activation remains valid; new activation before old BeginSend
rejects it; committed SendStarted is never treated as not happened.  
**Consequences:** Gate authority is durable and fenced; extra commands/state;
old receipts remain evidence; no exactly-once.

### ADR-033 — Receipt outcome taxonomy and trust

**Status:** Proposed R2.4  
**Context:** Generic provider errors/timeouts/disconnects were at risk of being
treated as no-side-effect failures; late/duplicate/contradictory receipts needed
classification.  
**Decision:** Receipt classes: ConfirmedSucceeded, ConfirmedNotExecuted,
ConfirmedFailedWithNoSideEffect, PartiallyExecuted, OutcomeUnknown,
ContradictoryEvidence. Only authenticated/trusted provider evidence or reviewed
trusted source may confirm outcomes. Generic errors/timeouts/disconnects are
OutcomeUnknown. Receipts are immutable/idempotent; contradictory receipts are
preserved and trigger reconciliation, not overwrite. Partial effects cannot use
ordinary retry. Automatic retry only with trusted no-side-effect evidence or an
explicit provider idempotency/reconciliation guarantee, a new Core authorization,
and no cancellation/revocation conflict; no exactly-once claim.  
**Consequences:** More audit/reconciliation state; conservative retries; no
silent failure/success.

### ADR-034 — Formal reconciliation state machine

**Status:** Proposed R2.4  
**Context:** Late/contradictory receipts and no-receipt outcomes need a formal,
auditable transition rather than implicit retries.  
**Decision:** Reconciliation states: not required / required / in progress /
resolved succeeded / resolved not executed / resolved failed without side effect
/ resolved partially executed / unresolved outcome unknown / quarantined.
Reconciliation queries only, never duplicates an external operation; preserves
late receipts; records actor, rationale, time, evidence, and links to
ExternalOperation/ExecutionAttempt; may resolve or remain unknown; late/old
generation receipts are evidence, not send authority. OutcomeUnknown blocks
scheduler auto-retry. No state marked success solely from BeginSend.  
**Consequences:** Explicit audit/recovery workflow; possible long-lived unknown/
quarantine; no exactly-once.

**FACT:** ADR-032…034 are design-only; no runtime implementation.

---

## R2.5 decision records

> **R2.5 notice:** ADR-001…034 remain. New records close Gate identity binding,
> task/external outcome separation, and Provider idempotency contracts.

### ADR-035 — Gate OS identity binding

**Status:** Proposed R2.5  
**Context:** R2.4 gate registration/generation used identities but did not fully
define trusted OS authentication or prevent declaration/ID impersonation.  
**Decision:** Verify Windows user SID/process identity/connection context before
registration; treat client `gate_instance_id` as declaration only and issue a
Core-bound instance identity; bind activation/BeginSend to verified connection +
gate instance/generation + Core epoch; registration/activation fail closed;
disconnect/Core restart invalidates old connection authority; new Gate must
re-register/reactivate. IDs are not credentials.  
**Consequences:** OS API verification/testing required; same-user malware remains
outside pipe authentication; no runtime implemented.

### ADR-036 — Task lifecycle vs ExternalOperation outcome

**Status:** Proposed R2.5  
**Context:** Cancellation could be mistaken for proof that no external side effect
occurred; external success could be mistaken for Task completion.  
**Decision:** Keep Task/CommandSession/ExecutionAttempt/ExternalOperation/
Reconciliation as independent dimensions. Cancel before BeginSend prevents send;
cancel after BeginSend does not erase possible external effect. External success
does not auto-complete a cancelled Task. Late receipts are audit evidence and
never silently revive/cancel Tasks; reconciliation preserves user cancellation and
external outcome separately. No exactly-once.  
**Consequences:** Business policy must explicitly handle cancelled tasks with
external effects; separate audit/state records; no silent overwrite.

### ADR-037 — Provider idempotency capability contract

**Status:** Proposed R2.5  
**Context:** Provider idempotency was described as "if supported" without scope,
expiry, payload identity, query semantics, or contract versioning.  
**Decision:** Require a reviewed Provider Capability Contract keyed by provider/
operation type/version with idempotency key scope, retention, canonical payload
fingerprint, duplicate behavior, query capability/consistency, contract version,
last verified. Same key+same payload only; same key+different payload never
reused; after retention no safe retry assumption; provider unavailable → unknown;
contract change invalidates old guarantee; no inheritance across providers;
idempotency key never equals exactly-once.  
**Consequences:** Provider adapters/review/tests required; more persistence/audit;
automatic retry remains conditional and conservative.

**FACT:** ADR-035…037 and all R2.5 content are design-only.

---

## Final authoritative ADR index (ADR-001…037)

**FACT:** Headings are unique and continuous from ADR-001 through ADR-037.
Every record has a status. Historical records are retained; superseded/refined
relationships are explicit.

| ADR | Title | Status / relationship |
|---|---|---|
| 001 | Single Core process, modular monolith | Active |
| 002 | Task, CommandSession, RunId | Active; execution model extended by ADR-012/017/036 |
| 003 | Agent definition/instance | Active |
| 004 | SQLite + journal/outbox | Active; implementation selected by ADR-022 |
| 005 | Single-writer state/revision | Active; clarified by ADR-013 |
| 006 | Default-deny capability / OS isolation | Active; extended by ADR-014/019/027/029/035 |
| 007 | Freeze protocol v1 / transport envelope | Active; refined by ADR-016/020 |
| 008 | At-least-once events / no exactly-once | Active; refined by ADR-015/018/024 |
| 009 | Scheduler permits only | Active; extended by ADR-012/036 |
| 010 | Checker exceptions narrow | Active; extended by ADR-023/026 |
| 011 | App manifest vs App instance | Active; App runtime deferred |
| 012 | ExecutionAttempt / uncertainty | Active |
| 013 | Core Loop sole committer | Active |
| 014 | Capability revocation/fencing/quarantine | Active; refined by R2.2–R2.5 |
| 015 | Sequence/replay/snapshot/compaction | Active; refined by ADR-018/024 |
| 016 | Four-layer protocol boundary | Active; refined by ADR-020 |
| 017 | Idempotency scopes | Active; extended by ADR-033/037 |
| 018 | Unified transactional sequence | Active |
| 019 | Dispatch Gate/revocation race | Partially superseded by ADR-027/029; remote-cancellation caution remains |
| 020 | Protocol v1/v2 hybrid | Active |
| 021 | Named Pipe security | Active (design); implementation OPEN |
| 022 | SQLite selection | Active (design); build OPEN |
| 023 | Minimal checker allowlist | Active; directory wording refined by ADR-026 |
| 024 | Replay floor boundary | Active |
| 025 | Dispatch Gate local linearization | Superseded by ADR-027 |
| 026 | Checker file/API authorization | Active |
| 027 | Core Loop serialized dispatch acceptance | Active; preflight retained by ADR-029 |
| 028 | Durable dispatch acceptance/send recovery | Active; refined by ADR-030 |
| 029 | Provisional acceptance + BeginSend recheck | Active |
| 030 | Gate generation/recovery | Active |
| 031 | SendStarted uncertainty boundary | Active |
| 032 | Gate generation authority/fencing | Active |
| 033 | Receipt outcome taxonomy/trust | Active |
| 034 | Formal reconciliation state machine | Active |
| 035 | Gate OS identity binding | Active |
| 036 | Task lifecycle vs ExternalOperation outcome | Active |
| 037 | Provider idempotency capability contract | Active |

### Integrity result

- Unique/continuous: **PASS**
- Every ADR has status: **PASS**
- Supersession references: **PASS** (ADR-025→027; ADR-019 partially; ADR-028 refined)
- No silent history deletion: **PASS**
- R2.1–R2.5 traceability: **PASS**
- No active decision conflicts after refinement: **PASS**
