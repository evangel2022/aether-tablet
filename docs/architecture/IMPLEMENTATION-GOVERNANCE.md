# Aether OS Implementation Governance

Status: **GOVERNANCE POLICY — BINDING FOR FUTURE PHASES**

Scope: B2 implementation and later Core phases unless explicitly superseded by a
human-approved ADR.

## 1. Authorization and phase gate

**MANDATORY:**

- Each phase in [IMPLEMENTATION-ROADMAP-v1.0.md](IMPLEMENTATION-ROADMAP-v1.0.md)
  requires explicit human authorization before work starts.
- Each phase starts with an audit report and a fixed Git baseline.
- No phase may begin while its prerequisites/acceptance gates are incomplete.
- Completion of one phase does not automatically authorize the next.

## 2. Fixed Git baseline

At phase start record:

```text
git rev-parse HEAD
git branch --show-current
git rev-parse --abbrev-ref --symbolic-full-name '@{u}'
git status --short --branch
git diff --check
git diff --stat
git ls-files --others --exclude-standard
```

**MANDATORY:**

- Preserve all pre-existing working-tree changes.
- Identify pre-existing vs phase-produced changes.
- No commit, push, reset, rebase, stash, or clean unless explicitly authorized.
- HEAD changes require approval; no hidden history rewrite.
- Do not delete or rewrite historical architecture reports.

## 3. Runtime modification authorization

**MANDATORY:**

- No Runtime code/config may be modified without an authorized phase.
- Allowed files/modules must be listed before implementation.
- Architecture checker, protocol schema/fixtures/generator, Cargo files, and
  package/scripts are protected unless the phase explicitly authorizes them.
- A change outside the phase scope stops the phase and requires approval.

## 4. Architecture exceptions

**MANDATORY:**

- Every fs/process/network/Windows/platform exception requires:
  - an ADR/approved decision,
  - exact file and API category,
  - reviewed dependency/version,
  - positive and negative checker tests,
  - no directory/crate-wide/global bypass.
- The Core Loop remains the only business-state committer.
- External side effects never execute inside a DB transaction.

## 5. Security governance

**MANDATORY:**

- Default deny; fail closed on identity/authorization/store/audit uncertainty.
- Never treat free-text principal, Gate ID, generation, local cache, or mutex as
  OS authentication.
- Named Pipe is transport, not a sandbox.
- Core capability checks are not OS process isolation.
- Do not claim exactly-once external execution.
- Do not claim Provider idempotency without a reviewed, versioned, scoped,
  unexpired contract.
- Security test evidence is required for every phase touching identity,
  capability, dispatch, transport, or external effects.

## 6. Windows host restrictions

**PROHIBITED unless explicitly authorized by a future Host Integration phase:**

- Hyper-V enable/disable or VM creation.
- Windows host configuration changes.
- Broad firewall/registry/service changes.
- Elevation for development convenience.
- Replacing security controls with mocks.

Any future OS API/security work must be separately approved, documented, and
tested; this document does not authorize it.

## 7. Simulation and provenance integrity

**MANDATORY:**

- Mock/simulated execution must be labeled simulated.
- Never describe simulated plans, fake agents, or local demo data as real AI/
  model/provider execution.
- `RuntimeProvenance` rules must be enforced: simulated has no model_id; model
  requires model_id.
- Provider execution claims require receipts/trusted evidence, not UI assertions.

## 8. Testing and evidence

Every phase must provide:

- **Normal-path tests**: unit/integration tests for declared behavior.
- **Failure-injection tests**: crash/rollback/duplicate/timeout/resource failure
  relevant to the phase.
- **Security tests**: unauthorized identity, stale generation, revoked
  capability, malformed input, replay, quota, etc.
- **Architecture check**: `npm run arch:check` and checker tests where scope
  changes.
- **Actual execution evidence**: command, timestamp, environment/host, output
  summary, failures. Do not claim a test was run if it was not.
- **No skipped phase tests** unless skipped tests are explicit and approved.

Acceptance commands in the roadmap are future commands; they must be actually
run in implementation phases before claiming acceptance.

## 9. Transaction and data governance

- State + journal + outbox + idempotency commit atomically.
- Rollback leaves no partial business state or committed sequence.
- No external operation inside a DB transaction.
- Migrations are forward-only, versioned, backed up before destructive changes.
- Unknown/newer schema refuses startup; no automatic downgrade.
- Disk full/corruption/migration failure is fail-closed; no false success.

## 10. Phase acceptance and stop rules

A phase may be accepted only when:

1. declared scope is complete;
2. required tests have actual evidence;
3. no critical P0/P1 issue remains hidden;
4. architecture/security exceptions are documented;
5. review approves the result;
6. working tree/Git state is recorded.

**STOP** immediately if:

- a required change exceeds authorized scope;
- a critical architecture invariant would be broken;
- a required dependency/lockfile change is unauthorized;
- identity/security guarantees cannot be proven;
- test/evidence requirements cannot be met;
- a hidden or urgent blocker appears.

## 11. Human approval

Human approval is required for:

- baseline/ADR changes;
- each implementation phase;
- protocol version/field changes;
- architecture checker exception changes;
- SQLite/Windows transport dependency approval;
- OS isolation/Tauri/Host Integration work;
- any commit/push/history operation.

## 12. Prohibited shortcuts

- No treating design approval as implementation approval.
- No bypassing Core Loop with module DB writes.
- No treating local/named-pipe identity as sandboxing.
- No automatic retry after OutcomeUnknown/partial execution without explicit
  safety.
- No silent state overwrite by late receipts.
- No protocol v1 field changes without review.
- No commit/push/reset/rebase/stash/clean.
- No VM/Hyper-V/Windows host modification.

**FACT:** This governance document is policy only; no implementation or runtime
change was made.
