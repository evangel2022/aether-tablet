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
TEST_MANIFEST.workspace_edges = TEST_MANIFEST.workspace_edges
  .filter((edge) => edge.to.startsWith('path+'))
  .map((edge) => {
    const match = edge.to.match(/\/crates\/([^/#]+)#/);
    return {
      ...edge,
      to: match && ROOT_IDS[match[1]] ? ROOT_IDS[match[1]] : edge.to,
    };
  });
TEST_MANIFEST.platform_structural_packages = [ROOT_IDS['aether-platform-api']];
const FILE_ID = TEST_MANIFEST.approved_packages.find((pkg) => pkg.name === 'file-id');
TEST_MANIFEST.workspace_edges.push({
  from: 'aether-platform-windows',
  to: FILE_ID.id,
  alias: 'file_id',
  kind: 'normal',
  target: 'cfg(windows)',
});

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

function approvedPackage(record) {
  return {
    id: record.id,
    name: record.name,
    version: record.version,
    source: record.source,
    license: record.license,
    features: record.features,
    dependencies: [],
  };
}

function edgeTargetPackageId(edge) {
  if (edge.from === TEST_MANIFEST.platform_root) return ROOT_IDS[edge.from];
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
  const edges = [];
  for (const edge of TEST_MANIFEST.workspace_edges) {
    edges.push({
      from: ROOT_IDS[edge.from],
      to: edge.to,
      alias: edge.alias,
      kind: edge.kind,
      target: edge.target ?? null,
      optional: false,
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

function fileIdDep(metadata) {
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  return node.deps.find((dep) => dep.pkg === FILE_ID.id);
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
  const windowsSys = manifest.approved_packages.find(
    (pkg) => pkg.name === 'windows-sys',
  );
  manifest.approved_edges.push({
    from: 'aether-platform-windows',
    to: windowsSys.id,
    alias: 'windows_sys',
    kind: 'normal',
    target: 'cfg(windows)',
    optional: false,
  });
  manifest.workspace_edges.push({
    from: 'aether-platform-windows',
    to: windowsSys.id,
    alias: 'windows_sys',
    kind: 'normal',
    target: 'cfg(windows)',
  });
  const metadata = buildBaseMetadata();
  const platform = metadata.resolve.nodes.find(
    (node) => node.id === ROOT_IDS['aether-platform-windows'],
  );
  platform.deps.push({
    name: 'windows_sys',
    pkg: windowsSys.id,
    dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
  });
  metadata.packages
    .find((pkg) => pkg.id === ROOT_IDS['aether-platform-windows'])
    .dependencies.push({
      name: windowsSys.name,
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
    name: 'windows_sys',
    pkg: MANIFEST.approved_packages.find((pkg) => pkg.name === 'windows-sys').id,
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
    name: 'windows_sys',
    pkg: MANIFEST.approved_packages.find((pkg) => pkg.name === 'windows-sys').id,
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
        name: 'windows_sys',
        pkg: MANIFEST.approved_packages.find((pkg) => pkg.name === 'windows-sys').id,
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
      name: 'windows_sys',
      pkg: MANIFEST.approved_packages.find((pkg) => pkg.name === 'windows-sys').id,
      dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
    });
  expectViolation(metadata, 'protected root aether-platform-api');
});

test('negative: host direct Windows closure bypass is unreviewed', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-host'])
    .deps.push({
      name: 'file_id',
      pkg: FILE_ID.id,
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
      name: 'file_id',
      pkg: MANIFEST.approved_packages.find((pkg) => pkg.name === 'file-id').id,
      dep_kinds: [{ kind: null, target: 'cfg(windows)' }],
    });
  expectViolation(metadata, 'protected root aether-core');
});

test('negative: unapproved version fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = metadata.packages.find((entry) => entry.name === 'file-id');
  pkg.version = '0.2.4';
  expectViolation(metadata, 'identity mismatch');
});

test('negative: unapproved source fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = metadata.packages.find((entry) => entry.name === 'file-id');
  pkg.source = 'git+https://example.invalid/file-id';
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
  fileIdDep(metadata).name = 'not_file_id';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: core build dependency fails', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-core'])
    .deps.push({
      name: 'windows_sys',
      pkg: MANIFEST.approved_packages.find((pkg) => pkg.name === 'windows-sys').id,
      dep_kinds: [{ kind: 'build', target: 'cfg(windows)' }],
    });
  expectViolation(metadata, 'protected root aether-core');
});

test('negative: platform build dependency is unapproved', () => {
  const metadata = buildBaseMetadata();
  metadata.resolve.nodes
    .find((node) => node.id === ROOT_IDS['aether-platform-windows'])
    .deps.find((dep) => dep.pkg === FILE_ID.id).dep_kinds[0].kind = 'build';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: removed Windows gate fails', () => {
  const metadata = buildBaseMetadata();
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  fileIdDep(metadata).dep_kinds[0].target = null;
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: non-Windows target fails', () => {
  const metadata = buildBaseMetadata();
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  fileIdDep(metadata).dep_kinds[0].target = 'cfg(unix)';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: unknown target expression fails', () => {
  const metadata = buildBaseMetadata();
  const node = metadata.resolve.nodes.find(
    (entry) => entry.id === ROOT_IDS['aether-platform-windows'],
  );
  fileIdDep(metadata).dep_kinds[0].target = 'cfg(windows_or_unix)';
  expectViolation(metadata, 'unapproved platform dependency edge');
});

test('negative: additional path without gate fails', () => {
  const metadata = buildBaseMetadata();
  const platform = metadata.resolve.nodes.find(
    (node) => node.id === ROOT_IDS['aether-platform-windows'],
  );
  const windowsSys = MANIFEST.approved_packages.find((pkg) => pkg.name === 'windows-sys').id;
  platform.deps.push({
    name: 'windows_sys',
    pkg: windowsSys,
    dep_kinds: [{ kind: null, target: null }],
  });
  expectViolation(metadata, 'Windows target gate missing');
});

test('negative: feature drift fails', () => {
  const metadata = buildBaseMetadata();
  const pkg = metadata.packages.find((entry) => entry.name === 'windows-sys');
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
      manifest.approved_edges.push(clone(manifest.approved_edges[0]));
    },
  ]) {
    const manifest = clone(MANIFEST);
    mutation(manifest);
    assert.throws(() => validateManifest(manifest), /manifest|approved|duplicate|must/);
  }
});

