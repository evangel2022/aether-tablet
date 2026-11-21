#!/usr/bin/env node
/**
 * Generate TypeScript protocol types from the Rust-emitted JSON Schema.
 *
 * The generator is intentionally fail-closed: only the explicit draft-07
 * subset produced by the Rust exporter is accepted. Unsupported keywords,
 * types and `$ref`s throw an error with the schema path instead of silently
 * degrading to `unknown` or `any`.
 */
import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const defaultSchemaPath = path.join(
  root,
  'crates',
  'aether-protocol',
  'schema',
  'protocol.schema.json',
);
const defaultOutputDir = path.join(root, 'src', 'core', 'generated');

const supportedKeywords = new Set([
  '$schema',
  '$ref',
  'definitions',
  'title',
  'description',
  'type',
  'format',
  'enum',
  'const',
  'oneOf',
  'anyOf',
  'allOf',
  'properties',
  'required',
  'additionalProperties',
  'items',
  'minLength',
  'maxLength',
  'pattern',
  'minimum',
  'maximum',
  'x-aether-protocol-version',
]);
const supportedTypes = new Set([
  'object',
  'array',
  'string',
  'integer',
  'number',
  'boolean',
  'null',
]);
const supportedFormats = new Set(['uint32', 'uint64']);
const identifierPattern = /^[A-Za-z_$][A-Za-z0-9_$]*$/;

function isRecord(value) {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function schemaPath(pathParts) {
  return pathParts.length === 0 ? '$' : `$.${pathParts.join('.')}`;
}

function fail(pathParts, message) {
  throw new Error(`${schemaPath(pathParts)}: ${message}`);
}

function checkDefinitionRef(ref, definitions, pathParts) {
  if (typeof ref !== 'string') fail(pathParts, '$ref must be a string');
  const prefix = '#/definitions/';
  if (!ref.startsWith(prefix)) fail(pathParts, `unsupported $ref ${JSON.stringify(ref)}`);
  const name = decodeURIComponent(ref.slice(prefix.length));
  if (!Object.prototype.hasOwnProperty.call(definitions, name)) {
    fail(pathParts, `unresolved $ref ${JSON.stringify(ref)}`);
  }
  return name;
}

function assertSupported(schema, pathParts, definitions, isRoot = false) {
  if (typeof schema === 'boolean') return;
  if (!isRecord(schema)) fail(pathParts, 'schema must be an object or boolean');

  for (const keyword of Object.keys(schema)) {
    if (!supportedKeywords.has(keyword)) {
      fail(pathParts, `unsupported keyword ${JSON.stringify(keyword)}`);
    }
  }

  if (isRoot) {
    if (schema.$schema !== 'http://json-schema.org/draft-07/schema#') {
      fail(pathParts, 'expected JSON Schema draft-07');
    }
    const version = schema['x-aether-protocol-version'];
    if (!Number.isInteger(version) || version < 1) {
      fail(pathParts, 'x-aether-protocol-version must be an integer >= 1');
    }
  } else {
    if (Object.prototype.hasOwnProperty.call(schema, '$schema')) {
      fail(pathParts, '$schema is only supported at the root');
    }
    if (Object.prototype.hasOwnProperty.call(schema, 'definitions')) {
      fail(pathParts, 'nested definitions are not supported');
    }
  }

  if (schema.$ref !== undefined) {
    checkDefinitionRef(schema.$ref, definitions, pathParts);
    const refSiblings = new Set(['$ref', 'description', 'title']);
    for (const keyword of Object.keys(schema)) {
      if (!refSiblings.has(keyword)) {
        fail(pathParts, `assertion sibling "${keyword}" is not supported next to $ref`);
      }
    }
  }

  const rawType = schema.type;
  const types = Array.isArray(rawType) ? rawType : rawType === undefined ? [] : [rawType];
  for (const type of types) {
    if (typeof type !== 'string' || !supportedTypes.has(type)) {
      fail(pathParts, `unsupported type ${JSON.stringify(type)}`);
    }
  }

  if (schema.format !== undefined && !supportedFormats.has(schema.format)) {
    fail(pathParts, `unsupported format ${JSON.stringify(schema.format)}`);
  }
  if (schema.enum !== undefined && (!Array.isArray(schema.enum) || schema.enum.length === 0)) {
    fail(pathParts, 'enum must be a non-empty array');
  }
  for (const key of ['minLength', 'maxLength']) {
    if (schema[key] !== undefined && (!Number.isInteger(schema[key]) || schema[key] < 0)) {
      fail(pathParts, `${key} must be an integer >= 0`);
    }
  }
  if (schema.pattern !== undefined && typeof schema.pattern !== 'string') {
    fail(pathParts, 'pattern must be a string');
  }
  for (const key of ['minimum', 'maximum']) {
    if (schema[key] !== undefined && (typeof schema[key] !== 'number' || !Number.isFinite(schema[key]))) {
      fail(pathParts, `${key} must be a finite number`);
    }
  }

  for (const combinator of ['oneOf', 'anyOf', 'allOf']) {
    if (schema[combinator] !== undefined) {
      if (!Array.isArray(schema[combinator]) || schema[combinator].length === 0) {
        fail(pathParts, `${combinator} must be a non-empty array`);
      }
      schema[combinator].forEach((child, index) =>
        assertSupported(child, [...pathParts, combinator, String(index)], definitions),
      );
    }
  }

  if (schema.properties !== undefined) {
    if (!isRecord(schema.properties)) fail(pathParts, 'properties must be an object');
    for (const [key, child] of Object.entries(schema.properties)) {
      assertSupported(child, [...pathParts, 'properties', key], definitions);
    }
  }
  if (schema.required !== undefined) {
    if (!Array.isArray(schema.required) || !schema.required.every((key) => typeof key === 'string')) {
      fail(pathParts, 'required must be an array of strings');
    }
    if (schema.properties === undefined) {
      fail(pathParts, 'required without properties is not supported');
    }
  }
  if (schema.additionalProperties !== undefined) {
    if (typeof schema.additionalProperties !== 'boolean') {
      assertSupported(schema.additionalProperties, [...pathParts, 'additionalProperties'], definitions);
    }
  }
  if (schema.items !== undefined) {
    assertSupported(schema.items, [...pathParts, 'items'], definitions);
  }
}

function renderPrimitiveType(type, node, pathParts, definitions, indent) {
  switch (type) {
    case 'string':
      return 'string';
    case 'integer':
    case 'number':
      return 'number';
    case 'boolean':
      return 'boolean';
    case 'null':
      return 'null';
    case 'array':
      if (node.items === undefined) fail(pathParts, 'array requires items');
      return `Array<${renderType(node.items, [...pathParts, 'items'], definitions, indent)}>`;
    case 'object':
      return renderObject(node, pathParts, definitions, indent);
    default:
      fail(pathParts, `unsupported type ${JSON.stringify(type)}`);
  }
}

function renderObject(node, pathParts, definitions, indent) {
  const properties = node.properties && isRecord(node.properties) ? node.properties : {};
  const required = new Set(Array.isArray(node.required) ? node.required : []);
  const lines = [];
  const hasProperties = Object.keys(properties).length > 0;
  const additional = node.additionalProperties;

  if (hasProperties && isRecord(additional)) {
    fail(pathParts, 'properties with schema-valued additionalProperties is not supported');
  }

  for (const [key, propertySchema] of Object.entries(properties)) {
    const docs = comment(propertySchema?.description, `${indent}  `);
    if (docs) lines.push(docs.trimEnd());
    const optional = required.has(key) ? '' : '?';
    const propertyType = renderType(
      propertySchema,
      [...pathParts, 'properties', key],
      definitions,
      `${indent}  `,
    );
    lines.push(`${indent}  ${propertyKey(key)}${optional}: ${propertyType};`);
  }

  if (!hasProperties) {
    if (additional === undefined || additional === true) return 'Record<string, unknown>';
    if (additional === false) return 'Record<string, never>';
    return `Record<string, ${renderType(additional, [...pathParts, 'additionalProperties'], definitions, indent)}>`;
  }

  return `{\n${lines.join('\n')}\n${indent}}`;
}

function renderType(node, pathParts, definitions, indent = '') {
  if (node === true) return 'unknown';
  if (node === false) return 'never';
  if (!isRecord(node)) fail(pathParts, 'invalid schema node');
  if (typeof node.$ref === 'string') {
    return checkDefinitionRef(node.$ref, definitions, pathParts);
  }

  if (Array.isArray(node.oneOf) || Array.isArray(node.anyOf)) {
    const variants = node.oneOf ?? node.anyOf;
    return variants
      .map((variant, index) => renderType(
        variant,
        [...pathParts, node.oneOf ? 'oneOf' : 'anyOf', String(index)],
        definitions,
        indent,
      ))
      .join(' | ');
  }
  if (Array.isArray(node.allOf)) {
    return node.allOf
      .map((variant, index) => renderType(
        variant,
        [...pathParts, 'allOf', String(index)],
        definitions,
        indent,
      ))
      .join(' & ');
  }
  if (Array.isArray(node.enum)) {
    return node.enum.map(literal).join(' | ');
  }
  if (Object.prototype.hasOwnProperty.call(node, 'const')) {
    return literal(node.const);
  }

  const types = Array.isArray(node.type) ? node.type : node.type === undefined ? [] : [node.type];
  if (types.length > 0) {
    return types
      .map((type) => renderPrimitiveType(type, node, pathParts, definitions, indent))
      .join(' | ');
  }
  if (node.properties !== undefined || node.additionalProperties !== undefined) {
    return renderObject(node, pathParts, definitions, indent);
  }
  fail(pathParts, 'schema has no supported type, properties or additionalProperties');
}

function literal(value) {
  if (value === null) return 'null';
  if (typeof value === 'string') return JSON.stringify(value);
  if (typeof value === 'number' || typeof value === 'boolean') return String(value);
  throw new Error(`unsupported literal ${JSON.stringify(value)}`);
}

function propertyKey(key) {
  return identifierPattern.test(key) ? key : JSON.stringify(key);
}

function comment(description, indent = '') {
  if (typeof description !== 'string' || description.trim() === '') return '';
  const lines = description
    .replace(/\*\//g, '*\\/')
    .split(/\r?\n/)
    .map((line) => line.trimEnd());
  return `${indent}/**\n${lines.map((line) => `${indent} * ${line}`).join('\n')}\n${indent} */\n`;
}

/** Render a TS module from a supported protocol schema. Exported for tests. */
export function generateTypeScript(schema) {
  if (!isRecord(schema)) throw new Error('schema root must be an object');
  const definitions = schema.definitions;
  if (!isRecord(definitions)) throw new Error('schema root must have definitions');

  assertSupported(schema, [], definitions, true);
  for (const [name, definition] of Object.entries(definitions)) {
    assertSupported(definition, ['definitions', name], definitions);
  }

  const definitionNames = Object.keys(definitions).sort();
  const chunks = [
    '// AUTO-GENERATED FILE — DO NOT EDIT BY HAND.',
    '// Source: crates/aether-protocol/schema/protocol.schema.json',
    '// Regenerate: npm run protocol:generate',
    '',
    `export const PROTOCOL_VERSION = ${schema['x-aether-protocol-version']} as const;`,
    '',
  ];

  for (const name of definitionNames) {
    if (!identifierPattern.test(name)) {
      throw new Error(`definition name is not a valid TypeScript identifier: ${name}`);
    }
    chunks.push(comment(definitions[name]?.description).trimEnd());
    chunks.push(
      `export type ${name} = ${renderType(definitions[name], ['definitions', name], definitions)};`,
    );
    chunks.push('');
  }

  return `${chunks.join('\n').replace(/\n{3,}/g, '\n\n').trimEnd()}\n`;
}

function main() {
  const schema = JSON.parse(readFileSync(defaultSchemaPath, 'utf8'));
  const generated = generateTypeScript(schema);
  const generatedSchemaPath = path.join(defaultOutputDir, 'protocol.schema.json');
  mkdirSync(defaultOutputDir, { recursive: true });
  writeFileSync(path.join(defaultOutputDir, 'protocol.ts'), generated, 'utf8');
  writeFileSync(
    generatedSchemaPath,
    `${JSON.stringify(schema, null, 2)}\n`,
    'utf8',
  );
  const rel = (file) => path.relative(root, file).replaceAll('\\', '/');
  console.log(
    `Generated ${rel(path.join(defaultOutputDir, 'protocol.ts'))} and ${rel(generatedSchemaPath)} from ${rel(defaultSchemaPath)} (${Object.keys(schema.definitions).length} types)`,
  );
}

const invokedDirectly =
  process.argv[1] !== undefined &&
  path.resolve(process.argv[1]).toLowerCase() ===
    path.resolve(fileURLToPath(import.meta.url)).toLowerCase();

if (invokedDirectly) {
  main();
}
