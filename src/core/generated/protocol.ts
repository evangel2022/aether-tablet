// AUTO-GENERATED FILE — DO NOT EDIT BY HAND.
// Source: crates/aether-protocol/schema/protocol.schema.json
// Regenerate: npm run protocol:generate

export const PROTOCOL_VERSION = 1 as const;

export type AgentId = string;

export type AgentSnapshot = {
  agent_id: AgentId;
  capability_ids: Array<string>;
  name: string;
  role: string;
  status: AgentStatus;
};

export type AgentStatus = "idle" | "working" | "waiting" | "offline";

export type AppId = string;

export type AppManifest = {
  app_id: AppId;
  /**
   * The Shell resolves this stable id to a presentation icon.
   */
  icon_id: string;
  name: string;
  window_height: number;
  window_min_height: number;
  window_min_width: number;
  window_width: number;
};

export type CapabilityDecision = {
  decision: CapabilityDecisionKind;
  /**
   * Unix epoch milliseconds.
   */
  expires_at_ms?: UnixMillis | null;
  reason?: string | null;
  request_id: RequestId;
};

export type CapabilityDecisionKind = "granted" | "denied" | "prompt_required";

export type CapabilityRequest = {
  capability_id: string;
  /**
   * `shell`, `agent:<id>` or `app:<id>`.
   */
  principal: string;
  reason?: string | null;
  request_id: RequestId;
};

export type CommandRequest = {
  locale: string;
  prompt: string;
  request_id: RequestId;
  /**
   * Unix epoch milliseconds.
   */
  submitted_at_ms: UnixMillis;
};

export type CommandResponse = {
  accepted: boolean;
  error?: CoreError | null;
  request_id: RequestId;
  run_id: RunId;
};

export type CoreError = {
  code: CoreErrorCode;
  message: string;
  retryable: boolean;
};

export type CoreErrorCode = "invalid_request" | "unsupported_protocol_version" | "capability_denied" | "not_found" | "not_implemented" | "timeout" | "cancelled" | "invalid_provenance" | "internal";

export type EventId = string;

export type HelloRequest = {
  client_name: string;
  client_version: string;
  protocol_version: number;
  request_id: RequestId;
};

export type HelloResponse = {
  accepted: boolean;
  capabilities: Array<string>;
  core_version: string;
  error?: CoreError | null;
  protocol_version: number;
  request_id: RequestId;
  /**
   * Unix epoch milliseconds.
   */
  server_time_ms: UnixMillis;
};

export type PingRequest = {
  request_id: RequestId;
  /**
   * Unix epoch milliseconds.
   */
  sent_at_ms: UnixMillis;
};

export type PingResponse = {
  core_version: string;
  /**
   * Unix epoch milliseconds.
   */
  received_at_ms: UnixMillis;
  request_id: RequestId;
};

export type RequestId = string;

/**
 * Explicit discriminated union for execution events.
 * 
 * Serialized form is internally tagged with `type`, for example: `{"type":"started","event_id":"evt-1","run_id":"run-1",...}`.
 */
export type RunEvent = {
  /**
   * Unix epoch milliseconds.
   */
  at_ms: UnixMillis;
  event_id: EventId;
  provenance: RuntimeProvenance;
  run_id: RunId;
  type: "started";
} | {
  /**
   * Unix epoch milliseconds.
   */
  at_ms: UnixMillis;
  event_id: EventId;
  provenance: RuntimeProvenance;
  run_id: RunId;
  stage_id: string;
  type: "stage";
} | {
  /**
   * Unix epoch milliseconds.
   */
  at_ms: UnixMillis;
  event_id: EventId;
  provenance: RuntimeProvenance;
  run_id: RunId;
  type: "completed";
} | {
  /**
   * Unix epoch milliseconds.
   */
  at_ms: UnixMillis;
  event_id: EventId;
  provenance: RuntimeProvenance;
  reason?: string | null;
  run_id: RunId;
  type: "cancelled";
} | {
  /**
   * Unix epoch milliseconds.
   */
  at_ms: UnixMillis;
  error: CoreError;
  event_id: EventId;
  provenance: RuntimeProvenance;
  run_id: RunId;
  type: "failed";
};

export type RunId = string;

/**
 * A validated runtime provenance record with a strict model/simulated shape.
 */
export type RuntimeProvenance = {
  kind: "simulated";
  provider_id: string;
} | {
  kind: "model";
  model_id: string;
  provider_id: string;
};

export type SnapshotRequest = {
  request_id: RequestId;
};

export type SnapshotResponse = {
  agents: Array<AgentSnapshot>;
  apps: Array<AppManifest>;
  core_version: string;
  /**
   * Unix epoch milliseconds.
   */
  generated_at_ms: UnixMillis;
  protocol_version: number;
  request_id: RequestId;
  tasks: Array<TaskSnapshot>;
};

export type TaskId = string;

/**
 * The single authoritative Task wire contract.
 * 
 * Every Task crossing a process or language boundary — the `getSnapshot` response, the loopback HTTP API and the generated TypeScript types — is this type. There is no second Task schema.
 * 
 * Field semantics (frozen by P0-2; see `docs/protocol.md`): - `status` is the *only* status field on the wire. It is required and its value set is exactly `TaskStatus`. A Task whose persisted status is not a known value cannot be represented; producers must fail rather than emit a null or a raw string, so that every reader sees a closed enum. - `revision` is the authoritative aggregate revision used for optimistic concurrency. It is part of a Task's identity on the wire: a snapshot without it cannot be used to issue a revision-checked command. It is a JSON integer in `0..=u32::MAX`, which keeps it an exact JavaScript number. - `provenance` is a product invariant, not an optional audit detail: every Task must state whether it came from the deterministic simulator or a real model. It is required on the wire and is never `null`.
 */
export type TaskSnapshot = {
  agent_id: AgentId;
  /**
   * Unix epoch milliseconds.
   */
  created_at_ms: UnixMillis;
  /**
   * The user's free-text description of the Task (P1-3A-12).
   * 
   * Required on the wire and never `null`, for the same reason `title` is: a Task always has a description value, it is simply empty when the user wrote none. Emitting `null` for that case would force every reader to handle two spellings of "nothing here".
   * 
   * Rows created before schema v9 read back as `""` -- the honest value, since what the user typed was never stored. Producers must never synthesise text to fill it.
   */
  description: string;
  provenance: RuntimeProvenance;
  /**
   * Authoritative aggregate revision for optimistic concurrency.
   * 
   * Declared `u32` so the wire value is always an exact JavaScript number.
   */
  revision: number;
  run_id: RunId;
  status: TaskStatus;
  task_id: TaskId;
  title: string;
  /**
   * Unix epoch milliseconds.
   */
  updated_at_ms: UnixMillis;
};

export type TaskStatus = "queued" | "running" | "review" | "completed" | "cancelled" | "failed";

export type UnixMillis = number;
