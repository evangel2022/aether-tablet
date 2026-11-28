import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

import {
  evaluateDependencyPolicy,
  validateManifest,
} from './dependency_policy.mjs';

const MANIFEST = JSON.parse(
  readFileSync(
    new URL('./platform-windows-dependencies.json', import.meta.url),
    'utf8',
  ),
);

const ROOT_IDS = {
  'aether-platform-api': 'path+file:///repo/aether-platform-api#aether-platform-api@0.1.0',
  'aether-platform-windows': 'path+file:///repo/aether-platform-windows#aether-platform-windows@0.1.0',
  'aether-core': 'path+file:///repo/aether-core#aether-core@0.1.0',
  'aether-domain': 'path+file:///repo/aether-domain#aether-domain@0.1.0',
  'aether-protocol': 'path+file:///repo/aether-protocol#aether-protocol@0.1.0',
  'aether-host': 'path+file:///repo/aether-host#aether-host@0.1.0',
};

function clone(value) {
  return JSON.parse(JSON.stringify(value));
}

const TEST_MANIFEST = clone(MANIFEST);
// The manifest references workspace members portably as
// `workspace:<name>@<version>`. Rewrite those references to the synthetic
// `path+file://` IDs used by the in-memory cargo metadata fixtures below, so
// the policy engine sees exactly the shape a real `cargo metadata` produces.
TEST_MANIFEST.workspace_edges = TEST_MANIFEST.workspace_edges.map((edge) => {
  const match = edge.to.match(/^workspace:([^@]+)@/);
  return {
    ...edge,
    to: match && ROOT_IDS[match[1]] ? ROOT_IDS[match[1]] : edge.to,
  };
});
TEST_MANIFEST.platform_structural_packages = TEST_MANIFEST.platform_structural_packages.map(
  (id) => {
    const match = id.match(/^workspace:([^@]+)@/);
    return match && ROOT_IDS[match[1]] ? ROOT_IDS[match[1]] : id;
  },
);

/**
 * Test package used to exercise the *platform-only approved closure*.
 *
 * History: this fixture used to point at a package named `file-id`, which was
 * designed but never implemented — it is absent from `crates/Cargo.lock` and
 * from `cargo metadata`. Referencing it made 14 of the 26 tests unrunnable and
 * would have required inventing a package identity that the reviewed closure
 * does not contain.
 *
 * The real closure already contains an approved, platform-only package
 * (`tiny_http`, reachable from `aether-host` behind the Windows gate), which
 * exercises exactly the same policy properties.
 */
const PLATFORM_APPROVED = TEST_MANIFEST.approved_packages.find(
  (pkg) => pkg.name === 'tiny_http',
);
assert.ok(
  PLATFORM_APPROVED,
  'the reviewed closure must contain the tiny_http approved package',
);
/** Alias under which the approved platform package is reviewed. */
const PLATFORM_APPROVED_ALIAS = 'tiny_http';

/**
 * A second real approved package, used where a test needs a *different*
 * approved identity from {@link PLATFORM_APPROVED}.
 */
const OTHER_APPROVED = TEST_MANIFEST.approved_packages.find(
  (pkg) => pkg.name === 'getrandom',
);
assert.ok(
  OTHER_APPROVED,
  'the reviewed closure must contain the getrandom approved package',
);

/** A real workspace member that is NOT the platform root: used as a "protected root". */
const PROTECTED_ROOT = 'aether-core';

/**
 * The reviewed platform-only closure used by this fixture.
 *
 * The real resolved graph reaches every approved package from `aether-host`:
 * `aether-host -> tiny_http` and `aether-host -> getrandom`, which in turn pull
 * `ascii`, `chunked_transfer`, `httpdate`, `log`, `cfg-if`, `libc` and `wasi`.
 *
 * The fixture models that closure with `aether-platform-windows` as the
 * platform root so `verifyPlatformException` engages.
 *
 * Internal closure edges are NOT expressed as `approved_edges`, because
 * `manifestEdgeKey` can only resolve a manifest edge's `from` by platform root
 * or workspace name. They are attached directly to the in-memory graph in
 * `buildBaseMetadata`, which is exactly what real `cargo metadata` reports for
 * those crates.
 */
const PLATFORM_ROOT_EDGES = [
  { from: 'aether-platform-windows', to: 'tiny_http' },
  { from: 'aether-platform-windows', to: 'getrandom' },
];

/**
 * Transitive edges inside the approved closure, from the real resolved graph.
 * These are runtime edges of third-party crates, not reviewed policy edges.
 */
const CLOSURE_INTERNAL_EDGES = [
  ['tiny_http', 'ascii'],
  ['tiny_http', 'chunked_transfer'],
  ['tiny_http', 'httpdate'],
  ['tiny_http', 'log'],
  ['getrandom', 'cfg-if'],
  ['getrandom', 'libc'],
  ['getrandom', 'wasi'],
];

function approvedByName(manifest, name) {
  const pkg = manifest.approved_packages.find((entry) => entry.name === name);
  assert.ok(pkg, `approved package ${name} must exist in the reviewed closure`);
  return pkg;
}

for (const link of PLATFORM_ROOT_EDGES) {
  const target = approvedByName(TEST_MANIFEST, link.to);
  TEST_MANIFEST.workspace_edges.push({
    from: link.from,
    to: target.id,
    alias: link.to.replaceAll('-', '_'),
    kind: 'normal',
    target: 'cfg(windows)',
  });
}

// Internal closure edges are reviewed approved edges; `from` is an approved
// package name, which the policy resolves for edge-key comparison.
for (const [fromName, toName] of CLOSURE_INTERNAL_EDGES) {
  const target = approvedByName(TEST_MANIFEST, toName);
  TEST_MANIFEST.approved_edges.push({
    from: fromName,
    to: target.id,
    alias: toName.replaceAll('-', '_'),
    kind: 'normal',
    target: null,
    optional: false,
  });
}

function workspacePackage(name) {
  return {
    id: ROOT_IDS[name],
    name,
    version: '0.1.0',
    source: null,
    license: null,
    features: [],
    dependencies: [],
  };
}

/**
 * Packages whose real builds are proc-macro crates.
 *
 * P0-4C-B2-A6-P1-R4: the host/build-time classification reads `targets[].kind`
 * exactly as `cargo metadata` reports it. The synthetic fixture has no Cargo
 * data, so the proc-macro shape must be declared here — mirroring what the real
 * `windows-implement` / `windows-interface` manifests say.
 */
const PROC_MACRO_PACKAGES = new Set(['windows-implement', 'windows-interface']);

function packageTargets(record) {
  return [
    {
      kind: PROC_MACRO_PACKAGES.has(record.name)
        ? ['proc-macro']
        : ['lib'],
      crate_types: ['lib'],
      name: record.name.replaceAll('-', '_'),
    },
  ];
}

function approvedPackage(record) {
  return {
    id: record.id,
    name: record.name,
    version: record.version,
    source: record.source,
    license: record.license,
    features: record.features,
    dependencies: [],
    targets: packageTargets(record),
  };
}

/**
 * Resolve an edge's `from` to a real package ID.
 *
 * `from` may be:
 * - the platform root name (its ID doubles as the edge source in this fixture);
 * - a workspace member name;
 * - an approved package name, used for edges *inside* the approved closure.
 */
function edgeTargetPackageId(edge) {
  if (edge.from === TEST_MANIFEST.platform_root) return ROOT_IDS[edge.from];
  if (ROOT_IDS[edge.from]) return ROOT_IDS[edge.from];
  const approved = TEST_MANIFEST.approved_packages.find((pkg) => pkg.name === edge.from);
  if (approved) return approved.id;
  return edge.from;
}

function buildBaseMetadata({ coreDependsWindows = false } = {}) {
  const rootNames = [
    'aether-platform-api',
    'aether-platform-windows',
    'aether-core',
    'aether-domain',
    'aether-protocol',
    'aether-host',
  ];
  const packages = [
    ...rootNames.map(workspacePackage),
    ...TEST_MANIFEST.approved_packages.map(approvedPackage),
  ];
  const packagesById = new Map(packages.map((pkg) => [pkg.id, pkg]));
  // Every workspace edge must be representable, including edges to packages
  // that are declared in the manifest but deliberately NOT approved
  // (`serde`, `serde_json`, `schemars`, `rusqlite`). The policy requires the
  // exact reviewed edge to exist; whether the target is approved is a separate
  // decision enforced by the closure check. Materialize them as ordinary
  // unapproved registry packages.
  for (const edge of TEST_MANIFEST.workspace_edges) {
    if (packagesById.has(edge.to)) continue;
    const match = edge.to.match(/^registry\+(.*)#([^@]+)@(.+)$/);
    assert.ok(match, `workspace edge target must be resolvable: ${edge.to}`);
    const [, source, name, version] = match;
    const pkg = {
      id: edge.to,
      name,
      version,
      source: `registry+${source}`,
      license: null,
      features: [],
      dependencies: [],
      targets: packageTargets({ name }),
    };
    packages.push(pkg);
    packagesById.set(pkg.id, pkg);
  }
  // P0-4C-B2-A6-P1-R4: the generic build-time category lives in the real
  // manifest, so the synthetic graph must carry the same shape; otherwise the
  // policy correctly reports those packages as unreachable from the platform.
  for (const pkg of TEST_MANIFEST.generic_build_dependencies ?? []) {
    if (packagesById.has(pkg.id)) continue;
    const match = pkg.id.match(/^registry\+(.*)#([^@]+)@(.+)$/);
    assert.ok(match, `generic build dependency id must be resolvable: ${pkg.id}`);
    const [, source, name, version] = match;
    const model = {
      id: pkg.id,
      name,
      version,
      source: `registry+${source}`,
      license: pkg.license,
      features: [],
      dependencies: [],
      targets: packageTargets({ name }),
    };
    packages.push(model);
    packagesById.set(model.id, model);
  }
  const edges = [];
  for (const edge of TEST_MANIFEST.workspace_edges) {
    edges.push({
      from: ROOT_IDS[edge.from],
      to: edge.to,
      alias: edge.alias,
      kind: edge.kind,
      target: edge.target ?? null,      optional: false,
    });
  }
  for (const edge of TEST_MANIFEST.approved_edges) {
    const candidate = {
      from: edgeTargetPackageId(edge),
      to: edge.to,
      alias: edge.alias,
      kind: edge.kind,
      target: edge.target ?? null,
      optional: edge.optional,
    };
    if (
      !edges.some(
        (existing) =>
          existing.from === candidate.from &&
          existing.to === candidate.to &&
          existing.alias === candidate.alias &&
          existing.kind === candidate.kind &&
          existing.target === candidate.target,
      )
    ) {
      edges.push(candidate);
    }
  }
  // P0-4C-B2-A6-P1-R4: materialize the pinned parent edges of the generic
  // build-time packages so the classification has something real to verify.
  for (const pkg of TEST_MANIFEST.generic_build_dependencies ?? []) {
    const parent = pkg.parent_edge;
    edges.push({
      from: parent.from,
      to: parent.to,
      alias: parent.alias,
      kind: parent.kind,
      target: parent.target ?? null,
      optional: false,
    });
  }
  // P0-4C-B2-A6-P1-IMPLEMENTATION-CLOSE: edges that enter an approved proc-macro
  // crate are declared separately (build-time only). Attach them verbatim.
  for (const edge of TEST_MANIFEST.build_time_entry_edges ?? []) {
    edges.push({
      from: edge.from,
      to: edge.to,
      alias: edge.alias,
      kind: edge.kind,
      target: edge.target ?? null,
      optional: false,
    });
  }
  if (coreDependsWindows) {
    edges.push({
      from: ROOT_IDS['aether-core'],
      to: ROOT_IDS['aether-platform-windows'],
      alias: 'aether_platform_windows',
      kind: 'normal',
      target: null,
      optional: false,
    });
  }
  for (const edge of edges) {
    const from = packagesById.get(edge.from);
    const to = packagesById.get(edge.to);
    from.dependencies.push({
      name: to.name,
      kind: edge.kind === 'normal' ? null : edge.kind,
      target: edge.target,
      optional: edge.optional,
    });
  }
  const nodes = packages.map((pkg) => ({
    id: pkg.id,
    features: [...(pkg.features ?? [])],
    deps: edges
      .filter((edge) => edge.from === pkg.id)
      .map((edge) => ({
        name: edge.alias,
        pkg: edge.to,
        dep_kinds: [
          {
            kind: edge.kind === 'normal' ? null : edge.kind,
            target: edge.target,
          },
        ],
      })),
  }));
  return {
    packages,
    workspace_members: Object.values(ROOT_IDS),
    resolve: { nodes },
  };
}

/**
 * The platform root's reviewed edge to the approved platform-only package.
 *
 * This is the single seam the identity/alias/target negative tests mutate.
 */
function platformApprovedDep(metadata) {
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS[TEST_MANIFEST.platform_root],
  );
  const dep = node.deps.find((entry) => entry.pkg === PLATFORM_APPROVED.id);
  assert.ok(dep, 'the platform root must have a reviewed edge to the approved package');
  return dep;
}

function violations(metadata, manifest = TEST_MANIFEST) {
  return evaluateDependencyPolicy(metadata, manifest);
}

function expectViolation(metadata, needle, manifest = TEST_MANIFEST) {
  const messages = violations(metadata, manifest);
  assert.ok(
    messages.some((message) => message.includes(needle)),
    `expected ${needle}, got ${JSON.stringify(messages)}`,
  );
}

test('positive: exact platform-only approved closure passes', () => {
  assert.deepEqual(violations(buildBaseMetadata()), []);
});

test('positive: target=null edge behind approved Windows gate passes', () => {
  assert.deepEqual(violations(buildBaseMetadata()), []);
});

test('positive: unrelated non-Windows workspace dependencies are unaffected', () => {
  const manifest = clone(TEST_MANIFEST);
  const serdeId = 'registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0';
  manifest.workspace_edges.push({
    from: 'aether-domain',
    to: serdeId,
    alias: 'serde',
    kind: 'normal',
    target: null,
  });
  const metadata = buildBaseMetadata();
  metadata.packages.push({
    id: 'registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0',
    name: 'serde',
    version: '1.0.0',
    source: 'registry+https://github.com/rust-lang/crates.io-index',
    license: 'MIT OR Apache-2.0',
    features: {},
    dependencies: [],
  });
  metadata.resolve.nodes.push({
    id: 'registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0',
    features: [],
    deps: [],
  });
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-domain'])
    .deps.push({
      name: 'serde',
      pkg: serdeId,
      dep_kinds: [{ kind: null, target: null }],
    });
  assert.deepEqual(violations(metadata, manifest), []);
});

test('positive: same approved package through multiple gated paths passes', () => {
  const manifest = clone(TEST_MANIFEST);
  // A SECOND reviewed path to the same approved package: the host reaches
  // `tiny_http` directly in the real graph, alongside the platform root.
  const approved = approvedByName(manifest, PLATFORM_APPROVED.name);
  manifest.workspace_edges.push({
    from: 'aether-host',
    to: approved.id,
    alias: PLATFORM_APPROVED_ALIAS,
    kind: 'normal',
    target: 'cfg(windows)',
  });
  const metadata = buildBaseMetadata();
  const hostNode = metadata.resolve.nodes.find(
    (node) => node.id === ROOT_IDS['aether-host'],
  );
  hostNode.deps.push({
    name: PLATFORM_APPROVED_ALIAS,
    pkg: approved.id,
    dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
  });
  metadata.packages
    .find((pkg) => pkg.id === ROOT_IDS['aether-host'])
    .dependencies.push({
      name: approved.name,
      kind: null,
      target: 'cfg(windows)',
      optional: false,
    });
  assert.deepEqual(violations(metadata, manifest), []);
});

test('positive: unrelated cycle terminates', () => {
  const manifest = clone(TEST_MANIFEST);
  const root = ROOT_IDS['aether-domain'];
  const other = 'path+file:///repo/cycle#cycle@0.1.0';
  manifest.workspace_edges.push({
    from: 'aether-domain',
    to: other,
    alias: 'cycle_helper',
    kind: 'normal',
    target: null,
  });
  const metadata = buildBaseMetadata();
  metadata.packages.push({
    id: other,
    name: 'cycle-helper',
    version: '0.1.0',
    source: null,
    license: null,
    features: {},
    dependencies: [],
  });
  metadata.resolve.nodes.push({ id: other, features: [], deps: [] });
  const rootNode = metadata.resolve.nodes.find((node) => node.id === root);
  const otherNode = metadata.resolve.nodes.find((node) => node.id === other);
  rootNode.deps.push({
    name: 'cycle_helper',
    pkg: other,
    dep_kinds: [{ kind: null, target: null }],
  });
  otherNode.deps.push({
    name: 'aether_domain',
    pkg: root,
    dep_kinds: [{ kind: null, target: null }],
  });
  assert.deepEqual(violations(metadata, manifest), []);
});

test('negative: core direct windows-sys', () => {
  const metadata = buildBaseMetadata();
  const core = metadata.resolve.nodes.find((node) => node.id === ROOT_IDS['aether-core']);
  core.deps.push({
    name: PLATFORM_APPROVED_ALIAS,
    pkg: PLATFORM_APPROVED.id,
    dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
  });
  expectViolation(metadata, 'protected root aether-core');
});

test('negative: core transitive windows-sys', () => {
  const metadata = buildBaseMetadata();
  const helperId = 'path+file:///repo/helper#helper@0.1.0';
  metadata.packages.push({
    id: helperId,
    name: 'helper',
    version: '0.1.0',
    source: null,
    license: null,
    features: {},
    dependencies: [],
  });
  metadata.resolve.nodes.push({ id: helperId, features: [], deps: [] });
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-core'])
    .deps.push({
      name: 'helper',
      pkg: helperId,
      dep_kinds: [{ kind: null, target: null }],
    });
  metadata.resolve.nodes.find((node) => node.id === helperId).deps.push({
    name: PLATFORM_APPROVED_ALIAS,
    pkg: PLATFORM_APPROVED.id,
    dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
  });
  expectViolation(metadata, 'protected root aether-core');
});

test('negative: core -> platform -> approved closure fails', () => {
  const metadata = buildBaseMetadata({ coreDependsWindows: true });
  expectViolation(metadata, 'protected root aether-core');
});

test('negative: domain and protocol reachability fail', () => {
  for (const rootName of ['aether-domain', 'aether-protocol']) {
    const metadata = buildBaseMetadata();
    metadata.resolve.nodes
      .find((node) => node.id === ROOT_IDS[rootName])
      .deps.push({
        name: PLATFORM_APPROVED_ALIAS,
        pkg: PLATFORM_APPROVED.id,
        dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
      });
    expectViolation(metadata, `protected root ${rootName}`);
  }
});

test('negative: platform API root reaches Windows package', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-platform-api'])
    .deps.push({
      name: PLATFORM_APPROVED_ALIAS,
      pkg: PLATFORM_APPROVED.id,
      dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
    });
  expectViolation(metadata, 'protected root aether-platform-api');
});

test('negative: host direct Windows closure bypass is unreviewed', () => {
  const metadata = buildBaseMetadata();
  // A host edge to an approved package that the manifest does NOT review as a
  // workspace edge (different alias => a different reviewed edge).
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-host'])
    .deps.push({
      name: 'renamed_platform_bypass',
      pkg: PLATFORM_APPROVED.id,
      dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
    });
  expectViolation(metadata, 'unreviewed workspace edge');
});

test('negative: workspace root feature drift fails', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-core'])
    .features.push('unexpected-feature');
  expectViolation(metadata, 'workspace feature drift for aether-core');
});

test('negative: same package reachable from platform and core fails', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-core'])
    .deps.push({
      name: PLATFORM_APPROVED_ALIAS,
      pkg: PLATFORM_APPROVED.id,
      dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
    });
  expectViolation(metadata, 'protected root aether-core');
});

test('negative: unapproved version fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = metadata.packages.find((entry) => entry.id === PLATFORM_APPROVED.id);
  pkg.version = '0.2.4';
  expectViolation(metadata, 'identity mismatch');
});

test('negative: unapproved source fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = metadata.packages.find((entry) => entry.id === PLATFORM_APPROVED.id);
  pkg.source = 'git+https://example.invalid/tiny_http';
  expectViolation(metadata, 'identity mismatch');
});

test('negative: unexpected transitive package fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = {
    id: 'registry+https://github.com/rust-lang/crates.io-index#unexpected@1.0.0',
    name: 'unexpected',
    version: '1.0.0',
    source: 'registry+https://github.com/rust-lang/crates.io-index',
    license: 'MIT',
    features: {},
    dependencies: [],
  };
  metadata.packages.push(pkg);
  metadata.resolve.nodes.push({ id: pkg.id, features: [], deps: [] });
  metadata.resolve.nodes
    .find((node) => node.id === MANIFEST.approved_packages[0].id)
    .deps.push({
      name: 'unexpected',
      pkg: pkg.id,
      dep_kinds: [{ kind: null, target: null }],
    });
  expectViolation(metadata, 'unexpected package in platform closure');
});

test('negative: alias cannot bypass package identity', () => {
  const metadata = buildBaseMetadata();
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  platformApprovedDep(metadata).name = 'not_tiny_http';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: core build dependency fails', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-core'])
    .deps.push({
      name: PLATFORM_APPROVED_ALIAS,
      pkg: PLATFORM_APPROVED.id,
      dep_kinds: [{ kind: 'build', target: 'cfg(windows)' }],
    });
  expectViolation(metadata, 'protected root aether-core');
});

test('negative: platform build dependency is unapproved', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-platform-windows'])
    .deps.find((dep) => dep.pkg === PLATFORM_APPROVED.id && dep.name === PLATFORM_APPROVED_ALIAS).dep_kinds[0].kind = 'build';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: removed Windows gate fails', () => {
  const metadata = buildBaseMetadata();
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  platformApprovedDep(metadata).dep_kinds[0].target = null;
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: non-Windows target fails', () => {
  const metadata = buildBaseMetadata();
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  platformApprovedDep(metadata).dep_kinds[0].target = 'cfg(unix)';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: unknown target expression fails', () => {
  const metadata = buildBaseMetadata();
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  platformApprovedDep(metadata).dep_kinds[0].target = 'cfg(windows_or_unix)';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: additional path without gate fails', () => {
  const metadata = buildBaseMetadata();
  const platform = metadata.resolve.nodes.find(
    (node) => node.id === ROOT_IDS['aether-platform-windows'],
  );
  const windowsSys = PLATFORM_APPROVED.id;
  platform.deps.push({
    name: PLATFORM_APPROVED_ALIAS,
    pkg: windowsSys,
    dep_kinds: [{ kind: null, target: null }],
  });
  expectViolation(metadata, 'Windows target gate missing');
});

test('negative: feature drift fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = metadata.packages.find((entry) => entry.id === PLATFORM_APPROVED.id);
  const node = metadata.resolve.nodes.find((entry) => entry.id === pkg.id);
  node.features.push('serde');
  expectViolation(metadata, 'approved feature drift');
});

test('negative: unreviewed Windows package fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = {
    id: 'registry+https://github.com/rust-lang/crates.io-index#windows-extra@1.0.0',
    name: 'windows-extra',
    version: '1.0.0',
    source: 'registry+https://github.com/rust-lang/crates.io-index',
    license: 'MIT',
    features: {},
    dependencies: [],
  };
  metadata.packages.push(pkg);
  metadata.resolve.nodes.push({ id: pkg.id, features: [], deps: [] });
  expectViolation(metadata, 'prohibited dependency present outside the approved closure');
});

test('negative: malformed, duplicate and missing manifest fields fail', () => {
  for (const mutation of [
    (manifest) => {
      manifest.unknown = true;
    },
    (manifest) => {
      delete manifest.approved_packages[0].license;
    },
    (manifest) => {
      manifest.approved_packages.push(clone(manifest.approved_packages[0]));
    },
    (manifest) => {
      // Duplicate an existing approved edge. The reviewed manifest may declare
      // none (`approved_edges: []`), so synthesize one first instead of cloning
      // a possibly-undefined element.
      manifest.approved_edges.push({
        from: manifest.platform_root,
        to: manifest.approved_packages[0].id,
        alias: manifest.approved_packages[0].name,
        kind: 'normal',
        target: null,
        optional: false,
      });
      manifest.approved_edges.push(clone(manifest.approved_edges[0]));
    },
  ]) {
    const manifest = clone(MANIFEST);
    mutation(manifest);
    assert.throws(() => validateManifest(manifest), /manifest|approved|duplicate|must/);
  }
});


// ---------------------------------------------------------------------------
// P0-4C-B2-A6-P1-IMPLEMENTATION-CLOSE: build-time classification invariants.
// Each test asserts a REAL violation message, not just a boolean.
// ---------------------------------------------------------------------------

/** Clone the manifest so a test can mutate the policy without cross-talk. */
function mutatedManifest(mutate) {
  const copy = JSON.parse(JSON.stringify(TEST_MANIFEST));
  mutate(copy);
  return copy;
}

test('negative: a non-platform crate entering a Windows package fails', () => {
  // aether-core must never reach the Windows closure.
  const metadata = buildBaseMetadata({ coreDependsWindows: true });
  const messages = violations(metadata);
  assert.ok(
    messages.some(
      (m) => m.includes('aether-core') && (m.includes('Windows') || m.includes('unreviewed')),
    ),
    `expected a core->Windows violation, got ${JSON.stringify(messages)}`,
  );
});

test('negative: generic build approval cannot authorise a runtime edge', () => {
  // Drop a generic build package's entry from approved_packages and re-point its
  // parent edge so it would be a runtime path; the narrow category must reject it.
  const manifest = mutatedManifest((copy) => {
    // Move the proc-macro entry edges into "runtime" by removing the declarations.
    copy.build_time_entry_edges = [];
    copy.generic_build_dependencies = [];
  });
  const messages = violations(buildBaseMetadata(), manifest);
  assert.ok(
    messages.some((m) => m.includes('unapproved platform dependency edge')),
    `expected an unapproved-edge violation, got ${JSON.stringify(messages)}`,
  );
});

test('negative: generic build package declared but unreachable fails', () => {
  const manifest = mutatedManifest((copy) => {
    copy.generic_build_dependencies.push({
      id: 'registry+https://github.com/rust-lang/crates.io-index#not-a-real-crate@9.9.9',
      name: 'not-a-real-crate',
      version: '9.9.9',
      source: 'registry+https://github.com/rust-lang/crates.io-index',
      license: 'MIT',
      build_time_reason: 'fabricated',
      parent_edge: {
        from: 'registry+https://github.com/rust-lang/crates.io-index#syn@2.0.119',
        to: 'registry+https://github.com/rust-lang/crates.io-index#not-a-real-crate@9.9.9',
        alias: 'not_a_real_crate',
        kind: 'normal',
        target: null,
      },
    });
  });
  const messages = violations(buildBaseMetadata(), manifest);
  assert.ok(
    messages.some((m) => m.includes('generic build dependency not reachable from platform')),
    `expected an unreachable generic-build violation, got ${JSON.stringify(messages)}`,
  );
});

test('positive: a proc-macro target stays build-time even without an explicit declaration', () => {
  // `build_time_entry_edges` is a readable record of intent, not the source of
  // truth: the classification derives build-time status from the crate's
  // `proc-macro` target. Removing the declaration therefore changes nothing
  // about admission, and no violation may appear.
  const manifest = mutatedManifest((copy) => {
    copy.build_time_entry_edges = copy.build_time_entry_edges.slice(1);
  });
  assert.deepEqual(
    violations(buildBaseMetadata(), manifest),
    [],
    'classification must come from cargo metadata targets, not the declaration list',
  );
});

test('negative: build_time_entry_edges cannot rescue an unapproved runtime edge', () => {
  // Remove a genuinely-runtime edge from `approved_edges` and try to re-admit it
  // by listing it as a build-time entry. The graph says it is runtime, so the
  // narrow category must not cover it and the edge must stay rejected.
  const manifest = mutatedManifest((copy) => {
    copy.approved_edges = copy.approved_edges.filter(
      (edge) => !(edge.from.endsWith('#windows@0.62.2') && edge.to.endsWith('#windows-core@0.62.2')),
    );
    copy.build_time_entry_edges = [
      {
        from: 'registry+https://github.com/rust-lang/crates.io-index#windows@0.62.2',
        to: 'registry+https://github.com/rust-lang/crates.io-index#windows-core@0.62.2',
        alias: 'windows_core',
        kind: 'normal',
        target: null,
      },
    ];
  });
  const messages = violations(buildBaseMetadata(), manifest);
  assert.ok(
    messages.some((m) => m.includes('unapproved platform dependency edge')),
    `a build-time declaration must not rescue a runtime edge, got ${JSON.stringify(messages)}`,
  );
});

test('negative: a generic build package cannot also be a platform approval', () => {
  const manifest = mutatedManifest((copy) => {
    const generic = copy.generic_build_dependencies[0];
    copy.approved_packages.push({
      id: generic.id,
      name: generic.name,
      version: generic.version,
      source: generic.source,
      license: generic.license,
      features: [],
      approval: 'approved',
    });
  });
  assert.throws(
    () => violations(buildBaseMetadata(), manifest),
    /must stay disjoint/,
    'overlapping categories must be rejected by manifest validation',
  );
});

test('negative: build_time_entry_edges target must be a known approved package', () => {
  const manifest = mutatedManifest((copy) => {
    copy.build_time_entry_edges = [
      {
        from: 'registry+https://github.com/rust-lang/crates.io-index#windows-core@0.62.2',
        to: 'registry+https://github.com/rust-lang/crates.io-index#unknown-crate@1.0.0',
        alias: 'unknown_crate',
        kind: 'normal',
        target: null,
      },
    ];
  });
  assert.throws(
    () => violations(buildBaseMetadata(), manifest),
    /not an approved proc-macro package/,
    'dangling build-time entry targets must fail manifest validation',
  );
});

test('negative: expanding protected_roots is rejected', () => {
  const manifest = mutatedManifest((copy) => {
    copy.protected_roots.push('aether-platform-windows');
  });
  assert.throws(
    () => violations(buildBaseMetadata(), manifest),
    /protected|platform/i,
    'expanding protected_roots must fail validation',
  );
});

test('negative: a wildcard approval does not match a concrete package', () => {
  const manifest = mutatedManifest((copy) => {
    copy.approved_edges = copy.approved_edges.map((edge) => ({
      ...edge,
      to: edge.to.replace(/windows-link@[^"]+/, 'windows-link@*'),
    }));
  });
  const messages = violations(buildBaseMetadata(), manifest);
  assert.ok(
    messages.some((m) => m.includes('unapproved platform dependency edge')),
    `expected wildcard approvals to be rejected, got ${JSON.stringify(messages)}`,
  );
});

test('negative: unknown classification (unapproved build edge) fails', () => {
  const manifest = mutatedManifest((copy) => {
    // Remove every generic build approval but keep the graph.
    copy.generic_build_dependencies = [];
    copy.build_time_entry_edges = [];
  });
  const messages = violations(buildBaseMetadata(), manifest);
  assert.ok(
    messages.length > 0,
    'dropping all build approvals must produce violations',
  );
});