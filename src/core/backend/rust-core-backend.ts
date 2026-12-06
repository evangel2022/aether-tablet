/**
 * `RustCoreBackend` — the real loopback HTTP client for the Rust Host.
 *
 * Transport rules this class guarantees:
 *
 * - It talks only to a loopback origin. A non-loopback base URL is refused at
 *   construction, so this can never become a remote API client.
 * - It authenticates exactly like the Host requires: `GET /api/v1/health`,
 *   then `POST /api/v1/bootstrap` for a per-process bearer token. The token is
 *   held in memory only and is never logged, never placed in a URL and never
 *   persisted.
 * - Every Task body is parsed by the P0-2 contract parsers
 *   (`parseTaskSnapshot`), so an unexpected shape is a `ProtocolViolation`
 *   rather than a silently accepted object.
 * - Every failure becomes a typed `TaskBackendError`; a network failure never
 *   becomes an empty list, and there is no fallback to the demo store.
 */

import { parseTaskSnapshot } from '@/core/protocol';
import type { TaskSnapshot } from '@/core/generated/protocol';
import {
  TaskBackendError,
  errorFromHostBody,
  type AgentRunListPage,
  type AgentRunRecoveryHistory,
  type AgentRunRecoveryState,
  type AgentRunSnapshot,
  type AgentResultContentKind,
  type AgentResultProvenance,
  type AgentResultExecutorKind,
  type AgentResultSnapshot,
  type AgentResultStatus,
  type AgentResultVerification,
  type CreateTaskRequest,
  type RecoveryDecisionRecord,
  type TaskBackend,
  type TaskDeleteResult,
  type TaskEventPage,
  type TaskEventRecord,
  type TaskListPage,
  type TaskListQuery,
  ArtifactSnapshot,
  ConversationDeleteResult,
  ConversationListPage,
  ConversationSnapshot,
  MessageListPage,
  MessageSnapshot,
} from './types';

/** Default loopback Host origin. Matches the Rust Host default port. */
export const DEFAULT_CORE_ORIGIN = 'http://127.0.0.1:48712';

/**
 * Use the page's own origin: send relative paths instead of an absolute URL.
 *
 * The desktop shell serves the UI and reverse-proxies `/api/*` on one port, so
 * a relative request stays same-origin. A cross-port absolute URL is
 * `Sec-Fetch-Site: same-site`, which the Host refuses, and JavaScript cannot
 * repair it because `Sec-Fetch-*` are forbidden header names. Callers that talk
 * to a standalone Host keep passing an absolute loopback origin instead.
 */
export const SAME_ORIGIN = '';

export interface RustCoreBackendOptions {
  /**
   * Host origin, e.g. `http://127.0.0.1:48712`, or `SAME_ORIGIN` to call
   * whatever origin served the page.
   */
  origin?: string;
  /** Injected for tests; defaults to the global `fetch`. */
  fetchImpl?: typeof fetch;
  /** Per-request timeout in milliseconds. */
  timeoutMs?: number;
  /**
   * P1-2E-B2-8.1: returns the local operator display name, or `''` when unset.
   *
   * Provided as a callback rather than a value so a name changed in settings
   * takes effect on the next request without rebuilding the backend. It is a
   * label for the audit trail, never a credential.
   */
  operatorName?: () => string;
  /**
   * AETHER-LOCAL-IDENTITY-2B: returns the live login session id, or `null`.
   *
   * The Host requires `X-Aether-Session` on bootstrap and on every business
   * request. The id is held by the Tauri shell (`auth_get_state` / `auth_login`)
   * and mirrored here in memory only -- see `auth_ipc.rs` for why it crosses the
   * IPC boundary at all.
   */
  sessionProvider?: () => string | null;
}

/** True when the URL host resolves to a loopback name/address. */
export function isLoopbackOrigin(origin: string): boolean {
  try {
    const url = new URL(origin);
    if (url.protocol !== 'http:') return false;
    return (
      url.hostname === '127.0.0.1' ||
      url.hostname === 'localhost' ||
      url.hostname === '[::1]' ||
      url.hostname === '::1'
    );
  } catch {
    return false;
  }
}

interface BootstrapResponse {
  session_token: string;
  token_type: string;
  api_version: number;
  origin: string;
}

export class RustCoreBackend implements TaskBackend {
  readonly kind = 'core' as const;

  private readonly origin: string;
  private readonly fetchImpl: typeof fetch;
  private readonly timeoutMs: number;
  /**
   * P1-2E-B2-8.1: returns the local operator display name, or `''` when unset.
   *
   * A LABEL ONLY. It is sent so the audit trail can record what the person at
   * this machine called themselves; it never authorises anything and is never
   * treated as an identity.
   */
  private readonly operatorName: (() => string) | null;
  /** AETHER-LOCAL-IDENTITY-2B: the live login session id, or `null`. */
  private readonly sessionProvider: (() => string | null) | null;
  private token: string | null = null;
  private bootstrap: Promise<string> | null = null;

  constructor(options: RustCoreBackendOptions = {}) {
    const origin = options.origin ?? DEFAULT_CORE_ORIGIN;
    // `SAME_ORIGIN` is the one non-loopback value allowed: it names no host at
    // all, so the request goes to the origin that served the page and inherits
    // that origin's security context rather than widening it.
    if (origin !== SAME_ORIGIN && !isLoopbackOrigin(origin)) {
      throw new TaskBackendError('NetworkUnavailable', {
        message: `refusing non-loopback core origin: ${origin}`,
      });
    }
    // Normalise away a trailing slash so path joins are unambiguous.
    this.origin = origin.replace(/\/+$/, '');
    // IMPORTANT: `window.fetch` must keep its `window` receiver. Storing the bare
    // function and invoking it as `this.fetchImpl(...)` throws
    // `TypeError: Illegal invocation` in browsers, which would surface as a
    // misleading NetworkUnavailable. Bind it (or wrap an injected implementation).
    const injected = options.fetchImpl;
    this.fetchImpl = injected ? injected.bind(globalThis) : globalThis.fetch.bind(globalThis);
    this.timeoutMs = options.timeoutMs ?? 10_000;
    this.operatorName = options.operatorName ?? null;
    this.sessionProvider = options.sessionProvider ?? null;
  }

  /* ---------------------------------------------------------------------- */
  /*  Public API                                                            */
  /* ---------------------------------------------------------------------- */

  async create(request: CreateTaskRequest): Promise<TaskSnapshot> {
    const body = await this.send('POST', '/api/v1/tasks', {
      task_id: request.taskId,
      run_id: request.runId,
      agent_id: request.agentId,
      title: request.title,
      // P1-3A-12: always present, even when empty. Omitting it would make the
      // Host's default indistinguishable from a deliberately blank description.
      description: request.description ?? '',
      idempotency_key: request.idempotencyKey,
      request_id: request.requestId,
    });

    const task = this.taskFromCommandOutcome(body);
    return this.parseTask(task);
  }

  async list(query: TaskListQuery = {}): Promise<TaskListPage> {
    const params = new URLSearchParams();
    if (query.status) params.set('status', query.status);
    if (query.limit !== undefined) params.set('limit', String(query.limit));
    if (query.cursor) params.set('cursor', query.cursor);
    const suffix = params.toString() ? `?${params.toString()}` : '';

    const body = await this.send('GET', `/api/v1/tasks${suffix}`);
    return this.parsePage(body);
  }

  async get(taskId: string): Promise<TaskSnapshot> {
    const body = await this.send('GET', `/api/v1/tasks/${encodeURIComponent(taskId)}`);
    return this.parseTask(body);
  }

  /**
   * Cancel a Task through the Host's `POST /tasks/{id}/cancel`.
   *
   * The Host requires `expected_revision` plus an idempotency key and request
   * id, so a stale or repeated click is rejected by the same revision check
   * every other command uses.
   */
  async cancel(
    taskId: string,
    expectedRevision: number,
    idempotencyKey: string,
    requestId: string,
  ): Promise<TaskSnapshot> {
    const body = await this.send(
      'POST',
      `/api/v1/tasks/${encodeURIComponent(taskId)}/cancel`,
      { expected_revision: expectedRevision, idempotency_key: idempotencyKey, request_id: requestId },
    );
    return this.parseTask(this.taskFromCommandOutcome(body));
  }

  /**
   * Read the durable journal events for one Task.
   *
   * P0-6: this is the only source of execution steps and the result timeline.
   * The Host answers `{ task_id, events: [{ event_id, event_type,
   * aggregate_sequence, global_sequence, created_at_ms, detail }] }`.
   */
  async events(taskId: string, limit?: number): Promise<TaskEventPage> {
    const query = limit === undefined ? '' : `?limit=${encodeURIComponent(String(limit))}`;
    const body = await this.send(
      'GET',
      `/api/v1/tasks/${encodeURIComponent(taskId)}/events${query}`,
    );
    if (typeof body !== 'object' || body === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'task events response was not a JSON object',
      });
    }
    const record = body as Record<string, unknown>;
    if (!Array.isArray(record.events)) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'task events response has no events array',
      });
    }
    const events: TaskEventRecord[] = [];
    for (const raw of record.events) {
      if (typeof raw !== 'object' || raw === null) {
        throw new TaskBackendError('InvalidResponse', {
          message: 'a task event was not a JSON object',
        });
      }
      const item = raw as Record<string, unknown>;
      if (
        typeof item.event_id !== 'string' ||
        typeof item.event_type !== 'string' ||
        typeof item.aggregate_sequence !== 'number' ||
        typeof item.global_sequence !== 'number' ||
        typeof item.created_at_ms !== 'number'
      ) {
        throw new TaskBackendError('InvalidResponse', {
          message: 'a task event was missing a required field',
        });
      }
      events.push({
        event_id: item.event_id,
        event_type: item.event_type,
        aggregate_sequence: item.aggregate_sequence,
        global_sequence: item.global_sequence,
        created_at_ms: item.created_at_ms,
        detail: item.detail,
      });
    }
    return {
      task_id: typeof record.task_id === 'string' ? record.task_id : taskId,
      events,
    };
  }

  /**
   * List the AgentRuns of one Task (P1-2E-B2-6).
   *
   * Read-only. Each item carries `recovery_state`, which is how a caller tells
   * a finished run from one waiting for a person.
   */
  async agentRuns(taskId: string, limit?: number): Promise<AgentRunListPage> {
    const query = limit === undefined ? '' : `?limit=${encodeURIComponent(String(limit))}`;
    const body = await this.send(
      'GET',
      `/api/v1/tasks/${encodeURIComponent(taskId)}/agent-runs${query}`,
    );
    if (typeof body !== 'object' || body === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'agent-run list response was not a JSON object',
      });
    }
    const record = body as Record<string, unknown>;
    if (!Array.isArray(record.items)) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'agent-run list response has no items array',
      });
    }
    return {
      items: record.items.map((raw) => this.parseAgentRun(raw)),
      truncated: record.truncated === true,
    };
  }

  /** Read one AgentRun, including its recovery projection (P1-2E-B2-6). */
  async agentRun(agentRunId: string): Promise<AgentRunSnapshot> {
    const body = await this.send(
      'GET',
      `/api/v1/agent-runs/${encodeURIComponent(agentRunId)}`,
    );
    return this.parseAgentRun(body);
  }

  /**
   * Create one AgentRun beneath an existing Task (P1-3A-8).
   *
   * The run lands at `created` / revision 1 and executes nothing by itself: the
   * scheduler only picks up runs that reach `ready`. The returned snapshot's
   * `revision` is what `submitAgentRun` must be given, so a caller should use
   * the value from this response rather than assume `1`.
   */
  async createAgentRun(
    taskId: string,
    agentRunId: string,
    metadataJson?: string,
  ): Promise<AgentRunSnapshot> {
    const payload: Record<string, unknown> = { agent_run_id: agentRunId };
    if (metadataJson !== undefined) payload.metadata_json = metadataJson;
    const body = await this.send(
      'POST',
      `/api/v1/tasks/${encodeURIComponent(taskId)}/agent-runs`,
      payload,
    );
    return this.parseAgentRun(body);
  }

  /**
   * Submit one AgentRun for execution (P1-3A-8).
   *
   * This is the call that can spend model tokens, so it is deliberately not
   * retried here: a transport failure leaves the caller unable to prove whether
   * the Host saw the request, and re-sending on a guess is exactly how one
   * execution becomes two. The caller decides, and `get`/`agentRun` lets it find
   * out first.
   *
   * A stale `expectedRevision` is refused by the Host with `Conflict`; that maps
   * through `errorFromHostBody` like every other status and is never swallowed.
   */
  async submitAgentRun(agentRunId: string, expectedRevision: number): Promise<AgentRunSnapshot> {
    const body = await this.send(
      'POST',
      `/api/v1/agent-runs/${encodeURIComponent(agentRunId)}/submit`,
      { expected_revision: expectedRevision },
    );
    return this.parseAgentRun(body);
  }

  /**
   * Request the cancellation of one AgentRun (P1-3A-32).
   *
   * `POST /api/v1/agent-runs/{id}/cancel` records the intent and returns the
   * AgentRun as the Core now holds it. That response is returned verbatim: this
   * method never rewrites `status` to `cancelled`, because the Host does not
   * either -- the Runtime commits that once the attempt has actually stopped.
   */
  async cancelAgentRun(agentRunId: string, expectedRevision: number): Promise<AgentRunSnapshot> {
    const body = await this.send(
      'POST',
      `/api/v1/agent-runs/${encodeURIComponent(agentRunId)}/cancel`,
      { expected_revision: expectedRevision },
    );
    return this.parseAgentRun(body);
  }

  /**
   * Read the recorded recovery decisions of one AgentRun (P1-2E-B2-7).
   *
   * Read-only. `evidence_json` is carried through as the raw stored string and
   * deliberately not parsed here: parsing belongs to whatever renders it, and a
   * backend that silently "fixes up" evidence would hide malformed records.
   */
  async agentRunRecoveryHistory(agentRunId: string): Promise<AgentRunRecoveryHistory> {
    const body = await this.send(
      'GET',
      `/api/v1/agent-runs/${encodeURIComponent(agentRunId)}/recovery-history`,
    );
    return this.parseRecoveryHistory(body);
  }

  /**
   * Read the delivered result of one AgentRun (P1-3A-3-B2).
   *
   * A 404 means "this run has nothing delivered", which is a normal outcome, so
   * it resolves to `null` instead of throwing. Every other failure -- auth,
   * transport, malformed body -- still rejects: a UI must be able to tell
   * "there is no result" apart from "the result could not be read", and
   * collapsing the two would let it show an empty state for a broken link.
   */
  async agentRunResult(agentRunId: string): Promise<AgentResultSnapshot | null> {
    let body: unknown;
    try {
      body = await this.send(
        'GET',
        `/api/v1/agent-runs/${encodeURIComponent(agentRunId)}/result`,
      );
    } catch (error) {
      if (error instanceof TaskBackendError && error.kind === 'NotFound') {
        return null;
      }
      throw error;
    }
    return this.parseAgentResult(body);
  }

  /**
   * Parse one AgentResult response.
   *
   * Strict on purpose: a missing or wrongly-typed field is a protocol
   * violation, not a value to default. Defaulting `executor_kind` would let a
   * deterministic delivery be rendered as a model's output, which is exactly
   * the confusion this endpoint exists to prevent.
   */
  /* ---------------------------------------------------------------- */
  /*  P1-5C: the conversation surface                                  */
  /* ---------------------------------------------------------------- */

  async conversations(): Promise<ConversationListPage> {
    const body = await this.send('GET', '/api/v1/conversations');
    return this.parseConversationPage(body);
  }

  async createConversation(
    conversationId: string,
    title: string,
  ): Promise<ConversationSnapshot> {
    const body = await this.send('POST', '/api/v1/conversations', {
      conversation_id: conversationId,
      title,
    });
    return this.parseConversation(body);
  }

  async conversation(conversationId: string): Promise<ConversationSnapshot> {
    const body = await this.send(
      'GET',
      `/api/v1/conversations/${encodeURIComponent(conversationId)}`,
    );
    return this.parseConversation(body);
  }

  async messages(conversationId: string): Promise<MessageListPage> {
    const body = await this.send(
      'GET',
      `/api/v1/conversations/${encodeURIComponent(conversationId)}/messages`,
    );
    return this.parseMessagePage(body, conversationId);
  }

  async appendMessage(
    conversationId: string,
    messageId: string,
    content: string,
  ): Promise<MessageSnapshot> {
    const body = await this.send(
      'POST',
      `/api/v1/conversations/${encodeURIComponent(conversationId)}/messages`,
      { message_id: messageId, content },
    );
    return this.parseMessage(body);
  }

  async attachAgentRun(
    agentRunId: string,
    conversationId: string,
    originatingMessageId: string | null,
  ): Promise<{
    agent_run_id: string;
    conversation_id: string;
    originating_message_id: string | null;
  }> {
    const body = await this.send(
      'POST',
      `/api/v1/agent-runs/${encodeURIComponent(agentRunId)}/attach`,
      {
        conversation_id: conversationId,
        originating_message_id: originatingMessageId,
      },
    );
    if (typeof body !== 'object' || body === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'attach response was not a JSON object',
      });
    }
    const record = body as Record<string, unknown>;
    const readString = (field: string): string | null => {
      const value = record[field];
      return typeof value === 'string' ? value : null;
    };
    const runId = readString('agent_run_id');
    const conversation = readString('conversation_id');
    if (runId === null || conversation === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'attach response is missing agent_run_id or conversation_id',
      });
    }
    return {
      agent_run_id: runId,
      conversation_id: conversation,
      originating_message_id: readString('originating_message_id'),
    };
  }

  async deliverConversation(
    path: string,
    payload: unknown,
  ): Promise<{
    message: MessageSnapshot;
    artifacts: ArtifactSnapshot[];
    already_delivered: boolean;
  }> {
    const body = await this.send('POST', path, payload);
    if (typeof body !== 'object' || body === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'delivery response was not a JSON object',
      });
    }
    const record = body as Record<string, unknown>;
    const artifacts = Array.isArray(record.artifacts) ? record.artifacts : [];
    return {
      message: this.parseMessage(record.message),
      artifacts: artifacts.map((item) => this.parseArtifact(item)),
      // A repeated delivery is reported, not hidden: the caller may want to say
      // "already delivered" rather than pretend it wrote something.
      already_delivered: record.already_delivered === true,
    };
  }

  async conversationArtifacts(conversationId: string): Promise<ArtifactSnapshot[]> {
    const body = await this.send(
      'GET',
      `/api/v1/conversations/${encodeURIComponent(conversationId)}/artifacts`,
    );
    const items = this.arrayField(body, 'items');
    return items.map((item) => this.parseArtifact(item));
  }

  async artifact(artifactId: string): Promise<ArtifactSnapshot> {
    const body = await this.send(
      'GET',
      `/api/v1/artifacts/${encodeURIComponent(artifactId)}`,
    );
    return this.parseArtifact(body);
  }

  /**
   * Download one artifact's bytes.
   *
   * A separate path from `send`, because the response is not JSON: the body is
   * the file itself. The digest is returned with the headers rather than checked
   * here -- a corruption is the caller's to report, and this method must not
   * decide that a wrong file is the right one.
   */
  async downloadArtifact(
    artifactId: string,
  ): Promise<{ bytes: ArrayBuffer; headers: Headers }> {
    const token = await this.ensureToken();
    const response = await this.fetchImpl(
      this.requestUrl(`/api/v1/artifacts/${encodeURIComponent(artifactId)}/download`),
      {
        method: 'GET',
        headers: {
          Authorization: `Bearer ${token}`,
          'Sec-Fetch-Site': 'same-origin',
          'Sec-Fetch-Mode': 'cors',
        },
      },
    );
    if (response.status < 200 || response.status >= 300) {
      // The error body is JSON even on the download path.
      let body: unknown = null;
      try {
        body = await response.json();
      } catch {
        body = null;
      }
      throw errorFromHostBody(response.status, body);
    }
    return { bytes: await response.arrayBuffer(), headers: response.headers };
  }

  /**
   * Delete a Task through the Host's `DELETE /tasks/{id}`.
   *
   * The expected revision is sent for the same reason `cancel` sends it: the
   * delete must land on the Task the user was looking at. A stale revision is
   * refused by the Host (409) rather than deleting a newer Task.
   */
  async deleteTask(
    taskId: string,
    expectedRevision: number,
    idempotencyKey: string,
    requestId: string,
  ): Promise<TaskDeleteResult> {
    const body = await this.send('DELETE', `/api/v1/tasks/${encodeURIComponent(taskId)}`, {
      expected_revision: expectedRevision,
      idempotency_key: idempotencyKey,
      request_id: requestId,
    });
    return this.parseTaskDelete(body, taskId);
  }

  /**
   * Delete a conversation through the Host's `DELETE /conversations/{id}`.
   *
   * The body carries no scope: the Core decides inside one transaction which
   * Tasks, messages, runs and files belong to this chat and queues the files for
   * the cleanup worker. Parsing the counts back is what lets the UI say what was
   * actually removed instead of assuming.
   */
  async deleteConversation(
    conversationId: string,
    idempotencyKey: string,
    requestId: string,
  ): Promise<ConversationDeleteResult> {
    const body = await this.send(
      'DELETE',
      `/api/v1/conversations/${encodeURIComponent(conversationId)}`,
      { idempotency_key: idempotencyKey, request_id: requestId },
    );
    return this.parseConversationDelete(body, conversationId);
  }

  private parseTaskDelete(value: unknown, expectedTaskId: string): TaskDeleteResult {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'task delete response was not an object',
      });
    }
    const payload = value as Record<string, unknown>;
    if (payload.outcome !== 'committed') {
      throw new TaskBackendError('InvalidResponse', {
        message: `unexpected delete outcome: ${String(payload.outcome)}`,
      });
    }
    return {
      taskId: expectedTaskId,
      outcome: 'committed',
      replayed: payload.replayed === true,
    };
  }

  private parseConversationDelete(
    value: unknown,
    expectedConversationId: string,
  ): ConversationDeleteResult {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'conversation delete response was not an object',
      });
    }
    const payload = value as Record<string, unknown>;
    if (payload.outcome !== 'deleted') {
      throw new TaskBackendError('InvalidResponse', {
        message: `unexpected delete outcome: ${String(payload.outcome)}`,
      });
    }
    const count = (name: string): number => {
      const raw = payload[name];
      return typeof raw === 'number' && Number.isFinite(raw) ? raw : 0;
    };
    const taskIds = Array.isArray(payload.deleted_task_ids)
      ? payload.deleted_task_ids.filter((id): id is string => typeof id === 'string')
      : [];
    return {
      conversationId: expectedConversationId,
      outcome: 'deleted',
      deletedMessages: count('deleted_messages'),
      deletedRuns: count('deleted_runs'),
      deletedResults: count('deleted_results'),
      deletedRecoveries: count('deleted_recoveries'),
      deletedArtifacts: count('deleted_artifacts'),
      deletedTaskIds: taskIds,
      queuedCleanups: count('queued_cleanups'),
    };
  }

  private parseConversation(value: unknown): ConversationSnapshot {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'conversation body was not a JSON object',
      });
    }
    const record = value as Record<string, unknown>;
    const conversationId = record.conversation_id;
    if (typeof conversationId !== 'string' || conversationId === '') {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'conversation is missing conversation_id',
      });
    }
    const number = (field: string): number =>
      typeof record[field] === 'number' ? (record[field] as number) : 0;
    return {
      conversation_id: conversationId,
      title: typeof record.title === 'string' ? record.title : '',
      created_at_ms: number('created_at_ms'),
      updated_at_ms: number('updated_at_ms'),
    };
  }

  private parseConversationPage(value: unknown): ConversationListPage {
    const items = this.arrayField(value, 'items');
    return { items: items.map((item) => this.parseConversation(item)) };
  }

  private parseMessage(value: unknown): MessageSnapshot {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'message body was not a JSON object',
      });
    }
    const record = value as Record<string, unknown>;
    const messageId = record.message_id;
    const conversationId = record.conversation_id;
    const role = record.role;
    if (typeof messageId !== 'string' || typeof conversationId !== 'string') {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'message is missing message_id or conversation_id',
      });
    }
    if (role !== 'user' && role !== 'assistant' && role !== 'system') {
      throw new TaskBackendError('ProtocolViolation', {
        message: `unknown message role: ${String(role)}`,
      });
    }
    return {
      message_id: messageId,
      conversation_id: conversationId,
      role,
      content: typeof record.content === 'string' ? record.content : '',
      agent_run_id:
        typeof record.agent_run_id === 'string' ? record.agent_run_id : null,
      created_at_ms:
        typeof record.created_at_ms === 'number' ? record.created_at_ms : 0,
    };
  }

  private parseMessagePage(value: unknown, conversationId: string): MessageListPage {
    const items = this.arrayField(value, 'items');
    return {
      conversation_id: conversationId,
      items: items.map((item) => this.parseMessage(item)),
    };
  }

  private parseArtifact(value: unknown): ArtifactSnapshot {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'artifact body was not a JSON object',
      });
    }
    const record = value as Record<string, unknown>;
    const artifactId = record.artifact_id;
    if (typeof artifactId !== 'string' || artifactId === '') {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'artifact is missing artifact_id',
      });
    }
    return {
      artifact_id: artifactId,
      agent_run_id: typeof record.agent_run_id === 'string' ? record.agent_run_id : '',
      originating_message_id:
        typeof record.originating_message_id === 'string'
          ? record.originating_message_id
          : null,
      filename: typeof record.filename === 'string' ? record.filename : '',
      media_type: typeof record.media_type === 'string' ? record.media_type : '',
      size_bytes: typeof record.size_bytes === 'number' ? record.size_bytes : 0,
      digest: typeof record.digest === 'string' ? record.digest : '',
      created_at_ms:
        typeof record.created_at_ms === 'number' ? record.created_at_ms : 0,
    };
  }

  private arrayField(value: unknown, field: string): unknown[] {
    if (typeof value !== 'object' || value === null) return [];
    const raw = (value as Record<string, unknown>)[field];
    return Array.isArray(raw) ? raw : [];
  }

  private parseAgentResult(value: unknown): AgentResultSnapshot {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'agent result was not a JSON object',
      });
    }
    const record = value as Record<string, unknown>;
    for (const field of [
      'result_id',
      'agent_run_id',
      'task_id',
      'attempt_id',
      'result_status',
      'content_kind',
      'content',
      'digest',
      'verification',
      'executor_kind',
    ]) {
      if (typeof record[field] !== 'string') {
        throw new TaskBackendError('ProtocolViolation', {
          message: `agent result was missing ${field}`,
        });
      }
    }
    if (typeof record.created_at_ms !== 'number') {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'agent result was missing created_at_ms',
      });
    }
    const modelId = record.model_id;
    if (modelId !== null && typeof modelId !== 'string') {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'agent result had a non-string model_id',
      });
    }
    return {
      result_id: record.result_id as string,
      agent_run_id: record.agent_run_id as string,
      task_id: record.task_id as string,
      attempt_id: record.attempt_id as string,
      result_status: record.result_status as AgentResultStatus,
      content_kind: record.content_kind as AgentResultContentKind,
      content: record.content as string,
      digest: record.digest as string,
      verification: record.verification as AgentResultVerification,
      executor_kind: record.executor_kind as AgentResultExecutorKind,
      model_id: modelId as string | null,
      provenance: parseProvenance(record.provenance_json),
      created_at_ms: record.created_at_ms,
    };
  }


  /**
   * Parse the recovery history response (P1-2E-B2-7).
   *
   * Every field is validated: a missing `decisions` array is a protocol error
   * rather than "no history", because the two mean opposite things to a caller.
   * `evidence_json` stays an opaque string.
   */
  private parseRecoveryHistory(value: unknown): AgentRunRecoveryHistory {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'recovery history was not a JSON object',
      });
    }
    const record = value as Record<string, unknown>;
    if (typeof record.agent_run_id !== 'string' || typeof record.task_id !== 'string') {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'recovery history was missing agent_run_id or task_id',
      });
    }
    if (!Array.isArray(record.decisions)) {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'recovery history has no decisions array',
      });
    }
    return {
      agent_run_id: record.agent_run_id,
      task_id: record.task_id,
      truncated: record.truncated === true,
      decisions: record.decisions.map((raw) => this.parseRecoveryDecision(raw)),
    };
  }

  /** Parse one recovery decision record. */
  private parseRecoveryDecision(value: unknown): RecoveryDecisionRecord {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'recovery decision was not a JSON object',
      });
    }
    const item = value as Record<string, unknown>;
    if (
      typeof item.recovery_id !== 'string' ||
      typeof item.actor !== 'string' ||
      typeof item.decision !== 'string' ||
      typeof item.reason !== 'string' ||
      typeof item.operator !== 'string' ||
      typeof item.from_status !== 'string' ||
      typeof item.to_status !== 'string' ||
      typeof item.from_revision !== 'number' ||
      typeof item.decided_at_ms !== 'number'
    ) {
      throw new TaskBackendError('ProtocolViolation', {
        message: 'recovery decision was missing a required field',
      });
    }
    return {
      recovery_id: item.recovery_id,
      attempt_id: typeof item.attempt_id === 'string' ? item.attempt_id : null,
      from_status: item.from_status,
      to_status: item.to_status,
      actor: item.actor,
      decision: item.decision,
      reason: item.reason,
      evidence_json: typeof item.evidence_json === 'string' ? item.evidence_json : null,
      operator: item.operator,
      from_revision: item.from_revision,
      decided_at_ms: item.decided_at_ms,
    };
  }

  /* ---------------------------------------------------------------------- */
  /*  Parsing                                                               */
  /* ---------------------------------------------------------------------- */

  /**
   * Extract the Task from a command response.
   *
   * The Host answers a command with
   * `{ outcome, final_result_known, replayed, task }`, or with
   * `{ outcome: "accepted_pending", final_result_known: false }` when the caller
   * stopped waiting. An unknown final result is NOT a success: it is reported
   * so the caller cannot record a phantom Task.
   */
  private taskFromCommandOutcome(body: unknown): unknown {
    if (typeof body !== 'object' || body === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'command response was not a JSON object',
      });
    }
    const record = body as Record<string, unknown>;
    if (record.outcome === 'accepted_pending') {
      throw new TaskBackendError('Conflict', {
        code: 'ACCEPTED_PENDING',
        message:
          'the Host accepted the command but its outcome is unknown; resubmit with the same identity',
      });
    }
    if (record.outcome !== 'committed') {
      throw new TaskBackendError('InvalidResponse', {
        message: `unexpected command outcome: ${String(record.outcome)}`,
      });
    }
    if (record.final_result_known !== true) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'committed response did not report a known final result',
      });
    }
    if (!('task' in record)) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'committed response is missing the task',
      });
    }
    return record.task;
  }

  /**
   * Parse one AgentRun from the Host JSON (P1-2E-B2-6).
   *
   * Every field is validated: a missing `recovery_state` is a protocol error,
   * not "no recovery", because the two mean opposite things to a caller.
   */
  private parseAgentRun(value: unknown): AgentRunSnapshot {
    if (typeof value !== 'object' || value === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'agent run was not a JSON object',
      });
    }
    const item = value as Record<string, unknown>;
    if (
      typeof item.agent_run_id !== 'string' ||
      typeof item.task_id !== 'string' ||
      typeof item.status !== 'string' ||
      typeof item.revision !== 'number'
    ) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'agent run was missing a required field',
      });
    }
    // `recovery_state` and `attempt_id` may be null, but must be present: an
    // absent key means the Host predates the projection, and silently treating
    // that as null would hide every run that needs a person.
    for (const key of ['recovery_state', 'attempt_id'] as const) {
      if (!(key in item)) {
        throw new TaskBackendError('ProtocolViolation', {
          message: `agent run response has no ${key} field`,
        });
      }
    }
    return {
      agent_run_id: item.agent_run_id,
      task_id: item.task_id,
      status: item.status,
      revision: item.revision,
      cancel_requested: item.cancel_requested === true,
      created_at_ms: typeof item.created_at_ms === 'number' ? item.created_at_ms : 0,
      updated_at_ms: typeof item.updated_at_ms === 'number' ? item.updated_at_ms : 0,
      started_at_ms: typeof item.started_at_ms === 'number' ? item.started_at_ms : null,
      finished_at_ms: typeof item.finished_at_ms === 'number' ? item.finished_at_ms : null,
      failure_code: typeof item.failure_code === 'string' ? item.failure_code : null,
      metadata_json: typeof item.metadata_json === 'string' ? item.metadata_json : '{}',
      recovery_state:
        typeof item.recovery_state === 'string'
          ? (item.recovery_state as AgentRunRecoveryState)
          : null,
      attempt_id: typeof item.attempt_id === 'string' ? item.attempt_id : null,
    };
  }

  private parseTask(value: unknown): TaskSnapshot {
    try {
      return parseTaskSnapshot(value);
    } catch (error) {
      throw new TaskBackendError('ProtocolViolation', {
        message: `task body failed contract validation: ${
          error instanceof Error ? error.message : String(error)
        }`,
        cause: error,
      });
    }
  }

  private parsePage(body: unknown): TaskListPage {
    if (typeof body !== 'object' || body === null) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'list response was not a JSON object',
      });
    }
    const record = body as Record<string, unknown>;
    if (!Array.isArray(record.items)) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'list response is missing the items array',
      });
    }
    const items = record.items.map((item) => this.parseTask(item));
    return {
      system_revision: this.requireNumber(record.system_revision, 'system_revision'),
      items,
      has_more: record.has_more === true,
      next_cursor: typeof record.next_cursor === 'string' ? record.next_cursor : null,
      total: this.requireNumber(record.total, 'total'),
    };
  }

  private requireNumber(value: unknown, field: string): number {
    if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0) {
      throw new TaskBackendError('InvalidResponse', {
        message: `list response field ${field} must be a non-negative integer`,
      });
    }
    return value;
  }

  /* ---------------------------------------------------------------------- */
  /*  Transport                                                             */
  /* ---------------------------------------------------------------------- */

  /** Obtain (once) and cache the per-process bearer token. */
  private async ensureToken(): Promise<string> {
    if (this.token) return this.token;
    if (!this.bootstrap) {
      this.bootstrap = this.bootstrapToken().finally(() => {
        this.bootstrap = null;
      });
    }
    return this.bootstrap;
  }

  private async bootstrapToken(): Promise<string> {
    const response = await this.rawRequest('POST', '/api/v1/bootstrap', undefined, false);
    if (response.status !== 200) {
      throw errorFromHostBody(response.status, response.body);
    }
    const body = response.body as Partial<BootstrapResponse> | null;
    const token = typeof body?.session_token === 'string' ? body.session_token : null;
    if (!token) {
      throw new TaskBackendError('InvalidResponse', {
        message: 'bootstrap response did not include a session token',
      });
    }
    this.token = token;
    return token;
  }

  /**
   * The URL for one API path.
   *
   * With a configured origin this is the absolute loopback URL callers expect.
   * In `SAME_ORIGIN` mode it is a rooted relative path, which the browser
   * resolves against the page's own origin.
   */
  private requestUrl(path: string): string {
    return `${this.origin}${path}`;
  }

  /** How to describe the target in a transport error. */
  private endpointLabel(): string {
    return this.origin === SAME_ORIGIN ? 'this origin' : this.origin;
  }

  /** Send an authenticated request and decode its JSON body. */
  private async send(
    method: 'GET' | 'POST' | 'DELETE',
    path: string,
    payload?: unknown,
  ): Promise<unknown> {
    const token = await this.ensureToken();
    const response = await this.rawRequest(method, path, payload, true, token);

    if (response.status === 401) {
      // The token belonged to a previous Host process. Drop it so the next
      // attempt re-bootstraps, but fail this call honestly.
      this.token = null;
      throw errorFromHostBody(401, response.body);
    }
    if (response.status < 200 || response.status >= 300) {
      throw errorFromHostBody(response.status, response.body);
    }
    return response.body;
  }

  private async rawRequest(
    method: 'GET' | 'POST' | 'DELETE',
    path: string,
    payload: unknown,
    authenticated: boolean,
    token?: string,
  ): Promise<{ status: number; body: unknown }> {
    const headers: Record<string, string> = { Accept: 'application/json' };
    if (authenticated && token) headers.Authorization = `Bearer ${token}`;
    // AETHER-LOCAL-IDENTITY-2B: the Host requires the login session on every
    // protected request, bootstrap included. It is read per call so a logout
    // takes effect on the very next request rather than on the next rebuild.
    const session = this.sessionProvider?.() ?? null;
    if (session) headers['X-Aether-Session'] = session;
    if (payload !== undefined) headers['Content-Type'] = 'application/json';
    // P1-2E-B2-8.1: the optional operator display name travels as a LABEL, never
    // as a credential. The Host cleans it again and records it only in the audit
    // trail; it never authorises anything. Sent only when the user set one.
    const operatorName = this.operatorName?.() ?? '';
    if (operatorName !== '') headers['X-Operator-Name'] = operatorName;
    // The Host validates Fetch Metadata in addition to Origin. A browser sets
    // these itself from the page's own origin; when the page is served from the
    // allowlisted origin they describe a same-origin fetch. They are declared
    // explicitly so the request is unambiguous in every environment.
    headers['Sec-Fetch-Site'] = 'same-origin';
    headers['Sec-Fetch-Mode'] = 'cors';

    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), this.timeoutMs);

    let response: Response;
    try {
      response = await this.fetchImpl(this.requestUrl(path), {
        method,
        headers,
        body: payload === undefined ? undefined : JSON.stringify(payload),
        // The Host compares the Origin header exactly; the browser sends it.
        signal: controller.signal,
        credentials: 'omit',
      });
    } catch (error) {
      // Transport-level failure: the Host is not reachable.
      throw new TaskBackendError('NetworkUnavailable', {
        message: `cannot reach the task host at ${this.endpointLabel()}`,
        cause: error,
      });
    } finally {
      clearTimeout(timer);
    }

    const text = await response.text().catch(() => '');
    let body: unknown = null;
    if (text.length > 0) {
      try {
        body = JSON.parse(text);
      } catch (error) {
        // A non-JSON body is a broken response, not a valid empty result.
        throw new TaskBackendError('InvalidResponse', {
          status: response.status,
          message: 'response body was not valid JSON',
          cause: error,
        });
      }
    }
    return { status: response.status, body };
  }
}

/**
 * P1-3A-4: parse the stored provenance object.
 *
 * The runtime writes a small, bounded JSON object describing where a delivery
 * came from. Anything unparseable yields `{}` rather than throwing: a malformed
 * provenance must not make a readable result unreadable. Every field is
 * validated individually, and a wrong type is dropped instead of coerced -- a
 * token count that was not a number must not render as `0`.
 */
function parseProvenance(value: unknown): AgentResultProvenance {
  if (typeof value !== 'string' || value === '') return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(value);
  } catch {
    return {};
  }
  if (typeof parsed !== 'object' || parsed === null) return {};
  const source = parsed as Record<string, unknown>;
  const provenance: AgentResultProvenance = {};
  for (const field of ['provider', 'model', 'request_id', 'executor'] as const) {
    if (typeof source[field] === 'string') provenance[field] = source[field] as string;
  }
  for (const field of ['input_tokens', 'output_tokens', 'latency_ms'] as const) {
    if (typeof source[field] === 'number' && Number.isFinite(source[field])) {
      provenance[field] = source[field] as number;
    }
  }
  return provenance;
}