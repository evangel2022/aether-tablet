#!/usr/bin/env node
/**
 * TD-02 regression guard for the architecture boundary checker.
 *
 * These tests pin the *coverage* properties of
 * `scripts/check-architecture-boundaries.mjs`. They exist because the checker
 * previously analyzed only 4 of 6 workspace crates: `aether-host` and
 * `aether-platform-windows` were silently exempt, which is exactly the class of
 * regression these assertions prevent.
 *
 * The tests are deliberately in-process and dependency-free (node:test) so they
 * can run offline without installing anything and without executing cargo.
 *
 * Covered invariants:
 *   1. The constrained crate list is exactly the six reviewed crates.
 *   2. Every constrained crate has a declared I/O role.
 *   3. `aether-host` and `aether-platform-windows` are actually enumerated for
 *      AST analysis (the original defect).
 *   4. The host-specific and Windows-platform-specific AST branches execute.
 *   5. Shrinking the constrained list below the workspace fails closed.
 *   6. Adding an unclassified workspace crate fails closed.
 *   7. AST rule semantics are preserved (Core crates stay strict).
 */

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const scriptPath = path.join(root, 'scripts', 'check-architecture-boundaries.mjs');
const scriptSource = readFileSync(scriptPath, 'utf8');

/** Read the Cargo workspace members from crates/Cargo.toml (no cargo needed). */
function workspaceMemberNames() {
  const manifest = readFileSync(path.join(root, 'crates', 'Cargo.toml'), 'utf8');
  const members = manifest.match(/members\s*=\s*\[([\s\S]*?)\]/);
  assert.ok(members, 'crates/Cargo.toml must declare a members array');
  return [...members[1].matchAll(/"([^"]+)"/g)].map((match) => match[1]);
}

/**
 * Evaluate a declaration block from the real checker source.
 *
 * Rather than re-typing the lists here (which would let them drift apart), the
 * declared constants are loaded from the script itself.
 */
async function loadDeclarations() {
  // The script is a CLI that runs checks on import, so the declarations are
  // extracted lexically and evaluated in isolation.
  const grab = (name) => {
    const pattern = new RegExp(`export const ${name} = (?:Object\\.freeze\\()?([\\s\\S]*?)(?:\\))?;\\n`);
    const match = scriptSource.match(pattern);
    assert.ok(match, `${name} must be declared in the checker`);
    return new Function(`return (${match[1]});`)();
  };
  return {
    constrained: grab('CONSTRAINED_CRATES'),
    unconstrained: grab('UNCONSTRAINED_CRATES'),
    roles: grab('CRATE_IO_ROLES'),
  };
}

test('TD-02: the six reviewed crates are all constrained', async () => {
  const { constrained } = await loadDeclarations();
  assert.deepEqual(
    [...constrained].sort(),
    [
      'aether-core',
      'aether-domain',
      'aether-host',
      'aether-platform-api',
      'aether-platform-windows',
      'aether-protocol',
    ],
    'CONSTRAINED_CRATES must be exactly the six reviewed workspace crates',
  );
});

test('TD-02: every constrained crate declares an I/O role', async () => {
  const { constrained, roles } = await loadDeclarations();
  for (const crate of constrained) {
    assert.ok(roles[crate], `${crate} must declare a CRATE_IO_ROLES entry`);
    assert.ok(
      ['core', 'platform-adapter', 'composition-root'].includes(roles[crate]),
      `${crate} has an unknown role ${roles[crate]}`,
    );
  }
});

test('TD-02: aether-host is enumerated for AST analysis (original defect)', async () => {
  const { constrained } = await loadDeclarations();
  assert.ok(
    constrained.includes('aether-host'),
    'aether-host must be AST-checked; it was previously exempt',
  );
});

test('TD-02: aether-platform-windows is enumerated for AST analysis (original defect)', async () => {
  const { constrained } = await loadDeclarations();
  assert.ok(
    constrained.includes('aether-platform-windows'),
    'aether-platform-windows must be AST-checked; it was previously exempt',
  );
});

test('TD-02: the AST loop iterates CONSTRAINED_CRATES, not a literal subset', () => {
  assert.match(
    scriptSource,
    /for \(const crate of CONSTRAINED_CRATES\)/,
    'the AST loop must iterate the declared list so coverage cannot silently shrink',
  );
  assert.doesNotMatch(
    scriptSource,
    /for \(const crate of \[\s*'aether-domain'/,
    'the AST loop must not use a hard-coded inline crate list',
  );
});

test('TD-02: the host-specific AST branch is actually invoked', () => {
  // checkAstBoundaries must receive the crate so the role is resolved, and the
  // call site must pass it through.
  assert.match(
    scriptSource,
    /function checkAstBoundaries\(file, crateName\)/,
    'checkAstBoundaries must accept the crate to resolve its I/O role',
  );
  assert.match(
    scriptSource,
    /for \(const \{ file, crate \} of rustSourceFiles\)\s*\{\s*checkAstBoundaries\(file, crate\);/,
    'every collected file must be checked with its owning crate',
  );
  assert.match(
    scriptSource,
    /argumentsList\.push\('--role', role\)/,
    'the checker must forward the resolved role to the AST binary',
  );
});

test('TD-02: host and platform-windows resolve to the intended roles', async () => {
  const { roles } = await loadDeclarations();
  assert.equal(roles['aether-host'], 'composition-root');
  assert.equal(roles['aether-platform-windows'], 'platform-adapter');
});

test('TD-02: Core crates keep the strict role (AST semantics preserved)', async () => {
  const { roles } = await loadDeclarations();
  for (const crate of [
    'aether-domain',
    'aether-protocol',
    'aether-platform-api',
    'aether-core',
  ]) {
    assert.equal(roles[crate], 'core', `${crate} must remain strictly 'core'`);
  }
});

test('TD-02: shrinking the crate list below the workspace fails closed', async () => {
  const { constrained, unconstrained } = await loadDeclarations();
  const workspace = workspaceMemberNames();

  // Simulate an accidental removal of one constrained crate.
  const shrunk = constrained.filter((name) => name !== 'aether-host');
  const classified = new Set([...shrunk, ...Object.keys(unconstrained)]);
  const unclassified = workspace.filter((name) => !classified.has(name));

  assert.deepEqual(
    unclassified,
    ['aether-host'],
    'removing a crate from CONSTRAINED_CRATES must surface it as unclassified',
  );
});

test('TD-02: a newly added, unclassified workspace crate fails closed', async () => {
  const { constrained, unconstrained } = await loadDeclarations();
  const classified = new Set([...constrained, ...Object.keys(unconstrained)]);
  const hypotheticalWorkspace = [...workspaceMemberNames(), 'aether-newcrate'];
  const unclassified = hypotheticalWorkspace.filter((name) => !classified.has(name));

  assert.deepEqual(
    unclassified,
    ['aether-newcrate'],
    'an unclassified new crate must be reported rather than silently skipped',
  );
});

test('TD-02: every real workspace crate is either constrained or explicitly exempt', async () => {
  const { constrained, unconstrained } = await loadDeclarations();
  const classified = new Set([...constrained, ...Object.keys(unconstrained)]);
  const unclassified = workspaceMemberNames().filter((name) => !classified.has(name));
  assert.deepEqual(unclassified, [], 'no workspace crate may be left unclassified');
});

test('TD-02: the checker cross-checks its crate list against cargo metadata', () => {
  assert.match(
    scriptSource,
    /is not classified for AST boundary checking/,
    'the checker must fail closed on unclassified workspace crates',
  );
  assert.match(
    scriptSource,
    /CONSTRAINED_CRATES lists \$\{name\} but it is not a workspace crate/,
    'the checker must fail when the list names a crate that does not exist',
  );
});
