# System Core Runtime Architecture

Status: design proposal. No runtime code exists in this phase.

## 1. Purpose and scope

This document proposes the runtime shape of the Aether OS System Core after the
closed B1 foundation. It covers process/thread ownership, the application
service boundary, startup and shutdown, and the relationship between the Core,
the durable store, the scheduler, and the future transport adapter.

**FACT:** B1 is a single headless Rust binary with no IPC, persistence, event
bus, scheduler, or Agent runtime. `Core` exposes only `hello`, `ping`, and
`get_snapshot`; its state is an empty in-memory `CoreState` (`crates/aether-core/src/lib.rs`).
The binary only supports `--version`, `--help`, and `--self-check`
(`crates/aether-core/src/bin/aether-core.rs`).

**FACT:** The workspace contains `aether-domain`, `aether-protocol`, and
`aether-core`; `PROTOCOL_VERSION = 1`; the only wire payloads are the frozen B1
DTOs in `crates/aether-protocol/src/dto.rs`. `docs/protocol.md` explicitly
leaves framing and IPC to B2.

**FACT:** The architecture checker currently forbids filesystem, network, and
process APIs in Rust Core source except the exact schema-exporter `std::fs`
allowance and `std::process::ExitCode` in the Core binary
(`scripts/check-architecture-boundaries.mjs`, `tools/archcheck`). This is a
guard for B1, not a permanent ban on a future persistence or transport module.

## 2. Goals

- One authoritative Core state, owned by one logical writer.
- Durable task/command/capability/audit state with crash recovery.
- A clear difference between command intake, scheduling, execution ownership,
  and event publication.
- A modular monolith that can be implemented incrementally in Rust without
  microservices, multiple processes, or premature crate proliferation.
- Explicit security boundaries: Core-internal checks are authorization, not OS
  isolation.

## 3. Process model

**DECISION:** Keep one System Core process. Keep the runtime as a **modular
monolith** inside `aether-core` for B2. Do not create one process per Agent,
App, Task, or capability subsystem.

Reasoning:

- The product is currently a local desktop demo; distributed scheduling and
  actor-per-agent process isolation would add failure modes without a current
  requirement.
- Agent/App isolation is a future OS mechanism (Windows job objects, AppContainer,
  or equivalent), not something an in-process module can prove.
- A single process keeps crash recovery, transactions, and event ordering
  tractable.

### Component diagram

```mermaid
flowchart LR
    Shell["Desktop Shell\nReact 19 + TypeScript"] -. future IPC .-> Adapter
    subgraph Core["aether-core process"]
        Adapter["Protocol Adapter\nframing, validation, mapping"]
        App["Application Service\ncommand handlers + transaction boundary"]
        Loop["Core Runtime Loop\nsingle state-owning logical writer"]
        Scheduler["Scheduler\nassignment only"]
        Sessions["Command Session Manager"]
        Registry["Agent Registry"]
        Capabilities["Capability Broker"]
        State["Authoritative State\naggregates + revision"]
        Events["Event Bus + Outbox"]
        Store["Persistence Adapter\nSQLite (proposed)"]
    end
    Adapter --> App
    App --> Loop
    App --> Scheduler
    App --> Sessions
    App --> Registry
    App --> Capabilities
    Loop --> State
    State --> Store
    App --> Store
    Events --> Store
    Store --> Events
    Events -. external stream .-> Adapter
    Scheduler --> Registry
    Sessions --> Registry
    Sessions --> Capabilities
```

**FACT:** The diagram is a target design. The current Core has none of the
components beyond the `Core` API.

## 4. Threading and ownership

**DECISION:** Use a bounded command queue into one authoritative Core loop. The
loop is the only component allowed to mutate state. Other components submit
commands or read immutable projections.

Proposed threads/tasks:

| Component | Ownership | Rule |
|---|---|---|
| Transport listener(s) | Future B2 | May block on IPC I/O; never touches state directly. |
| Request handlers | Future B2 | Validate wire input and submit a command; bounded queue. |
| Core loop | Authoritative state writer | Serializes mutations; increments revision; commits a transaction. |
| Persistence adapter | Called by Core loop | No independent state cache; all writes in the command transaction. |
| Scheduler tick | Timer/worker | Submits scheduler commands through the same queue; no direct state mutation. |
| Event dispatcher | Outbox reader | Reads committed outbox rows; may be retried; never invents events. |
| Worker/Agent execution | Future B2 | Receives an execution permit; reports outcomes as commands; no direct DB writes. |

**DECISION:** No `Arc<Mutex<HashMap<...>>>` as a shared authoritative state
store. A read cache is a projection with an explicit revision and may be
discarded. This is how the design prevents multiple modules from maintaining
conflicting state copies.

**OPEN:** The exact Rust concurrency primitive (thread + channels, Tokio
runtime, or another executor) is an implementation choice. The logical rule is
single-writer state, bounded queues, and no direct cross-module mutation.

## 5. Command path

```mermaid
sequenceDiagram
    participant S as Shell
    participant A as Protocol Adapter
    participant H as Application Handler
    participant L as Core Loop
    participant P as Persistence
    participant E as Outbox
    S->>A: request (future IPC)
    A->>A: frame + JSON + runtime validation
    A->>H: typed command
    H->>H: authenticate session, capability check, validate
    H->>L: submit state command
    L->>P: BEGIN; mutate; append events; COMMIT
    P-->>L: committed revision
    L->>E: outbox rows committed in same transaction
    E-->>A: committed event projection
    A-->>S: response and/or event stream
```

**DECISION:** A successful response is emitted only after the state mutation and
its outbox event rows are committed. An in-memory event that has not been
durably committed is never reported as success.

## 6. Startup and shutdown

### Startup order

1. Load configuration and open the durable store with exclusive ownership.
2. Verify the store schema version; refuse unknown newer versions.
3. Recover interrupted state: mark interrupted command sessions, reconcile
   pending outbox rows, rebuild scheduler queues from durable tasks.
4. Initialize capability policies and Agent definitions.
5. Start the Core loop and scheduler only after recovery succeeds.
6. Start transport and accept `hello` only after the Core reports ready.
7. Publish `core_ready`-equivalent internal state; external protocol details are
   an OPEN transport decision.

### Shutdown order

1. Stop accepting new commands.
2. Cancel/drain in-flight sessions according to a bounded shutdown policy.
3. Let the Core loop finish the current transaction.
4. Flush outbox/database and close the store.
5. Stop transport last so clients observe a controlled disconnect.

**DECISION:** A stop is a controlled failure of in-flight work, not a success.
Any uncommitted command is unknown and must be reconciled or retried by the
caller.

## 7. Read path and snapshots

- `getSnapshot` is a read-only projection from authoritative state in one
  database read transaction.
- The Shell may cache a snapshot, but must mark it with the Core instance id,
  revision (if exposed), and receive time. The Shell never writes Core state.
- A snapshot is not a lease and cannot be patched into a newer state without
  server-issued events or a fresh snapshot.
- **OPEN:** Protocol v1 `SnapshotResponse` has no revision field. The runtime
  must track an internal revision; exposing it requires an additive protocol
  decision (see `../protocol.md` compatibility section in the design report).

## 8. Security boundary statement

**DECISION:** Core capability checks are product authorization, not a Windows
security boundary. A malicious Agent or App must not be considered contained
merely because it runs in a Rust module or has a capability record.

**FACT:** Current B1 has no Agent/App process execution at all. Future isolation
requires OS-level mechanisms and is outside this design's security proof.

## 9. Design alternatives rejected

| Alternative | Why rejected for B2 |
|---|---|
| One OS process per Agent/App now | Adds IPC, lifecycle, and crash isolation complexity before a real executor exists; agent isolation must ultimately use OS mechanisms anyway. |
| Microservice split of scheduler/event bus | No independent scaling or deployment need; increases partial-failure surface. |
| Direct Shell mutation of Core state | Violates a single authoritative writer; impossible to audit. |
| In-memory state only | Loses task/session/audit state on Core restart; contradicts recovery goals. |

## 10. Open questions

- **OPEN:** Transport listener and envelope are not designed in this phase; B2
  implementation must first produce an IPC design (Named Pipe or otherwise).
- **OPEN:** Whether the Core loop should be a thread, an async task, or a
  dedicated actor library; only the single-writer rule is frozen.
- **OPEN:** Exact durability mode of SQLite (`FULL` versus `NORMAL`) after
  performance measurements.
- **OPEN:** How much of the event stream is synchronous inside a request versus
  delivered after commit; this design requires durability-before-success.

## See also

- [Runtime Domain Model](runtime-domain-model.md)
- [Core State & Lifecycle](core-state-lifecycle.md)
- [Module Dependencies](module-dependencies.md)
- [ADR index](adr.md)

---

## R1 revision — authority, commit boundary, and protocol layers

> **R1 notice:** The Phase 0 text above is retained for history. The following
> section is the current design. Where the earlier diagrams/text implied that
> the Application Service, Persistence adapter, Scheduler, Event Bus, Registry,
> Session Manager, or Capability Broker could write business state directly,
> those statements are **SUPERSEDED** by this section.

### R1-01 — Single writer and the persistence boundary

**FACT:** Phase 0 text mixed two valid but different statements: "the Core loop
is the only state writer" and "the Application Service/Persistence adapter
performs writes." That was not precise enough for implementation.

**DECISION:** The **Core Loop is the only business-state committer**. The
Application Service prepares/validates commands only. Persistence is a
transaction adapter invoked by the Core Loop. Scheduler, Event Bus, Agent
Registry, Command Session Manager, and Capability Broker emit internal commands
or proposals; they never write business state directly.

```mermaid
flowchart LR
    subgraph Edge["Edge"]
        A["Protocol Adapter\nvalidate only"]
    end
    subgraph Command["Command plane"]
        AS["Application Service\npure preparation + validation"]
        H["Handlers\nno database handle"]
        Q["Bounded command queue"]
        LOOP["Core Loop\nsingle business writer"]
    end
    subgraph Decisions["Non-writer modules"]
        S["Scheduler\nproposal only"]
        R["Agent Registry\nproposal only"]
        CS["Command Session Manager\nproposal only"]
        CB["Capability Broker\nproposal only"]
        EB["Event Bus/Outbox\npublication metadata only"]
    end
    subgraph Persist["Commit adapter"]
        P["Persistence\nBEGIN / write / COMMIT"]
        DB[("SQLite")]
    end
    A --> AS --> H --> Q --> LOOP
    S -. internal command .-> Q
    R -. internal command .-> Q
    CS -. internal command .-> Q
    CB -. internal command .-> Q
    LOOP --> P --> DB
    EB -. read committed outbox / update delivery metadata .-> P
    P --> RO["Read-only snapshot query"]
```

### The complete business transaction

**DECISION:** The following steps are one logical transaction, executed only by
the Core Loop:

1. Dequeue a `BusinessCommand` (including authentication context and
   `request_id`/idempotency key).
2. Validate the authenticated identity and authorization context.
3. Load current aggregate state and validate `expected_revision` (if supplied).
4. Execute the pure domain transition; produce a transition result or error.
5. Allocate aggregate sequence(s) and a contiguous global sequence range under
   the transaction.
6. Write the changed business state.
7. Append the Runtime Event(s) to the journal.
8. Append matching Outbox row(s).
9. Upsert the command Idempotency Record.
10. Atomically `COMMIT`.
11. Return the committed response/event projection.

Failure semantics:

- Any validation/authorization/transition error: rollback; no sequence advance;
  no event/outbox/idempotency record.
- Any persistence/journal/outbox/idempotency write failure: rollback the whole
  transaction; return an explicit non-success. Never return success.
- If `COMMIT` success confirmation is lost, recovery reads the committed state;
  the idempotency record exists. The original client must retry the same
  `request_id`; the loop returns the stored response rather than executing twice.
- Sequence counters are part of the transaction. Rollback does not leave
  committed holes; see `event-bus-semantics.md` R1.

**DECISION:** External side effects are never performed inside the database
transaction. See `agent-registry-command-session.md` R1 and
`persistence-recovery.md` R1.

### Concurrency and reads

- One bounded command queue and one writer transaction at a time. This is the
  logical single-writer guarantee; SQLite `BEGIN IMMEDIATE` is a defense in
  depth, not a second writer path.
- Read-only snapshots use a separate read transaction/WAL snapshot and cannot see
  uncommitted rows.
- Scheduler decisions are proposals: it emits `AssignTask`/`ReleaseTask` commands;
  the loop revalidates revision, lease, capability, and queue policy before
  committing.
- Registry/session/capability changes likewise become internal commands. Their
  module APIs must not accept a database handle.
- The Event Bus may update only outbox delivery metadata; it must not mutate
  business aggregates.

### R1-05 — Four-layer protocol boundary

**DECISION:** Treat four layers separately; a field belongs to exactly one layer
unless explicitly projected.

```mermaid
flowchart LR
    P["Protocol Payload\nbusiness DTOs"] -->|encode/decode| E["Transport Envelope\nmessage/frame/replay metadata"]
    E -->|commit| R["Runtime Event\ninternal domain event + journal"]
    R -->|project| S["Shell Projection\nUI view model"]
    S -. never authority .-> P
```

| Layer | Purpose | Version |
|---|---|---|
| Protocol Payload | Business request/response fields shared by Rust/TS | `PROTOCOL_VERSION` |
| Transport Envelope | Message id, request/response correlation, frame length, transport sequence, error envelope | Transport design; not business schema |
| Runtime Event | Durable internal event, sequence, provenance, causation | `event_version` + DB schema |
| Shell Projection | UI-facing view model, derived and replaceable | UI model/version |

**DECISION:** Do not hide necessary business identity (for example `task_id`) in
the transport envelope merely to keep v1 frozen. Business fields needed by the
Shell belong in a reviewed Protocol Payload extension. Transport metadata such as
message correlation and replay watermarks belong in the envelope.

**OPEN:** Protocol v1 lacks task identity in command/event responses, event
sequence/correlation/causation, cancellation methods, subscription, and snapshot
revision. Any extension is a separate protocol decision; see the R1 report and
`../protocol.md`. The design does not silently change v1.

### SUPERSEDED

- The earlier arrow `Application --> Store` is superseded: only the Core Loop
  invokes the persistence transaction adapter.
- The earlier implication that outbox dispatcher writes business state is
  superseded: it may update outbox delivery metadata only.

---

## R2 revision — protocol compatibility, dispatch gate, and transport security

> **R2 notice:** R1 separated protocol layers and made the Core Loop the sole
> committer. R2 closes the compatibility/transport decisions. This section
> **supersedes** R1 statements that treat optional fields as automatically
> compatible, and any implication that Named Pipe access equals process isolation.

### R2-03 — Protocol v1/v2 decision

#### Facts that constrain the decision

**FACT:** Current generated schemas for non-provenance DTOs are open objects:
`HelloRequest`, `CoreError`, `TaskSnapshot`, etc. do not set
`additionalProperties:false`. `RuntimeProvenance` is explicitly closed and
strict.

**FACT:** The TypeScript validator only rejects unknown object properties when
the schema says `additionalProperties:false`; for open DTOs, it validates known
properties and ignores unknown ones. Parsers explicitly read known fields and
ignore others.

**FACT:** Rust DTOs do not use `deny_unknown_fields` except the internal
provenance wire type; serde therefore ignores unknown DTO fields. Provenance
rejects unknown fields.

**FACT:** Handshake is exact-version; there is no version negotiation/fallback.
Current `HelloResponse.capabilities` is an array of strings and can carry
feature tokens; `HelloRequest` has no feature list. `CoreErrorCode` has
`NotImplemented` but no dedicated unsupported-method code.

#### Options compared

| Option | Compatibility with strict validation | Runtime gaps addressed? | Cost/risk |
|---|---|---|---|
| **A. Add optional fields to protocol v1** | Works for currently open DTOs if both old/new readers ignore unknown fields and the field is absent-safe; **does not work for RuntimeProvenance/closed objects**; old schema validators do not reject unknown open fields. Optional does not guarantee semantic compatibility. | Can carry task_id/snapshot revision etc. only if optional and feature-gated | Schema/generator/TS parser/fixtures must change; old Shell ignores functions it does not know; required semantics must not be inferred. |
| **B. Freeze v1, use compatibility capability negotiation** | Safe baseline; existing `HelloResponse.capabilities` can advertise features; no payload shape change | Cannot carry new business data by itself; methods can be absent; new Shell must fallback | No field-level data; feature negotiation alone is insufficient for task identity/cancel payloads. |
| **C. Keep v1 and add v2** | Clean for required fields/closed objects/new semantics; exact handshake isolates versions | Addresses all gaps | Breaks old Shell/Core; requires dual-version support or forced upgrade; migration/UX cost. |

#### DECISION

**DECISION:** Adopt a **hybrid policy**:

1. Keep `PROTOCOL_VERSION = 1` as the B2 baseline for existing payload semantics.
2. Use the existing `HelloResponse.capabilities` as a **feature negotiation
   channel**, not as protocol-version negotiation. Feature tokens are additive;
   absent tokens mean the feature is unavailable.
3. Allow **A (optional, absent-safe fields)** only when:
   - the affected DTO is open (not `RuntimeProvenance` or a closed object);
   - old readers ignore the field without semantic loss for baseline behavior;
   - new readers tolerate absence and gate behavior on the feature token;
   - generated schema/validator/TS parser/fixtures are updated together and
     compatibility tests cover old/new directions.
4. Use **C (a new protocol version)** for any required field, closed-object
   change, breaking semantics, or a new capability that old readers cannot
   safely ignore. Do not silently mutate v1 into v2.
5. **B alone** is insufficient for business fields; it is used together with A
   for feature gating.

**Recommended initial B2 posture:** Do not add new Protocol v1 fields in Phase 0.
First implement only what existing v1 supports (hello/ping/snapshot/command and
RunEvent projection); expose task identity via snapshot correlation or a later
feature-gated additive decision. Cancellation/control and subscription require a
separate protocol extension review.

#### Required semantics

- **Protocol version:** exact integer handshake; mismatch is rejected with
  `unsupported_protocol_version`, `accepted:false`; no fallback, no synthetic
  success.
- **Schema version:** separate from protocol version; identifies generated
  schema shape and event/DB schema. It does not replace `PROTOCOL_VERSION`.
  Exact field/name/metadata is **OPEN**; do not add a schema keyword without
  generator/validator tests.
- **Feature negotiation:** `HelloResponse.capabilities` includes stable feature
  tokens; old Shell ignores unknown tokens; new Shell enables only advertised
  features. No client-supplied free-text trust.
- **Unsupported method:** explicit error (`not_implemented` for now; a dedicated
  unsupported-method code would require a protocol review); never return a
  fabricated success or empty result.
- **Unsupported field:** open DTO ignores; closed/strict DTO rejects; a new
  semantic field must not be silently ignored by a component that needs it.
- **Old Shell + new Core:** same protocol version may accept; old Shell ignores
  new optional fields/features it does not use. New Core must retain old field
  semantics and not require new features for old operations.
- **New Shell + old Core:** handshake may accept v1 but capabilities lack new
  features; new Shell must disable/fallback and fail closed for required
  features. It must not assume a new optional field exists.
- **Version mismatch:** fail closed; no "best effort" mixed-version command.
- **Migration:** additive field change → schema/parser/fixture updates +
  compatibility tests; breaking change → v2 decision and explicit dual-support
  plan. No protocol schema change is made in this phase.

### R2-04 — Named Pipe transport security (design only)

**FACT:** B1 has no IPC; the binary's `ipc_status` is `not_implemented`. No Windows
API or Named Pipe code exists in Core.

#### Threat model

Assume a local process may:

- run as the same Windows user;
- attempt to connect to the Core pipe;
- spoof a free-text `principal`;
- replay or duplicate requests;
- send oversized/slow messages;
- attempt to read/write Core files if ACLs are wrong.

A malicious same-user process is not fully isolated by a pipe DACL. Core must
not claim the pipe is a sandbox.

#### Pipe creation and permissions

**DECISION (proposal):**

- Pipe name is user-specific, e.g. `\\.\pipe\aether-os.<userSidHash>.core.v1`.
  The name is not a secret.
- Create with a restrictive DACL containing only the running user SID (and
  optionally SYSTEM for administrative recovery); deny remote clients with
  `PIPE_REJECT_REMOTE_CLIENTS`; limit instances/connection count.
- Use `CreateNamedPipeW` with security descriptor; do not use a permissive
  default `Everyone`/`Users` ACL.
- Reject remote/non-local connections; close unauthorized handshakes without
  exposing sensitive diagnostics; audit attempts where safe.
- Restrict pipe/file permissions via Windows ACLs; do not rely on the name being
  unpredictable.

Exact SDDL and ACL construction are implementation-phase work (**OPEN**), and
must be tested on Windows; this design phase adds no code.

#### Client identity

**DECISION:**

- Verify the connecting process/user via OS facilities
  (`GetNamedPipeClientProcessId` + process token SID/image path; exact API is
  implementation detail) and require the Core's Windows user SID.
- Bind each connection to a Core-generated authenticated **connection session**
  (random connection id/nonce), not to a client-supplied `principal`.
- The `principal` in a CapabilityRequest must be resolved from the authenticated
  connection/agent/app registration; raw free text is never trusted.
- Shell identity: OS user + verified Shell process context. Process ID alone is
  not sufficient; image path/signature checks are future hardening.
- Agent/App future identity: separate authenticated registration/OS token; not
  the Shell identity. No Agent/App execution exists in B1.

#### Replay and idempotency binding

**DECISION:** Idempotency records are scoped by **authenticated connection
session + request_id** for request replay, never by a raw client principal.

- A retry on the same authenticated connection can return the stored result.
- A reconnect creates a new connection session; a lost response is recovered by
  snapshot/event baseline, not by assuming the old request never executed.
- If cross-reconnect command replay is desired, a future durable client
  identity/feature decision is required; do not silently accept old request
  ids under a new connection.
- Add a transport-level replay/nonce only if required by the future transport
  design; Named Pipe local connections do not make arbitrary replay safe by
  themselves.

#### Limits and resource exhaustion

**DECISION:** Enforce before dispatch:

- maximum frame length (for example 1 MiB, final value OPEN),
- maximum request/response payload size,
- connection count/quota,
- read/handshake/idle timeout,
- bounded outbound queues; slow Shell → resync/close, not Core write blocking,
- per-connection request rate and in-flight request limit.

#### Security property split

| Property | Windows OS | Core |
|---|---|---|
| Pipe DACL/user SID | creates/enforces ACL | chooses restrictive policy |
| Remote client rejection | pipe flag | requests the flag and audits |
| Process identity | token/PID lookup | verifies expected context |
| Message framing/size/timeouts | no | validates/enforces |
| Capability authorization | no | default deny/grants/audit |
| Request replay/idempotency | no | connection-bound records |
| Process/sandbox isolation | future OS mechanisms | not claimed in Core |
| Agent/App isolation | future OS mechanism | not claimed in B2 |

**DECISION:** Named Pipe is a local transport, not a process sandbox. A pipe
carries messages; it does not prove the peer is benign or contained.

### R2-02 — Dispatch Gate in the architecture

The execution path is:

```text
Core Loop commits Dispatch Permit (grant version + fencing + lease)
        ↓
Dispatch Gate (local, last check)
        ↓
external request / worker
        ↓
provider receipt or unknown
        ↓
Core Loop commits outcome/reconciliation event
```

The gate is not a state writer. It refuses stale permits and records whether a
send was attempted; it cannot retract a request already sent. See
[capability-model.md](capability-model.md) R2.

---

## R2.1 revision — replay and dispatch boundaries

> **R2.1 notice:** This section clarifies two local boundaries without changing
> R2 decisions.

### Replay boundary

The Core uses `event-bus-semantics.md` R2.1:

- `journal_floor_sequence` is the lowest retained event; empty journal has
  `floor = last + 1`.
- A client with `last_seen == floor - 1` is at the valid replay boundary.
- `last_seen < floor - 1` requires a snapshot.
- Interior gaps/corruption require a snapshot; never synthesize or skip events.
- Compaction advances the floor; it does not renumber or create interior gaps.

### Dispatch Gate linearization

**DECISION:** Gate acceptance is a **local authorization linearization point**,
not durable business authorization and not proof of remote execution.

The durable order is:

1. Core Loop commits Dispatch Permit/InProgress marker.
2. Dispatch Gate accepts a permit only through its local serialized queue.
3. Gate acceptance occurs after its final permit/revocation check.
4. External send follows acceptance.

A Core Loop revocation commit is installed as a local revocation fence in the
same gate queue. If the fence is ordered before acceptance, the permit is
rejected and no send occurs. If acceptance is ordered before the revocation
fence, dispatch may proceed; revocation cannot retract a request already
accepted or sent. The design does not eliminate the check/send race.

**DECISION:** Gate acceptance does not prove the provider executed anything; the
outcome is established only by a receipt/reconciliation state.

---

## R2.1 revision — Checker boundary clarification

**DECISION:** Persistence/transport directories are candidate locations, not
authorization. Each file and API category requires explicit review, exact
dependency review, and positive/negative tests. Directory membership alone never
allows filesystem, process, network, or Windows API access.

See [module-dependencies.md](module-dependencies.md) R2.1 for the five-concept
model and required tests.

---

## R2.2 revision — Core Loop serialized dispatch acceptance

> **R2.2 notice:** R2.1's "Gate acceptance is the local authorization
> linearization point" is **SUPERSEDED**. The authorization linearization point
> is now the Core Loop's durable `DispatchAcceptance` commit.

### Revised ordering

```mermaid
sequenceDiagram
    participant L as Core Loop
    participant G as Dispatch Gate
    participant P as External Provider
    L->>L: commit provisional DispatchPermit
    G->>L: RequestDispatchAcceptance(permit, acceptance_id)
    L->>L: transaction: check current grant/version/lease; commit accepted/rejected
    L-->>G: durable acceptance result
    G->>G: only proceed if accepted
    G->>L: BeginDispatchSend(permit, acceptance_id)
    L->>L: commit DispatchSendStarted/InProgress
    L-->>G: send-started durable
    G->>P: external request
    P-->>G: receipt or no receipt
    G->>L: ReportOutcome/reconciliation
```

### Linearization proof

A revocation `R` and acceptance `A` are both Core Loop commands. They are
serialized by the single-writer loop and therefore have a total commit order:

- If `R` commits before `A`, `A` sees revoked status/version N+1 and rejects the
  N permit. No durable acceptance means no authorized send. This is true even if
  the Gate's revocation notification is delayed.
- If `A` commits before `R`, the permit is durably accepted and may proceed to
  send. `R` cannot retroactively invalidate that accepted decision; the result
  may be an in-flight/unknown external operation and is reconciled.

The Gate has no authority to accept a permit locally, so a stale local cache or
notification cannot create an acceptance. This is the necessary happens-before
argument; no asynchronous delivery assumption is required.

### Durability/provisional semantics

- `DispatchPermit` is provisional.
- `DispatchAcceptance(accepted)` is durable Core authorization for the exact
  permit/gate/lease generation.
- `DispatchSendStarted` is durable before external send.
- Acceptance is not proof of remote execution; receipt/reconciliation determines
  outcome.
- No exactly-once external execution is claimed.

### Crash behavior

| Crash point | Recovery |
|---|---|
| Before acceptance commit | No send authorized; retry acceptance if valid |
| After acceptance, before send-started | Gate must revalidate and BeginSend; no send known |
| After send-started, before/during send | Unknown; no blind retry; reconcile |
| Acceptance response lost | Resubmit same acceptance id; no duplicate acceptance; do not send without response |
| Revocation after acceptance | Accepted decision stands; dispatch may proceed; unknown/quarantine/reconcile; no remote cancellation claim |

### Gate implementation boundary

The Gate may be a thread or a separate local component; it must communicate
through Core Loop commands. It must not hold a database write handle or treat a
local `valid` flag as authorization.

**SUPERSEDED:** R2.1 local Gate acceptance as authorization linearization; local
acceptance remains a queue/execution step only.

---

## R2.3 revision — provisional acceptance and BeginSend boundary

> **R2.3 notice:** R2.2's `DispatchAcceptance(accepted)` as durable send
> authorization is **SUPERSEDED** by Option B: acceptance is provisional;
> BeginSend rechecks current capability and is the local send authorization
> boundary.

### Exact commit order

```text
T1 Core Loop commits provisional DispatchPermit
T2 Gate requests RequestDispatchAcceptance
T3 Core Loop commits DispatchAcceptance(provisional accepted/rejected)
T4 Gate requests BeginDispatchSend
T5 Core Loop transaction checks current grant status/version,
   permit identity/expiry, attempt, acceptance, lease/gate generation
T6 Core Loop commits BeginSend/SendStarted
T7 Gate sends only after T6 commit
T8 receipt/outcome through Core Loop
```

Rules:

- Acceptance does not authorize unconditional future send.
- BeginSend is always a Core Loop command; Gate cannot send from cached
  acceptance.
- Revocation before BeginSend → rejection, no send.
- BeginSend before Revocation → local send authorization boundary; external
  cancellation not guaranteed; outcome may be unknown.
- BeginSend commit is the uncertainty boundary; no receipt afterward →
  OutcomeUnknown/ReconciliationRequired.
- No exactly-once external execution.

```mermaid
sequenceDiagram
    participant G as Dispatch Gate
    participant L as Core Loop
    participant P as Provider
    L->>L: T1 provisional permit
    G->>L: T2 RequestDispatchAcceptance
    L->>L: T3 provisional acceptance commit
    L-->>G: provisionally accepted
    G->>L: T4 BeginDispatchSend
    L->>L: T5 recheck current grant/permit/lease
    alt revocation committed before T5
        L-->>G: reject; no send
    else T5 valid
        L->>L: T6 BeginSend/SendStarted commit
        L-->>G: send authorization
        G->>P: external send
        P-->>G: receipt or none
        G->>L: T8 outcome/reconciliation
    end
```

**DECISION:** BeginSend commit is the local send authorization boundary and the
point after which a remote side effect may exist. It is not proof of external
execution.

---

## R2.4 revision — Gate generation activation and fencing

> **R2.4 notice:** R2.3 specified BeginSend checks but not how authoritative
> generations are created/fenced. This section defines the Core Loop activation
> transaction and concurrent old/new Gate cases.

### Authority

**DECISION:** Core persists exactly one authoritative active Gate generation:

```text
gate_generation_counter
active_gate_generation
core_epoch
```

Only Core Loop commands may register/activate/revoke/fence a generation. Gate
local caches are never authority.

### Commands and transaction

```text
RegisterGateInstance(gate_instance_id, process/connection identity)
        ↓
ActivateGateGeneration(gate_instance_id, expected_current, activation_nonce)
        ↓
Core Loop transaction:
  validate registered instance
  validate expected current generation
  reject if another live generation is active
  increment counter
  mark previous generation fenced (reason/revision)
  insert new generation active
  update system_meta.active_gate_generation
  append audit/event/outbox
COMMIT
        ↓
Gate receives durable generation/activation response
```

- Activation is a Core Loop transaction/commit; it is durable.
- Multiple Gate activations are serialized; only one can become active.
- A second activation while a live generation is active is rejected unless the
  old generation is expired/revoked through an authorized command.
- `RevokeGateGeneration` fences the current generation; existing SendStarted
  records remain.
- `BeginSend` checks `permit.gate_generation == active_gate_generation` and the
  gate instance/generation/lease; otherwise rejects.

### Core restart

**DECISION:** On startup, increment `core_epoch`, mark the previous active
generation `interrupted`, leave `active_gate_generation` empty until a new Gate
activates. Existing SendStarted/receipts remain evidence; old generation cannot
new-send; new Gate must reconcile, not resend.

### Concurrency matrix

| Order | Behavior |
|---|---|
| **A. Old BeginSend commits before new activation** | Old send authorization/SendStarted is valid and remains; activation fences only new sends; old Gate may send; new Gate must not send the same attempt; receipt/unknown reconciles. |
| **B. New activation commits before old BeginSend** | Old BeginSend transaction reads active generation mismatch; rejects; no send; new Gate uses new permit/acceptance. |
| Concurrent attempt | Core Loop total order decides; no third state; stale local cache cannot change it. |

**DECISION:** A committed old SendStarted is never treated as "not happened" just
because a new generation activated. It remains a possible external effect.

### Receipts/reconciliation boundary

Receipts and reconciliation are recorded by Core Loop commands and linked to the
original attempt/external operation; old-generation receipts are evidence, not
new send authority. No exactly-once claim.

---

## R2.5 revision — Provider idempotency contract

> **R2.5 notice:** R2.2–R2.4 correctly avoid exactly-once claims but did not
> define when a Provider's idempotency key actually makes retry safe. R2.5 adds
> an explicit, versioned Provider Capability Contract.

### Contract record

**DECISION:** No Provider idempotency guarantee is generic. Each guarantee is
scoped by:

```text
provider_id
operation_type
idempotency_key
key_scope
retention_period
request_payload_fingerprint
duplicate_request_behavior
query_capability
result_consistency
provider_contract_version
last_verified_at
```

| Field | Meaning |
|---|---|
| `provider_id` | exact configured provider |
| `operation_type` | exact operation (not all provider APIs) |
| `idempotency_key` | key used for this external operation |
| `key_scope` | provider/account/operation-type scope |
| `retention_period` | how long duplicate dedupe is guaranteed |
| `request_payload_fingerprint` | canonical payload identity; must match for reuse |
| `duplicate_request_behavior` | same key/same payload; same key/different payload; conflict/error behavior |
| `query_capability` | read-only query support and consistency |
| `result_consistency` | strong/eventual/unknown query result semantics |
| `provider_contract_version` | reviewed contract version |
| `last_verified_at` | verification timestamp |

### Rules

1. **Scope:** guarantee applies only to exact provider + operation type +
   contract version; never inherited by another provider/operation.
2. **Same key + same payload fingerprint:** provider may dedupe; Core may retry
   only if within retention, contract verified, and no partial/contradictory
   evidence.
3. **Same key + different payload:** never reuse as an idempotent retry; reject/
   conflict; do not assume provider handling.
4. **Retention:** after retention, no continued safe retry assumption; treat as
   `OutcomeUnknown` unless independent trusted evidence.
5. **Query:** query is read-only reconciliation; no duplicate side effect.
6. **Result consistency:** eventual/stale query result cannot alone confirm
   final outcome; require repeated/consistent trusted evidence or manual review.
7. **Provider unavailable:** no automatic retry; keep unknown/reconciliation.
8. **Contract change:** new contract version invalidates old idempotency
   assumptions; old keys/operations must be revalidated; no silent inheritance.
9. **No exactly-once:** idempotency key support ≠ exactly-once execution.

### Automatic retry safety (provider portion)

**DECISION:** Automatic retry requires all:

- verified provider contract for provider + operation type + version;
- same idempotency key and same canonical payload fingerprint;
- retry within retention;
- no `PartiallyExecuted`, contradictory, or unknown-send evidence that lacks
  provider resolution;
- Core-issued new permit/acceptance/BeginSend under current Gate generation;
- valid capability/lease; no pending revocation/cancel;
- explicit reconciliation decision if prior state was `OutcomeUnknown`.

If any condition is unknown, no automatic retry. Provider idempotency guarantees
never turn into an exactly-once claim.

### Contract review/version management

**DECISION:** Provider adapters must have a reviewed contract entry with test
evidence for:

- duplicate same-key/same-payload behavior;
- same-key/different-payload behavior;
- retention boundary/expiry;
- query capability and consistency;
- provider-unavailable behavior;
- contract version/date/reviewer.

A contract change creates a new version; old guarantees are not silently
inherited. Business modules cannot call providers directly; only a provider
adapter with a reviewed contract may.
