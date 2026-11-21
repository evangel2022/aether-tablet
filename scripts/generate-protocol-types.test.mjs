import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { generateTypeScript } from './generate-protocol-types.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const schema = JSON.parse(
  readFileSync(path.join(root, 'crates', 'aether-protocol', 'schema', 'protocol.schema.json'), 'utf8'),
);

function baseSchema(definition) {
  return {
    $schema: 'http://json-schema.org/draft-07/schema#',
    'x-aether-protocol-version': 1,
    definitions: {
      Fixture: definition,
    },
    properties: {},
    required: [],
    title: 'FixtureProtocol',
    type: 'object',
  };
}

test('current generated schema renders without any or unknown fallback', () => {
  const output = generateTypeScript(schema);
  assert.match(output, /export type RuntimeProvenance = \{/);
  assert.match(output, /kind: "simulated"/);
  assert.match(output, /kind: "model"/);
  assert.match(output, /export type UnixMillis = number;/);
  assert.doesNotMatch(output, /\bany\b/);
});

test('unknown type fails with a schema path', () => {
  assert.throws(
    () => generateTypeScript(baseSchema({ type: 'uuid' })),
    /\$\.definitions\.Fixture: unsupported type "uuid"/,
  );
});

test('unknown keyword fails with a schema path', () => {
  assert.throws(
    () => generateTypeScript(baseSchema({ type: 'string', mystery: true })),
    /\$\.definitions\.Fixture: unsupported keyword "mystery"/,
  );
});

test('unresolved $ref fails', () => {
  assert.throws(
    () => generateTypeScript(baseSchema({ $ref: '#/definitions/Missing' })),
    /unresolved \$ref/,
  );
});

test('properties with schema-valued additionalProperties is explicitly rejected', () => {
  assert.throws(
    () =>
      generateTypeScript(
        baseSchema({
          type: 'object',
          properties: { name: { type: 'string' } },
          additionalProperties: { type: 'string' },
        }),
      ),
    /properties with schema-valued additionalProperties/,
  );
});

test('boolean false schema renders never rather than unknown', () => {
  const output = generateTypeScript(baseSchema(false));
  assert.match(output, /export type Fixture = never;/);
});

test('pattern is a supported string annotation', () => {
  const output = generateTypeScript(
    baseSchema({ type: 'string', minLength: 1, pattern: '\\S' }),
  );
  assert.match(output, /export type Fixture = string;/);
});

test('closed-object enforcement is runtime-only in generated static types', () => {
  const output = generateTypeScript(
    baseSchema({
      type: 'object',
      properties: { name: { type: 'string' } },
      required: ['name'],
      additionalProperties: false,
    }),
  );
  // TypeScript structural typing cannot express additionalProperties:false;
  // the generated type remains a normal object and the runtime validator
  // (src/core/schema-validator.test.ts) rejects the extra property.
  assert.match(output, /export type Fixture = \{/);
  assert.doesNotMatch(output, /never/);
});
