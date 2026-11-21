import generatedSchema from '@/core/generated/protocol.schema.json';

/**
 * Fail-closed JSON Schema runtime validator.
 *
 * Dialect: JSON Schema draft-07. This is the dialect emitted by the Rust
 * `schemars` exporter (`$schema: http://json-schema.org/draft-07/schema#`).
 * The implementation deliberately supports a small, explicit keyword subset:
 * unsupported keywords, unknown types and unresolved `$ref`s are rejected as
 * schema-definition errors instead of being silently ignored.
 *
 * Review decision: a mature validator (Ajv) was evaluated, but using it would
 * add a second validation dependency and still require strict unknown-keyword
 * configuration. This dependency-free whitelist implementation keeps the
 * generated Rust contract as the single source of truth and fails closed.
 */
type SchemaNode = Record<string, unknown>;

export interface SchemaValidationResult {
  valid: boolean;
  errors: string[];
}

export class SchemaDefinitionError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'SchemaDefinitionError';
  }
}

const draft07Uri = 'http://json-schema.org/draft-07/schema#';
const rootSchema = generatedSchema as unknown as SchemaNode;
const definitions = readDefinitions(rootSchema);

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
  'not',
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
const MAX_UINT32 = 4_294_967_295;
const MAX_SAFE_INTEGER = 9_007_199_254_740_991;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function readDefinitions(schema: unknown): Record<string, SchemaNode> {
  if (!isRecord(schema)) {
    throw new SchemaDefinitionError('protocol schema root must be an object');
  }
  const defs = schema.definitions;
  if (!isRecord(defs)) {
    throw new SchemaDefinitionError('protocol schema must have an object definitions map');
  }
  for (const [name, definition] of Object.entries(defs)) {
    if (!isRecord(definition) && typeof definition !== 'boolean') {
      throw new SchemaDefinitionError(`definition ${name} must be an object or boolean`);
    }
  }
  return defs as Record<string, SchemaNode>;
}

function schemaPath(path: string): string {
  return `$schema${path}`;
}

function assertFiniteNumber(value: unknown, path: string): number {
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    throw new SchemaDefinitionError(`${path} must be a finite number`);
  }
  return value;
}

function auditNode(schema: unknown, path: string, isRoot = false): void {
  if (typeof schema === 'boolean') return;
  if (!isRecord(schema)) {
    throw new SchemaDefinitionError(`${path} must be an object or boolean schema`);
  }

  for (const keyword of Object.keys(schema)) {
    if (!supportedKeywords.has(keyword)) {
      throw new SchemaDefinitionError(`${path}: unsupported JSON Schema keyword "${keyword}"`);
    }
  }

  if (isRoot) {
    if (schema.$schema !== draft07Uri) {
      throw new SchemaDefinitionError(
        `${path}: expected JSON Schema draft-07 dialect ${draft07Uri}`,
      );
    }
    if (schema.definitions !== undefined && !isRecord(schema.definitions)) {
      throw new SchemaDefinitionError(`${path}.definitions must be an object`);
    }
    const version = schema['x-aether-protocol-version'];
    if (version !== undefined && (!Number.isInteger(version) || (version as number) < 1)) {
      throw new SchemaDefinitionError(`${path}.x-aether-protocol-version must be an integer >= 1`);
    }
  } else {
    if (Object.prototype.hasOwnProperty.call(schema, '$schema')) {
      throw new SchemaDefinitionError(`${path}: $schema is only supported at the root`);
    }
    if (Object.prototype.hasOwnProperty.call(schema, 'definitions')) {
      throw new SchemaDefinitionError(`${path}: nested definitions are not supported`);
    }
  }

  if (typeof schema.$ref === 'string') {
    if (!schema.$ref.startsWith('#/definitions/')) {
      throw new SchemaDefinitionError(`${path}: unsupported $ref "${schema.$ref}"`);
    }
    const name = decodeURIComponent(schema.$ref.slice('#/definitions/'.length));
    if (!Object.prototype.hasOwnProperty.call(definitions, name)) {
      throw new SchemaDefinitionError(`${path}: unresolved $ref "${schema.$ref}"`);
    }
    const refSiblings = new Set(['$ref', 'description', 'title']);
    for (const keyword of Object.keys(schema)) {
      if (!refSiblings.has(keyword)) {
        throw new SchemaDefinitionError(
          `${path}: assertion sibling "${keyword}" is not supported next to $ref`,
        );
      }
    }
  } else if (schema.$ref !== undefined) {
    throw new SchemaDefinitionError(`${path}.$ref must be a string`);
  }

  const rawType = schema.type;
  const types = Array.isArray(rawType) ? rawType : rawType === undefined ? [] : [rawType];
  for (const type of types) {
    if (typeof type !== 'string' || !supportedTypes.has(type)) {
      throw new SchemaDefinitionError(`${path}: unsupported type ${JSON.stringify(type)}`);
    }
  }

  if (schema.format !== undefined) {
    if (typeof schema.format !== 'string' || !supportedFormats.has(schema.format)) {
      throw new SchemaDefinitionError(
        `${path}: unsupported format ${JSON.stringify(schema.format)}`,
      );
    }
  }

  if (schema.enum !== undefined) {
    if (!Array.isArray(schema.enum) || schema.enum.length === 0) {
      throw new SchemaDefinitionError(`${path}.enum must be a non-empty array`);
    }
  }

  if (schema.minLength !== undefined) {
    if (!Number.isInteger(schema.minLength) || (schema.minLength as number) < 0) {
      throw new SchemaDefinitionError(`${path}.minLength must be an integer >= 0`);
    }
  }
  if (schema.maxLength !== undefined) {
    if (!Number.isInteger(schema.maxLength) || (schema.maxLength as number) < 0) {
      throw new SchemaDefinitionError(`${path}.maxLength must be an integer >= 0`);
    }
  }
  if (schema.pattern !== undefined) {
    if (typeof schema.pattern !== 'string') {
      throw new SchemaDefinitionError(`${path}.pattern must be a string`);
    }
    try {
      new RegExp(schema.pattern);
    } catch {
      throw new SchemaDefinitionError(`${path}.pattern is not a valid regular expression`);
    }
  }
  if (schema.minimum !== undefined) assertFiniteNumber(schema.minimum, `${path}.minimum`);
  if (schema.maximum !== undefined) assertFiniteNumber(schema.maximum, `${path}.maximum`);

  for (const combinator of ['oneOf', 'anyOf', 'allOf'] as const) {
    if (schema[combinator] !== undefined) {
      if (!Array.isArray(schema[combinator]) || schema[combinator].length === 0) {
        throw new SchemaDefinitionError(`${path}.${combinator} must be a non-empty array`);
      }
      schema[combinator].forEach((child, index) =>
        auditNode(child, `${path}.${combinator}[${index}]`),
      );
    }
  }
  if (schema.not !== undefined) auditNode(schema.not, `${path}.not`);

  if (schema.properties !== undefined) {
    if (!isRecord(schema.properties)) {
      throw new SchemaDefinitionError(`${path}.properties must be an object`);
    }
    for (const [key, property] of Object.entries(schema.properties)) {
      auditNode(property, `${path}.properties.${key}`);
    }
  }

  if (schema.required !== undefined) {
    if (!Array.isArray(schema.required) || !schema.required.every((key) => typeof key === 'string')) {
      throw new SchemaDefinitionError(`${path}.required must be an array of strings`);
    }
  }

  if (schema.additionalProperties !== undefined) {
    if (typeof schema.additionalProperties !== 'boolean') {
      auditNode(schema.additionalProperties, `${path}.additionalProperties`);
    }
  }

  if (schema.items !== undefined) {
    auditNode(schema.items, `${path}.items`);
  }
}

function collectRefs(schema: unknown, path: string, refs: Set<string>): void {
  if (!isRecord(schema)) return;
  if (typeof schema.$ref === 'string') refs.add(schema.$ref);
  for (const key of ['oneOf', 'anyOf', 'allOf', 'not', 'items', 'additionalProperties']) {
    const child = schema[key];
    if (Array.isArray(child)) {
      child.forEach((entry, index) => collectRefs(entry, `${path}.${key}[${index}]`, refs));
    } else {
      collectRefs(child, `${path}.${key}`, refs);
    }
  }
  if (isRecord(schema.properties)) {
    for (const [key, child] of Object.entries(schema.properties)) {
      collectRefs(child, `${path}.properties.${key}`, refs);
    }
  }
}

/** Validate that the generated schema uses only supported draft-07 features. */
export function assertRootSchema(schema: unknown = rootSchema): void {
  auditNode(schema, '$schema', true);
  if (!isRecord(schema) || !isRecord(schema.definitions)) {
    throw new SchemaDefinitionError('protocol schema root definitions are missing');
  }
  for (const [name, definition] of Object.entries(schema.definitions)) {
    auditNode(definition, schemaPath(`.definitions.${name}`));
  }
  const refs = new Set<string>();
  collectRefs(schema, '$schema', refs);
  for (const ref of refs) {
    const name = ref.startsWith('#/definitions/') ? ref.slice('#/definitions/'.length) : '';
    if (!name || !Object.prototype.hasOwnProperty.call(schema.definitions, name)) {
      throw new SchemaDefinitionError(`unresolved schema reference: ${ref}`);
    }
  }
}

assertRootSchema(rootSchema);

function unicodeLength(value: string): number {
  return Array.from(value).length;
}

function valuesEqual(left: unknown, right: unknown): boolean {
  if (left === right) return true;
  if (Array.isArray(left) && Array.isArray(right)) {
    return left.length === right.length && left.every((v, i) => valuesEqual(v, right[i]));
  }
  if (isRecord(left) && isRecord(right)) {
    const leftKeys = Object.keys(left);
    const rightKeys = Object.keys(right);
    return (
      leftKeys.length === rightKeys.length &&
      leftKeys.every((key) => valuesEqual(left[key], right[key]))
    );
  }
  return false;
}

function resolveRef(ref: string): unknown {
  const prefix = '#/definitions/';
  if (!ref.startsWith(prefix)) {
    throw new SchemaDefinitionError(`unsupported $ref: ${ref}`);
  }
  const name = decodeURIComponent(ref.slice(prefix.length));
  if (!Object.prototype.hasOwnProperty.call(definitions, name)) {
    throw new SchemaDefinitionError(`unresolved $ref: ${ref}`);
  }
  return definitions[name];
}

function typeMatches(type: string, value: unknown): boolean {
  switch (type) {
    case 'object':
      return isRecord(value);
    case 'array':
      return Array.isArray(value);
    case 'string':
      return typeof value === 'string';
    case 'integer':
      return typeof value === 'number' && Number.isSafeInteger(value);
    case 'number':
      return typeof value === 'number' && Number.isFinite(value);
    case 'boolean':
      return typeof value === 'boolean';
    case 'null':
      return value === null;
    default:
      throw new SchemaDefinitionError(`unsupported type: ${type}`);
  }
}

function formatError(schema: Record<string, unknown>, value: unknown): string | null {
  if (schema.format === undefined) return null;
  if (typeof value !== 'number' || !Number.isSafeInteger(value)) {
    return `format ${schema.format} requires a JavaScript-safe integer`;
  }
  if (schema.format === 'uint32' && (value < 0 || value > MAX_UINT32)) {
    return `format uint32 is outside 0..${MAX_UINT32}`;
  }
  if (schema.format === 'uint64' && (value < 0 || value > MAX_SAFE_INTEGER)) {
    return `format uint64 is outside 0..${MAX_SAFE_INTEGER}`;
  }
  return null;
}

function validateNode(
  schema: unknown,
  value: unknown,
  path: string,
  errors: string[],
  depth = 0,
): void {
  if (depth > 64) throw new SchemaDefinitionError('schema recursion limit reached');
  if (typeof schema === 'boolean') {
    if (!schema) errors.push(`${path}: false schema does not allow a value`);
    return;
  }
  if (!isRecord(schema)) {
    throw new SchemaDefinitionError(`${path}: invalid schema node`);
  }

  if (typeof schema.$ref === 'string') {
    validateNode(resolveRef(schema.$ref), value, path, errors, depth + 1);
    return;
  }

  if (Array.isArray(schema.allOf)) {
    for (const child of schema.allOf) validateNode(child, value, path, errors, depth + 1);
  }

  if (Array.isArray(schema.oneOf)) {
    let matches = 0;
    for (const child of schema.oneOf) {
      const childErrors: string[] = [];
      validateNode(child, value, path, childErrors, depth + 1);
      if (childErrors.length === 0) matches += 1;
    }
    if (matches !== 1) {
      errors.push(`${path}: oneOf must match exactly one branch (matched ${matches})`);
    }
  }

  if (Array.isArray(schema.anyOf)) {
    const matched = schema.anyOf.some((child) => {
      const childErrors: string[] = [];
      validateNode(child, value, path, childErrors, depth + 1);
      return childErrors.length === 0;
    });
    if (!matched) errors.push(`${path}: anyOf matched no branch`);
  }

  if (schema.not !== undefined) {
    const childErrors: string[] = [];
    validateNode(schema.not, value, path, childErrors, depth + 1);
    if (childErrors.length === 0) errors.push(`${path}: not schema matched`);
  }

  if (Array.isArray(schema.enum) && !schema.enum.some((candidate) => valuesEqual(candidate, value))) {
    errors.push(`${path}: value is not in enum`);
  }
  if (Object.prototype.hasOwnProperty.call(schema, 'const') && !valuesEqual(schema.const, value)) {
    errors.push(`${path}: value does not match const`);
  }

  const rawType = schema.type;
  const types = Array.isArray(rawType) ? rawType : rawType === undefined ? [] : [rawType];
  if (types.length > 0 && !types.some((type) => typeMatches(type as string, value))) {
    errors.push(`${path}: expected ${types.join(' or ')}`);
    return;
  }

  const formatProblem = formatError(schema, value);
  if (formatProblem) errors.push(`${path}: ${formatProblem}`);

  if (typeof value === 'number') {
    if (typeof schema.minimum === 'number' && value < schema.minimum) {
      errors.push(`${path}: number is below minimum`);
    }
    if (typeof schema.maximum === 'number' && value > schema.maximum) {
      errors.push(`${path}: number is above maximum`);
    }
  }

  if (typeof value === 'string') {
    if (typeof schema.minLength === 'number' && unicodeLength(value) < schema.minLength) {
      errors.push(`${path}: string is shorter than minLength`);
    }
    if (typeof schema.maxLength === 'number' && unicodeLength(value) > schema.maxLength) {
      errors.push(`${path}: string is longer than maxLength`);
    }
    if (typeof schema.pattern === 'string' && !new RegExp(schema.pattern).test(value)) {
      errors.push(`${path}: string does not match pattern`);
    }
  }

  if (Array.isArray(value) && schema.items !== undefined) {
    value.forEach((item, index) =>
      validateNode(schema.items, item, `${path}[${index}]`, errors, depth + 1),
    );
  }

  if (
    isRecord(value) &&
    (schema.properties !== undefined ||
      schema.required !== undefined ||
      schema.additionalProperties !== undefined)
  ) {
    if (!isRecord(schema.properties) && schema.properties !== undefined) {
      throw new SchemaDefinitionError(`${path}: properties must be an object`);
    }
    const properties = isRecord(schema.properties) ? schema.properties : {};
    const known = new Set(Object.keys(properties));
    const required = new Set(
      Array.isArray(schema.required)
        ? schema.required.filter((key): key is string => typeof key === 'string')
        : [],
    );
    for (const key of required) {
      if (!Object.prototype.hasOwnProperty.call(value, key)) {
        errors.push(`${path}.${key}: required property is missing`);
      }
    }
    for (const [key, propertySchema] of Object.entries(properties)) {
      if (Object.prototype.hasOwnProperty.call(value, key)) {
        validateNode(propertySchema, value[key], `${path}.${key}`, errors, depth + 1);
      }
    }
    if (schema.additionalProperties === false) {
      for (const key of Object.keys(value)) {
        if (!known.has(key)) errors.push(`${path}.${key}: additional property is not allowed`);
      }
    } else if (schema.additionalProperties !== undefined && schema.additionalProperties !== true) {
      for (const key of Object.keys(value)) {
        if (!known.has(key)) {
          validateNode(
            schema.additionalProperties,
            value[key],
            `${path}.${key}`,
            errors,
            depth + 1,
          );
        }
      }
    }
  }
}

/** Validate one value against an arbitrary supported Schema node. */
export function validateValueAgainstSchema(schema: unknown, value: unknown): SchemaValidationResult {
  auditNode(schema, '$schema');
  const errors: string[] = [];
  validateNode(schema, value, '$', errors);
  return { valid: errors.length === 0, errors };
}

/** Validate a payload against a named definition in the generated schema. */
export function validateProtocolPayload(
  schemaName: string,
  value: unknown,
): SchemaValidationResult {
  if (!Object.prototype.hasOwnProperty.call(definitions, schemaName)) {
    throw new SchemaDefinitionError(`unknown protocol schema: ${schemaName}`);
  }
  const errors: string[] = [];
  validateNode(definitions[schemaName], value, '$', errors);
  return { valid: errors.length === 0, errors };
}
