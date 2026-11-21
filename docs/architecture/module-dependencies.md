# Module Dependency Architecture

Status: design proposal. B1 currently has three workspace crates and one
`aether-core` library/binary; no runtime modules exist yet.

## 1. Packaging decision

**DECISION:** Keep the B2 runtime as a **modular monolith inside `aether-core`**
rather than adding one crate per subsystem or one process per service.

Reasons:

- The compiler can enforce crate boundaries later, but premature crates create
  public API surface and dependency cycles of their own.
- The state, persistence, event, scheduler, and session modules need to share
  transaction/application orchestration; a single application service is easier
  to audit than cross-crate service calls.
- A future split is allowed only when a boundary is naturally stable and needs
  compiler enforcement or independent testing/deployment.

**FACT:** `crates/Cargo.toml` has exactly three workspace members:
`aether-domain`, `aether-protocol`, `aether-core`. The architecture checker
requires those three and forbids UI/platform/dependency leakage.

## 2. Proposed module structure

```text
aether-core/src/
├─ lib.rs                    # public Core facade only
├─ bin/aether-core.rs        # process entry; no business logic
├─ application/              # handlers, transactions, orchestration
├─ state/                    # aggregate state + pure transition logic
├─ persistence/              # SQLite adapter, repositories, migrations
├─ events/                   # envelope, journal/outbox, dispatcher
├─ tasks/                    # intake + scheduler eligibility
├─ sessions/                 # command session lifecycle
├─ agents/                   # definition/instance registry
├─ capabilities/             # definitions, grants, decisions, audit
├─ runtime/                  # loop, startup/shutdown, recovery coordination
└─ protocol_adapter/         # future transport-facing mapping only
```

Proposed external crates remain:

```text
aether-domain      pure domain values, no I/O
aether-protocol    wire DTOs, no transport/runtime
aether-core        runtime implementation
```

`protocol_adapter` is inside `aether-core` in B2 because it is not yet a stable
transport crate. It may become a separate crate when IPC is implemented and
tested in isolation.

## 3. Dependency graph

```mermaid
flowchart TD
    Domain[aether-domain\npure domain]
    Protocol[aether-protocol\nwire DTOs]
    Runtime[aether-core\napplication/runtime]
    Adapter[protocol_adapter\nfuture edge]
    State[state]
    Store[persistence]
    Events[events]
    Tasks[tasks]
    Sessions[sessions]
    Agents[agents]
    Capabilities[capabilities]

    Protocol --> Domain
    State --> Domain
    Store --> Domain
    Events --> Domain
    Tasks --> Domain
    Sessions --> Domain
    Agents --> Domain
    Capabilities --> Domain

    Runtime --> State
    Runtime --> Store
    Runtime --> Events
    Runtime --> Tasks
    Runtime --> Sessions
    Runtime --> Agents
    Runtime --> Capabilities
    Adapter --> Protocol
    Adapter --> Runtime
    lib[Core lib/bin] --> Runtime
    lib --> Adapter

    Store -. no dependency on .-> Runtime
    Events -. no dependency on .-> Runtime
    Tasks -. no dependency on .-> Store
    Sessions -. no dependency on .-> Store
    Agents -. no dependency on .-> Tasks
    Capabilities -. no dependency on .-> Agents
```

The dotted edges are explicit **non-dependencies**. There must be no cycle in
the solid graph.

**DECISION:** The application service is the composition root for state,
persistence, event journal, scheduler, session, registry, and capability
services. Individual services may depend on pure domain types and ports, not on
each other's concrete implementations.

## 4. Module responsibilities and boundaries

| Module | Sole responsibility | Inputs | Outputs | Forbidden dependencies | State ownership | Failure propagation | Unit test boundary |
|---|---|---|---|---|---|---|---|
| `domain` (crate) | Validated values, entities, invariants | Primitive values | Typed values | I/O, protocol transport, UI | Value objects only | `DomainError` | Pure constructor/validation tests |
| `protocol` (crate) | Wire DTOs/schema | Domain types | Serializable DTOs | Runtime, state, I/O, transport | None | serde/schema error | Round-trip/schema tests |
| `application` | Command orchestration and transaction boundary | Commands, authenticated session | Responses/events | UI, transport details | No persistent copy; owns use-case flow | Typed application error | Fake ports, transaction tests |
| `state` | Aggregate transitions, revisions, invariants | Domain values + commands | State mutations/outcomes | Persistence concrete, transport | Pure logical aggregate state | Transition error | State-machine/property tests |
| `persistence` | Durable storage and recovery | Repository requests | Stored state/events | Application, UI, transport | Durable rows only | Storage error (fail closed) | SQLite integration/fault tests |
| `events` | Envelope/journal/outbox/dispatch | Committed events | Outbox/external projection | Application direct mutation | Journal/outbox rows | Publish error/retry | Journal/dedupe/order tests |
| `tasks` | Intake validation and scheduler eligibility | Task commands, dependencies | Eligible/lease commands | Task execution, UI | Logical work-item queue only | Validation/scheduling error | Scheduler policy tests |
| `sessions` | Command session lifecycle/lease/result | Session commands, execution outcomes | State transitions/events | OS process management, UI | Session lifecycle | Terminal outcome/error | State-machine/idempotency tests |
| `agents` | Definitions, instances, leases | Registry commands, heartbeats | Eligibility queries/events | Scheduler decisions, session execution | Definition/instance rows | Registry error/lease loss | Registry/lease tests |
| `capabilities` | Definitions, grants, decisions, audit | Auth context, requests | Allow/deny/grant events | OS sandbox, UI | Grant/audit rows | Fail closed | Policy/revocation tests |
| `protocol_adapter` | Envelope/framing/validation/mapping | Wire bytes/messages | Application commands | Domain mutation, persistence | Connection-local session | Protocol error to boundary | Parser/framing tests |
| `runtime` | Loop/startup/shutdown/recovery | Module commands | Coordinated lifecycle | UI/transport details | Lifecycle state | Fatal/degraded startup | Recovery/integration tests |

## 5. State ownership rules

**DECISION:** No module owns a second authoritative copy of another module's
state.

- Application/state loop owns mutations.
- Persistence is the only module touching the database adapter.
- Scheduler holds only derived queues/leases, rebuilt from durable state.
- Registry holds definition/instance state, not Tasks.
- Session manager owns session lifecycle, not Task membership.
- Capability broker owns grants/audit, not Task state.
- Protocol adapter owns neither durable state nor capability decisions.

**FACT:** B1's `CoreState` is a single struct with vectors; there is no
cross-module cache problem yet. The rule is a B2 design requirement.

## 6. Failure propagation

- Domain/application validation errors → typed client/protocol error; no state
  mutation.
- Persistence errors → command fails; no success; Core enters degraded mode if
  commit safety cannot be guaranteed.
- Event/outbox errors → state transaction rolls back if same transaction;
  post-commit dispatcher errors are retried, not converted into success for the
  command.
- Scheduler/registry query errors → no assignment; task remains queued.
- Session execution failure → terminal session error and Task result; no
  fabricated success.
- Capability store/audit failure → deny/fail closed.

## 7. Architecture checker evolution

**FACT:** Current `arch:check`:

- inspects the real Cargo dependency closure with `--locked --offline`;
- forbids Tauri/windows/winapi/web/wasm/react dependencies;
- AST-checks each Rust file for process/fs/net/platform paths;
- allows `ExitCode` only in the Core binary and `std::fs` only in the schema
  exporter;
- checks TypeScript Core → React UI separation and the Tauri lockfile.

**DECISION:** Persistence and future IPC transport require narrow, reviewed
exceptions in the checker. Do not weaken the global rule to "any module may
use fs/net/windows."

Proposed implementation-phase changes:

1. Persistence module may use a deliberately selected SQLite crate; its file I/O
   stays inside the storage adapter.
2. Future transport/host module may use the selected IPC/platform API; it must
   be a dedicated module with explicit tests.
3. Add checker rules that reject direct database/filesystem access from
   scheduler/domain/protocol/session modules.
4. Keep dependency allowlists explicit and reviewable.
5. Keep Core runtime independent of React/Tauri/WinUI.

**OPEN:** Exact checker exception syntax and allowed dependency list require a
separate architecture review before implementation.

## 8. Crate split criteria

Only split out a crate when at least one holds:

- compiler-enforced dependency direction is required by a real leak;
- a module needs independent integration tests without linking the whole runtime;
- a stable public API is required by another product component;
- build times or dependency graphs justify separation.

Do not split merely to resemble microservices.

## 9. Test boundaries

- Domain: pure tests, no DB/transport.
- Protocol: round-trip/schema/fixture tests, no runtime.
- State: pure transition/property tests.
- Persistence: integration tests against temporary SQLite files; fault injection.
- Events: journal ordering, idempotency, outbox retry.
- Scheduler: eligibility/property tests with fake registry/time.
- Sessions: fake execution owner; idempotency/cancel/timeout/crash.
- Capability: fake principal/auth context; default-deny/audit.
- Adapter: framing/validation tests with no OS side effects until a dedicated
  transport test.
- Architecture: dependency closure + AST rules + targeted negative tests.

## 10. Open questions

- **OPEN:** exact module visibility/public facade shape during incremental B2.
- **OPEN:** when `protocol_adapter` should become a separate crate.
- **OPEN:** single-thread vs async executor choice (logical single-writer rule
  is fixed).
- **OPEN:** how architecture checker expresses persistence/transport exceptions
  without becoming permissive.
- **OPEN:** whether a future Host Integration process is separate from the Core
  process; this design does not assume it.

---

## R1 revision — corrected dependency direction and commit ownership

> **R1 notice:** Phase 0 module responsibilities are retained as history. The
> Phase 0 graph/table allowed ambiguous write paths (`Runtime`/`Store`); this
> section is the authoritative module graph and **SUPERSEDES** that ambiguity.

### R1-01 — Authoritative dependency graph

```mermaid
flowchart TD
    Domain["aether-domain\npure"]
    Protocol["aether-protocol\nwire DTOs"]
    Adapter["protocol_adapter\nedge; no state write"]
    App["application\nprepare/validate only"]
    Loop["core_loop\nsingle business committer"]
    State["state\npure transitions"]
    Store["persistence\ntransaction adapter"]
    Journal["event_journal + outbox\ninfrastructure"]
    Scheduler["scheduler\nproposal only"]
    Sessions["session_manager\nproposal only"]
    Registry["agent_registry\nproposal only"]
    Capability["capability_broker\nproposal only"]
    Public["lib/bin facade"]

    Protocol --> Domain
    Adapter --> Protocol
    Adapter --> App
    App --> Domain
    App --> State
    Loop --> App
    Loop --> State
    Loop --> Store
    Loop --> Journal
    Scheduler --> State
    Scheduler --> Registry
    Sessions --> State
    Sessions --> Registry
    Sessions --> Capability
    Registry --> Domain
    Capability --> Domain
    Store --> Domain
    Journal --> Domain
    Public --> Adapter
    Public --> Loop
```

There is no `Store → Loop`, `Scheduler → Store`, `EventBus → business state`, or
`Application → Store write` edge. A dependency means "may call a read-only query
or submit an internal command"; it does **not** grant a database write handle.

### R1-01 — Write ownership matrix

| Component | May prepare | May commit business state | May write DB | Allowed to own |
|---|---:|---:|---:|---|
| Protocol Adapter | yes | no | no | connection/message validation |
| Application Service | yes | no | no | pure transition plans |
| Core Loop | orchestrate | **only** | only via Persistence | commit boundary |
| Persistence | no domain decisions | only as loop's transaction adapter | yes (called by loop only) | DB adapter/migrations |
| Scheduler | proposals | no | no | derived eligibility/lease proposals |
| Session Manager | proposals | no | no | session lifecycle plans |
| Agent Registry | proposals | no | no | registry definitions/instance records (through loop) |
| Capability Broker | decisions/proposals | no | no | policy/grant decisions (through loop) |
| Event Journal/Outbox | publication | no | outbox delivery metadata only | journal/outbox state |
| Protocol Adapter | transport mapping | no | no | connection-local state |

### R1-01 — Failure propagation and test boundaries

- Application validation failure: no command submitted; typed error.
- Core Loop transaction failure: rollback; no success; caller may retry with same
  request key.
- Persistence/journal/outbox failure in transaction: rollback; fail command.
- Outbox dispatcher failure after commit: retry; client may resync; no business
  state mutation.
- Scheduler/registry/capability proposal rejection: no state change; proposal
  retried/refreshed.
- Read projection stale: refresh snapshot; never patch authority.

Test boundaries:

- Application/state: pure unit/property tests; no DB.
- Core Loop: transaction boundary tests with a fake/real persistence adapter;
  idempotency/rollback/recovery.
- Persistence: transaction/crash/migration tests.
- Scheduler/registry/session/capability: fake ports and pure decision tests.
- Adapter: framing/validation tests with no business state.
- Architecture checker: new module-specific rules for persistence/transport
  exceptions plus negative tests; no global fs/net allow.

### R1 checker implications

**DECISION:** The implementation-phase architecture checker must enforce:

- no database handle outside `persistence`;
- no business SQL outside `core_loop`/`persistence`;
- no transport/platform API outside the future transport module;
- no scheduler/registry/session/capability direct filesystem/network access;
- dependency closure remains locked/offline and Tauri/UI-free.

**OPEN:** Exact allowlist syntax and module-path rules require the implementation
ADR; the design does not modify the checker.

### SUPERSEDED

- Phase 0 graph edges that implied `Application → Store` or `Runtime → Store`
  writes are **SUPERSEDED** by the sole `Core Loop → Persistence` commit edge.
- The Phase 0 claim that module dependencies alone can enforce state ownership is
  **SUPERSEDED**: the checker + loop API + no-DB-handle rule are all required.

---

## R2 revision — Architecture Checker minimal allowlist

> **R2 notice:** R1 corrected module write ownership. This section records
> R2-06: the future checker must grant narrow module/file exceptions without
> weakening the Core boundary globally. The checker is **not modified** in this
> phase.

### R2-06 — Current checker facts

**FACT:** `tools/archcheck` parses Rust with `syn` and rejects path segments
`process`, `fs`, `net`, `tauri`, `windows`, `windows_sys`, `winapi`, `web_sys`,
`wasm_bindgen`, and `react`. The Node wrapper passes `--allow-fs` only for
`crates/aether-protocol/src/bin/export-schema.rs` and `--allow-exit-code` only
for `crates/aether-core/src/bin/aether-core.rs`. Dependency closure checks use
`cargo metadata --locked --offline` and ban Tauri/Electron/Windows/browser/React
package names. The checker is an independent tool, not a Core runtime dependency.

### R2-06 — Target allowlist

| Capability | Exact allowed location | Must remain forbidden |
|---|---|---|
| SQLite filesystem access | `crates/aether-core/src/persistence/**` and the exact SQLite adapter module | domain, protocol, state, scheduler, registry, session, capability, application, adapter, lib/bin |
| SQLite dependency | workspace dependency used only by the persistence module; verify via source/module rules and dependency review | no direct DB use in other modules |
| Named Pipe / Windows API | future `crates/aether-core/src/transport/windows/**` (only when transport work is approved) | pure logic, application, domain, protocol; no process/network access elsewhere |
| Process creation/termination | future `crates/aether-core/src/host_integration/**` only (B9/Host Integration decision) | Core business modules; no current allowance |
| Network APIs | no allowance in B2 runtime; future provider adapters require separate network module/ADR | all current Core modules |
| Schema exporter `std::fs` | existing exact `crates/aether-protocol/src/bin/export-schema.rs` | all other files |
| Core binary `ExitCode` | existing exact `crates/aether-core/src/bin/aether-core.rs` | all other files |

**DECISION:** No allow rule may be `aether-core`-wide or crate-wide. The
checker takes exact file/module paths; a moved file loses the exception.

### R2-06 — Dependency allowlist policy

- `rusqlite`/`libsqlite3-sys` (if approved) are dependencies, but source access
  is still restricted to the persistence module.
- A future `windows`/`windows-sys` dependency for Named Pipes must be explicitly
  allowed by the checker's dependency rules **and** restricted by source path to
  the transport module. Allowing the crate globally is forbidden.
- Tauri/Electron/browser/React dependencies remain banned everywhere, including
  transport and persistence.
- The architecture checker should reject direct `std::fs`, `std::process`,
  `std::net`, Windows path segments, and re-exported wrappers outside the
  allowed module. AST path checks plus module path gating are both required.
- Dependencies can perform hidden I/O internally; the allowlist must include
  dependency review and license/security review, not just source AST checks.

### R2-06 — Bypass prevention

**DECISION:** Future checker implementation must include:

1. Exact file/module path allowlist, not substring matching.
2. AST path/use/macro scanning so `use`, grouped imports, aliases, re-exports,
   and fully qualified paths cannot hide `fs`/`process`/`net`/`windows`.
3. A rule that a pure module cannot import a persistence/transport wrapper and
   thereby gain I/O; wrappers must expose ports/pure types, not raw handles.
4. Dependency closure plus source-module correspondence audit.
5. Positive tests for allowed adapter files and negative tests for each bypass
   form (alias, grouped, re-export, nested module, macro token).
6. A review note documenting the exact dependency and module exception.
7. No global allow flag/environment bypass in CI.

### R2-06 — Checker change boundary

**OPEN:** Exact syntax/implementation of module-path exceptions, source-file
mapping, and dependency allow rules. The current checker remains unchanged in
this design phase. The checker must be updated and tested before adding SQLite or
Named Pipe code; implementation must not add fs/windows code under a temporary
global exception.

### R2 integration with SQLite and transport decisions

- Persistence dependency approval is conditional on checker rules and actual
  Windows build evidence (see `persistence-recovery.md` R2).
- Named Pipe work is conditional on transport security approval and checker
  exception; no code exists in this phase.
- If a required exception cannot be expressed precisely, stop and revise the
  module split rather than broad-allowlisting the Core.

---

## R2.1 revision — Checker exception authorization is per file/API, not per directory

> **R2.1 notice:** R2-06 listed candidate locations. This section removes any
> implication that a directory name grants access. It is a boundary clarification;
> the checker is not modified.

### Five distinct concepts

**SUPERSEDED:** The R2 table row `crates/aether-core/src/persistence/**` as an
"allowed location" and the corresponding `transport/windows/**` row are
superseded: those are candidate directories, not authorization. Only explicit
file/API entries authorize access.

| Concept | Meaning | Authorization effect |
|---|---|---|
| Candidate directory | A location that may contain a future adapter (e.g. `persistence/`, `transport/windows/`) | **None.** It only bounds review. |
| Authorized source file | Exact file path with an explicit allowlist entry | File may use only its listed APIs |
| Allowed API category | `filesystem`, `process`, `network`, `windows` (specific categories) | Applies only to that file; no wildcard |
| Reviewed dependency | Exact crate/name/version/owner/reason, reviewed for the authorized file | Does not authorize source use elsewhere |
| Required negative test | Test proving unauthorized files/aliases/reexports cannot use the exception | Required before enabling exception |

**DECISION:** Directory membership is never authorization. Adding a new file
under `persistence/` or `transport/windows/` starts denied until an explicit
reviewed allowlist entry and negative tests exist.

### Proposed authorization record

Each future exception must carry:

```text
exact_source_path
allowed_api_categories[]
allowed_dependency_name_and_version
authorizing_decision/adr
owner/reviewer
positive_test
negative_tests[]
review_date/review_scope
```

Example shape (design only, not an implementation schema):

```text
path: crates/aether-core/src/persistence/sqlite_store.rs
apis: [filesystem]
dependency: rusqlite <pinned version>
negative_tests:
  - other persistence file cannot use std::fs
  - alias/re-export in a pure module cannot obtain fs
  - transport file cannot use SQLite directly
```

### Exact policy

- `persistence/` is a **candidate directory**, not a grant. Only explicitly
  authorized adapter files may use `std::fs`/SQLite.
- `transport/windows/` is a candidate directory; only explicitly authorized
  transport files may use Windows API/path categories.
- Existing `crates/aether-protocol/src/bin/export-schema.rs` fs and
  `crates/aether-core/src/bin/aether-core.rs` ExitCode remain file-scoped.
- A dependency allowlist entry is not permission for arbitrary modules to import
  it; dependency + exact source file + API category must all match.
- No wildcard, substring, directory, crate-wide, environment-variable, or CI-skip
  exception is allowed.
- If a new file needs the same API category, it requires its own entry and tests.

### Required negative tests

At minimum:

1. Unauthorized file in the same candidate directory is rejected.
2. Alias/grouped import/re-export/full path of forbidden API is rejected.
3. A pure module importing a wrapper that exposes fs/process/net/windows is
   rejected by the wrapper API/design rule.
4. A dependency allowed for the adapter is inaccessible from a non-authorized
   file.
5. Nested module file under the candidate directory without explicit entry is
   denied.

**OPEN:** Exact checker implementation/allowlist syntax and test harness. No
checker change is made in this phase.

---

## R2.2 revision — Dispatch Gate command path

> **R2.2 notice:** R2.1 local Gate acceptance is **SUPERSEDED** by Core Loop
> serialized acceptance. The Gate remains a non-writer execution boundary.

**DECISION:** Gate dependency path:

```text
Dispatch Gate --RequestDispatchAcceptance--> Core Loop
Dispatch Gate <--durable accepted/rejected-- Core Loop
Dispatch Gate --BeginDispatchSend------------> Core Loop
Dispatch Gate <--send-started/rejected------- Core Loop
Dispatch Gate --> external provider (after send-started commit)
```

The Gate has no database handle, no direct graph-edge to persistence, and no
business-state write authority. Acceptance/send records are written by the Core
Loop through the persistence adapter. A local cache/notification is not an
authorization source.

No new crate or dependency is introduced by this design. The existing module
boundary rule remains: only the Core Loop commits business state.

---

## R2.3 revision — BeginSend is a Core Loop command

> **R2.3 notice:** R2.2's acceptance-as-send-authority path is **SUPERSEDED**.
> The Gate must call Core Loop for BeginSend; a cached acceptance is never
> permission to send.

**DECISION:** Gate command path:

```text
Gate --RequestDispatchAcceptance--> Core Loop
Gate <--provisional acceptance---- Core Loop
Gate --BeginDispatchSend---------> Core Loop
Core Loop --recheck grant/permit/lease; commit send-started--> persistence
Gate <--send authorization------- Core Loop
Gate --> external provider (after BeginSend commit)
```

The Gate has no DB handle and no authority to send from cached acceptance. Only
the Core Loop commits `dispatch_sends(started)`; the Persistence adapter is the
only DB writer; no new crate/dependency is introduced.

**SUPERSEDED:** Any inference that acceptance alone authorizes Gate send.

---

## R2.4 revision — Gate generation command path

> **R2.4 notice:** Gate generation authority is Core Loop-owned; no Gate local
> cache or DB access is authorization.

**DECISION:** Gate command path:

```text
Gate --RegisterGateInstance------> Core Loop
Gate --ActivateGateGeneration----> Core Loop
Core Loop --persist generation----> Persistence
Gate <--durable active generation-- Core Loop
Gate --BeginDispatchSend---------> Core Loop
Core Loop --check active gen------> Persistence (transaction)
Core Loop --commit SendStarted----> Persistence
Gate <--send authorization-------- Core Loop
Gate --> external provider (after commit)
Gate --receipt/reconciliation-----> Core Loop
```

- Gate has no DB handle and no authority to activate/fence/authorize itself.
- Persistence is the only DB writer; Core Loop is the only committer.
- A new Gate generation cannot inherit old authority; old receipts are evidence.
- No new crate/dependency; architecture checker rules unchanged.

---

## R2.5 revision — Gate identity and provider adapter boundaries

> **R2.5 notice:** R2.4's Gate registration path is refined: OS identity
> authentication is a prerequisite, not an optional identity input.

**DECISION:** Gate authority path:

```text
Gate connection --> Core authentication (OS user/process/SID/connection)
        --> RegisterGateInstance (Core-issued ID)
        --> ActivateGateGeneration (verified connection)
        --> BeginDispatchSend (verified connection + active generation)
        --> external provider
```

- `gate_instance_id`/generation are not credentials.
- Gate has no DB handle and cannot self-activate.
- Provider calls must go through a reviewed provider adapter; business modules
  cannot call providers directly.
- Provider adapter holds no business-state write authority; Core Loop commits
  external operation/receipt/reconciliation state.
- No new crate or dependency is introduced in this phase.
