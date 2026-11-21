# Event Bus Semantics

Status: design proposal. No event bus or Shell event stream exists in B1.

## 1. Three event planes

Aether OS must not use one vague "event bus" to mean three different things.

| Plane | Purpose | Durability | Consumer |
|---|---|---|---|
| **A. In-process domain events** | Notify Core modules during/after a command | Not independently durable | Core modules/handlers |
| **B. Durable journal + outbox** | Audit and reliable external publication | Same SQLite transaction as state | Outbox dispatcher, future replay/audit |
| **C. External Shell stream** | Incremental UI updates | Derived from durable outbox; connection-local | Desktop Shell |

**DECISION:** The durable journal is the source for external publication. An
in-process event that was emitted before a rollback is never published.

**FACT:** B1 has `RunEvent` as a wire DTO (`started`, `stage`, `completed`,
`cancelled`, `failed`) with `event_id`, `run_id`, `at_ms`, and provenance. B1
has no event envelope, subscription, sequence, correlation, or transport.

## 2. Event envelope

Proposed internal/outbox envelope:

```json
{
  "event_id": "evt-...",
  "event_type": "task.queued",
  "aggregate_type": "task",
  "aggregate_id": "task-...",
  "sequence": 7,
  "global_sequence": 1042,
  "event_version": 1,
  "at_ms": 1700000000000,
  "correlation_id": "req-...",
  "causation_id": "evt-...",
  "provenance": {
    "kind": "simulated",
    "provider_id": "aether.sim"
  },
  "payload": {}
}
```

Fields:

| Field | Meaning | Required |
|---|---|---|
| `event_id` | Globally unique immutable event identity | yes |
| `event_type` | Stable domain event name | yes |
| `aggregate_type` | Task, session, agent, capability, system | yes |
| `aggregate_id` | Aggregate identity | yes |
| `sequence` | Monotonic per aggregate | yes |
| `global_sequence` | Committed journal order | yes |
| `event_version` | Payload schema version, separate from protocol | yes |
| `at_ms` | Unix epoch milliseconds, `UnixMillis` bounds | yes |
| `correlation_id` | Request/correlation identity, often `RequestId` | when caused by a client command |
| `causation_id` | Prior event that caused this one | when applicable |
| `provenance` | RuntimeProvenance | yes for task/execution events |
| `payload` | Typed domain event payload | yes |

**FACT:** Protocol v1 `RunEvent` carries `event_id`, `run_id`, `at_ms`,
provenance, and a variant payload. It does not carry `aggregate_type`,
`sequence`, `correlation_id`, `causation_id`, or `event_version`.

**DECISION:** The envelope is a transport/internal-journal concern for B2. Do
not pretend it already exists in protocol v1. A future shell stream envelope
must be designed and reviewed before transport implementation.

## 3. Ordering guarantees

**DECISION:**

- Per aggregate: events are totally ordered by `sequence` and delivered in
  order.
- Per committed transaction: journal order is `global_sequence`.
- Per Shell connection: external events are delivered in outbox/global order,
  but only after the client has a valid snapshot baseline.
- No global real-time order is promised across independent aggregate streams
  beyond `global_sequence`.

A client that detects a gap in its own expected sequence must request a fresh
snapshot/resync; it must not guess missing events.

## 4. Delivery semantics

**DECISION: at-least-once for durable external delivery; not exactly-once.**

- The outbox dispatcher may retry after a crash, so duplicate delivery is
  possible.
- Consumers de-duplicate by `event_id`; a repeated event must not repeat a
  side effect.
- The Core does not claim exactly-once delivery anywhere in the product or
  documentation.
- In-process listeners are best-effort notifications after commit; they are not
  the durability mechanism.
- External event loss is not acceptable while a client is connected and within
  the retained stream. If a consumer cannot keep up or reconnects without a
  valid baseline, the protocol must force resync rather than silently skip.

## 5. Slow consumers and backpressure

**DECISION:** Use bounded queues and protect the Core loop.

- The Core must never block a state transaction on a slow Shell socket.
- A bounded per-connection outbound queue; on high-water mark, mark
  `resync_required` and close the stream rather than dropping events silently.
- The durable journal/outbox remains intact; reconnect uses a full snapshot
  baseline and then new events.
- Backpressure is a transport concern, not a reason to block scheduler/state.

**OPEN:** Exact queue sizes and disconnect grace period require load testing.

## 6. Subscription lifecycle

1. Client completes protocol `hello` and exact version handshake.
2. Client requests a snapshot (or receives an initial snapshot according to the
   future transport design).
3. Client subscribes from the snapshot's revision/sequence boundary.
4. Events flow until disconnect or an explicit unsubscribe/shutdown.
5. Disconnect does not imply task cancellation; durable work continues.
6. A new connection starts with a new subscription; it must not assume the old
   socket's outstanding events were delivered.

**OPEN:** Protocol v1 has no subscribe/unsubscribe method or stream envelope;
this is B2 transport scope and must be designed before implementation.

## 7. Restart recovery

```mermaid
sequenceDiagram
    participant DB as SQLite
    participant O as Outbox Dispatcher
    participant C as Core
    participant S as Shell
    C->>DB: recover committed state and pending outbox
    C->>C: mark interrupted sessions/tasks per policy
    C->>O: start dispatcher after ready
    O->>O: claim pending outbox rows
    O-->>S: publish event (at-least-once)
    S->>S: dedupe by event_id
    Note over S: On gap or missing baseline, request snapshot/resync
```

- Pending outbox rows survive restart and are retried.
- An event already committed but not delivered is not lost.
- An event delivered twice is a duplicate, not a second domain transition.
- A task/session marked interrupted by recovery generates explicit failure/
  interruption events; it never silently disappears.

## 8. Event payload mapping

**DECISION:** Internal runtime events are not automatically the B1 `RunEvent`.
Map only the public projection needed by the Shell.

Example mapping:

| Internal event | External `RunEvent` |
|---|---|
| `session.started` | `RunEvent::Started` |
| `session.stage_changed` | `RunEvent::Stage` |
| `session.completed` | `RunEvent::Completed` |
| `session.cancelled` | `RunEvent::Cancelled` |
| `session.failed` | `RunEvent::Failed` |

Internal events for task queueing, capability grants, agent registration, and
storage recovery remain internal until a future protocol exposes them. Do not
invent public events by exposing internal persistence details.

## 9. Consumer failure handling

| Failure | Handling |
|---|---|
| In-process handler fails | Log/record a diagnostic; committed state is already durable; do not roll back just because a non-critical listener failed. |
| Outbox dispatcher crashes | Retry pending rows; `event_id` dedupe. |
| Shell disconnects mid-stream | Close subscription; client resyncs with snapshot on reconnect. |
| Shell cannot keep up | Bounded queue overflow → resync required; no silent loss. |
| Invalid/duplicate event from Core | Consumer rejects/dedupes; protocol-level error, never state patch. |

## 10. Loss policy

- **Durable events:** must not be lost after commit; journal retention policy
  may archive/compact only after audit requirements allow.
- **In-process notifications:** may be lost; they are not authoritative.
- **Connected Shell stream:** may be interrupted; correctness requires resync.
- **Uncommitted commands:** may be unknown after crash; client retries with
  `request_id`; Core returns committed result or conflict.

## 11. Open questions

- **OPEN:** exact external event envelope and subscription protocol.
- **OPEN:** snapshot/revision boundary fields; protocol v1 lacks them.
- **OPEN:** journal/outbox retention and archival.
- **OPEN:** whether future clients may replay events, and from what retention
  window.
- **OPEN:** backpressure thresholds and maximum event batch size.

---

## R1 revision — complete sequence, replay, snapshot, and compaction semantics

> **R1 notice:** The Phase 0 three-plane model and at-least-once decision remain.
> This section supersedes incomplete Phase 0 statements about sequence
> allocation, replay baselines, snapshot identity, and journal deletion.

### R1-04 — Sequence allocation

**DECISION:** Sequence allocation is part of the Core Loop transaction
(see `persistence-recovery.md` R1).

#### Global sequence

- Source: `system_meta.next_global_sequence`, advanced in the same transaction
  by the number of committed events.
- Events in one transaction receive a **contiguous** range in deterministic
  event-ordinal order.
- Rollback rolls back the counter; a committed transaction does not leave a
  hole from rollback.
- A committed global sequence is never reused or renumbered.
- Journal compaction may remove old events; it advances an explicit
  `journal_floor_sequence`, which is not a sequence hole. A replay request below
  the floor requires a snapshot.
- Multi-aggregate transaction: global sequence is the total order; aggregate
  sequences are independent counters. Do not sort by aggregate sequence for a
  whole-transaction journal.

#### Aggregate sequence

- Source: per-aggregate sequence counter, advanced in the same transaction for
  that aggregate's events.
- Contiguous per aggregate within the retained journal; no reuse after rollback.
- Compaction creates missing historical ranges per aggregate, not new gaps in
  newly committed events.
- Consumers use aggregate sequence only for aggregate-local ordering, never as a
  global cursor.

**DECISION:** The journal and outbox rows share the same `event_id`,
`global_sequence`, and event payload in one transaction.

### R1-04 — Snapshot contract

A runtime snapshot has:

| Field | Meaning |
|---|---|
| `snapshot_id` | unique snapshot identity |
| `global_sequence` | last journal sequence included in the snapshot |
| `state_revision` | authoritative state revision at creation |
| `created_at` | creation time (`UnixMillis`) |
| `schema_version` | store/event schema version |
| `protocol_version` | wire contract version (1 currently) |

**DECISION:** Snapshot creation reads from one committed read transaction. It
represents a deterministic transaction boundary; it must not include partially
committed state. The snapshot's `global_sequence` means "no event after this
sequence is reflected" and replay starts at `global_sequence + 1`.

**OPEN:** Protocol v1 `SnapshotResponse` does not carry `snapshot_id`,
`global_sequence`, or `state_revision`. A Shell cannot get this metadata as-is.
A future additive protocol/transport decision is required; until then the safest
recovery is a new snapshot and a fresh event baseline, not patched cache state.

### R1-04 — Replay protocol semantics

When a Shell reconnects:

1. It reports `last_seen_global_sequence` (from a snapshot or prior stream).
2. Core validates it against `journal_floor_sequence` and the current
   `global_sequence`.
3. If the requested range is still retained and contiguous, replay
   `last_seen + 1 .. current` in order, then continue live.
4. If the sequence is older than the floor, unknown, or a gap is detected, send
   a new authoritative snapshot; do not synthesize missing events.
5. After snapshot at `global_sequence = N`, replay starts at `N + 1`; never
   deliver an event already included in the snapshot.
6. Duplicates are allowed; the Shell deduplicates by `event_id`.

**DECISION:** Replay is from the durable journal, not from ephemeral in-process
notifications. A snapshot plus replay cannot be replaced by "best effort" event
guessing.

### R1-04 — Compaction and retention

**DECISION:** Compaction must be conservative, crash-safe, and never remove data
needed by a live snapshot/replay boundary.

Rules:

- Maintain `journal_floor_sequence`, `outbox_floor_sequence`, and retention
  metadata.
- Journal retention: retain at least the configured replay/audit window,
  including events required to reconcile external outcomes. Audit retention may
  exceed replay retention.
- Outbox rows may be deleted only after publication/acknowledgement policy and
  retention; never delete a row still required for retry.
- Consumer cursors: a resumable cursor is bounded by `journal_floor_sequence`.
  A cursor older than the floor is invalid and forces a snapshot.
- Snapshot/event deletion safety: a snapshot at global sequence N is safe only
  if the journal floor is <= N and events after N are retained for replay; do
  not delete events needed to reconstruct a supported snapshot boundary.
- Compaction transaction: update floor/delete in a controlled transaction;
  crash truncates/rolls back; on restart re-derive/verify floors from retained
  rows. A torn compaction must fail closed, not leave an inconsistent floor.

### R1-04 — Delivery and backpressure

- At-least-once delivery; duplicates possible; no exactly-once claim.
- Deduplicate by `event_id`; a replay after snapshot starts at `N+1`.
- Slow consumers use bounded queues; overflow marks `resync_required` and closes
  the stream rather than dropping silently. Core state writes never block on a
  slow consumer.
- Consumer failure: reconnect/replay or snapshot; durable events are not lost
  while within retention.

### R1-04 — Snapshot + replay flow

```mermaid
sequenceDiagram
    participant S as Shell
    participant C as Core
    participant J as Journal
    S->>C: hello + last_seen_global_sequence
    alt range retained
        C->>J: read events (last_seen+1..N)
        C-->>S: snapshot baseline + ordered replay
    else range expired/gap
        C->>J: read committed state at snapshot boundary
        C-->>S: authoritative snapshot(snapshot_id, global_sequence, revision)
        C-->>S: live stream from N+1
    end
    S->>S: dedupe by event_id; reject gap; no state patching from guess
```

### SUPERSEDED

- Phase 0 did not define snapshot identity, replay floor, or compaction safety.
  Those omissions are **SUPERSEDED** by this section.
- Phase 0's phrase "event sequence ordering" without distinguishing global vs
  aggregate sequence is **SUPERSEDED** by the two-sequence model above.

---

## R2 revision — unified transaction sequence semantics

> **R2 notice:** R1 introduced sequence/replay/snapshot/compaction, but its
> wording still allowed ambiguity between transaction rollback and committed
> sequence continuity. This section is the authoritative R2-01 decision. It
> **supersedes** any R1 sentence that suggests non-transactional allocation or
> conflicting rollback rules.

### R2-01 — One sequence rule

**FACT:** The B1 protocol has no sequence field; this is an internal runtime
decision, not an existing wire behavior.

**DECISION:** Both global and aggregate sequences are allocated **inside the
same Core Loop transaction as the state change**, using explicit counters in the
same SQLite database. No counter is allocated before the transaction, by an
in-memory atomic, or by a non-transactional SQLite `AUTOINCREMENT` mechanism.

| Sequence | Source | Allocation | Rollback |
|---|---|---|---|
| `global_sequence` | `system_meta.next_global_sequence` | Reserve a contiguous range for all events in the transaction, ordered by deterministic event ordinal | Counter update rolls back; no committed sequence is consumed |
| `aggregate_sequence` | per-aggregate counter | Reserve contiguous values for that aggregate's events in the transaction | Counter update rolls back; no committed sequence is consumed |

This means:

- **Only committed events participate in continuity guarantees.**
- A rolled-back transaction creates **no permanent committed hole**.
- A committed global sequence range is contiguous; committed aggregate
  sequences are contiguous per aggregate.
- No sequence is reused after commit; a rolled-back value may be assigned later
  because it was never committed.
- A database crash after `COMMIT` leaves the committed state and counters
  together; recovery never reconstructs a counter from a non-transactional
  cache.

### R2-01 — Multiple aggregates in one transaction

**DECISION:** If one transaction writes events for multiple aggregates:

1. All events get one contiguous global range.
2. Their order is the deterministic event ordinal chosen by the Core Loop.
3. Each aggregate's events get its own contiguous aggregate sequence.
4. Global order is the total journal/commit order; aggregate order is local only.

Consumers must not infer cross-aggregate causality from aggregate sequence
alone. Use `correlation_id`/`causation_id` when they are exposed; otherwise use
global sequence for journal order.

### R2-01 — Snapshot boundary

**DECISION:** A snapshot records:

- `snapshot_id`,
- `global_sequence` = the maximum event sequence included in the snapshot,
- `state_revision` = committed state revision,
- `created_at`, `schema_version`, `protocol_version`.

The snapshot is read from one committed database read transaction. Events with
`global_sequence > snapshot.global_sequence` are not included. Replaying from
the snapshot starts at `snapshot.global_sequence + 1`. There is no snapshot that
mixes two commit boundaries.

### R2-01 — Compaction and replay continuity

- Maintain `journal_floor_sequence` as the lowest retained journal sequence.
- Compaction may delete only a prefix below the current floor requirement; it
  must never create an interior committed gap.
- Replay is valid only when:
  - requested `last_seen_global_sequence >= journal_floor_sequence`, and
  - the retained range contains every expected sequence through current.
- If an interior gap is detected (corruption/manual deletion), **do not replay
  across it**; send a fresh authoritative snapshot and start a new baseline.
- Compaction is transactional/idempotent; a crash leaves either the old floor or
  the new floor, never an in-between unverified state. On startup, verify
  `floor <= min(retained)` and contiguity before accepting replay.
- Outbox rows use the same event sequence values; deleting outbox rows does not
  renumber the journal.

### R2-01 — Explicitly rejected alternatives

| Alternative | Why rejected |
|---|---|
| In-memory atomic sequence outside the DB transaction | A crash after sequence allocation but before commit creates a permanent hole and can reorder events relative to commit. |
| SQLite `AUTOINCREMENT`/rowid as the protocol sequence | Rollback and deletion semantics are not a business sequence contract; sequence gaps/reuse rules would differ from aggregate sequence. |
| Separate counters with different rollback behavior | Forces consumers to reason about two conflicting continuity models. |
| Gap-free requirement across compaction | Historical deletion necessarily removes values; use a floor and snapshot instead of pretending the prefix still exists. |

### R2-01 — Verification requirements (implementation phase, OPEN)

- Crash test at each transaction phase: sequence counter unchanged on rollback,
  committed range contiguous.
- Multi-aggregate transaction test: global contiguous, aggregate per-ID
  contiguous, deterministic order.
- Snapshot/replay boundary test: no event <= snapshot sequence replayed; no gap
  accepted silently.
- Compaction fault test: crash before/after floor update; no interior gap.

---

## R2.1 revision — exact replay floor boundary

> **R2.1 notice:** R2 said replay is valid only when
> `last_seen >= journal_floor` and retained contiguous. That was too strict at
> the boundary: a client that has consumed exactly `journal_floor - 1` is
> aligned with the retained journal. This section **clarifies** the boundary.
> It does not change the R2 transactional sequence allocation model.

### Definitions

```text
journal_floor_sequence  = lowest event sequence still retained
journal_last_sequence   = highest committed event sequence
last_seen_sequence      = client-reported last event it has applied
requested_start         = last_seen_sequence + 1
```

`journal_floor_sequence` is a watermark, not the sequence of a required event.
If the journal is empty, `journal_floor_sequence = journal_last_sequence + 1`
(equivalently, the next global sequence to be allocated). Before any event,
both the empty-journal invariants are `last = 0` and `floor = 1`.

### Exact replay matrix

| Condition | Result |
|---|---|
| `last_seen == journal_floor - 1` | **Valid boundary.** Replay starts at `journal_floor`; all retained events from floor..last are delivered. If the journal is empty, replay is empty. |
| `last_seen >= journal_floor` and `last_seen < journal_last` | Replay `last_seen+1 .. journal_last` in order. |
| `last_seen == journal_last` | Valid; no replay; go/continue live. |
| `last_seen < journal_floor - 1` | Required range was compacted; **snapshot required**. |
| `last_seen > journal_last` | Invalid/ahead-of-Core or corrupt state; **snapshot required** (or protocol error if the peer claims a future sequence). |
| Missing/unknown `last_seen` | Snapshot required. |
| Requested retained range has an interior sequence gap | **Snapshot required**; never skip the gap. |
| Journal corrupted/unreadable for the range | Snapshot/fail closed; no partial replay. |

**DECISION:** A snapshot at `global_sequence = N` establishes a client state
boundary. Replay starts at `N + 1`. If `N < journal_floor - 1`, the snapshot is
too old and a newer snapshot is required. If `N == journal_floor - 1`, replay
may use the retained range.

### Empty journal and full compaction

- **Empty journal:** `floor = last + 1`. A client with `last_seen == floor - 1`
  (for example 0 before any event) is at the valid boundary and replay yields no
  events. A fresh client with no snapshot still receives an authoritative
  snapshot before live events; "empty replay" is not a substitute for initial
  state.
- **Complete compaction:** after compacting all currently retained events, the
  floor advances to the next unassigned sequence (`floor = last + 1`). A client
  with `last_seen == floor - 1` (the last compacted event) has a complete local
  baseline and may receive no historical events. A client with any older
  `last_seen` must receive a snapshot.
- **Replay watermark after compaction:** the minimum accepted `last_seen` without
  a snapshot becomes `journal_floor - 1`. The last-committed watermark remains
  `journal_last`. Compaction never renumbers events and never creates an interior
  gap.
- **Snapshot after complete compaction:** the snapshot's `global_sequence` must
  be at least `journal_last` for the current state boundary; restarting live
  replay at `global_sequence + 1` remains valid.

### Interior gap/corruption

**DECISION:** Any detected interior gap (missing/duplicate out-of-order sequence,
corrupt journal row, failed contiguity check) invalidates continuous replay for
that range. The Core must send a new authoritative snapshot and start a new
baseline; it must not synthesize missing events or skip the gap.

### Mermaid: boundary decision

```mermaid
flowchart TD
    A[Client reports last_seen] --> B{last_seen > last?}
    B -->|yes| S[Snapshot/reset]
    B -->|no| C{last_seen < floor - 1?}
    C -->|yes| S
    C -->|no| D[Replay from last_seen + 1]
    D --> E{range contiguous and readable?}
    E -->|no| S
    E -->|yes| F[Deliver replay then live]
    S --> G[Snapshot baseline; live from snapshot_global_sequence + 1]
```

### Superseded wording

**SUPERSEDED:** R2's statement that replay requires `last_seen >= floor` is
superseded by the exact boundary above. `last_seen == floor - 1` is valid and
does not require a snapshot. The R2 transaction sequence allocation decision is
unchanged.

---

## R2.2 review — event/replay interaction with dispatch acceptance

**DECISION:** R2.2 does not change R2.1 replay-floor semantics or sequence
allocation. Dispatch acceptance/send-start/receipt events are normal Core Loop
journalled events in the same transaction model:

- acceptance/audit events receive the transaction's global/aggregate sequences;
- they are persisted/outboxed with the state records;
- they do not create a second delivery or ordering domain;
- event delivery remains at-least-once with `event_id` dedupe; no exactly-once
  external execution claim.

**FACT:** The replay boundary remains `last_seen == floor - 1` valid,
`last_seen < floor - 1` snapshot, empty/full compaction `floor = last + 1`.

---

## R2.3 review — dispatch events and replay

**DECISION:** R2.3 does not change R2.1 replay-floor semantics or sequence
allocation. Provisional acceptance, BeginSend, receipts, and reconciliation are
normal Core Loop journalled events:

- they receive the transaction's global/aggregate sequences;
- they are persisted with state/outbox atomically;
- at-least-once delivery + `event_id` dedupe remains;
- no exactly-once external execution claim.

**FACT:** Replay boundary remains `last_seen == floor - 1` valid; older requires
snapshot; interior gap/corruption requires snapshot; compaction floor unchanged.

---

## R2.4 review — gate/receipt/reconciliation events

**DECISION:** R2.4 does not change R2.1 replay-floor or sequence semantics.
Gate activation/fencing, BeginSend, receipt, late-evidence, and reconciliation
transitions are normal Core Loop journalled events:

- same transaction sequence allocation;
- same journal/outbox consistency;
- at-least-once delivery + `event_id` dedupe;
- no exactly-once external execution claim;
- old-generation receipts are auditable late/orphan evidence, not new send
  authority.

**FACT:** Replay remains valid at `last_seen == floor - 1`; older requires a
snapshot; interior gap/corruption requires snapshot; compaction semantics
unchanged.

---

## R2.5 review — identity, cancellation, and provider evidence events

**DECISION:** R2.5 does not change R2.1 replay-floor/compaction semantics or
sequence allocation. Gate registration/activation, cancellation, external
outcome, provider contract invalidation, late receipt, and reconciliation are
normal Core Loop journalled events:

- same global/aggregate sequence transaction;
- same journal/outbox consistency;
- at-least-once delivery + `event_id` dedupe;
- no exactly-once external execution claim.

**FACT:** Replay floor remains: `last_seen == floor - 1` valid; older requires
snapshot; interior gap/corruption requires snapshot.
