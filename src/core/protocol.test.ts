import { describe, expect, it } from 'vitest';
import fixtures from '../../fixtures/protocol/cases.json';
import type { HelloRequest, RuntimeProvenance } from '@/core/generated/protocol';
import {
  ProtocolValidationError,
  UnsupportedProtocolVersionError,
  parseAgentSnapshot,
  parseAppManifest,
  parseCapabilityDecision,
  parseCapabilityRequest,
  parseCommandRequest,
  parseCommandResponse,
  parseCoreError,
  parseHelloRequest,
  parseHelloRequestStructure,
  parseHelloResponse,
  parsePingRequest,
  parsePingResponse,
  parseRunEvent,
  parseRuntimeProvenance,
  parseSnapshotRequest,
  parseSnapshotResponse,
  parseTaskSnapshot,
} from '@/core/protocol';
import { validateProtocolPayload } from '@/core/schema-validator';
import generatedSchema from '@/core/generated/protocol.schema.json';

const provenance = { kind: 'simulated', provider_id: 'aether.sim' } as const;
const modelProvenance = {
  kind: 'model',
  provider_id: 'deepseek',
  model_id: 'deepseek-chat',
} as const;
const coreError = { code: 'internal', message: 'boom', retryable: false } as const;

const validTask = {
  task_id: 'task-1',
  run_id: 'run-1',
  agent_id: 'research',
  title: 'Plan',
  description: '',
  status: 'queued' as const,
  provenance,
  revision: 1,
  created_at_ms: 1_700_000_000_000,
  updated_at_ms: 1_700_000_000_000,
};

const validAgent = {
  agent_id: 'research',
  name: 'Research',
  role: 'Research',
  status: 'idle' as const,
  capability_ids: ['task.read'],
};

const validApp = {
  app_id: 'files',
  name: 'Files',
  icon_id: 'files',
  window_width: 800,
  window_height: 600,
  window_min_width: 320,
  window_min_height: 240,
};

const validSnapshot = {
  request_id: 'req-snapshot',
  protocol_version: 1,
  core_version: '0.1.0',
  generated_at_ms: 1_700_000_000_000,
  agents: [validAgent],
  apps: [validApp],
  tasks: [validTask],
};

interface FixtureSet {
  provenance: Array<{
    id: string;
    valid: boolean;
    value: unknown;
    expected?: RuntimeProvenance;
  }>;
  ids: Array<{
    kind: string;
    id: string;
    valid: boolean;
    value: unknown;
    expected?: string;
  }>;
  numbers: Array<{
    id: string;
    schema: string;
    valid: boolean;
    value: unknown;
  }>;
  free_text: Array<{
    id: string;
    dto: string;
    field: string;
    valid: boolean;
    value: unknown;
  }>;
  versions: Array<{
    id: string;
    protocol_version: number;
    structural_valid: boolean;
    handshake_valid: boolean;
  }>;
  response_versions: Array<{
    id: string;
    dto: string;
    protocol_version: number;
    structural_valid: boolean;
    parser_valid: boolean;
  }>;
}

const fixtureSet = fixtures as unknown as FixtureSet;

function parseFixtureId(kind: string, value: unknown): string {
  switch (kind) {
    case 'TaskId':
      return parseTaskSnapshot({ ...validTask, task_id: value }).task_id;
    case 'AgentId':
      return parseAgentSnapshot({ ...validAgent, agent_id: value }).agent_id;
    case 'AppId':
      return parseAppManifest({ ...validApp, app_id: value }).app_id;
    case 'RunId':
      return parseTaskSnapshot({ ...validTask, run_id: value }).run_id;
    case 'RequestId':
      return parsePingRequest({ request_id: value, sent_at_ms: 0 }).request_id;
    case 'EventId':
      return parseRunEvent({
        type: 'started',
        event_id: value,
        run_id: 'run-1',
        at_ms: 1_700_000_000_000,
        provenance,
      }).event_id;
    default:
      throw new Error(`unknown fixture ID kind: ${kind}`);
  }
}

describe('generated protocol types', () => {
  it('exposes the frozen provenance discriminant values', () => {
    const simulated: RuntimeProvenance = {
      kind: 'simulated',
      provider_id: 'aether.sim',
    };
    const model: RuntimeProvenance = {
      kind: 'model',
      provider_id: 'deepseek',
      model_id: 'deepseek-chat',
    };
    expect(simulated.kind).toBe('simulated');
    expect(model.model_id).toBe('deepseek-chat');
  });

  it('exposes the hello request fields', () => {
    const request: HelloRequest = {
      request_id: 'req-1',
      protocol_version: 1,
      client_name: 'aether-shell',
      client_version: '0.1.0',
    };
    expect(request.protocol_version).toBe(1);
  });
});

describe('runtime validation: RuntimeProvenance', () => {
  it('parses the frozen simulated shape', () => {
    expect(parseRuntimeProvenance(provenance)).toEqual(provenance);
  });

  it('parses the frozen model shape', () => {
    expect(parseRuntimeProvenance(modelProvenance)).toEqual(modelProvenance);
  });

  it('rejects model provenance without model_id', () => {
    expect(() => parseRuntimeProvenance({ ...modelProvenance, model_id: undefined })).toThrow(
      ProtocolValidationError,
    );
  });

  it('rejects simulated provenance carrying model_id, including null', () => {
    expect(() =>
      parseRuntimeProvenance({
        ...provenance,
        model_id: 'forbidden',
      }),
    ).toThrow(ProtocolValidationError);
    expect(() =>
      parseRuntimeProvenance({
        ...provenance,
        model_id: null,
      }),
    ).toThrow(ProtocolValidationError);
  });

  it('rejects empty provider_id and whitespace normalization is shared', () => {
    expect(() => parseRuntimeProvenance({ kind: 'simulated', provider_id: '   ' })).toThrow(
      ProtocolValidationError,
    );
    expect(
      parseRuntimeProvenance({ kind: 'simulated', provider_id: '  aether.sim  ' }),
    ).toEqual(provenance);
    expect(
      parseRuntimeProvenance({
        kind: 'model',
        provider_id: ' deepseek ',
        model_id: ' deepseek-chat ',
      }),
    ).toEqual(modelProvenance);
  });

  it('rejects unknown kinds, unknown fields and raw wire bypasses', () => {
    expect(() =>
      parseRuntimeProvenance({ kind: 'cached', provider_id: 'aether.sim' }),
    ).toThrow(ProtocolValidationError);
    expect(() =>
      parseRuntimeProvenance({ ...provenance, extra: true }),
    ).toThrow(ProtocolValidationError);
    const raw: unknown = JSON.parse(
      '{"kind":"simulated","provider_id":"aether.sim","model_id":null}',
    );
    expect(() => parseRuntimeProvenance(raw)).toThrow(ProtocolValidationError);
  });

  it('uses the same shared fixtures as Rust', () => {
    for (const testCase of fixtureSet.provenance) {
      let parsed: RuntimeProvenance | undefined;
      let error: unknown;
      try {
        parsed = parseRuntimeProvenance(testCase.value);
      } catch (caught) {
        error = caught;
      }
      expect(error === undefined).toBe(testCase.valid);
      if (parsed !== undefined && testCase.expected) {
        expect(parsed).toEqual(testCase.expected);
      }
    }
  });
});

describe('runtime validation: all DTO parsers', () => {
  it('parses hello, ping and snapshot request/response envelopes', () => {
    const hello = {
      request_id: 'req-1',
      protocol_version: 1,
      client_name: 'aether-shell',
      client_version: '0.1.0',
    };
    expect(parseHelloRequest(hello)).toEqual(hello);
    expect(
      parseHelloResponse({
        request_id: 'req-1',
        accepted: true,
        protocol_version: 1,
        core_version: '0.1.0',
        capabilities: ['simulation'],
        server_time_ms: 1_700_000_000_000,
      }).accepted,
    ).toBe(true);

    expect(parsePingRequest({ request_id: 'req-ping', sent_at_ms: 0 })).toEqual({
      request_id: 'req-ping',
      sent_at_ms: 0,
    });
    expect(
      parsePingResponse({
        request_id: 'req-ping',
        received_at_ms: 1,
        core_version: '0.1.0',
      }).request_id,
    ).toBe('req-ping');
    expect(parseSnapshotRequest({ request_id: 'req-snapshot' })).toEqual({
      request_id: 'req-snapshot',
    });
    expect(parseSnapshotResponse(validSnapshot).tasks[0]?.task_id).toBe('task-1');
  });

  it('parses command and capability envelopes', () => {
    expect(
      parseCommandRequest({
        request_id: 'req-command',
        prompt: 'Plan a calm launch',
        locale: 'zh-CN',
        submitted_at_ms: 1_700_000_000_000,
      }).prompt,
    ).toBe('Plan a calm launch');
    expect(
      parseCommandResponse({
        request_id: 'req-command',
        run_id: 'run-1',
        accepted: true,
        error: coreError,
      }).error?.code,
    ).toBe('internal');
    expect(
      parseCapabilityRequest({
        request_id: 'req-cap',
        principal: 'shell',
        capability_id: 'task.read',
        reason: 'test',
      }).capability_id,
    ).toBe('task.read');
    expect(
      parseCapabilityDecision({
        request_id: 'req-cap',
        decision: 'granted',
        expires_at_ms: 1_700_000_000_000,
      }).decision,
    ).toBe('granted');
    expect(parseCoreError(coreError).message).toBe('boom');
  });

  it('parses all five RunEvent branches and nested provenance', () => {
    expect(
      parseRunEvent({
        type: 'started',
        event_id: 'evt-1',
        run_id: 'run-1',
        at_ms: 1,
        provenance,
      }).type,
    ).toBe('started');
    expect(
      parseRunEvent({
        type: 'stage',
        event_id: 'evt-2',
        run_id: 'run-1',
        at_ms: 2,
        stage_id: 'understand',
        provenance: modelProvenance,
      }).type,
    ).toBe('stage');
    expect(
      parseRunEvent({
        type: 'completed',
        event_id: 'evt-3',
        run_id: 'run-1',
        at_ms: 3,
        provenance,
      }).type,
    ).toBe('completed');
    expect(
      parseRunEvent({
        type: 'cancelled',
        event_id: 'evt-4',
        run_id: 'run-1',
        at_ms: 4,
        reason: 'user cancelled',
        provenance,
      }).type,
    ).toBe('cancelled');
    expect(
      parseRunEvent({
        type: 'failed',
        event_id: 'evt-5',
        run_id: 'run-1',
        at_ms: 5,
        error: coreError,
        provenance,
      }).type,
    ).toBe('failed');
  });

  it('rejects invalid nested provenance and invalid IDs in snapshot/events', () => {
    expect(() =>
      parseRunEvent({
        type: 'started',
        event_id: 'evt-1',
        run_id: 'run-1',
        at_ms: 1,
        provenance: { kind: 'model', provider_id: 'deepseek' },
      }),
    ).toThrow(ProtocolValidationError);
    expect(() =>
      parseTaskSnapshot({
        ...validTask,
        task_id: '   ',
      }),
    ).toThrow(ProtocolValidationError);
    expect(() =>
      parseRunEvent({
        type: 'started',
        event_id: '',
        run_id: 'run-1',
        at_ms: 1,
        provenance,
      }),
    ).toThrow(ProtocolValidationError);
  });

  it('parses task, agent and app snapshots and normalizes their IDs', () => {
    expect(
      parseTaskSnapshot({
        ...validTask,
        task_id: '  task-1  ',
        provenance: modelProvenance,
      }).task_id,
    ).toBe('task-1');
    expect(parseAgentSnapshot({ ...validAgent, agent_id: ' research ' }).agent_id).toBe(
      'research',
    );
    expect(parseAppManifest({ ...validApp, app_id: ' files ' }).app_id).toBe('files');
  });
});

describe('shared fixtures and numeric bounds', () => {
  it('uses the same ID fixtures as Rust', () => {
    for (const testCase of fixtureSet.ids) {
      let parsed: string | undefined;
      let error: unknown;
      try {
        parsed = parseFixtureId(testCase.kind, testCase.value);
      } catch (caught) {
        error = caught;
      }
      expect(error === undefined).toBe(testCase.valid);
      if (parsed !== undefined && testCase.expected !== undefined) {
        expect(parsed).toBe(testCase.expected);
      }
    }
  });

  it('uses the same numeric fixtures as Rust', () => {
    for (const testCase of fixtureSet.numbers) {
      const parse = (() => {
        switch (testCase.schema) {
          case 'HelloRequest':
            return parseHelloRequestStructure;
          case 'AppManifest':
            return parseAppManifest;
          case 'PingRequest':
            return parsePingRequest;
          default:
            throw new Error(`unknown fixture schema: ${testCase.schema}`);
        }
      })();
      const accepted = (() => {
        try {
          parse(testCase.value);
          return true;
        } catch {
          return false;
        }
      })();
      expect(accepted).toBe(testCase.valid);
    }
  });

  it('accepts free-text fixtures in Rust-compatible parsers', () => {
    const parserFor = (dto: string): ((value: unknown) => unknown) => {
      switch (dto) {
        case 'HelloRequest':
          return parseHelloRequest;
        case 'CommandRequest':
          return parseCommandRequest;
        case 'TaskSnapshot':
          return parseTaskSnapshot;
        case 'AgentSnapshot':
          return parseAgentSnapshot;
        case 'AppManifest':
          return parseAppManifest;
        case 'CapabilityRequest':
          return parseCapabilityRequest;
        case 'RunEvent':
          return parseRunEvent;
        case 'CoreError':
          return parseCoreError;
        case 'HelloResponse':
          return parseHelloResponse;
        case 'PingResponse':
          return parsePingResponse;
        case 'SnapshotResponse':
          return parseSnapshotResponse;
        default:
          throw new Error(`unknown free-text fixture DTO: ${dto}`);
      }
    };

    for (const testCase of fixtureSet.free_text) {
      const parse = parserFor(testCase.dto);
      const accepted = (() => {
        try {
          parse(testCase.value);
          return true;
        } catch {
          return false;
        }
      })();
      expect(accepted).toBe(testCase.valid);
    }
  });

  it('keeps DTO structure and handshake version semantics separate', () => {
    const base = {
      request_id: 'req-version',
      client_name: 'aether-shell',
      client_version: '0.1.0',
    };

    for (const testCase of fixtureSet.versions) {
      const value = { ...base, protocol_version: testCase.protocol_version };
      expect(validateProtocolPayload('HelloRequest', value).valid).toBe(
        testCase.structural_valid,
      );

      const structureAccepted = (() => {
        try {
          parseHelloRequestStructure(value);
          return true;
        } catch {
          return false;
        }
      })();
      expect(structureAccepted).toBe(testCase.structural_valid);

      let handshakeAccepted = true;
      try {
        parseHelloRequest(value);
      } catch {
        handshakeAccepted = false;
      }
      expect(handshakeAccepted).toBe(testCase.handshake_valid);
    }
  });

  it('checks response versions from the shared fixtures', () => {
    const helloBase = {
      request_id: 'req-1',
      accepted: true,
      core_version: '0.1.0',
      capabilities: [],
      server_time_ms: 0,
    };
    const snapshotBase = {
      request_id: 'req-snapshot',
      core_version: '0.1.0',
      generated_at_ms: 0,
      agents: [],
      apps: [],
      tasks: [],
    };

    for (const testCase of fixtureSet.response_versions) {
      const base = testCase.dto === 'HelloResponse' ? helloBase : snapshotBase;
      const value = { ...base, protocol_version: testCase.protocol_version };
      const parser =
        testCase.dto === 'HelloResponse' ? parseHelloResponse : parseSnapshotResponse;

      expect(validateProtocolPayload(testCase.dto, value).valid).toBe(
        testCase.structural_valid,
      );

      const accepted = (() => {
        try {
          parser(value);
          return true;
        } catch {
          return false;
        }
      })();
      expect(accepted).toBe(testCase.parser_valid);
    }
  });

  it('rejects incompatible versions with the stable handshake error class', () => {
    for (const version of [0, 2, 4_294_967_295]) {
      let caught: unknown;
      try {
        parseHelloRequest({
          request_id: 'req-version',
          protocol_version: version,
          client_name: 'aether-shell',
          client_version: '0.1.0',
        });
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(UnsupportedProtocolVersionError);
      expect((caught as UnsupportedProtocolVersionError).code).toBe(
        'unsupported_protocol_version',
      );
    }
  });

  it('checks versions in HelloResponse and SnapshotResponse', () => {
    const helloResponse = {
      request_id: 'req-1',
      accepted: true,
      protocol_version: 1,
      core_version: '0.1.0',
      capabilities: [],
      server_time_ms: 0,
    };
    const snapshotResponse = {
      request_id: 'req-snapshot',
      protocol_version: 1,
      core_version: '0.1.0',
      generated_at_ms: 0,
      agents: [],
      apps: [],
      tasks: [],
    };

    expect(parseHelloResponse(helloResponse).protocol_version).toBe(1);
    expect(parseSnapshotResponse(snapshotResponse).protocol_version).toBe(1);
    for (const version of [0, 2]) {
      const helloValue = { ...helloResponse, protocol_version: version };
      const snapshotValue = { ...snapshotResponse, protocol_version: version };
      expect(validateProtocolPayload('HelloResponse', helloValue).valid).toBe(true);
      expect(validateProtocolPayload('SnapshotResponse', snapshotValue).valid).toBe(true);
      expect(() => parseHelloResponse(helloValue)).toThrow(
        UnsupportedProtocolVersionError,
      );
      expect(() => parseSnapshotResponse(snapshotValue)).toThrow(
        UnsupportedProtocolVersionError,
      );
    }
  });

  it('does not accept u32 and u64 values outside the frozen contract', () => {
    expect(() =>
      parseHelloRequest({
        request_id: 'req-1',
        protocol_version: 4_294_967_296,
        client_name: 'aether-shell',
        client_version: '0.1.0',
      }),
    ).toThrow(ProtocolValidationError);
    expect(() =>
      parsePingRequest({
        request_id: 'req-1',
        sent_at_ms: 9_007_199_254_740_992,
      }),
    ).toThrow(ProtocolValidationError);
  });

  it('validates outbound response structures with the same parsers', () => {
    expect(validateProtocolPayload('HelloResponse', {
      request_id: 'req-1',
      accepted: true,
      protocol_version: 1,
      core_version: '0.1.0',
      capabilities: [],
      server_time_ms: 1,
    }).valid).toBe(true);
    const parsed = parseHelloResponse({
      request_id: 'req-1',
      accepted: false,
      protocol_version: 1,
      core_version: '0.1.0',
      capabilities: [],
      server_time_ms: 1,
      error: coreError,
    });
    expect(parsed.error?.code).toBe('internal');
  });
});

describe('runtime validation: HelloRequest', () => {
  const valid = {
    request_id: 'req-1',
    protocol_version: 1,
    client_name: 'aether-shell',
    client_version: '0.1.0',
  };

  it('parses a valid hello request', () => {
    expect(parseHelloRequest(valid)).toEqual(valid);
  });

  it('validates the same payload against the generated JSON Schema', () => {
    expect(validateProtocolPayload('HelloRequest', valid)).toEqual({
      valid: true,
      errors: [],
    });
    const missing = { request_id: 'req-1', protocol_version: 1 };
    const invalid = validateProtocolPayload('HelloRequest', missing);
    expect(invalid.valid).toBe(false);
    expect(invalid.errors.join(' ')).toContain('client_name');
  });

  it('rejects empty request ids and non-integer protocol versions', () => {
    expect(() => parseHelloRequest({ ...valid, request_id: '   ' })).toThrow(
      ProtocolValidationError,
    );
    expect(() => parseHelloRequest({ ...valid, protocol_version: 1.5 })).toThrow(
      ProtocolValidationError,
    );
    expect(() => parseHelloRequest({ ...valid, protocol_version: -1 })).toThrow(
      ProtocolValidationError,
    );
  });

  it('rejects non-object input', () => {
    expect(() => parseHelloRequest('hello')).toThrow(ProtocolValidationError);
    expect(() => parseHelloRequest(null)).toThrow(ProtocolValidationError);
  });
});

/* -------------------------------------------------------------------------- */
/*  P0-2: single authoritative Task contract (TypeScript side)                */
/* -------------------------------------------------------------------------- */

describe('Task contract: the single authoritative wire shape', () => {
  const task = {
    task_id: 'task-1',
    run_id: 'run-1',
    agent_id: 'agent-1',
    title: 'Synthesize the ambient computing landscape',
    description: '',
    status: 'running' as const,
    provenance: { kind: 'simulated', provider_id: 'aether.sim' } as const,
    revision: 1,
    created_at_ms: 1000,
    updated_at_ms: 2000,
  };

  it('parses a valid wire task field by field', () => {
    const parsed = parseTaskSnapshot(task);
    expect(parsed).toEqual(task);
  });

  it('exposes exactly the contract fields', () => {
    const parsed = parseTaskSnapshot(task);
    expect(Object.keys(parsed).sort()).toEqual(
      [
        'agent_id',
        'created_at_ms',
        'description',
        'provenance',
        'revision',
        'run_id',
        'status',
        'task_id',
        'title',
        'updated_at_ms',
      ].sort(),
    );
    // `status_wire` is a Core-internal diagnostic and is never on the wire.
    expect(parsed).not.toHaveProperty('status_wire');
  });

  it('requires every field', () => {
    for (const field of [
      'task_id',
      'run_id',
      'agent_id',
      'title',
      'status',
      'provenance',
      'revision',
      'created_at_ms',
      'description',
      'updated_at_ms',
    ]) {
      const copy: Record<string, unknown> = { ...task };
      delete copy[field];
      expect(
        () => parseTaskSnapshot(copy),
        `missing ${field} must be rejected`,
      ).toThrow(ProtocolValidationError);
    }
  });

  it('rejects null for required fields', () => {
    for (const field of ['status', 'provenance', 'revision', 'created_at_ms', 'updated_at_ms']) {
      expect(
        () => parseTaskSnapshot({ ...task, [field]: null }),
        `null ${field} must be rejected`,
      ).toThrow(ProtocolValidationError);
    }
  });

  it('accepts exactly the six status values and rejects others', () => {
    for (const status of ['queued', 'running', 'review', 'completed', 'cancelled', 'failed']) {
      expect(parseTaskSnapshot({ ...task, status }).status).toBe(status);
    }
    for (const status of ['in_progress', 'RUNNING', 'Running', 'archived']) {
      expect(() => parseTaskSnapshot({ ...task, status })).toThrow(ProtocolValidationError);
    }
  });

  it('keeps revision a bounded uint32 integer', () => {
    expect(parseTaskSnapshot({ ...task, revision: 0 }).revision).toBe(0);
    expect(parseTaskSnapshot({ ...task, revision: 4294967295 }).revision).toBe(4294967295);
    for (const revision of [4294967296, -1, 1.5, '1']) {
      expect(
        () => parseTaskSnapshot({ ...task, revision }),
        `revision ${String(revision)} must be rejected`,
      ).toThrow(ProtocolValidationError);
    }
  });

  it('treats provenance as a required product invariant', () => {
    expect(parseTaskSnapshot(task).provenance.kind).toBe('simulated');
    expect(
      parseTaskSnapshot({
        ...task,
        provenance: { kind: 'model', provider_id: 'aether.sim', model_id: 'm-1' },
      }).provenance.kind,
    ).toBe('model');
    expect(() =>
      parseTaskSnapshot({
        ...task,
        provenance: { kind: 'simulated', provider_id: 'aether.sim', model_id: 'm-1' },
      }),
    ).toThrow(ProtocolValidationError);
    expect(() =>
      parseTaskSnapshot({ ...task, provenance: { kind: 'model', provider_id: 'aether.sim' } }),
    ).toThrow(ProtocolValidationError);
  });

  it('validates every shared task fixture identically to Rust', () => {
    const cases = (fixtures as unknown as {
      task_snapshots?: Array<{ id: string; schema: string; valid: boolean; value: unknown }>;
    }).task_snapshots;
    expect(cases, 'the shared fixture must cover the Task contract').toBeDefined();
    expect(cases!.length).toBeGreaterThan(0);

    for (const testCase of cases!) {
      expect(testCase.schema).toBe('TaskSnapshot');
      if (testCase.valid) {
        expect(
          () => parseTaskSnapshot(testCase.value),
          `shared task fixture ${testCase.id} must be accepted by TypeScript`,
        ).not.toThrow();
      } else {
        expect(
          () => parseTaskSnapshot(testCase.value),
          `shared task fixture ${testCase.id} must be rejected by TypeScript`,
        ).toThrow(ProtocolValidationError);
      }
    }
  });

  it('keeps the generated schema aligned with the TypeScript contract', () => {
    const generated = generatedSchema as unknown as {
      definitions: Record<string, { required?: string[]; properties?: Record<string, unknown> }>;
    };
    const taskSchema = generated.definitions.TaskSnapshot;
    expect(taskSchema).toBeDefined();
    expect([...taskSchema.required!].sort()).toEqual(
      [
        'agent_id',
        'created_at_ms',
        'description',
        'provenance',
        'revision',
        'run_id',
        'status',
        'task_id',
        'title',
        'updated_at_ms',
      ].sort(),
    );
    expect(taskSchema.properties).toHaveProperty('revision');
    expect(taskSchema.properties).not.toHaveProperty('status_wire');
  });
});
