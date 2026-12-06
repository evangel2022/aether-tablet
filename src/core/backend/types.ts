/**
 * Task backend abstraction (P0-3).
 *
 * The React UI and the task engine depend on this interface, never on a
 * concrete transport. Two implementations exist:
 *
 * - `DemoBackend`     — the browser-local deterministic demo store (default)
 * - `RustCoreBackend` — the real loopback HTTP client for the Rust Host
 *
 * Both speak the single authoritative Task contract from P0-2
 * (`aether_protocol::TaskSnapshot` → `@/core/protocol`). A backend must never
 * define its own Task shape.
 */

import type { TaskSnapshot } from '@/core/generated/protocol';

/* -------------------------------------------------------------------------- */
/*  Typed failures                                                            */
/* -------------------------------------------------------------------------- */

/**
 * Every failure a backend can produce is one of these kinds.
 *
 * The distinction matters: a caller must be able to tell "the Host is not
 * running" apart from "the task does not exist" without string matching, and
 * must never mistake a failure for an empty-but-successful result.
 */
export type TaskBackendErrorKind =
  | 'NetworkUnavailable'
  | 'HttpError'
  | 'NotFound'
  | 'Conflict'
  /** The request was understood but cannot be applied (HTTP 422). */
  | 'Unprocessable'
  | 'InvalidResponse'
  | 'ProtocolViolation';

export interface TaskBackendErrorDetail {
  /** HTTP status, when a response was actually received. */
  status?: number;
  /** Stable machine code from the Host error body, when present. */
  code?: string;
  /** Non-sensitive diagnostic message. Never contains credentials. */
  message?: string;
  /** Underlying cause, for logging/tests only. */
  cause?: unknown;
}

export class TaskBackendError extends Error {
  readonly kind: TaskBackendErrorKind;
  readonly status?: number;
  readonly code?: string;
  readonly cause?: unknown;

  constructor(kind: TaskBackendErrorKind, detail: TaskBackendErrorDetail = {}) {
    super(detail.message ?? kind);
    this.name = 'TaskBackendError';
    this.kind = kind;
    this.status = detail.status;
    this.code = detail.code;
    this.cause = detail.cause;
  }

  /** Whether retrying the identical call could plausibly succeed. */
  get retryable(): boolean {
    return this.kind === 'NetworkUnavailable';
  }
}

/* -------------------------------------------------------------------------- */
/*  Request / response shapes                                                 */
/* -------------------------------------------------------------------------- */

/** Input accepted by every backend's `create`. */
export interface CreateTaskRequest {
  /** Client-chosen Task identity. Must be unique within the Host store. */
  taskId: string;
  /** Client-chosen run identity for this Task. */
  runId: string;
  agentId: string;
  title: string;
  /**
   * The user's free-text description (P1-3A-12).
   *
   * Optional: a Task may be described by its title alone. It is stored by the
   * Core and later reaches an executor as *context*, never as an instruction.
   * An empty value is sent as empty, never omitted-then-invented.
   */
  description?: string;
  /** Stable idempotency key: the same key with the same payload replays. */
  idempotencyKey: string;
  /** Stable request identity used for command correlation. */
  requestId: string;
}

/** Filtering accepted by `list`. Mirrors the Host query parameters. */
export interface TaskListQuery {
  status?: TaskSnapshot['status'];
  limit?: number;
  cursor?: string;
}

/**
 * A Task list page.
 *
 * Returned as a page (not a bare array) because the Host reports
 * `system_revision`, `has_more` and `next_cursor` alongside the items; dropping
 * them would lose information the contract makes available.
 */
export interface TaskListPage {
  system_revision: number;
  items: TaskSnapshot[];
  has_more: boolean;
  next_cursor?: string | null;
  total: number;
}

/**
 * One durable event from the Host task journal, as reported by
 * `GET /api/v1/tasks/{id}/events`.
 *
 * P0-6: `detail` is the Host's typed envelope. For event types the Host has a
 * dedicated decoder for it carries a `kind` discriminator; for everything else
 * (including the `task.execution_step` events the Runtime writes) it carries
 * `{ kind: 'unsupported', event_type, schema_version, raw_payload }`. A caller
 * must therefore treat `raw_payload` as opaque JSON and never assume a shape.
 */
export interface TaskEventRecord {
  event_id: string;
  event_type: string;
  aggregate_sequence: number;
  global_sequence: number;
  created_at_ms: number;
  detail: unknown;
}

/* -------------------------------------------------------------------------- */
/*  AgentRun recovery projection (P1-2E-B2-6)                                 */
/* -------------------------------------------------------------------------- */

/**
 * The stored recovery marker of an AgentRun.
 *
 * `outcome_unknown` means the run's outcome could not be established and a
 * person has to decide. `retry_authorized` records that a person authorized a
 * retry. The Core may also store a marker this build does not know; treat any
 * other value as "not one we can act on" rather than mapping it to `null`.
 */
export type AgentRunRecoveryState =
  | 'outcome_unknown'
  | 'retry_authorized'
  | (string & {});

/**
 * One AgentRun as reported by `GET /api/v1/agent-runs/{id}` and
 * `GET /api/v1/tasks/{id}/agent-runs`.
 *
 * Mirrors the Host's `AgentRunView` JSON exactly. `recovery_state` and
 * `attempt_id` are the P1-2E-B2-6 additions: they are the only fields that tell
 * a caller whether the run is merely finished or is waiting for a person.
 */
export interface AgentRunSnapshot {
  agent_run_id: string;
  task_id: string;
  status: string;
  revision: number;
  cancel_requested: boolean;
  created_at_ms: number;
  updated_at_ms: number;
  started_at_ms: number | null;
  finished_at_ms: number | null;
  failure_code: string | null;
  metadata_json: string;
  /** `null` when no recovery decision is pending. */
  recovery_state: AgentRunRecoveryState | null;
  /** The attempt the run currently names, if any. */
  attempt_id: string | null;
}

/** A page of AgentRuns for one Task (`GET /api/v1/tasks/{id}/agent-runs`). */
export interface AgentRunListPage {
  items: AgentRunSnapshot[];
  truncated: boolean;
}

/**
 * Who recorded a recovery decision.
 *
 * `automatic` is startup recovery acting on its own; `human` is an operator
 * decision submitted through the recovery endpoint. This says nothing about
 * *who* the operator is — the Host authenticates a session, not a person.
 */
export type RecoveryDecisionActor = 'automatic' | 'human' | (string & {});

/**
 * One recorded recovery decision
 * (`GET /api/v1/agent-runs/{id}/recovery-history`).
 *
 * Field-for-field the `agent_run_recovery` row. `evidence_json` is the raw
 * recorded string: it is opaque evidence, not verified fact, and must never be
 * rendered as markup.
 */
export interface RecoveryDecisionRecord {
  recovery_id: string;
  attempt_id: string | null;
  from_status: string;
  to_status: string;
  actor: RecoveryDecisionActor;
  decision: string;
  reason: string;
  /** Raw evidence JSON exactly as stored, or `null` when none was recorded. */
  evidence_json: string | null;
  /**
   * The stored operator string, e.g. `system:startup_recovery` or
   * `local-session`. Never a user identity — see the Host's `LOCAL_OPERATOR`.
   */
  operator: string;
  from_revision: number;
  decided_at_ms: number;
}

/** The recovery decision history of one AgentRun, newest first. */
export interface AgentRunRecoveryHistory {
  agent_run_id: string;
  task_id: string;
  /** Newest first, at most 100 entries. */
  decisions: RecoveryDecisionRecord[];
  /** True when the history hit the read cap and is therefore incomplete. */
  truncated: boolean;
}

/**
 * P1-3A-3-B2: the delivered result of one AgentRun.
 *
 * Mirrors `GET /api/v1/agent-runs/{id}/result` exactly. `content` is what the
 * runtime actually committed; `digest` is the sha256 of those exact bytes, so a
 * reader can verify the text rather than trusting it.
 *
 * `executor_kind` is the one field a UI MUST NOT ignore: `deterministic` means
 * no model produced this text. `model_id` is `null` in that case.
 */
export interface AgentResultSnapshot {
  result_id: string;
  agent_run_id: string;
  task_id: string;
  attempt_id: string;
  /** `complete`, `partial`, `failed` or `empty`. */
  result_status: AgentResultStatus;
  /** `text`, `markdown` or `json`. */
  content_kind: AgentResultContentKind;
  content: string;
  /** `sha256:<hex>` over the exact UTF-8 bytes of `content`. */
  digest: string;
  /** `verified`, `unverified` or `rejected`. */
  verification: AgentResultVerification;
  /** `deterministic` or `llm`. */
  executor_kind: AgentResultExecutorKind;
  /** Always `null` when `executor_kind` is `deterministic`. */
  model_id: string | null;
  /**
   * P1-3A-4: where the content came from, parsed from the stored provenance.
   *
   * A model delivery names its provider, model, token counts and latency; a
   * deterministic one names only its fixed provider. Absent fields mean the
   * provider did not report them -- the UI must show nothing rather than a zero.
   */
  provenance: AgentResultProvenance;
  created_at_ms: number;
}

/** Parsed `provenance_json`. Every field is optional: providers differ. */
export interface AgentResultProvenance {
  /** `openai`, `deepseek`, `ollama`, or the deterministic provider id. */
  provider?: string;
  /** The model the provider actually used. */
  model?: string;
  /** Caller-side request identity. Never a credential. */
  request_id?: string;
  input_tokens?: number;
  output_tokens?: number;
  latency_ms?: number;
  /** `deterministic` or `llm`, as recorded by the runtime. */
  executor?: string;
}

export type AgentResultStatus = 'complete' | 'partial' | 'failed' | 'empty';
export type AgentResultContentKind = 'text' | 'markdown' | 'json';
export type AgentResultVerification = 'verified' | 'unverified' | 'rejected';
export type AgentResultExecutorKind = 'deterministic' | 'llm';
/** A page of Task journal events. */
export interface TaskEventPage {
  task_id: string;
  events: TaskEventRecord[];
}

/**
 * The backend contract.
 *
 * All methods reject with {@link TaskBackendError}; none returns an empty
 * success to hide a failure.
 */
export interface TaskBackend {
  /** Stable identifier used for diagnostics and for backend assertions. */
  readonly kind: 'demo' | 'core';

  create(request: CreateTaskRequest): Promise<TaskSnapshot>;
  list(query?: TaskListQuery): Promise<TaskListPage>;
  get(taskId: string): Promise<TaskSnapshot>;

  /**
   * Read the durable journal events for one Task.
   *
   * Optional: a backend that has no journal must omit it rather than return an
   * empty list, so a caller can tell "no events" from "cannot read events".
   */
  events?(taskId: string, limit?: number): Promise<TaskEventPage>;

  /**
   * Cancel a Task: `queued|running -> cancelled`.
   *
   * This is the Host's only user-reachable termination command. It is
   * revision-checked and idempotent exactly like every other transition, so a
   * stale or duplicated request is rejected rather than applied twice.
   *
   * Optional: a backend without it omits the method rather than pretending to
   * have cancelled something.
   */
  cancel?(
    taskId: string,
    expectedRevision: number,
    idempotencyKey: string,
    requestId: string,
  ): Promise<TaskSnapshot>;

  /**
   * List the AgentRuns of one Task, oldest first (P1-2E-B2-6).
   *
   * Read-only. Each item carries `recovery_state`, which is how a UI tells a
   * finished run from one waiting for a person.
   *
   * Optional: a backend with no AgentRun concept omits it rather than returning
   * an empty list, so a caller can tell "no runs" from "cannot list runs".
   */
  agentRuns?(taskId: string, limit?: number): Promise<AgentRunListPage>;

  /**
   * Read one AgentRun, including its recovery projection (P1-2E-B2-6).
   *
   * Read-only. Optional for the same reason as `agentRuns`.
   */
  agentRun?(agentRunId: string): Promise<AgentRunSnapshot>;

  /**
   * Read the recorded recovery decisions of one AgentRun (P1-2E-B2-7).
   *
   * Read-only: it never submits a decision. A run with no decisions resolves to
   * an empty list, not an error. Optional for the same reason as `agentRuns`.
   */
  agentRunRecoveryHistory?(agentRunId: string): Promise<AgentRunRecoveryHistory>;

  /**
   * Read the delivered result of one AgentRun (P1-3A-3-B2).
   *
   * Read-only. Resolves to `null` when the run has no delivery — that is a
   * normal state (a failed run, or one that completed before results existed),
   * not an error. A transport failure rejects with `TaskBackendError`; a UI must
   * show those two cases differently and must never substitute placeholder text
   * for either.
   */
  agentRunResult?(agentRunId: string): Promise<AgentResultSnapshot | null>;

  /**
   * Create one AgentRun beneath an existing Task (P1-3A-8).
   *
   * A run starts at `created` / revision 1. Creating it executes nothing: the
   * scheduler only picks up runs that reach `ready`, so this call is safe on its
   * own and a caller that stops here has spent no model tokens.
   *
   * The Host enforces one *active* run per Task (any status outside
   * `completed|failed|cancelled`). A second create beneath a Task that already
   * has an unfinished run is refused with `Conflict` and the existing run id --
   * that is the backstop behind the caller's own duplicate guard, not a
   * replacement for it.
   *
   * Optional: a backend with no AgentRun concept omits both this and
   * `submitAgentRun`, and a caller must treat the absence as "cannot execute",
   * never as "already executed".
   */
  createAgentRun?(
    taskId: string,
    agentRunId: string,
    metadataJson?: string,
  ): Promise<AgentRunSnapshot>;

  /**
   * Submit one AgentRun for execution (P1-3A-8).
   *
   * Drives `created -> planning -> ready`. Once the run is `ready` the Runtime
   * Loop schedules it and a real executor may be invoked, so this is the call
   * that can cost money. It is revision-checked: a stale `expectedRevision`
   * is refused with `Conflict` rather than applied, which is what makes an
   * accidental double submit harmless instead of duplicated.
   *
   * Submitting an already-submitted run is a no-op that returns the current run;
   * it never dispatches a second execution.
   *
   * Optional, together with `createAgentRun`.
   */
  submitAgentRun?(
    agentRunId: string,
    expectedRevision: number,
  ): Promise<AgentRunSnapshot>;

  /**
   * Request the cancellation of one AgentRun (P1-3A-32).
   *
   * Records the *intent* only. The Host forwards `expectedRevision` to the Core,
   * which sets `cancel_requested` and bumps the revision; it deliberately does
   * NOT move the status. Reaching `cancelled` is the attempt's own terminal
   * outcome, committed by the Runtime once the executor has stopped. A caller
   * must therefore treat a successful response as "stop requested", never as
   * "stopped" -- the declared field to read is `cancel_requested`, and `status`
   * may still be `running`.
   *
   * Revision-checked: a stale `expectedRevision` is refused with `Conflict`
   * rather than applied, so a double click cannot turn into a second intent.
   *
   * Optional, like `createAgentRun`/`submitAgentRun`. A caller that finds it
   * absent must treat the backend as unable to cancel and say so; it must never
   * report a cancellation it did not perform.
   */
  cancelAgentRun?(
    agentRunId: string,
    expectedRevision: number,
  ): Promise<AgentRunSnapshot>;

  /* ---- P1-5C: the conversation surface -------------------------------- */
  //
  // Every method below is optional for the same reason the AgentRun methods
  // are: a backend that cannot serve them (the demo one) must be able to say so,
  // and a caller that finds one absent must report the feature as unavailable
  // instead of inventing a conversation locally.

  /** Every conversation, most recently touched first. */
  conversations?(): Promise<ConversationListPage>;

  /** Create a conversation. `title` may be empty until something names it. */
  createConversation?(conversationId: string, title: string): Promise<ConversationSnapshot>;

  /** One conversation. */
  conversation?(conversationId: string): Promise<ConversationSnapshot>;

  /** The messages of one conversation, oldest first. */
  messages?(conversationId: string): Promise<MessageListPage>;

  /** Append a user message. */
  appendMessage?(
    conversationId: string,
    messageId: string,
    content: string,
  ): Promise<MessageSnapshot>;

  /**
   * Bind an AgentRun to the conversation and the message that asked for it.
   *
   * This is the association the whole delivery rests on: without it a run has no
   * chat to answer into.
   */
  attachAgentRun?(
    agentRunId: string,
    conversationId: string,
    originatingMessageId: string | null,
  ): Promise<{ agent_run_id: string; conversation_id: string; originating_message_id: string | null }>;

  /**
   * Commit one delivery: the assistant message and its files.
   *
   * Idempotent at the Core: a second call for the same run returns the rows that
   * already exist rather than writing a second answer. The call takes the already
   * validated `{agent_run_id, message_id, content, artifacts}` body.
   */
  deliverConversation?(
    path: string,
    payload: unknown,
  ): Promise<{ message: MessageSnapshot; artifacts: ArtifactSnapshot[]; already_delivered: boolean }>;

  /**
   * Every file delivered into one conversation, oldest first.
   *
   * Each entry names the message it was delivered with, which is what lets a
   * chat put a file under the request that produced it -- and what makes the
   * file cards survive a reload: the association is read back from the Host,
   * not remembered in the page.
   */
  conversationArtifacts?(conversationId: string): Promise<ArtifactSnapshot[]>;

  /** Metadata of one delivered file. */
  artifact?(artifactId: string): Promise<ArtifactSnapshot>;

  /**
   * Download one delivered file.
   *
   * Returns the raw bytes and the response headers. The caller verifies the
   * digest; this method deliberately does not, so a corrupted payload is reported
   * by whoever asked for it rather than being silently accepted here.
   */
  downloadArtifact?(artifactId: string): Promise<{ bytes: ArrayBuffer; headers: Headers }>;

  /**
   * Delete a Task permanently (P1-8-2 surface, reachable from the UI).
   *
   * This is not `cancel`: cancel moves a Task to a terminal state it keeps, while
   * delete removes the Task and everything that hung off it. The Host refuses it
   * for a Task that is still `queued`, `running` or `review` -- those must be
   * cancelled first -- and it is revision-checked and idempotent exactly like the
   * other transitions, so a duplicated request replays its first result rather
   * than deleting twice.
   *
   * Optional: a backend without deletion omits the method rather than pretending
   * to have deleted something.
   */
  deleteTask?(
    taskId: string,
    expectedRevision: number,
    idempotencyKey: string,
    requestId: string,
  ): Promise<TaskDeleteResult>;

  /**
   * Delete a conversation and everything it exclusively owns.
   *
   * The Core decides the scope inside one transaction: its messages, its runs,
   * the Tasks only that chat owns, and any delivered files (which are then queued
   * for the cleanup worker). A Task another conversation also names is never
   * touched, and a chat holding a Task that is still schedulable is refused.
   *
   * Conversations carry no revision, so the request names only the idempotency
   * key and the request id.
   */
  deleteConversation?(
    conversationId: string,
    idempotencyKey: string,
    requestId: string,
  ): Promise<ConversationDeleteResult>;
}

/* -------------------------------------------------------------------------- */
/*  Deletion results                                                          */
/* -------------------------------------------------------------------------- */

/**
 * What the Host reports after a successful Task delete.
 *
 * The Task itself is gone, so this carries its id and the outcome rather than a
 * snapshot. `replayed` distinguishes a first commit from an idempotent replay,
 * which is what lets the UI treat both as success without guessing.
 */
export interface TaskDeleteResult {
  taskId: string;
  outcome: 'committed';
  replayed: boolean;
}

/**
 * What the Host reports after a successful conversation delete.
 *
 * The counts are the Host's own account of what the transaction removed. They are
 * shown to the user as confirmation that the cascade did what the dialog
 * promised -- in particular `queuedCleanups`, which says how many files went to
 * the cleanup worker instead of being unlinked inline.
 */
export interface ConversationDeleteResult {
  conversationId: string;
  outcome: 'deleted';
  deletedMessages: number;
  deletedRuns: number;
  deletedResults: number;
  deletedRecoveries: number;
  deletedArtifacts: number;
  /** Tasks this conversation exclusively owned; they are gone too. */
  deletedTaskIds: string[];
  /** Files handed to the cleanup worker. Zero when the chat carried no files. */
  queuedCleanups: number;
}

/* -------------------------------------------------------------------------- */
/*  Shared helpers                                                            */
/* -------------------------------------------------------------------------- */

/**
 * Map an HTTP status to the matching typed error kind.
 *
 * P1-2E-B2-6: `422` gets its own kind. The Host uses it for "the request was
 * understood but cannot be applied" -- a recovery decision refused for want of
 * evidence, or for a status that cannot reach the requested one. Folding it into
 * `HttpError` would tell a caller "something went wrong on the server" when the
 * truth is "this run cannot be decided that way".
 */
export function errorKindForStatus(status: number): TaskBackendErrorKind {
  if (status === 404) return 'NotFound';
  if (status === 409) return 'Conflict';
  if (status === 422) return 'Unprocessable';
  return 'HttpError';
}

/**
 * Build a `TaskBackendError` from an already-parsed Host error body.
 *
 * The Host emits `{ error: { code, message, retryable, detail? } }`. Only the
 * machine code is retained; the human message is derived locally so a backend
 * never injects remote text into the UI or logs.
 */
export function errorFromHostBody(status: number, body: unknown): TaskBackendError {
  let code: string | undefined;
  if (typeof body === 'object' && body !== null && 'error' in body) {
    const envelope = (body as { error?: unknown }).error;
    if (typeof envelope === 'object' && envelope !== null && 'code' in envelope) {
      const raw = (envelope as { code?: unknown }).code;
      if (typeof raw === 'string') code = raw;
    }
  }
  const kind = errorKindForStatus(status);
  return new TaskBackendError(kind, {
    status,
    code,
    message: code ? `${kind} (${code})` : kind,
  });
}

/* -------------------------------------------------------------------------- */
/*  P1-5C: conversations, messages and artifacts                              */
/* -------------------------------------------------------------------------- */

/**
 * One conversation, exactly as `GET /api/v1/conversations` returns it.
 *
 * `title` is `''` when the chat has no title yet. It is never invented: the
 * conversation exists from the moment a user types, which is before anything
 * could summarise it.
 */
export interface ConversationSnapshot {
  conversation_id: string;
  title: string;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface ConversationListPage {
  items: ConversationSnapshot[];
}

/** Who wrote a message. `assistant` messages are deliveries from a run. */
export type MessageRole = 'user' | 'assistant' | 'system';

export interface MessageSnapshot {
  message_id: string;
  conversation_id: string;
  role: MessageRole;
  content: string;
  /** The run that produced an assistant delivery; `null` for user messages. */
  agent_run_id: string | null;
  created_at_ms: number;
}

export interface MessageListPage {
  conversation_id: string;
  items: MessageSnapshot[];
}

/**
 * One delivered file.
 *
 * Deliberately carries no storage key and no path: a caller addresses a payload
 * by `artifact_id` and the Host resolves it. `digest` is `sha256:<hex>` over the
 * exact bytes, so a client can verify what it downloaded.
 */
export interface ArtifactSnapshot {
  artifact_id: string;
  agent_run_id: string;
  originating_message_id: string | null;
  filename: string;
  media_type: string;
  size_bytes: number;
  digest: string;
  created_at_ms: number;
}

