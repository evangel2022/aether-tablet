import { PROTOCOL_VERSION } from '@/core/generated/protocol';
import type {
  AgentSnapshot,
  AppManifest,
  CapabilityDecision,
  CapabilityDecisionKind,
  CapabilityRequest,
  CommandRequest,
  CommandResponse,
  CoreError,
  CoreErrorCode,
  HelloRequest,
  HelloResponse,
  PingRequest,
  PingResponse,
  RunEvent,
  RuntimeProvenance,
  SnapshotRequest,
  SnapshotResponse,
  TaskSnapshot,
  UnixMillis,
} from '@/core/generated/protocol';
import { validateProtocolPayload } from '@/core/schema-validator';

/**
 * Runtime parsers for every B1/R2 protocol DTO.
 *
 * Wire data is untrusted. Each parser accepts `unknown`, validates the
 * generated JSON Schema first, and then performs field-level semantic checks.
 * The same parsers are intended for inbound messages and for outbound message
 * checks in tests/development.
 */
export class ProtocolValidationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'ProtocolValidationError';
  }
}

/** Stable TypeScript counterpart of CoreErrorCode::UnsupportedProtocolVersion. */
export class UnsupportedProtocolVersionError extends ProtocolValidationError {
  readonly code = 'unsupported_protocol_version' as const;

  constructor(received: number) {
    super(`unsupported protocol version ${received}; expected ${PROTOCOL_VERSION}`);
    this.name = 'UnsupportedProtocolVersionError';
  }
}

const MAX_UINT32 = 4_294_967_295;
const MAX_SAFE_INTEGER = 9_007_199_254_740_991;

const CORE_ERROR_CODES: readonly CoreErrorCode[] = [
  'invalid_request',
  'unsupported_protocol_version',
  'capability_denied',
  'not_found',
  'not_implemented',
  'timeout',
  'cancelled',
  'invalid_provenance',
  'internal',
];

const TASK_STATUSES = ['queued', 'running', 'review', 'completed', 'cancelled', 'failed'] as const;
const AGENT_STATUSES = ['idle', 'working', 'waiting', 'offline'] as const;
const CAPABILITY_DECISIONS: readonly CapabilityDecisionKind[] = [
  'granted',
  'denied',
  'prompt_required',
];

function asRecord(value: unknown, label: string): Record<string, unknown> {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new ProtocolValidationError(`${label} must be a JSON object`);
  }
  return value as Record<string, unknown>;
}

function requireString(value: unknown, label: string): string {
  if (typeof value !== 'string') {
    throw new ProtocolValidationError(`${label} must be a string`);
  }
  return value;
}

function requireNonEmptyString(value: unknown, label: string, trim = false): string {
  const text = requireString(value, label);
  const normalized = trim ? text.trim() : text;
  if (normalized.length === 0 || (trim && normalized.trim().length === 0)) {
    throw new ProtocolValidationError(`${label} must be a non-empty string`);
  }
  return normalized;
}

function requireBoolean(value: unknown, label: string): boolean {
  if (typeof value !== 'boolean') {
    throw new ProtocolValidationError(`${label} must be a boolean`);
  }
  return value;
}

function requireUint32(value: unknown, label: string): number {
  if (
    typeof value !== 'number' ||
    !Number.isSafeInteger(value) ||
    value < 0 ||
    value > MAX_UINT32
  ) {
    throw new ProtocolValidationError(`${label} must be a uint32 integer`);
  }
  return value;
}

function requireCurrentProtocolVersion(value: unknown, label: string): number {
  const version = requireUint32(value, label);
  if (version !== PROTOCOL_VERSION) {
    throw new UnsupportedProtocolVersionError(version);
  }
  return version;
}

function requireUnixMillis(value: unknown, label: string): UnixMillis {
  if (
    typeof value !== 'number' ||
    !Number.isSafeInteger(value) ||
    value < 0 ||
    value > MAX_SAFE_INTEGER
  ) {
    throw new ProtocolValidationError(`${label} must be a safe Unix-epoch millisecond integer`);
  }
  return value;
}

function requireArray<T>(
  value: unknown,
  label: string,
  parser: (item: unknown, label: string) => T,
): T[] {
  if (!Array.isArray(value)) {
    throw new ProtocolValidationError(`${label} must be an array`);
  }
  return value.map((item, index) => parser(item, `${label}[${index}]`));
}

function requireOptional<T>(
  record: Record<string, unknown>,
  key: string,
  label: string,
  parser: (value: unknown, label: string) => T,
): T | undefined {
  if (!Object.prototype.hasOwnProperty.call(record, key)) return undefined;
  return parser(record[key], label);
}

function requireOneOf<T extends string>(
  value: unknown,
  label: string,
  allowed: readonly T[],
): T {
  if (typeof value !== 'string' || !(allowed as readonly string[]).includes(value)) {
    throw new ProtocolValidationError(`${label} has an unsupported value`);
  }
  return value as T;
}

function assertSchema(schemaName: string, value: unknown): void {
  const result = validateProtocolPayload(schemaName, value);
  if (!result.valid) {
    throw new ProtocolValidationError(
      `${schemaName} failed JSON Schema validation: ${result.errors[0] ?? 'unknown error'}`,
    );
  }
}

function requestId(value: unknown, label: string): string {
  return requireNonEmptyString(value, label, true);
}

function eventId(value: unknown, label: string): string {
  return requireNonEmptyString(value, label, true);
}

export function parseCoreError(value: unknown, label = 'CoreError'): CoreError {
  assertSchema('CoreError', value);
  const record = asRecord(value, label);
  return {
    code: requireOneOf(record.code, `${label}.code`, CORE_ERROR_CODES),
    message: requireString(record.message, `${label}.message`),
    retryable: requireBoolean(record.retryable, `${label}.retryable`),
  };
}

/** Parse and validate RuntimeProvenance against the frozen wire rules. */
export function parseRuntimeProvenance(value: unknown): RuntimeProvenance {
  assertSchema('RuntimeProvenance', value);
  const record = asRecord(value, 'RuntimeProvenance');
  const providerId = requireNonEmptyString(
    record.provider_id,
    'RuntimeProvenance.provider_id',
    true,
  );

  if (record.kind === 'simulated') {
    if (Object.prototype.hasOwnProperty.call(record, 'model_id')) {
      throw new ProtocolValidationError(
        'simulated provenance must not contain model_id',
      );
    }
    return { kind: 'simulated', provider_id: providerId };
  }

  if (record.kind === 'model') {
    if (!Object.prototype.hasOwnProperty.call(record, 'model_id')) {
      throw new ProtocolValidationError('model provenance requires model_id');
    }
    const modelId = requireNonEmptyString(
      record.model_id,
      'RuntimeProvenance.model_id',
      true,
    );
    return { kind: 'model', provider_id: providerId, model_id: modelId };
  }

  throw new ProtocolValidationError(
    'RuntimeProvenance.kind must be "simulated" or "model"',
  );
}

/**
 * Structural HelloRequest parser.
 *
 * This accepts any structurally valid uint32 version. It is intended for
 * diagnostics/tests and MUST NOT be treated as handshake acceptance. Use
 * `parseHelloRequest` at the Shell handshake boundary.
 */
export function parseHelloRequestStructure(value: unknown): HelloRequest {
  assertSchema('HelloRequest', value);
  const record = asRecord(value, 'HelloRequest');
  return {
    request_id: requestId(record.request_id, 'HelloRequest.request_id'),
    protocol_version: requireUint32(record.protocol_version, 'HelloRequest.protocol_version'),
    client_name: requireString(record.client_name, 'HelloRequest.client_name'),
    client_version: requireString(record.client_version, 'HelloRequest.client_version'),
  };
}

/**
 * Shell handshake parser: structural validation plus exact current protocol
 * version. A structurally valid but incompatible version must be rejected with
 * the stable `unsupported_protocol_version` error semantics.
 */
export function parseHelloRequest(value: unknown): HelloRequest {
  const request = parseHelloRequestStructure(value);
  requireCurrentProtocolVersion(
    request.protocol_version,
    'HelloRequest.protocol_version',
  );
  return request;
}

export function parseHelloResponse(value: unknown): HelloResponse {
  assertSchema('HelloResponse', value);
  const record = asRecord(value, 'HelloResponse');
  const error = requireOptional(record, 'error', 'HelloResponse.error', (entry, label) =>
    entry === null ? undefined : parseCoreError(entry, label),
  );
  return {
    request_id: requestId(record.request_id, 'HelloResponse.request_id'),
    accepted: requireBoolean(record.accepted, 'HelloResponse.accepted'),
    protocol_version: requireCurrentProtocolVersion(
      record.protocol_version,
      'HelloResponse.protocol_version',
    ),
    core_version: requireString(record.core_version, 'HelloResponse.core_version'),
    capabilities: requireArray(
      record.capabilities,
      'HelloResponse.capabilities',
      (entry, label) => requireString(entry, label),
    ),
    server_time_ms: requireUnixMillis(record.server_time_ms, 'HelloResponse.server_time_ms'),
    ...(error === undefined ? {} : { error }),
  };
}

export function parsePingRequest(value: unknown): PingRequest {
  assertSchema('PingRequest', value);
  const record = asRecord(value, 'PingRequest');
  return {
    request_id: requestId(record.request_id, 'PingRequest.request_id'),
    sent_at_ms: requireUnixMillis(record.sent_at_ms, 'PingRequest.sent_at_ms'),
  };
}

export function parsePingResponse(value: unknown): PingResponse {
  assertSchema('PingResponse', value);
  const record = asRecord(value, 'PingResponse');
  return {
    request_id: requestId(record.request_id, 'PingResponse.request_id'),
    received_at_ms: requireUnixMillis(record.received_at_ms, 'PingResponse.received_at_ms'),
    core_version: requireString(record.core_version, 'PingResponse.core_version'),
  };
}

export function parseSnapshotRequest(value: unknown): SnapshotRequest {
  assertSchema('SnapshotRequest', value);
  const record = asRecord(value, 'SnapshotRequest');
  return {
    request_id: requestId(record.request_id, 'SnapshotRequest.request_id'),
  };
}

export function parseCommandRequest(value: unknown): CommandRequest {
  assertSchema('CommandRequest', value);
  const record = asRecord(value, 'CommandRequest');
  return {
    request_id: requestId(record.request_id, 'CommandRequest.request_id'),
    prompt: requireString(record.prompt, 'CommandRequest.prompt'),
    locale: requireString(record.locale, 'CommandRequest.locale'),
    submitted_at_ms: requireUnixMillis(
      record.submitted_at_ms,
      'CommandRequest.submitted_at_ms',
    ),
  };
}

export function parseCommandResponse(value: unknown): CommandResponse {
  assertSchema('CommandResponse', value);
  const record = asRecord(value, 'CommandResponse');
  const error = requireOptional(record, 'error', 'CommandResponse.error', (entry, label) =>
    entry === null ? undefined : parseCoreError(entry, label),
  );
  return {
    request_id: requestId(record.request_id, 'CommandResponse.request_id'),
    run_id: requireNonEmptyString(record.run_id, 'CommandResponse.run_id', true),
    accepted: requireBoolean(record.accepted, 'CommandResponse.accepted'),
    ...(error === undefined ? {} : { error }),
  };
}

export function parseRunEvent(value: unknown): RunEvent {
  assertSchema('RunEvent', value);
  const record = asRecord(value, 'RunEvent');
  const type = requireOneOf(record.type, 'RunEvent.type', [
    'started',
    'stage',
    'completed',
    'cancelled',
    'failed',
  ]);
  const common = {
    event_id: eventId(record.event_id, 'RunEvent.event_id'),
    run_id: requireNonEmptyString(record.run_id, 'RunEvent.run_id', true),
    at_ms: requireUnixMillis(record.at_ms, 'RunEvent.at_ms'),
    provenance: parseRuntimeProvenance(record.provenance),
  };

  switch (type) {
    case 'started':
      return { type: 'started', ...common };
    case 'stage':
      return {
        type: 'stage',
        ...common,
        stage_id: requireString(record.stage_id, 'RunEvent.stage_id'),
      };
    case 'completed':
      return { type: 'completed', ...common };
    case 'cancelled': {
      const reason = requireOptional(record, 'reason', 'RunEvent.reason', (entry, label) => {
        if (entry === null) return undefined;
        return requireString(entry, label);
      });
      return { type: 'cancelled', ...common, ...(reason === undefined ? {} : { reason }) };
    }
    case 'failed':
      return {
        type: 'failed',
        ...common,
        error: parseCoreError(record.error, 'RunEvent.error'),
      };
    default:
      throw new ProtocolValidationError(`RunEvent.type has an unsupported value`);
  }
}

export function parseTaskSnapshot(value: unknown): TaskSnapshot {
  assertSchema('TaskSnapshot', value);
  const record = asRecord(value, 'TaskSnapshot');
  return {
    task_id: requireNonEmptyString(record.task_id, 'TaskSnapshot.task_id', true),
    run_id: requireNonEmptyString(record.run_id, 'TaskSnapshot.run_id', true),
    agent_id: requireNonEmptyString(record.agent_id, 'TaskSnapshot.agent_id', true),
    title: requireString(record.title, 'TaskSnapshot.title'),
    // P1-3A-12: required on the wire, like `title`. A Task always has a
    // description value; it is `""` when the user wrote none.
    description: requireString(record.description, 'TaskSnapshot.description'),
    status: requireOneOf(record.status, 'TaskSnapshot.status', TASK_STATUSES),
    provenance: parseRuntimeProvenance(record.provenance),
    // The authoritative aggregate revision is part of the contract: a Task
    // snapshot without it cannot be used for a revision-checked command.
    revision: requireUint32(record.revision, 'TaskSnapshot.revision'),
    created_at_ms: requireUnixMillis(record.created_at_ms, 'TaskSnapshot.created_at_ms'),
    updated_at_ms: requireUnixMillis(record.updated_at_ms, 'TaskSnapshot.updated_at_ms'),
  };
}

export function parseAgentSnapshot(value: unknown): AgentSnapshot {
  assertSchema('AgentSnapshot', value);
  const record = asRecord(value, 'AgentSnapshot');
  return {
    agent_id: requireNonEmptyString(record.agent_id, 'AgentSnapshot.agent_id', true),
    name: requireString(record.name, 'AgentSnapshot.name'),
    role: requireString(record.role, 'AgentSnapshot.role'),
    status: requireOneOf(record.status, 'AgentSnapshot.status', AGENT_STATUSES),
    capability_ids: requireArray(
      record.capability_ids,
      'AgentSnapshot.capability_ids',
      (entry, label) => requireString(entry, label),
    ),
  };
}

export function parseAppManifest(value: unknown): AppManifest {
  assertSchema('AppManifest', value);
  const record = asRecord(value, 'AppManifest');
  return {
    app_id: requireNonEmptyString(record.app_id, 'AppManifest.app_id', true),
    name: requireString(record.name, 'AppManifest.name'),
    icon_id: requireString(record.icon_id, 'AppManifest.icon_id'),
    window_width: requireUint32(record.window_width, 'AppManifest.window_width'),
    window_height: requireUint32(record.window_height, 'AppManifest.window_height'),
    window_min_width: requireUint32(record.window_min_width, 'AppManifest.window_min_width'),
    window_min_height: requireUint32(record.window_min_height, 'AppManifest.window_min_height'),
  };
}

export function parseCapabilityRequest(value: unknown): CapabilityRequest {
  assertSchema('CapabilityRequest', value);
  const record = asRecord(value, 'CapabilityRequest');
  const reason = requireOptional(record, 'reason', 'CapabilityRequest.reason', (entry, label) =>
    entry === null ? undefined : requireString(entry, label),
  );
  return {
    request_id: requestId(record.request_id, 'CapabilityRequest.request_id'),
    principal: requireString(record.principal, 'CapabilityRequest.principal'),
    capability_id: requireString(
      record.capability_id,
      'CapabilityRequest.capability_id',
    ),
    ...(reason === undefined ? {} : { reason }),
  };
}

export function parseCapabilityDecision(value: unknown): CapabilityDecision {
  assertSchema('CapabilityDecision', value);
  const record = asRecord(value, 'CapabilityDecision');
  const reason = requireOptional(record, 'reason', 'CapabilityDecision.reason', (entry, label) =>
    entry === null ? undefined : requireString(entry, label),
  );
  const expiresAt = requireOptional(
    record,
    'expires_at_ms',
    'CapabilityDecision.expires_at_ms',
    (entry, label) => (entry === null ? undefined : requireUnixMillis(entry, label)),
  );
  return {
    request_id: requestId(record.request_id, 'CapabilityDecision.request_id'),
    decision: requireOneOf(
      record.decision,
      'CapabilityDecision.decision',
      CAPABILITY_DECISIONS,
    ),
    ...(reason === undefined ? {} : { reason }),
    ...(expiresAt === undefined ? {} : { expires_at_ms: expiresAt }),
  };
}

export function parseSnapshotResponse(value: unknown): SnapshotResponse {
  assertSchema('SnapshotResponse', value);
  const record = asRecord(value, 'SnapshotResponse');
  return {
    request_id: requestId(record.request_id, 'SnapshotResponse.request_id'),
    protocol_version: requireCurrentProtocolVersion(
      record.protocol_version,
      'SnapshotResponse.protocol_version',
    ),
    core_version: requireString(record.core_version, 'SnapshotResponse.core_version'),
    generated_at_ms: requireUnixMillis(
      record.generated_at_ms,
      'SnapshotResponse.generated_at_ms',
    ),
    agents: requireArray(record.agents, 'SnapshotResponse.agents', (entry) =>
      parseAgentSnapshot(entry),
    ),
    apps: requireArray(record.apps, 'SnapshotResponse.apps', (entry) =>
      parseAppManifest(entry),
    ),
    tasks: requireArray(record.tasks, 'SnapshotResponse.tasks', (entry) =>
      parseTaskSnapshot(entry),
    ),
  };
}
