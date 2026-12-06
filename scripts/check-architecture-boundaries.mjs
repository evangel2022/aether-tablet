#!/usr/bin/env node
/**
 * Static architecture-boundary guard for the Rust Core.
 *
 * This check intentionally uses real Cargo metadata (--locked --offline)
 * instead of Cargo.toml regexes. That resolves dependency aliases to their
 * actual package names and inspects the transitive workspace graph.
 *
 * It also scans Rust src, tests and build.rs for platform/UI/file-system/
 * network/process APIs. Those Rust syntax checks are delegated to the
 * standalone `tools/archcheck` syn AST checker, which is not a Core runtime
 * dependency. The protocol schema exporter is the only development tool
 * allowed to write files.
 */
import { readFileSync, readdirSync, existsSync } from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

import {
  evaluateDependencyPolicy,
  loadPolicyManifest,
} from '../tools/archcheck/policy/dependency_policy.mjs';
import { checkPlatformApiSource } from '../tools/archcheck/policy/api_boundary.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const cratesDir = path.join(root, 'crates');

/**
 * P1-3A-4: the platform `cargo build` targets, used to describe the dependency
 * graph `cargo metadata` should resolve.
 *
 * Resolved from the toolchain rather than hard-coded so this stays correct on a
 * different machine or a cross-compiling setup. Falls back to the platforms this
 * project actually ships for if `rustc` cannot be queried, which keeps the check
 * runnable instead of turning a toolchain hiccup into a build failure.
 */
function hostTriple() {
  const result = spawnSync('rustc', ['-vV'], { encoding: 'utf8' });
  if (!result.error && result.status === 0) {
    const match = /^host:\s*(\S+)/m.exec(result.stdout ?? '');
    if (match) return match[1];
  }
  return process.platform === 'win32' ? 'x86_64-pc-windows-msvc' : 'x86_64-unknown-linux-gnu';
}

const HOST_TRIPLE = hostTriple();
const archcheckManifest = path.join(root, 'tools', 'archcheck', 'Cargo.toml');
const failures = [];
let checks = 0;

function check(condition, message) {
  checks += 1;
  if (!condition) failures.push(message);
}

const coreLoopPrefix = 'crates/aether-core/src/core_loop/';

/**
 * TD-02: every workspace crate whose Rust sources are subject to the AST
 * boundary checker. This list is explicit and exhaustive on purpose: a crate
 * must never become exempt from the architecture rules merely because it was
 * added to the Cargo workspace and forgotten here.
 *
 * The list is cross-checked against real `cargo metadata` below, so dropping an
 * entry or adding an unclassified crate fails the check instead of silently
 * reducing coverage.
 */
export const CONSTRAINED_CRATES = Object.freeze([
  'aether-domain',
  'aether-protocol',
  'aether-platform-api',
  'aether-platform-windows',
  'aether-core',
  'aether-agent',
  'aether-host',
  // P1-3A-4: analysed, not exempt. It gets the narrowest I/O role in the tree
  // (`network-client`), but every universal rule -- the platform/UI path
  // denylist, the unsafe_code single-module boundary, the process-API rules --
  // applies to it exactly as it does to the Core crates.
  'aether-llm',
]);

/**
 * Crates that are intentionally outside the AST rule set, each with the reason
 * it is exempt. Reviewed explicitly rather than left implicit.
 *
 * `tools/archcheck` is a separate Cargo workspace (its own Cargo.toml/lock) and
 * is the checker itself; it is not part of `crates/Cargo.toml`.
 */
export const UNCONSTRAINED_CRATES = Object.freeze({
  'aether-archcheck': 'standalone checker crate in tools/archcheck; not a Core runtime crate',
});

/**
 * Layered I/O authority per crate, mirroring `IoRole` in tools/archcheck.
 *
 * The four Core crates keep the original strict posture: no filesystem,
 * network, process or Windows-conditional code. The two boundary crates are
 * granted exactly the I/O their role requires and nothing else.
 *
 * This is not a relaxation of an existing boundary: before TD-02,
 * `aether-host` and `aether-platform-windows` were not analyzed by the AST
 * checker at all, so they had no rules. They now have explicit, enforced ones.
 */
export const CRATE_IO_ROLES = Object.freeze({
  'aether-domain': 'core',
  'aether-protocol': 'core',
  'aether-platform-api': 'core',
  'aether-core': 'core',
  // P1-2A: AgentRun domain crate. core role: it may not touch SQLite,
  // the Store or any platform capability.
  'aether-agent': 'core',
  'aether-platform-windows': 'platform-adapter',
  'aether-host': 'composition-root',
  // P1-3A-4: the LLM gateway is unavoidably a network client, and `aether-core`
  // must stay network-free. This role grants the network and nothing else --
  // no filesystem, no process API, no Windows-conditional code. It is strictly
  // narrower than `composition-root`, which is why the gateway did not simply
  // reuse that role.
  'aether-llm': 'network-client',
});

/**
 * AST exemptions applied per file. Each entry grants a single reviewed
 * capability to a single exact file; there is no crate-wide or pattern-wide
 * exemption.
 */
export const AST_FILE_EXEMPTIONS = Object.freeze([
  {
    pathSuffix: '/bin/aether-core.rs',
    flag: '--allow-exit-code',
    reason: 'host binary defines the process exit-code contract',
  },
  {
    pathSuffix: '/bin/export-schema.rs',
    flag: '--allow-fs',
    reason: 'protocol schema exporter is the only development tool allowed to write files',
  },
  {
    pathSuffix: '/core_loop/persistence/store_marker_tests.rs',
    flag: '--allow-fs',
    reason: 'store-marker fault test must create the marker file on disk',
  },
]);

/** Flags for one file, in stable order. */
function astExemptionsFor(relPath) {
  return AST_FILE_EXEMPTIONS.filter((entry) => relPath.endsWith(entry.pathSuffix)).map(
    (entry) => entry.flag,
  );
}

/**
 * CP2-B1: the only two files allowed to re-export application-level items
 * from the private `core_loop` module tree are the public facade
 * (`host_api/mod.rs`) and the opaque runtime owner module (`app_runtime.rs`).
 * Even there only whitelisted application concepts may cross the boundary.
 */
const FACADE_FILES = new Set([
  'crates/aether-core/src/host_api/mod.rs',
  'crates/aether-core/src/app_runtime.rs',
]);

const FACADE_ALLOWED_ITEMS = new Set([
  'CommandOrigin',
  'RuntimeHandle',
  'RuntimeRejection',
  'RuntimeState',
  'TaskSubmitOutcome',
  'QuerySubmitOutcome',
  'TaskCommand',
  'TaskCommandError',
  'TaskCommandSuccess',
  'TaskPage',
  'TaskPageQuery',
  'TaskQueryItem',
  'TaskState',
  'TaskStatusFilter',
  'TaskEventPage',
  'EventRecord',
  'PersistenceError',
  'QueryRequest',
  'QueryResponse',
  'QueryError',
  'RuntimeLoop',
  'CoreRuntime',
  'RuntimeReportView',
  'ShutdownRejected',
  // P1-5: the artifact storage contract. `ArtifactStore` is a pure trait -- it
  // names and verifies a payload but has no method that opens a file -- so it
  // carries no filesystem capability across the facade. The implementation lives
  // in `aether-host` (composition-root), which already has that authority under
  // TD-02. Listing these individually keeps the existing no-wildcard rule.
  'ArtifactStore',
  'ArtifactStoreError',
  'StoredArtifact',
  'is_valid_storage_key',
  'MAX_ARTIFACT_BYTES',
  // P1-5: the conversation command surface. These are the same shape as the
  // Task and AgentRun command types already listed: plain enums that name a
  // write, with no database capability of their own.
  'ConversationCommand',
  'ConversationCommandError',
  'ConversationCommandSuccess',
  // P1-8-3: the payload of `ConversationCommandSuccess::Deleted`. It has to be
  // reachable wherever that enum is, and it is the same kind of value -- ids and
  // counters describing what a command removed, with no capability of its own.
  'ConversationDeleteReport',
  // P1-5C: the shapes a delivery is built from.
  //
  // A caller has to construct a `Deliver` command, and that command carries a
  // draft made of these three. All three are plain values -- a filename, a media
  // type, a byte string, three ids and a list -- with no method that reads a
  // database or opens a file. Listing them keeps the no-wildcard rule and keeps
  // the facade's exposure to "the shapes a write is described with".
  'ArtifactPayload',
  'DeliveryDraft',
  'DeliveryOutcome',
  // P1-6B: one file an agent attempt produced.
  //
  // A structural counterpart of `ArtifactPayload`, and a plain value for the
  // same reason: a name, a media type and a byte string. It exists separately
  // because the executor boundary and the delivery boundary are different
  // contracts -- an attempt produces files, a delivery commits them -- and
  // sharing one type would let an attempt construct a delivery directly.
  'AgentArtifact',
  // P1-1C-FIX-R1: the Execution contract that may cross the facade.
  //
  // These seven names are the whole public execution surface an external
  // `Executor` implementation needs. They are listed individually on purpose:
  // no wildcard, no `Execution*` prefix rule, and no relaxation of the other
  // entries. None of them carries database capability — an executor is only
  // invoked, and the Runtime commits its result through
  // `Store::commit_execution_result_with_steps`. `Store`, `RuntimeLoop`,
  // `WriteTransaction` and `ReadTransaction` remain in FORBIDDEN_PUBLIC_TYPES.
  'Executor',
  'ExecutionRequest',
  'ExecutionOutcome',
  'ExecutionError',
  'ExecutionRecord',
  'ExecutionStepRecord',
  'ExecutionStepStatus',
  // P1-3A-4: the AgentExecutor contract.
  //
  // Same reasoning as the seven names above, for a second kind of external
  // executor. An LLM executor has to be a real network client, and the Core
  // crates are kept network-free, so that executor lives in its own crate
  // (`aether-llm`) and needs the trait plus the record types it returns in order
  // to be injected into the runtime.
  //
  // Listed individually, no wildcard and no `Agent*` prefix rule -- the same
  // posture as the group above. The names cover exactly one execution contract:
  // an executor is handed a bounded request and hands back a record. None of them
  // carries database capability; `Store`, `RuntimeLoop`, `WriteTransaction` and
  // `ReadTransaction` remain in FORBIDDEN_PUBLIC_TYPES.
  //
  // `EXECUTOR_KIND_DETERMINISTIC` is listed with `EXECUTOR_KIND_LLM` so the two
  // source labels stay described by one vocabulary; an external executor reads it
  // to assert it is not mislabelling itself.
  'AgentExecutor',
  'AgentExecutionRequest',
  'AgentExecutionRecord',
  'AgentExecutionOutcome',
  'AgentDelivery',
  'AgentStage',
  'AgentStageEvidence',
  'DeliveryProvenance',
  'EXECUTOR_KIND_LLM',
  'EXECUTOR_KIND_DETERMINISTIC',
]);

/** Type names that must never appear in a public Core API signature. */
const FORBIDDEN_PUBLIC_TYPES = [
  'RuntimeLoop',
  'WriteTransaction',
  'ReadTransaction',
  'Store',
];

function facadeAllowed(relPath, source) {
  const normalized = relPath.replace(/\\\\/g, '/');
  if (!FACADE_FILES.has(normalized)) return false;
  const reexports = source.match(/pub(?:\s*\([^)]*\))?\s+use\s+[^;]*\bcore_loop\b[^;]*;/g) ?? [];
  for (const statement of reexports) {
    const braces = statement.match(/\{([^}]*)\}/);
    let items;
    if (braces) {
      items = braces[1]
        .split(',')
        .map((item) => item.trim().split(/\s+as\s+/)[0].trim())
        .filter(Boolean);
    } else {
      // Single-item form: `pub use crate::core_loop::module::Item;`
      const single = statement.replace(/;$/, '').trim().split('::').pop();
      items = single ? [single.trim()] : [];
    }
    if (items.length === 0) return false;
    for (const item of items) {
      const base = item.split('::').pop() || item;
      if (!FACADE_ALLOWED_ITEMS.has(base)) return false;
    }
  }
  return reexports.length > 0;
}

/** CP2-B1: public facade signatures must not return internal handle types. */
function publicApiLeakViolation(relPath, source) {
  const normalized = relPath.replace(/\\\\/g, '/');
  if (normalized !== 'crates/aether-core/src/host_api/mod.rs') return null;
  const signatures = source.match(/pub fn [^{]*/g) ?? [];
  for (const signature of signatures) {
    const arrow = signature.indexOf('->');
    if (arrow < 0) continue;
    const ret = signature.slice(arrow + 2);
    for (const forbidden of FORBIDDEN_PUBLIC_TYPES) {
      if (new RegExp(`\\b${forbidden}\\b`).test(ret)) {
        return `public API returns internal type ${forbidden}`;
      }
    }
  }
  return null;
}

/**
 * Remove string/char literal contents so text inside a literal can never be
 * mistaken for real code.
 *
 * This matters for the public-exposure rule: a test that *enforces* the
 * boundary does so with `assert!(!lib.contains("pub mod core_loop"))`, and the
 * literal must not be read as an actual `pub mod` declaration.
 *
 * Only the literal bodies are blanked; line structure is preserved so reported
 * line numbers stay correct.
 */
function stripStringLiterals(source) {
  return source
    .replace(/(?<!["\\])(?:"(?:[^"\\\n]|\\.)*")/g, '""')
    .replace(/(?<!['\\])'(?:[^'\\\n]|\\.)+'/g, "''");
}

function persistenceAccessViolation(rel, text) {
  if (rel.startsWith(coreLoopPrefix)) return null;
  const code = stripStringLiterals(text);
  const patterns = [
    {
      pattern: /\b(?:crate|aether_core)::core_loop::persistence\b/,
      label: 'Persistence access outside the Core Loop module tree',
    },
    {
      pattern: /\b(?:crate|aether_core)::persistence\b/,
      label: 'removed public Persistence path',
    },
    {
      pattern: /\bpub(?:\s*\([^)]*\))?\s+(?:use|mod)\s+[^;]*\bcore_loop\b/,
      allowWhen: facadeAllowed,
      label: 'public Core Loop/Persistence re-export or module exposure',
    },
    {
      pattern: /\bpub\s+mod\s+persistence\b/,
      label: 'public Persistence module declaration',
    },
  ];
  for (const candidate of patterns) {
    if (!candidate.pattern.test(code)) continue;
    if (candidate.allowWhen && candidate.allowWhen(rel, code)) continue;
    return candidate.label;
  }
  return null;
}

const testPrincipalAllowedPrefix = `${coreLoopPrefix}a0/`;

function testPrincipalViolation(rel, text) {
  if (!/\bTestPrincipal\b/.test(text)) return null;
  if (rel.startsWith(testPrincipalAllowedPrefix)) return null;
  return 'TestPrincipal outside the cfg(test)-only a0 module';
}

function runTestPrincipalBoundarySelfTest() {
  const allowed = testPrincipalViolation(
    'crates/aether-core/src/core_loop/a0/identity.rs',
    'struct TestPrincipal;',
  );
  if (allowed) {
    console.error(`TestPrincipal boundary self-test FAIL: allowed path rejected: ${allowed}`);
    process.exit(1);
  }
  const forbidden = testPrincipalViolation(
    'crates/aether-core/src/lib.rs',
    'use crate::core_loop::a0::TestPrincipal;',
  );
  if (!forbidden) {
    console.error('TestPrincipal boundary self-test FAIL: production reference accepted');
    process.exit(1);
  }

  const fixtureRoot = path.join(
    root,
    'tools',
    'archcheck',
    'fixtures',
    'test-principal',
  );
  const runFixture = (fixture) => {
    const result = spawnSync(
      'cargo',
      [
        'run',
        '--quiet',
        '--offline',
        '--locked',
        '--manifest-path',
        archcheckManifest,
        '--',
        fixture,
      ],
      {
        cwd: root,
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'pipe'],
      },
    );
    return result;
  };
  const contextRoot = path.join(fixtureRoot, 'contexts');
  const positiveFixtures = [
    path.join(root, 'crates', 'aether-core', 'src', 'core_loop', 'a0', 'identity.rs'),
    path.join(fixtureRoot, 'production', 'legit_module.rs'),
    path.join(fixtureRoot, 'production', 'data_include.rs'),
    path.join(fixtureRoot, 'production', 'ordinary_module.rs'),
    path.join(contextRoot, 'safe', 'src', 'lib.rs'),
    path.join(contextRoot, 'repeated', 'src', 'lib.rs'),
    path.join(contextRoot, 'cycle', 'src', 'lib.rs'),
    path.join(contextRoot, 'path_child_safe', 'src', 'lib.rs'),
  ];
  for (const fixture of positiveFixtures) {
    const result = runFixture(fixture);
    if (result.status !== 0) {
      console.error(
        `TestPrincipal boundary self-test FAIL: allowed fixture rejected: ${fixture}: ${
          (result.stderr || result.stdout || '').trim()
        }`,
      );
      process.exit(1);
    }
  }
  for (const name of [
    'direct',
    'alias',
    'glob',
    'reexport',
    'qualified',
    'intermediate',
    'path_direct',
    'path_nested',
    'path_traversal',
    'include_direct',
    'include_nested',
    'include_dynamic',
    'path_dynamic',
    'path_outside',
    'path_windows',
    'path_case',
    'cfg_attr_path',
    'cfg_attr_nested',
    'cfg_attr_production',
    'cfg_attr_test',
    'path_taint',
    'include_taint',
    'include_nested_taint',
    'nested_module_taint',
    'ordinary_module_taint',
    'include_ordinary_taint',
  ]) {
    const fixture = path.join(fixtureRoot, 'production', `${name}.rs`);
    const result = runFixture(fixture);
    if (result.status === 0) {
      console.error(
        `TestPrincipal boundary self-test FAIL: negative fixture ${name} was accepted`,
      );
      process.exit(1);
    }
  }
  for (const name of [
    'taint',
    'three',
    'include_path',
    'inline',
    'missing',
    'cycle_second',
    'path_child_taint',
    'path_child_nested',
    'path_child_include',
    'path_child_inline',
  ]) {
    const fixture = path.join(contextRoot, name, 'src', 'lib.rs');
    const result = runFixture(fixture);
    if (result.status === 0) {
      console.error(
        `TestPrincipal boundary self-test FAIL: context fixture ${name} was accepted`,
      );
      process.exit(1);
    }
  }
  const a0NotAllowed = runFixture(
    path.join(fixtureRoot, 'core_loop', 'a0', 'not_allowed.rs'),
  );
  if (a0NotAllowed.status === 0) {
    console.error(
      'TestPrincipal boundary self-test FAIL: A0 file outside exact allowlist was accepted',
    );
    process.exit(1);
  }
  console.log('TestPrincipal boundary self-test PASS');
}

function runPersistenceBoundarySelfTest() {
  const forbiddenRel = 'crates/aether-core/src/not_core_loop/forbidden.rs';
  const forbidden = persistenceAccessViolation(
    forbiddenRel,
    'use crate::core_loop::persistence::Store;',
  );
  if (!forbidden) {
    console.error('Persistence boundary self-test FAIL: synthetic access was not rejected');
    process.exit(1);
  }
  const allowedRel = 'crates/aether-core/src/core_loop/persistence/tests.rs';
  if (persistenceAccessViolation(allowedRel, 'use crate::core_loop::persistence::Store;')) {
    console.error('Persistence boundary self-test FAIL: Core Loop path was rejected');
    process.exit(1);
  }
  const reexport = persistenceAccessViolation(
    forbiddenRel,
    'pub use crate::core_loop::persistence::Store;',
  );
  if (!reexport) {
    console.error('Persistence boundary self-test FAIL: public re-export was not rejected');
    process.exit(1);
  }
  const remodule = persistenceAccessViolation(
    'crates/aether-core/src/lib.rs',
    'pub mod persistence;',
  );
  if (!remodule) {
    console.error('Persistence boundary self-test FAIL: public module was not rejected');
    process.exit(1);
  }
  console.log('Persistence boundary self-test PASS');
}

if (process.argv.includes('--self-test-persistence-boundary')) {
  runPersistenceBoundarySelfTest();
  process.exit(0);
}

if (process.argv.includes('--self-test-test-principal-boundary')) {
  runTestPrincipalBoundarySelfTest();
  process.exit(0);
}

/**
 * P0-4C-B2-A6-P1-R1: the controlled `unsafe` boundary.
 *
 * The workspace lint is `unsafe_code = "deny"` (relaxed from `forbid` because
 * `forbid` cannot be overridden by any `allow`, and Win32 security APIs are
 * `unsafe fn`). That means the boundary is now a *convention* unless something
 * enforces it mechanically — this is that something.
 *
 * Exactly five files may contain an `unsafe_code` allow:
 *   crates/aether-platform-windows/src/acl.rs
 *   crates/aether-platform-windows/src/dpapi.rs
 *   crates/aether-platform-windows/src/uac_reset.rs
 *   crates/aether-platform-windows/src/process_identity.rs
 *   crates/aether-platform-windows/src/authenticode.rs
 *
 * The list stays an exact enumeration: no prefix, no wildcard, no directory rule.
 * Adding an entry is a deliberate, reviewable act, which is the point of keeping
 * it here rather than scattering the permission through the tree.
 *
 * The check covers Rust sources (`src`, `tests`, `examples`, `benches`,
 * `build.rs`) across every crate, plus a Cargo manifest check so the exception
 * cannot be smuggled in via `[lints]` in a Cargo.toml.
 */
export const UNSAFE_ALLOW_MODULES = new Set([
  'crates/aether-platform-windows/src/acl.rs',
  // P1-3A-5: DPAPI (CryptProtectData / CryptUnprotectData / LocalFree) for the
  // credential store. A distinct file from the DACL boundary so each unsafe grant
  // corresponds to exactly one reviewed OS surface.
  'crates/aether-platform-windows/src/dpapi.rs',
  // AETHER-LOCAL-IDENTITY-2C: the UAC password-reset boundary. It needs
  // ShellExecuteW (raise the real elevation prompt), CreateNamedPipeW with an
  // explicit DACL, GetNamedPipeClientProcessId (who actually connected), and
  // OpenProcessToken + GetTokenInformation(TokenElevation) (is that process
  // elevated). Every one of those is an `unsafe fn`. Keeping it in its own file
  // preserves the one-grant-one-surface rule rather than piling a second OS
  // surface into `acl.rs`.
  'crates/aether-platform-windows/src/uac_reset.rs',
  // AETHER-LOCAL-IDENTITY-2C-R1: OpenProcess + QueryFullProcessImageNameW, the
  // handle-based identity check. Split from `uac_reset.rs` so the file that
  // decides "is this our helper" is auditable on its own.
  'crates/aether-platform-windows/src/process_identity.rs',
  // AETHER-LOCAL-IDENTITY-2C-R2: WinVerifyTrust, the Authenticode check on the
  // reset helper. Its own file so the signature policy is auditable in isolation.
  'crates/aether-platform-windows/src/authenticode.rs',
]);

/** Human-readable rendering of the allowlist, for violation messages. */
const UNSAFE_ALLOW_MODULES_LABEL = [...UNSAFE_ALLOW_MODULES].join(' or ');

/**
 * Directories scanned for `unsafe_code` overrides, on top of `src`/`tests`.
 */
const UNSAFE_SCAN_SUBDIRS = ['src', 'tests', 'examples', 'benches', 'test'];

/**
 * Returns a violation message when `rel` is not allowed to relax `unsafe_code`
 * but its source still does, otherwise `null`.
 *
 * Matches any of: `#[allow(unsafe_code)]`, `#![allow(unsafe_code)]`,
 * `allow(unsafe_code)` with arbitrary inner spacing, and the
 * `cfg_attr(..., allow(unsafe_code))` form.
 */
export function unsafeAllowViolation(rel, source) {
  if (UNSAFE_ALLOW_MODULES.has(rel)) return null;
  // Deliberately loose: any mention of `allow(... unsafe_code ...)` in any
  // spelling counts as a violation, including bare mentions in comments. A
  // false positive here is cheap (rename a comment); a false negative would
  // silently defeat the single-module boundary.
  const pattern = /allow\s*\([^)]*\bunsafe_code\b/;
  if (!pattern.test(source)) return null;
  return `${rel} may not relax unsafe_code (only ${UNSAFE_ALLOW_MODULES_LABEL} may)`;
}

/**
 * Returns a violation message when a Cargo.toml relaxes `unsafe_code` above
 * `deny` outside the workspace root manifest.
 */
export function unsafeCargoViolation(rel, text) {
  // The workspace root manifest is the single place allowed to state the policy.
  if (rel === 'crates/Cargo.toml') return null;
  const pattern = /unsafe_code\s*=\s*["'](?:allow|warn|forbid)["']/;
  if (!pattern.test(text)) return null;
  return `${rel} may not override the workspace unsafe_code policy`;
}

/**
 * Self-test: proves the unsafe guard actually rejects unauthorized overrides.
 * Run with `--self-test-unsafe-boundary`.
 */
function runUnsafeBoundarySelfTest() {
  const unapproved = 'crates/aether-core/src/lib.rs';
  const cases = [
    ['#[allow(unsafe_code)]\nfn f() {}', true],
    ['#![allow(unsafe_code)]', true],
    ['# [ allow ( unsafe_code ) ]\nfn f() {}', true],
    ['#[cfg_attr(test, allow(unsafe_code))]\nmod m;', true],
    ['#[allow(unsafe_code, clippy::all)]\nfn f() {}', true],
    ['// allow(unsafe_code) mentioned in a comment', true],
    ['fn safe() {}', false],
    ['#[allow(dead_code)]\nfn f() {}', false],
  ];
  let failures = 0;
  for (const [src, shouldViolate] of cases) {
    const violation = unsafeAllowViolation(unapproved, src) !== null;
    if (violation !== shouldViolate) {
      failures += 1;
      console.error(
        `unsafe self-test FAILED: expected violation=${shouldViolate} for ${JSON.stringify(src)}`,
      );
    }
  }
  // Every approved module must never be flagged...
  for (const modulePath of UNSAFE_ALLOW_MODULES) {
    if (unsafeAllowViolation(modulePath, '#![allow(unsafe_code)]') !== null) {
      failures += 1;
      console.error(`unsafe self-test FAILED: approved module ${modulePath} was flagged`);
    }
  }
  // ...and nothing else may slip in. A third file, a prefix and a bare stem must
  // all still be refused: the allowlist is an exact set, not a namespace.
  for (const outsider of [
    'crates/aether-platform-windows/src/other.rs',
    'crates/aether-platform-windows/src/dpapi_extra.rs',
    'crates/aether-platform-windows/src/dpapi',
    'crates/aether-core/src/lib.rs',
  ]) {
    if (unsafeAllowViolation(outsider, '#![allow(unsafe_code)]') === null) {
      failures += 1;
      console.error(`unsafe self-test FAILED: unapproved module ${outsider} was accepted`);
    }
  }
  // Cargo-level overrides outside the root manifest must be rejected.
  if (unsafeCargoViolation('crates/aether-core/Cargo.toml', '[lints.rust]\nunsafe_code = "allow"') === null) {
    failures += 1;
    console.error('unsafe self-test FAILED: crate Cargo override was accepted');
  }
  if (unsafeCargoViolation('crates/Cargo.toml', 'unsafe_code = "deny"') !== null) {
    failures += 1;
    console.error('unsafe self-test FAILED: workspace manifest was flagged');
  }
  console.log(`unsafe boundary self-test ${failures === 0 ? 'PASS' : `FAIL (${failures})`}`);
  process.exit(failures === 0 ? 0 : 1);
}

if (process.argv.includes('--self-test-unsafe-boundary')) {
  runUnsafeBoundarySelfTest();
}

function walk(dir, results = []) {
  if (!existsSync(dir)) return results;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walk(full, results);
    else results.push(full);
  }
  return results;
}

function walkRustFiles(crate) {
  const files = [];
  for (const relative of ['src', 'tests']) {
    const dir = path.join(cratesDir, crate, relative);
    for (const file of walk(dir)) {
      if (file.endsWith('.rs')) files.push(file);
    }
  }
  const buildScript = path.join(cratesDir, crate, 'build.rs');
  if (existsSync(buildScript)) files.push(buildScript);
  return files;
}

function relative(file) {
  return path.relative(root, file).replaceAll('\\', '/');
}

function metadata() {
  const result = spawnSync(
    'cargo',
    [
      'metadata',
      '--manifest-path',
      path.join(cratesDir, 'Cargo.toml'),
      '--locked',
      '--offline',
      '--format-version',
      '1',
      // P1-3A-4: resolve the dependency graph for the platform this workspace
      // is actually built for, exactly as `cargo build`/`cargo test` do.
      //
      // Without this, `cargo metadata` resolves EVERY target's dependency tree,
      // so a crate that is only reachable on a foreign target (the LLM
      // gateway's HTTP client pulls `windows-sys` for non-Windows builds) has to
      // be present in the local registry even though it can never be compiled
      // here. That made an offline machine unable to run this check at all.
      //
      // This narrows WHICH graph is described; it does not relax a single
      // boundary rule. Every policy below -- the forbidden path segments, the
      // single-module `unsafe` allowance, the constrained-crate list -- is
      // applied exactly as before.
      '--filter-platform',
      HOST_TRIPLE,
    ],
    {
      cwd: root,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'inherit'],
    },
  );
  if (result.error) {
    failures.push(`cargo metadata failed: ${result.error.message}`);
    return null;
  }
  if (result.status !== 0) {
    failures.push(`cargo metadata exited with code ${result.status}`);
    return null;
  }
  try {
    return JSON.parse(result.stdout);
  } catch (error) {
    failures.push(`cargo metadata returned invalid JSON: ${error.message}`);
    return null;
  }
}

const cargoMetadata = metadata();
const workspacePackageNames = new Set();

if (cargoMetadata) {
  const packagesById = new Map(cargoMetadata.packages.map((pkg) => [pkg.id, pkg]));
  const workspaceIds = new Set(cargoMetadata.workspace_members);

  for (const id of workspaceIds) {
    const pkg = packagesById.get(id);
    if (pkg) workspacePackageNames.add(pkg.name);
  }

  for (const required of [
    'aether-domain',
    'aether-protocol',
    'aether-core',
    'aether-platform-api',
    'aether-platform-windows',
    'aether-host',
  ]) {
    check(workspacePackageNames.has(required), `workspace is missing ${required}`);
  }

  // TD-02: the AST crate list must match the real Cargo workspace exactly.
  // Any crate present in the workspace but missing from CONSTRAINED_CRATES (and
  // not explicitly reviewed in UNCONSTRAINED_CRATES) would silently escape the
  // AST rules, so it fails closed here instead.
  const classifiedCrates = new Set([
    ...CONSTRAINED_CRATES,
    ...Object.keys(UNCONSTRAINED_CRATES),
  ]);
  for (const name of workspacePackageNames) {
    check(
      classifiedCrates.has(name),
      `workspace crate ${name} is not classified for AST boundary checking; ` +
        'add it to CONSTRAINED_CRATES or record it in UNCONSTRAINED_CRATES with a reason',
    );
  }
  for (const name of CONSTRAINED_CRATES) {
    check(
      workspacePackageNames.has(name),
      `CONSTRAINED_CRATES lists ${name} but it is not a workspace crate`,
    );
  }

  let policy = null;
  try {
    policy = loadPolicyManifest(
      path.join(root, 'tools', 'archcheck', 'policy', 'platform-windows-dependencies.json'),
    );
  } catch (error) {
    check(false, `dependency policy could not be loaded: ${error.message}`);
  }

  // Preserve the historical package-name denylist as a second, fail-closed
  // check. Exact approved package IDs are exempt; any other Windows/UI package
  // is still rejected. The policy engine performs the root/target/edge-aware
  // validation below.
  const approvedIds = new Set(
    (policy?.approved_packages ?? []).map((pkg) => pkg.id),
  );
  const bannedDependencyPatterns = [
    { label: 'Tauri', pattern: /^tauri(?:-|$)/ },
    { label: '@tauri-apps', pattern: /^@tauri-apps(?:\/|$)/ },
    { label: 'Electron', pattern: /^electron(?:-|$)/ },
    { label: 'Windows', pattern: /^windows(?:-|$)/ },
    { label: 'windows-sys', pattern: /^windows-sys(?:-|$)/ },
    { label: 'winapi', pattern: /^winapi(?:-|$)/ },
    { label: 'WebAssembly/browser', pattern: /^(web-sys|wasm-bindgen|js-sys)(?:-|$)/ },
    { label: 'React', pattern: /^(react|react-dom)(?:-|$)/ },
  ];
  for (const pkg of cargoMetadata.packages) {
    for (const banned of bannedDependencyPatterns) {
      check(
        !banned.pattern.test(pkg.name) || approvedIds.has(pkg.id),
        `${banned.label} dependency present outside the exact approved closure: ${pkg.id}`,
      );
    }
  }

  // The policy review record is intentionally allowed to approve packages that
  // are not installed yet. If any approved package becomes reachable, the
  // complete exact closure and every edge are validated.
  if (policy) {
    try {
      const policyViolations = evaluateDependencyPolicy(cargoMetadata, policy);
      check(
        policyViolations.length === 0,
        `dependency policy violations:\n${policyViolations.join('\n')}`,
      );
    } catch (error) {
      check(false, `dependency policy could not be evaluated: ${error.message}`);
    }
  }
} else {
  failures.push('dependency graph could not be inspected');
}

function checkAstBoundaries(file, crateName) {
  const rel = relative(file);
  const argumentsList = [
    'run',
    '--quiet',
    '--offline',
    '--locked',
    '--manifest-path',
    archcheckManifest,
    '--',
  ];
  // TD-02: the crate's reviewed I/O role selects which capabilities are legal.
  const role = CRATE_IO_ROLES[crateName];
  if (role === undefined) {
    check(false, `${rel}: no I/O role declared for crate ${crateName}`);
    return;
  }
  argumentsList.push('--role', role);
  // TD-02: exemptions come from the declarative table so the host and Windows
  // platform files are checked with the same mechanism as everything else.
  for (const flag of astExemptionsFor(rel)) {
    argumentsList.push(flag, file);
  }
  argumentsList.push(file);

  const result = spawnSync('cargo', argumentsList, {
    cwd: root,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  check(
    result.status === 0,
    `${rel}: AST architecture check failed: ${
      (result.stderr || result.stdout || result.error?.message || 'unknown checker error').trim()
    }`,
  );
}

const rustSourceFiles = [];
for (const file of walkRustFiles('aether-platform-api')) {
  const rel = relative(file);
  const apiViolations = checkPlatformApiSource(readFileSync(file, 'utf8'), rel);
  check(
    apiViolations.length === 0,
    `platform API boundary violations:\n${apiViolations.join('\n')}`,
  );
}

for (const crate of CONSTRAINED_CRATES) {
  for (const file of walkRustFiles(crate)) {
    rustSourceFiles.push({ file, crate });
    const text = readFileSync(file, 'utf8');
    const rel = relative(file);
    check(
      !/src[/\\]data/.test(text) && !/@\/data/.test(text),
      `${rel} must not depend on the React UI data layer`,
    );
    const persistenceViolation = persistenceAccessViolation(rel, text);
    check(
      !persistenceViolation,
      `${rel}: ${persistenceViolation ?? 'unauthorized Persistence access'}`,
    );
    const testPrincipalIssue = testPrincipalViolation(rel, text);
    check(
      !testPrincipalIssue,
      `${rel}: ${testPrincipalIssue ?? 'unauthorized TestPrincipal access'}`,
    );
  }
}

const coreLoopModulePath = path.join(
  root,
  'crates/aether-core/src/core_loop/mod.rs',
);
const coreLoopModuleText = existsSync(coreLoopModulePath)
  ? readFileSync(coreLoopModulePath, 'utf8')
  : '';
check(
  /#\[cfg\(test\)\]\s*\n\s*mod a0;/.test(coreLoopModuleText),
  'core_loop/mod.rs must gate the a0 module behind #[cfg(test)]',
);
check(
  !/\bpub\s+mod\s+a0\b/.test(coreLoopModuleText),
  'a0 must never be a public module',
);

for (const { file, crate } of rustSourceFiles) {
  checkAstBoundaries(file, crate);
}

// P0-4C-B2-A6-P1-R1: enforce the controlled unsafe boundary across every crate,
// including directories the AST walker does not cover.
for (const crate of [...CONSTRAINED_CRATES, ...Object.keys(UNCONSTRAINED_CRATES ?? {})]) {
  for (const sub of UNSAFE_SCAN_SUBDIRS) {
    for (const file of walk(path.join(cratesDir, crate, sub))) {
      if (!file.endsWith('.rs')) continue;
      const rel = relative(file);
      const violation = unsafeAllowViolation(rel, readFileSync(file, 'utf8'));
      check(!violation, violation ?? 'unauthorized unsafe_code override');
    }
  }
  const buildScript = path.join(cratesDir, crate, 'build.rs');
  if (existsSync(buildScript)) {
    const rel = relative(buildScript);
    const violation = unsafeAllowViolation(rel, readFileSync(buildScript, 'utf8'));
    check(!violation, violation ?? 'unauthorized unsafe_code override');
  }
  const manifest = path.join(cratesDir, crate, 'Cargo.toml');
  if (existsSync(manifest)) {
    const rel = relative(manifest);
    const violation = unsafeCargoViolation(rel, readFileSync(manifest, 'utf8'));
    check(!violation, violation ?? 'unauthorized unsafe_code policy override');
  }
}

// The workspace manifest must state `deny`, and the one approved module must
// still carry its allow (so the boundary cannot silently disappear).
{
  const workspaceManifest = readFileSync(path.join(cratesDir, 'Cargo.toml'), 'utf8');
  check(
    /unsafe_code\s*=\s*"deny"/.test(workspaceManifest),
    'crates/Cargo.toml must set unsafe_code = "deny"',
  );
  for (const modulePath of UNSAFE_ALLOW_MODULES) {
    const approvedPath = path.join(root, modulePath);
    check(
      existsSync(approvedPath) &&
        /allow\s*\(\s*unsafe_code\s*\)/.test(readFileSync(approvedPath, 'utf8')),
      `${modulePath} must remain an approved unsafe boundary`,
    );
  }
}

const tsCoreFiles = walk(path.join(root, 'src', 'core'));
for (const file of tsCoreFiles) {
  if (!file.endsWith('.ts')) continue;
  const text = readFileSync(file, 'utf8');
  check(
    !/\bfrom ['"]react['"]|from ['"]react-dom['"]|@\/components|@\/pages|@\/state/.test(text),
    `${relative(file)} must not depend on React UI modules`,
  );
}

const tauriLock = existsSync(path.join(cratesDir, 'Cargo.lock'))
  ? readFileSync(path.join(cratesDir, 'Cargo.lock'), 'utf8')
  : '';
check(!/name = "tauri(?:-[^"]+)?"/.test(tauriLock), 'Cargo.lock must not contain Tauri packages');

// Process/fs/net negative syntax cases live in tools/archcheck's unit tests,
// which exercise the AST checker directly. The Tauri dependency negative case
// remains in the metadata section above.

if (failures.length > 0) {
  console.error(`Architecture boundary check FAIL (${checks} checks, ${failures.length} failures):`);
  for (const failure of failures) console.error(`- ${failure}`);
  process.exit(1);
}

console.log(`Architecture boundary check PASS (${checks} checks).`);
