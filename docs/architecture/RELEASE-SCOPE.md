# Architecture documents — publication scope

This directory is the **design and verification record** written while Aether Tablet's Core was
being built. It is preserved because the reasoning behind the runtime's invariants is more useful
than the invariants alone, but it is **not** a user manual and it is **not** a statement of what
0.1.0 does today.

## What this directory contains

| Kind | Examples | Status for readers |
| --- | --- | --- |
| Design documents | `system-core-runtime-architecture.md`, `persistence-recovery.md`, `task-scheduler.md`, `adr.md` | Describe the architecture that exists. Useful reference. |
| Contracts | `*-Contract.md`, `P2.0-Core-Loop-API-Contracts.md` | Describe guarantees the code is held to. |
| Verification reports | `*-Verification.md`, `*-Audit.md` | **Historical.** They record what was checked on a given day, against a given baseline. They are not re-run on release. |
| Closure / decision reports | `P2.0-*-Report.md`, `P2.1-B4*-Report.md` | **Historical.** They close a phase of work. |
| Roadmaps and governance | `IMPLEMENTATION-ROADMAP-v1.0.md`, `IMPLEMENTATION-GOVERNANCE.md` | Planning documents. Schedules in them are not commitments. |

## What this directory is not

- **Not a changelog.** See [CHANGELOG.md](../../CHANGELOG.md) for what shipped in 0.1.0.
- **Not installation instructions.** See [INSTALL.md](../../INSTALL.md) and [BUILDING.md](../../BUILDING.md).
- **Not a security audit.** There has been no external security review of Aether Tablet.

## Reading the reports

Reports in this directory were written during development and refer to baselines, branches and
internal phase names (B1, B2, P2.0, P2.1, …) that do not exist in the public repository. They are
kept as written rather than retroactively edited, because rewriting a record destroys its value as
a record. Where a report contradicts the current code, **the code and [CHANGELOG.md](../../CHANGELOG.md)
win**.

The first section of some documents says `Aether OS`. That was the working name of the platform
during early development; the product is **Aether Tablet**.

## If a document is wrong

Open an issue naming the file. Documentation drift is a bug.