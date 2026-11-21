# Aether OS Protocol Contract

## Scope

This document freezes the B1/R2 System Core wire contract. It does not define
an IPC transport. Named Pipe framing, request correlation and the Shell client
are B2 work.

## Protocol version

- Current protocol version: **1**.
- `PROTOCOL_VERSION` is a single compiled constant in `aether-protocol`.
- B2 uses an **exact version handshake**: the Shell sends `hello` with
  `protocol_version` and an unsupported value is rejected with
  `unsupported_protocol_version`, `accepted: false`, and no simulated success.
- No version negotiation or fallback is implemented in this stage.
- DTO structure validation accepts a syntactically valid uint32 version;
  handshake acceptance additionally requires exact equality with the current
  protocol version. The TypeScript boundary exposes
  `parseHelloRequestStructure` for structure-only diagnostics and
  `parseHelloRequest` for handshake acceptance. `parseHelloResponse` and
  `parseSnapshotResponse` also enforce the current version.

## Wire format

- JSON-RPC style messages with a future 4-byte little-endian length prefix and
  UTF-8 JSON payload are B2 scope; this document only freezes the payloads.
- All IDs are non-empty strings. Empty or whitespace-only IDs are rejected.
- IDs are normalized by trimming leading/trailing whitespace during
  deserialization and parser validation.
- Unknown kinds, unresolved references and malformed messages are rejected.

## Strings and identifiers

- **IDs are validated newtypes**: `TaskId`, `AgentId`, `AppId`, `RunId`,
  `RequestId`, `EventId`, plus provenance `provider_id`/`model_id`. They trim
  surrounding whitespace and reject empty/whitespace-only values.
- **Free-form text accepts any JSON string**, including empty and
  whitespace-only strings, because the Rust Serde DTOs and generated JSON Schema
  define these fields as plain strings. This includes `client_name`,
  `client_version`, `core_version`, `prompt`, `locale`, `title`, `name`, `role`,
  `message`, `principal`, `capability_id`, `stage_id`, and `icon_id`.
- `stage_id`/`icon_id`/`principal`/`capability_id` are not currently typed
  identifier newtypes; capability semantics may add stronger checks in B2, but
  protocol v1 must not make TypeScript reject values that Rust and Schema
  accept.
- `parseHelloRequestStructure` accepts any structurally valid uint32 version;
  `parseHelloRequest` is the exact-version handshake entry.

## Unknown fields

| Area | Policy |
| --- | --- |
| `RuntimeProvenance` | Strict. Unknown fields are rejected; both schema branches use `additionalProperties: false`. |
| Other protocol DTOs | Rust ignores unknown fields and the generated schema does not close the object. This permits additive evolution. Parsers validate known fields and currently ignore unknown fields. |
| Static vs runtime | Generated TypeScript types cannot express closed objects; `additionalProperties: false` is enforced by the runtime validator/parser, never by the compiler. |
| Handshake/version | An unsupported protocol version fails explicitly; it is never treated as a compatible request. |

Any change from "ignore unknown fields" to strict rejection for a non-provenance
DTO is a compatibility decision and must be documented before B2.

## Optional and required fields

- Optional fields may be added under protocol version 1 only if old readers can
  safely ignore them and no existing field changes meaning.
- Adding a required field, removing a field, changing a field type or changing
  its semantics requires a new **major** protocol version.
- `RuntimeProvenance` is special: `model` requires `model_id`, while
  `simulated` must not contain `model_id` at all (including `null`).

## Numeric contract

- `u32` fields use JSON integers in the range `0..=4_294_967_295`.
- `u64` timestamp fields use the `UnixMillis` newtype. JSON numbers must be
  JavaScript-safe integers in the range `0..=9_007_199_254_740_991`.
- Values beyond the JavaScript-safe range are rejected by Rust deserialization
  and by the TypeScript parser; precision is never silently lost.
- The full `u64` range would require a new decimal-string wire format, which is
  not part of protocol version 1.

## Timestamps

All `*_ms` protocol timestamps are **Unix epoch milliseconds** and are
serialized as JSON numbers through `UnixMillis`:

- `HelloResponse.server_time_ms`
- `PingRequest.sent_at_ms`
- `PingResponse.received_at_ms`
- `CommandRequest.submitted_at_ms`
- `RunEvent.at_ms` (all branches)
- `TaskSnapshot.created_at_ms`, `TaskSnapshot.updated_at_ms`
- `CapabilityDecision.expires_at_ms`
- `SnapshotResponse.generated_at_ms`

## Runtime validation

The TypeScript side validates the generated draft-07 schema and then runs
explicit semantic parsers for every DTO. The validator is a fail-closed
whitelist implementation: unsupported keywords, unknown types, unresolved
`$ref`s, malformed schemas and `oneOf` ambiguities are errors, not silent
passes.

### Static TypeScript types vs runtime schema

Generated TypeScript types describe the structural shape only. They cannot
express JSON Schema `additionalProperties: false`; for example, a generated
union branch for `RuntimeProvenance` is a normal TypeScript object type and
structurally permits extra properties at compile time. The runtime schema
validator enforces the closed-object rule and rejects extra properties.

All protocol boundaries must therefore call the runtime parser/validator before
trusting a value. A successful TypeScript compile is not a runtime validation
result and is never accepted as a substitute for parser validation.

Ajv 6.15.0 is present only as a transitive ESLint dependency, not as a declared
runtime dependency. Adopting it would require a direct dependency addition and
strict unknown-keyword configuration. The dependency-free whitelist validator
was selected instead so the generated Rust contract remains the only schema
source of truth; its supported dialect and keyword subset are explicit and
tested.

## Incompatible Core/Shell combinations

If the handshake version does not match, the Core returns a protocol error with
`unsupported_protocol_version`, `accepted: false`, and no accepted session.
The caller must not fall back to processing commands with a mismatched
protocol. A future version may add negotiation, but that is not part of B2.
