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
const archcheckManifest = path.join(root, 'tools', 'archcheck', 'Cargo.toml');
const failures = [];
let checks = 0;

function check(condition, message) {
  checks += 1;
  if (!condition) failures.push(message);
}

const coreLoopPrefix = 'crates/aether-core/src/core_loop/';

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

function persistenceAccessViolation(rel, text) {
  if (rel.startsWith(coreLoopPrefix)) return null;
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
    if (!candidate.pattern.test(text)) continue;
    if (candidate.allowWhen && candidate.allowWhen(rel, text)) continue;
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

function checkAstBoundaries(file) {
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
  if (rel.endsWith('/bin/aether-core.rs')) {
    argumentsList.push('--allow-exit-code', file);
  }
  if (rel.endsWith('/bin/export-schema.rs')) {
    argumentsList.push('--allow-fs', file);
  }
  if (rel.endsWith('/core_loop/persistence/store_marker_tests.rs')) {
    argumentsList.push('--allow-fs', file);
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

for (const crate of ['aether-domain', 'aether-protocol', 'aether-platform-api', 'aether-core']) {
  for (const file of walkRustFiles(crate)) {
    rustSourceFiles.push(file);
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

for (const file of rustSourceFiles) {
  checkAstBoundaries(file);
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
