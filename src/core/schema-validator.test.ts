import { describe, expect, it } from 'vitest';
import {
  SchemaDefinitionError,
  validateProtocolPayload,
  validateValueAgainstSchema,
} from '@/core/schema-validator';

function expectInvalid(schema: unknown, value: unknown): string[] {
  const result = validateValueAgainstSchema(schema, value);
  expect(result.valid).toBe(false);
  expect(result.errors.length).toBeGreaterThan(0);
  return result.errors;
}

describe('fail-closed schema definition handling', () => {
  it('rejects unknown types instead of treating them as true', () => {
    expect(() => validateValueAgainstSchema({ type: 'uuid' }, 'x')).toThrow(
      SchemaDefinitionError,
    );
  });

  it('rejects unknown keywords instead of ignoring them', () => {
    expect(() =>
      validateValueAgainstSchema({ type: 'string', mystery: true }, 'x'),
    ).toThrow(/unsupported JSON Schema keyword/);
  });

  it('rejects invalid schema shapes', () => {
    expect(() =>
      validateValueAgainstSchema({ type: 'object', properties: 'bad' }, {}),
    ).toThrow(SchemaDefinitionError);
    expect(() => validateValueAgainstSchema(undefined, {})).toThrow(
      SchemaDefinitionError,
    );
  });

  it('rejects unresolved $refs', () => {
    expect(() =>
      validateValueAgainstSchema({ $ref: '#/definitions/Missing' }, {}),
    ).toThrow(/unresolved \$ref/);
  });

  it('rejects unsupported keywords such as if/then', () => {
    expect(() =>
      validateValueAgainstSchema(
        { if: { type: 'string' }, then: { minLength: 1 } },
        'x',
      ),
    ).toThrow(/unsupported JSON Schema keyword "if"/);
  });
});

describe('oneOf and object/array assertions', () => {
  it('rejects zero oneOf matches', () => {
    expectInvalid(
      { oneOf: [{ type: 'string' }, { type: 'number' }] },
      true,
    );
  });

  it('rejects multiple oneOf matches', () => {
    expectInvalid(
      { oneOf: [{ type: 'string' }, { type: 'string', minLength: 1 }] },
      'x',
    );
  });

  it('enforces additionalProperties: false', () => {
    const schema = {
      type: 'object',
      properties: { name: { type: 'string' } },
      required: ['name'],
      additionalProperties: false,
    };
    expect(validateValueAgainstSchema(schema, { name: 'ok' }).valid).toBe(true);
    expectInvalid(schema, { name: 'ok', extra: true });
  });

  it('reports missing required fields', () => {
    const errors = expectInvalid(
      {
        type: 'object',
        properties: { name: { type: 'string' } },
        required: ['name'],
      },
      {},
    );
    expect(errors.join(' ')).toContain('required property is missing');
  });

  it('validates nested objects and arrays recursively', () => {
    const schema = {
      type: 'object',
      properties: {
        items: {
          type: 'array',
          items: {
            type: 'object',
            properties: { name: { type: 'string' } },
            required: ['name'],
            additionalProperties: false,
          },
        },
      },
      required: ['items'],
    };
    expect(validateValueAgainstSchema(schema, { items: [{ name: 'x' }] }).valid).toBe(true);
    expectInvalid(schema, { items: [{ name: 1 }] });
    expectInvalid(schema, { items: [{ name: 'x', extra: true }] });
  });
});

describe('numeric wire bounds', () => {
  it('accepts u32 maximum and rejects u32 overflow', () => {
    const schema = { type: 'integer', format: 'uint32' };
    expect(validateValueAgainstSchema(schema, 4_294_967_295).valid).toBe(true);
    expectInvalid(schema, 4_294_967_296);
  });

  it('accepts JavaScript safe u64 maximum and rejects overflow', () => {
    const schema = { type: 'integer', format: 'uint64' };
    expect(validateValueAgainstSchema(schema, 9_007_199_254_740_991).valid).toBe(true);
    expectInvalid(schema, 9_007_199_254_740_992);
  });

  it('enforces minimum and maximum', () => {
    expectInvalid({ type: 'integer', minimum: 1, maximum: 3 }, 0);
    expectInvalid({ type: 'integer', minimum: 1, maximum: 3 }, 4);
    expect(validateValueAgainstSchema({ type: 'integer', minimum: 1, maximum: 3 }, 2).valid).toBe(
      true,
    );
  });
});

describe('JSON Schema string length counts Unicode code points', () => {
  it('counts an astral character as one code point', () => {
    const minTwo = { type: 'string', minLength: 2 };
    expect(validateValueAgainstSchema(minTwo, '\u{1F600}').valid).toBe(false);
    expect(validateValueAgainstSchema(minTwo, '\u{1F600}a').valid).toBe(true);
    expect(validateValueAgainstSchema({ type: 'string', minLength: 1 }, '\u{1F600}').valid).toBe(
      true,
    );
  });

  it('applies maxLength by code points', () => {
    const maxOne = { type: 'string', maxLength: 1 };
    expect(validateValueAgainstSchema(maxOne, '\u{1F600}').valid).toBe(true);
    expect(validateValueAgainstSchema(maxOne, '\u{1F600}a').valid).toBe(false);
  });
});

describe('generated RuntimeProvenance schema is strict', () => {
  it('rejects simulated with model_id, including null', () => {
    expect(
      validateProtocolPayload('RuntimeProvenance', {
        kind: 'simulated',
        provider_id: 'aether.sim',
        model_id: null,
      }).valid,
    ).toBe(false);
    expect(
      validateProtocolPayload('RuntimeProvenance', {
        kind: 'simulated',
        provider_id: 'aether.sim',
        model_id: 'x',
      }).valid,
    ).toBe(false);
  });

  it('requires model_id for model provenance', () => {
    expect(
      validateProtocolPayload('RuntimeProvenance', {
        kind: 'model',
        provider_id: 'deepseek',
      }).valid,
    ).toBe(false);
    expect(
      validateProtocolPayload('RuntimeProvenance', {
        kind: 'model',
        provider_id: 'deepseek',
        model_id: 'deepseek-chat',
      }).valid,
    ).toBe(true);
  });

  it('rejects extra fields and whitespace-only strings', () => {
    expect(
      validateProtocolPayload('RuntimeProvenance', {
        kind: 'simulated',
        provider_id: 'aether.sim',
        extra: true,
      }).valid,
    ).toBe(false);
    expect(
      validateProtocolPayload('RuntimeProvenance', {
        kind: 'simulated',
        provider_id: '   ',
      }).valid,
    ).toBe(false);
    expect(
      validateValueAgainstSchema({ type: 'string', minLength: 1, pattern: '\\S' }, '   ')
        .valid,
    ).toBe(false);
  });

  it('throws for an unknown schema name', () => {
    expect(() => validateProtocolPayload('MissingDto', {})).toThrow(
      SchemaDefinitionError,
    );
  });
});
