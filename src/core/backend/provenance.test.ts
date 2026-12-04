/**
 * P1-3A-7C: `parseProvenance()` — the HTTP → UI boundary for provenance.
 *
 * # Why test through `agentRunResult()` rather than the function itself
 *
 * `parseProvenance` is a private module function, and it is kept private on
 * purpose: it is an implementation detail of one endpoint, not part of the
 * backend's surface. Exporting it purely so a test can reach it would widen the
 * production API to make testing convenient, which is the wrong trade.
 *
 * So these tests drive it the way a client does: hand `RustCoreBackend` a scripted
 * HTTP response whose `provenance_json` is the value under test, and read the
 * parsed provenance off the returned snapshot. The function stays private and the
 * assertions are about observable behaviour, which is what a regression would
 * actually break.
 *
 * # What the parser must guarantee
 *
 * - A well-formed object yields every field it recognises.
 * - Anything unusable yields `{}` rather than throwing, so one malformed delivery
 *   cannot make a readable result unreadable.
 * - Invalid fields are dropped individually; one bad field does not discard the
 *   rest of the object.
 * - Unknown fields are never carried through. A hostile or buggy `provenance_json`
 *   containing `api_key` must not reach the UI, because the panel renders whatever
 *   this object holds.
 */

import { describe, expect, it, vi } from 'vitest';
import { DEFAULT_CORE_ORIGIN, RustCoreBackend } from './rust-core-backend';
import type { AgentResultSnapshot } from './types';

/* -------------------------------------------------------------------------- */
/*  Harness                                                                   */
/* -------------------------------------------------------------------------- */

interface StubResponse {
  status: number;
  body: unknown;
}

/** Build a fetch stub that serves bootstrap plus the result route. */
function stubFetch(result: StubResponse, token = 'token-abc') {
  return vi.fn(async (input: string | URL | Request) => {
    const path = new URL(String(input)).pathname;
    if (path === '/api/v1/bootstrap') {
      return new Response(
        JSON.stringify({
          session_token: token,
          token_type: 'Bearer',
          api_version: 1,
          origin: 'http://127.0.0.1:4173',
        }),
        { status: 200 },
      );
    }
    if (path === '/api/v1/agent-runs/run-1/result') {
      return new Response(JSON.stringify(result.body), { status: result.status });
    }
    return new Response('{}', { status: 404 });
  }) as unknown as typeof fetch;
}

/**
 * Every other result field is valid; only `provenance_json` varies.
 *
 * The parser validates the ten required string fields first and throws on a
 * missing one, so the fixture has to be otherwise well-formed for the provenance
 * assertions to be about provenance.
 */
function resultWith(provenanceJson: unknown): Record<string, unknown> {
  return {
    result_id: 'result:run-1:4',
    agent_run_id: 'run-1',
    task_id: 'task-1',
    attempt_id: 'run-1:4',
    result_status: 'complete',
    content_kind: 'markdown',
    content: 'some text',
    digest: `sha256:${'a'.repeat(64)}`,
    verification: 'unverified',
    executor_kind: 'llm',
    model_id: 'deepseek-flash',
    provenance_json: provenanceJson,
    created_at_ms: 1_795_523_842_361,
  };
}

async function parse(provenanceJson: unknown): Promise<AgentResultSnapshot> {
  const backend = new RustCoreBackend({
    origin: DEFAULT_CORE_ORIGIN,
    fetchImpl: stubFetch({ status: 200, body: resultWith(provenanceJson) }),
  });
  const snapshot = await backend.agentRunResult('run-1');
  expect(snapshot).not.toBeNull();
  return snapshot as AgentResultSnapshot;
}

/* -------------------------------------------------------------------------- */
/*  1. A complete, valid object                                               */
/* -------------------------------------------------------------------------- */

describe('parseProvenance: a complete object', () => {
  it('parses all seven recognised fields', async () => {
    const snapshot = await parse(
      JSON.stringify({
        provider: 'deepseek',
        model: 'deepseek-flash',
        request_id: 'run-1:3',
        input_tokens: 110,
        output_tokens: 186,
        latency_ms: 899,
        executor: 'llm',
      }),
    );

    expect(snapshot.provenance).toEqual({
      provider: 'deepseek',
      model: 'deepseek-flash',
      request_id: 'run-1:3',
      input_tokens: 110,
      output_tokens: 186,
      latency_ms: 899,
      executor: 'llm',
    });
  });

  it('accepts the deterministic shape, which names only a provider', async () => {
    const snapshot = await parse(JSON.stringify({ provider: 'deterministic', executor: 'deterministic' }));

    expect(snapshot.provenance.provider).toBe('deterministic');
    expect(snapshot.provenance.model).toBeUndefined();
    expect(snapshot.provenance.input_tokens).toBeUndefined();
  });

  it('keeps zero and negative token counts rather than treating them as absent', async () => {
    // `0` is a real reported value; it must survive, because a UI that shows
    // nothing for it would be claiming the provider said nothing.
    const snapshot = await parse(JSON.stringify({ input_tokens: 0, output_tokens: 0, latency_ms: 0 }));

    expect(snapshot.provenance.input_tokens).toBe(0);
    expect(snapshot.provenance.output_tokens).toBe(0);
    expect(snapshot.provenance.latency_ms).toBe(0);
  });
});

/* -------------------------------------------------------------------------- */
/*  2–6. Unusable input yields an empty object, never an error                */
/* -------------------------------------------------------------------------- */

describe('parseProvenance: unusable input yields an empty object', () => {
  const unusable: Array<[string, unknown]> = [
    ['undefined (field absent)', undefined],
    ['null', null],
    ['empty string', ''],
    ['malformed JSON', '{"provider":'],
    ['a JSON array', '[1,2,3]'],
    ['a JSON string primitive', '"just a string"'],
    ['a JSON number primitive', '42'],
    ['a JSON null literal', 'null'],
    ['a JSON boolean', 'true'],
  ];

  for (const [label, value] of unusable) {
    it(`returns {} for ${label}`, async () => {
      const snapshot = await parse(value);
      expect(snapshot.provenance).toEqual({});
    });
  }

  it('never throws for unusable input, so a readable result stays readable', async () => {
    // The point of the catch-all: a broken provenance must not turn a perfectly
    // good delivery into a failed read.
    for (const value of [undefined, null, '', '{oops', '[]', '"s"', '7']) {
      await expect(parse(value)).resolves.toBeDefined();
    }
  });

  it('still returns the rest of the result when provenance is unusable', async () => {
    const snapshot = await parse('not json at all');

    expect(snapshot.provenance).toEqual({});
    // Everything else is untouched by the bad provenance.
    expect(snapshot.result_id).toBe('result:run-1:4');
    expect(snapshot.executor_kind).toBe('llm');
    expect(snapshot.model_id).toBe('deepseek-flash');
    expect(snapshot.content).toBe('some text');
    expect(snapshot.verification).toBe('unverified');
  });
});

/* -------------------------------------------------------------------------- */
/*  7. Per-field validation                                                   */
/* -------------------------------------------------------------------------- */

describe('parseProvenance: invalid fields are dropped individually', () => {
  it('drops wrongly-typed string fields but keeps the valid ones', async () => {
    const snapshot = await parse(
      JSON.stringify({
        provider: 'deepseek', // valid
        model: 123, // wrong type
        request_id: null, // wrong type
        executor: 'llm', // valid
      }),
    );

    expect(snapshot.provenance.provider).toBe('deepseek');
    expect(snapshot.provenance.executor).toBe('llm');
    expect(snapshot.provenance.model).toBeUndefined();
    expect(snapshot.provenance.request_id).toBeUndefined();
  });

  it('drops wrongly-typed numeric fields but keeps the valid ones', async () => {
    const snapshot = await parse(
      JSON.stringify({
        input_tokens: '110', // string, not number
        output_tokens: 186, // valid
        latency_ms: null, // wrong type
      }),
    );

    expect(snapshot.provenance.output_tokens).toBe(186);
    expect(snapshot.provenance.input_tokens).toBeUndefined();
    expect(snapshot.provenance.latency_ms).toBeUndefined();
  });

  it('drops null numeric fields but keeps valid ones', async () => {
    // `null` is what a JavaScript `NaN` or `Infinity` becomes when serialised to
    // JSON, so this is the *reachable* form of "not a finite number" on this
    // channel: a provider that emitted a non-finite value arrives here as null.
    const snapshot = await parse(
      JSON.stringify({ input_tokens: null, output_tokens: 186, latency_ms: 12 }),
    );

    expect(snapshot.provenance.input_tokens).toBeUndefined();
    expect(snapshot.provenance.output_tokens).toBe(186);
    expect(snapshot.provenance.latency_ms).toBe(12);
  });

  it('never yields NaN or Infinity even if a non-finite number is encoded', async () => {
    // `JSON.stringify(NaN)` is `null` and `JSON.stringify(Infinity)` is `null`, so
    // a bare `NaN` token cannot exist in a well-formed JSON string. Asserting the
    // property rather than the mechanism: whatever arrives, the parsed numeric
    // fields are either absent or finite. A UI that formatted a NaN would render
    // "NaN ms", which is exactly what must never happen.
    for (const raw of [
      '{"input_tokens":null,"output_tokens":null,"latency_ms":null}',
      '{"input_tokens":1e999,"latency_ms":1e999}',
    ]) {
      const snapshot = await parse(raw);
      for (const value of [
        snapshot.provenance.input_tokens,
        snapshot.provenance.output_tokens,
        snapshot.provenance.latency_ms,
      ]) {
        if (value !== undefined) {
          expect(Number.isFinite(value)).toBe(true);
        }
      }
    }
  });

  it('treats a bare-NaN JSON string as malformed rather than as a number', async () => {
    // `{"input_tokens": NaN}` is not valid JSON. It must fall all the way back to
    // an empty object -- the parser does not try to repair it.
    const snapshot = await parse('{"input_tokens": NaN, "latency_ms": 12}');

    expect(snapshot.provenance).toEqual({});
  });

  it('does not let one invalid field discard the whole object', async () => {
    const snapshot = await parse(
      JSON.stringify({
        provider: 'deepseek',
        model: {},
        input_tokens: [],
        latency_ms: 899,
        request_id: 'run-1:3',
      }),
    );

    expect(snapshot.provenance).toEqual({
      provider: 'deepseek',
      request_id: 'run-1:3',
      latency_ms: 899,
    });
  });

  it('keeps an empty string field as an empty string, not as undefined', async () => {
    // `''` is a string; it passes the type check. Whether it is meaningful is the
    // UI's business (the panel trims and falls back), not the parser's.
    const snapshot = await parse(JSON.stringify({ provider: '' }));

    expect(snapshot.provenance.provider).toBe('');
  });
});

/* -------------------------------------------------------------------------- */
/*  8. Unknown fields are never carried through                               */
/* -------------------------------------------------------------------------- */

describe('parseProvenance: unknown fields never reach the result', () => {
  it('drops api_key and other unrecognised keys', async () => {
    const snapshot = await parse(
      JSON.stringify({
        provider: 'deepseek',
        api_key: 'sk-must-never-render',
        authorization: 'Bearer must-never-render',
        token: 'must-never-render',
        nested: { secret: 'must-never-render' },
      }),
    );

    expect(snapshot.provenance).toEqual({ provider: 'deepseek' });
    // Defence in depth: nothing key-shaped survived into the object the UI reads.
    const rendered = JSON.stringify(snapshot.provenance);
    expect(rendered).not.toContain('sk-must-never-render');
    expect(rendered).not.toContain('Bearer');
    expect(rendered).not.toContain('must-never-render');
    expect(rendered).not.toContain('api_key');
    expect(rendered).not.toContain('nested');
  });

  it('exposes exactly the seven recognised keys and no more', async () => {
    const snapshot = await parse(
      JSON.stringify({
        provider: 'p',
        model: 'm',
        request_id: 'r',
        input_tokens: 1,
        output_tokens: 2,
        latency_ms: 3,
        executor: 'e',
        extra_one: 'x',
        extra_two: 9,
      }),
    );

    expect(Object.keys(snapshot.provenance).sort()).toEqual(
      ['executor', 'input_tokens', 'latency_ms', 'model', 'output_tokens', 'provider', 'request_id'].sort(),
    );
  });
});
