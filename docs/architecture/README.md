# Aether Tablet runtime architecture

Design reference for the Core runtime. These documents describe the architecture that exists; they
are not a user manual and they are not a statement of what the current release does. See
[RELEASE-SCOPE.md](RELEASE-SCOPE.md) for what belongs here and what does not.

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

## Labels used in every design document

| Label | Meaning |
|---|---|
| **FACT** | Verified in the source, schema, fixtures, tests, or checker. |
| **DECISION** | Proposed freezing decision for architecture review. |
| **OPEN** | Deliberately unresolved question; must not be presented as implemented. |

## Planning and governance

- [Architecture Baseline v1.0](BASELINE-v1.0.md)
- [Implementation Roadmap v1.0](IMPLEMENTATION-ROADMAP-v1.0.md)
- [Implementation Governance](IMPLEMENTATION-GOVERNANCE.md)

Baseline v1.0 is a design freeze; it is not an implementation authorization.

## Further design material

- [P2.0-B2 Final Architecture Baseline Review](P2.0-B2-Final-Architecture-Baseline-Review.md)
- [P2.0.1 ADR-038..041 proposal drafts](P2.0.1-ADR-Proposals.md)
- [P2.1-A1-R2 Quarantine Read Boundary](P2.1-A1-R2-Quarantine-Read-Boundary.md)

## What is not here

The phase-by-phase implementation and verification records that accompanied this design work are
internal development history and are not part of the public tree. Where a document above refers to
a phase name (B1, B2, P2.0, P2.1, …), that name identifies the design stage, not a product version.

## If a document is wrong

Open an issue naming the file. Documentation drift is a bug.