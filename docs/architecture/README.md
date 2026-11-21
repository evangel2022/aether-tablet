# Aether OS Runtime Architecture Design (B2 Phase 0)

Status: **DESIGN PROPOSAL — not implemented**

This directory is the Phase 0 output of P2.0-B2. It audits the closed B1
foundation, proposes the System Core runtime architecture, and records decisions
that must be reviewed before any B2 implementation begins.

Nothing in this directory is runtime functionality. No Rust, TypeScript, UI,
protocol, schema, fixture, Cargo, or transport file was changed to produce it.

## Reading order

1. [System Core Runtime Architecture](system-core-runtime-architecture.md)
2. [Runtime Domain Model](runtime-domain-model.md)
3. [Core State & Lifecycle](core-state-lifecycle.md)
4. [Persistence & Recovery](persistence-recovery.md)
5. [Event Bus Semantics](event-bus-semantics.md)
6. [Task Scheduler](task-scheduler.md)
7. [Agent Registry & Command Session](agent-registry-command-session.md)
8. [Capability Model](capability-model.md)
9. [Module Dependencies](module-dependencies.md)
10. [Architecture Decision Records](adr.md)
11. [Phase 0 Closure Report](P2.0-B2-System-Core-Runtime-Design-Report.md)

## Labels used in every design document

| Label | Meaning |
|---|---|
| **FACT** | Verified in the current B1 source, schema, fixtures, tests, or checker. |
| **DECISION** | Proposed freezing decision for architecture review. |
| **OPEN** | Deliberately unresolved question; must not be presented as implemented. |

## Non-goals of this phase

- No IPC, Named Pipes, event loop, scheduler, database, or capability broker.
- No protocol version bump.
- No Tauri, shell integration, or Windows system configuration.
- No claims that the design is already implemented.

## R1 refinement

The Phase 0 documents above are preserved. The second-round refinements are in:

- [P2.0-B2-R1 Architecture Refinement Report](P2.0-B2-R1-Architecture-Refinement-Report.md)

R1 resolves the single-writer/persistence boundary, uncertain external outcomes,
capability revocation/fencing, event replay/compaction, and the four-layer protocol
boundary. It is still **design only**; no runtime implementation is approved or
started.

## R2 decision closure

The R1 refinements are followed by:

- [P2.0-B2-R2 Architecture Decision Closure Report](P2.0-B2-R2-Architecture-Decision-Closure-Report.md)

R2 closes sequence allocation, revocation/dispatch racing, protocol compatibility,
Named Pipe security, SQLite selection, and checker allowlist decisions at design
level. No runtime implementation is approved or started.

## R2.1 boundary clarification

- [P2.0-B2-R2.1 Architecture Boundary Clarification Report](P2.0-B2-R2.1-Architecture-Boundary-Clarification-Report.md)

R2.1 corrects the replay floor equality boundary, defines the Dispatch Gate local
linearization point, and makes Checker exceptions per-file/API rather than
directory-based. R2 decisions remain unchanged.

## R2.2 capability revocation linearizability

- [P2.0-B2-R2.2 Capability Revocation Linearizability Report](P2.0-B2-R2.2-Capability-Revocation-Linearizability-Report.md)

R2.2 replaces R2.1's local Gate acceptance linearization with Core Loop serialized
durable dispatch acceptance, while preserving all R2/R2.1 replay, checker,
protocol, transport, and storage decisions.

## R2.3 dispatch revocation/recovery closure

- [P2.0-B2-R2.3 Dispatch Revocation and Recovery Closure Report](P2.0-B2-R2.3-Dispatch-Revocation-Recovery-Closure-Report.md)

R2.3 refines R2.2: acceptance is provisional, BeginSend is the Core Loop send
authorization boundary, Gate generations cannot reuse old authority, and
SendStarted is an uncertainty marker, not execution proof. R2.1 replay/checker
policies remain unchanged.

## R2.4 gate fencing, receipt and reconciliation closure

- [P2.0-B2-R2.4 Gate Fencing, Receipt and Reconciliation Closure Report](P2.0-B2-R2.4-Gate-Fencing-Receipt-Reconciliation-Closure-Report.md)

R2.4 closes Gate generation authority/fencing, receipt outcome classification, and
formal late-receipt/reconciliation semantics without changing R2.1 replay or
Checker policies.

## R2.5 identity, cancellation and provider contract

- [P2.0-B2-R2.5 Identity, Cancellation and Provider Contract Closure Report](P2.0-B2-R2.5-Identity-Cancellation-Provider-Contract-Closure-Report.md)

R2.5 closes Gate OS identity binding, Task/external-outcome cancellation
separation, and versioned Provider idempotency contracts. R2.1 replay/checker and
R2.2–R2.4 revocation/uncertainty decisions remain in force.

## Final B2 architecture baseline

- [P2.0-B2 Final Architecture Baseline Review](P2.0-B2-Final-Architecture-Baseline-Review.md)

The final review records the design-closed baseline, ADR-001–037 integrity,
protocol gap inventory, implementation readiness matrix, and explicit
implementation/security gates. The baseline is not an implementation
authorization.

## B2.1 baseline freeze and planning

- [Architecture Baseline v1.0](BASELINE-v1.0.md)
- [Implementation Roadmap v1.0](IMPLEMENTATION-ROADMAP-v1.0.md)
- [Implementation Governance](IMPLEMENTATION-GOVERNANCE.md)
- [P2.0-B2.1 Baseline Freeze Report](P2.0-B2.1-Baseline-Freeze-Report.md)

Baseline v1.0 is a design freeze only. Runtime implementation remains
unauthorized until explicit human approval; no code or configuration was changed
by this planning phase.

## P2.0 Core Loop design series

- [P2.0 Phase 0 Design Review](P2.0-Phase0-Design-Review-Report.md)
- [P2.0.1 Decision Closure](P2.0.1-Decision-Closure-Report.md)
- [P2.0.2 Recovery & Identity Contract Closure](P2.0.2-Decision-Closure-Report.md)
- [P2.0.3 Readiness Closure](P2.0.3-Readiness-Closure-Report.md)
- [ADR-038..041 PROPOSED drafts](P2.0.1-ADR-Proposals.md)

The P2.0.x series is design/review only. P2.1 implementation is not authorized by
these documents; the latest readiness decision is PARTIAL with explicit OPEN
recovery/identity gates.

## P2.1-A0 test-only Core Loop foundation

- [P2.1-A0 Implementation Report](P2.1-A0-Implementation-Report.md)
- [P2.1-A0 TestPrincipal Verification](P2.1-A0-TestPrincipal-Verification.md)
- [P2.1-A0 Core Loop Verification](P2.1-A0-Core-Loop-Verification.md)
- [P2.1-A0 Event Journal/Outbox Verification](P2.1-A0-Event-Journal-Outbox-Verification.md)
- [P2.1-A0 Commit Failure Verification](P2.1-A0-Commit-Failure-Verification.md)

A0 is an internal test-only foundation. Production command entry is not
authorized; P2.1-B Recovery Gate and P9 Transport Identity remain unimplemented.

## P2.1-A1 remediation and acceptance closure

- [P2.1-A1 Remediation Report](P2.1-A1-Remediation-Report.md)
- [P2.1-A1 Checker Verification](P2.1-A1-Checker-Verification.md)
- [P2.1-A1 Schema Verification](P2.1-A1-Schema-Verification.md)
- [P2.1-A1 Store Boundary Verification](P2.1-A1-Store-Boundary-Verification.md)
- [P2.1-A1 Panic Safety Verification](P2.1-A1-Panic-Safety-Verification.md)
- [P2.1-A1 Commit Boundary Verification](P2.1-A1-Commit-Boundary-Verification.md)

A1 closes the actionable A0-R1 checker, schema, Store marker, panic and
commit-boundary gaps. P2.1-B Recovery Gate, P9 Transport Identity and production
command entry remain unauthorized.

## P2.1-A1-R2 checker and Store boundary closure

- [P2.1-A1-R2 Implementation Report](P2.1-A1-R2-Implementation-Report.md)
- [P2.1-A1-R2 Checker Verification](P2.1-A1-R2-Checker-Verification.md)
- [P2.1-A1-R2 Store Marker Verification](P2.1-A1-R2-Store-Marker-Verification.md)
- [P2.1-A1-R2 Quarantine Read Boundary](P2.1-A1-R2-Quarantine-Read-Boundary.md)
- [P2.1-A1-R2 Duplicate Command Verification](P2.1-A1-R2-Duplicate-Command-Verification.md)

R2 closes the actionable R1 checker-module-loading bypasses, direct
`initialize_system` marker rejection, quarantine read boundary and same-CoreLoop
duplicate-command gaps. A0 remains test-only; P2.1-B, P9 and production command
entry remain unauthorized.

## P2.1-A1-R4 checker and admission remediation

- [P2.1-A1-R4 Implementation Report](P2.1-A1-R4-Implementation-Report.md)
- [P2.1-A1-R4 Checker Verification](P2.1-A1-R4-Checker-Verification.md)
- [P2.1-A1-R4 Quarantine Admission Verification](P2.1-A1-R4-Quarantine-Admission-Verification.md)
- [P2.1-A1-R4 Store Marker Verification](P2.1-A1-R4-Store-Marker-Verification.md)

R4 adds recursive source-inclusion analysis, exact A0 allowlist verification,
pre-queue quarantine/poison admission rejection and direct marker-entry tests for
`Store::open`/`Store::open_read_only`. A0 remains a candidate for independent
audit; P2.1-B, P9 and production command entry remain unauthorized.

## P2.1-A1-R5 checker recursion and poison termination

- [P2.1-A1-R5 Implementation Report](P2.1-A1-R5-Implementation-Report.md)

R5 fixes ordinary Rust module recursion, exact `#[cfg(test)]` A0 root validation
and bounded `run_until_idle`/`shutdown` termination after executor poison. A0
remains a candidate for independent audit; P2.1-B, P9 and production command entry
remain unauthorized.
