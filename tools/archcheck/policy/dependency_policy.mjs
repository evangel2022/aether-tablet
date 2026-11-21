/**
 * Package-ID-aware, root-aware, target-aware dependency policy for the Aether
 * architecture checker.
 *
 * This module is deliberately dependency-free. It consumes the JSON object
 * produced by `cargo metadata --locked --offline --format-version 1` and an
 * exact reviewed policy manifest.
 *
 * The policy does not implement Windows identity. It only decides whether a
 * reviewed platform-only dependency closure may remain reachable from
 * aether-platform while protected roots stay free of prohibited packages.
 */

import { readFileSync } from 'node:fs';

export class PolicyError extends Error {
  constructor(message) {
    super(message);
    this.name = 'PolicyError';
  }
}

const MANIFEST_KEYS = new Set([
  'policy_version',
  'platform_root',
  'protected_roots',
  'composition_roots',
  'workspace_edges',
  'workspace_features',
  'platform_structural_packages',
  'approved_packages',
  'approved_edges',
  'windows_gates',
]);
const PACKAGE_KEYS = new Set([
  'id',
  'name',
  'version',
  'source',
  'license',
  'features',
  'approval',
]);
const EDGE_KEYS = new Set([
  'from',
  'to',
  'alias',
  'kind',
  'target',
  'optional',
]);
const BANNED_NAME_PATTERNS = [
  /^tauri(?:-|$)/,
  /^@tauri-apps(?:\/|$)/,
  /^electron(?:-|$)/,
  /^windows(?:-|$)/,
  /^windows-sys(?:-|$)/,
  /^winapi(?:-|$)/,
  /^(?:web-sys|wasm-bindgen|js-sys)(?:-|$)/,
  /^(?:react|react-dom)(?:-|$)/,
];

function fail(message) {
  throw new PolicyError(message);
}

function exactKeys(object, allowed, label) {
  if (object === null || typeof object !== 'object' || Array.isArray(object)) {
    fail(`${label} must be an object`);
  }
  for (const key of Object.keys(object)) {
    if (!allowed.has(key)) fail(`${label} has unknown field ${key}`);
  }
}

function requiredString(object, key, label) {
  const value = object[key];
  if (typeof value !== 'string' || value.length === 0) {
    fail(`${label}.${key} must be a non-empty string`);
  }
  return value;
}

function normalizeKind(kind) {
  return kind === null || kind === undefined ? 'normal' : kind;
}

function packageById(metadata) {
  if (!metadata || !Array.isArray(metadata.packages)) {
    fail('cargo metadata is missing packages');
  }
  if (!Array.isArray(metadata.workspace_members)) {
    fail('cargo metadata is missing workspace_members');
  }
  if (!metadata.resolve || !Array.isArray(metadata.resolve.nodes)) {
    fail('cargo metadata is missing resolve.nodes');
  }
  const byId = new Map();
  for (const pkg of metadata.packages) {
    if (!pkg || typeof pkg.id !== 'string' || typeof pkg.name !== 'string') {
      fail('cargo metadata contains a malformed package');
    }
    if (byId.has(pkg.id)) fail(`duplicate package id in cargo metadata: ${pkg.id}`);
    byId.set(pkg.id, pkg);
  }
  return byId;
}

export function validateManifest(manifest) {
  exactKeys(manifest, MANIFEST_KEYS, 'manifest');
  if (manifest.policy_version !== 1) fail('manifest.policy_version must be 1');
  const platform = requiredString(manifest, 'platform_root', 'manifest');
  if (!Array.isArray(manifest.protected_roots) || manifest.protected_roots.length === 0) {
    fail('manifest.protected_roots must be a non-empty array');
  }
  const protectedRoots = new Set();
  for (const root of manifest.protected_roots) {
    if (typeof root !== 'string' || root.length === 0) {
      fail('manifest.protected_roots entries must be non-empty strings');
    }
    if (root === platform) fail('platform_root must not be a protected root');
    if (protectedRoots.has(root)) fail(`duplicate protected root: ${root}`);
    protectedRoots.add(root);
  }
  const compositionRoots = new Set();
  if (!Array.isArray(manifest.composition_roots) || manifest.composition_roots.length === 0) {
    fail('manifest.composition_roots must be a non-empty array');
  }
  for (const root of manifest.composition_roots) {
    if (typeof root !== 'string' || root.length === 0) {
      fail('manifest.composition_roots entries must be non-empty strings');
    }
    if (protectedRoots.has(root) || root === platform) {
      fail(`composition root must be distinct from protected/platform roots: ${root}`);
    }
    if (compositionRoots.has(root)) fail(`duplicate composition root: ${root}`);
    compositionRoots.add(root);
  }
  if (!Array.isArray(manifest.windows_gates) || manifest.windows_gates.length === 0) {
    fail('manifest.windows_gates must be a non-empty array');
  }
  const gates = new Set();
  for (const gate of manifest.windows_gates) {
    if (typeof gate !== 'string' || gate.length === 0) {
      fail('manifest.windows_gates entries must be non-empty strings');
    }
    if (gates.has(gate)) fail(`duplicate windows gate: ${gate}`);
    gates.add(gate);
  }
  if (!Array.isArray(manifest.platform_structural_packages)) {
    fail('manifest.platform_structural_packages must be an array');
  }
  const structuralPackages = new Set();
  for (const id of manifest.platform_structural_packages) {
    if (typeof id !== 'string' || id.length === 0) {
      fail('manifest.platform_structural_packages entries must be package IDs');
    }
    if (structuralPackages.has(id)) fail(`duplicate structural package: ${id}`);
    structuralPackages.add(id);
  }
  if (!Array.isArray(manifest.workspace_edges)) {
    fail('manifest.workspace_edges must be an array');
  }
  const workspaceEdgeKeys = new Set();
  for (const edge of manifest.workspace_edges) {
    exactKeys(edge, EDGE_KEYS, 'workspace edge');
    for (const key of ['from', 'to', 'alias', 'kind']) {
      requiredString(edge, key, 'workspace edge');
    }
    if (edge.target !== null && typeof edge.target !== 'string') {
      fail('workspace edge target must be a string or null');
    }
    const key = JSON.stringify([edge.from, edge.to, edge.alias, edge.kind, edge.target]);
    if (workspaceEdgeKeys.has(key)) fail(`duplicate workspace edge: ${key}`);
    workspaceEdgeKeys.add(key);
  }
  if (
    manifest.workspace_features === null ||
    typeof manifest.workspace_features !== 'object' ||
    Array.isArray(manifest.workspace_features)
  ) {
    fail('manifest.workspace_features must be an object');
  }
  const workspaceFeatures = new Map();
  for (const [name, features] of Object.entries(manifest.workspace_features)) {
    if (!Array.isArray(features) || !features.every((item) => typeof item === 'string')) {
      fail(`manifest.workspace_features.${name} must be a string array`);
    }
    if (new Set(features).size !== features.length) {
      fail(`manifest.workspace_features.${name} has duplicate features`);
    }
    workspaceFeatures.set(name, [...features].sort());
  }
  if (!Array.isArray(manifest.approved_packages)) {
    fail('manifest.approved_packages must be an array');
  }
  const packageIds = new Set();
  for (const pkg of manifest.approved_packages) {
    exactKeys(pkg, PACKAGE_KEYS, 'approved package');
    for (const key of ['id', 'name', 'version', 'source', 'license']) {
      requiredString(pkg, key, 'approved package');
    }
    if (pkg.approval !== 'approved') {
      fail(`approved package ${pkg.id} has approval=${JSON.stringify(pkg.approval)}`);
    }
    if (!Array.isArray(pkg.features) || !pkg.features.every((item) => typeof item === 'string')) {
      fail(`approved package ${pkg.id} has malformed features`);
    }
    if (new Set(pkg.features).size !== pkg.features.length) {
      fail(`approved package ${pkg.id} has duplicate features`);
    }
    if (packageIds.has(pkg.id)) fail(`duplicate approved package id: ${pkg.id}`);
    packageIds.add(pkg.id);
  }
  if (!Array.isArray(manifest.approved_edges)) {
    fail('manifest.approved_edges must be an array');
  }
  const edgeKeys = new Set();
  for (const edge of manifest.approved_edges) {
    exactKeys(edge, EDGE_KEYS, 'approved edge');
    for (const key of ['from', 'to', 'alias', 'kind']) {
      requiredString(edge, key, 'approved edge');
    }
    if (edge.target !== null && typeof edge.target !== 'string') {
      fail('approved edge target must be a string or null');
    }
    if (edge.optional !== false) {
      fail('approved edge optional must be exactly false');
    }
    const key = JSON.stringify([
      edge.from,
      edge.to,
      edge.alias,
      edge.kind,
      edge.target,
    ]);
    if (edgeKeys.has(key)) fail(`duplicate approved edge: ${key}`);
    edgeKeys.add(key);
  }
  return {
    platformRoot: platform,
    protectedRoots,
    compositionRoots,
    workspaceEdges: manifest.workspace_edges,
    workspaceFeatures,
    structuralPackages,
    gates,
    approvedPackages: manifest.approved_packages,
    approvedEdges: manifest.approved_edges,
  };
}

export function loadPolicyManifest(path) {
  let parsed;
  try {
    parsed = JSON.parse(readFileSync(path, 'utf8'));
  } catch (error) {
    fail(`cannot read policy manifest ${path}: ${error.message}`);
  }
  validateManifest(parsed);
  return parsed;
}

function buildEdges(metadata, packagesById) {
  const edges = [];
  for (const node of metadata.resolve.nodes) {
    const fromPackage = packagesById.get(node.id);
    if (!fromPackage) fail(`resolve node references unknown package: ${node.id}`);
    for (const dependency of node.deps ?? []) {
      const target = packagesById.get(dependency.pkg);
      if (!target) fail(`dependency edge references unknown package: ${dependency.pkg}`);
      for (const depKind of dependency.dep_kinds ?? []) {
        const edge = {
          from: node.id,
          to: dependency.pkg,
          alias: dependency.name,
          kind: normalizeKind(depKind.kind),
          target: depKind.target ?? null,
          optional: optionalAttribution(fromPackage, target, depKind),
        };
        edges.push(edge);
      }
    }
  }
  return edges;
}

function optionalAttribution(fromPackage, targetPackage, depKind) {
  const dependencies = Array.isArray(fromPackage.dependencies)
    ? fromPackage.dependencies
    : [];
  const matches = dependencies.filter(
    (dependency) =>
      dependency.name === targetPackage.name &&
      normalizeKind(dependency.kind) === normalizeKind(depKind.kind) &&
      (dependency.target ?? null) === (depKind.target ?? null),
  );
  if (matches.length === 0) return null;
  if (matches.length > 1) return null;
  return matches[0].optional === true;
}

function collectReachability(startId, edges) {
  const edgesByFrom = new Map();
  for (const edge of edges) {
    if (!edgesByFrom.has(edge.from)) edgesByFrom.set(edge.from, []);
    edgesByFrom.get(edge.from).push(edge);
  }
  const queue = [startId];
  const reached = new Set([startId]);
  const pathById = new Map([[startId, [startId]]]);
  while (queue.length > 0) {
    const current = queue.shift();
    for (const edge of edgesByFrom.get(current) ?? []) {
      if (!pathById.has(edge.to)) {
        pathById.set(edge.to, [...pathById.get(current), edge.to]);
      }
      if (!reached.has(edge.to)) {
        reached.add(edge.to);
        queue.push(edge.to);
      }
    }
  }
  return { reached, pathById, edgesByFrom };
}

function rootId(metadata, packagesById, name) {
  const matches = metadata.workspace_members
    .map((id) => packagesById.get(id))
    .filter((pkg) => pkg && pkg.name === name);
  if (matches.length !== 1) {
    fail(`expected exactly one workspace root named ${name}, found ${matches.length}`);
  }
  return matches[0].id;
}

function approvedPackageMap(manifest) {
  return new Map(manifest.approvedPackages.map((pkg) => [pkg.id, pkg]));
}

function approvedEdgeKey(edge) {
  return JSON.stringify([edge.from, edge.to, edge.alias, edge.kind, edge.target]);
}

function manifestEdgeKey(manifestEdge, platformId, platformRoot) {
  return JSON.stringify([
    manifestEdge.from === platformRoot ? platformId : manifestEdge.from,
    manifestEdge.to,
    manifestEdge.alias,
    manifestEdge.kind,
    manifestEdge.target,
  ]);
}

function addViolation(violations, message) {
  violations.push(message);
}

function verifyPackageRecord(violations, actual, approved) {
  if (!actual) {
    addViolation(violations, `approved package is missing from metadata: ${approved.id}`);
    return;
  }
  if (
    actual.name !== approved.name ||
    actual.version !== approved.version ||
    actual.source !== approved.source ||
    actual.license !== approved.license
  ) {
    addViolation(
      violations,
      `approved package identity mismatch: ${approved.id}; observed ` +
        `${actual.name}@${actual.version} source=${actual.source} license=${actual.license}`,
    );
  }
}

function verifyFeatures(violations, node, approved) {
  if (!node) {
    addViolation(violations, `approved package has no resolve node: ${approved.id}`);
    return;
  }
  const observed = [...(node.features ?? [])].sort();
  const expected = [...approved.features].sort();
  if (JSON.stringify(observed) !== JSON.stringify(expected)) {
    addViolation(
      violations,
      `approved feature drift for ${approved.id}: expected ${JSON.stringify(expected)}, observed ${JSON.stringify(observed)}`,
    );
  }
}

function workspaceEdgeKey(edge, fromId) {
  return JSON.stringify([fromId, edge.to, edge.alias, edge.kind, edge.target]);
}

function verifyWorkspaceEdges(metadata, packagesById, edges, manifest, rootIds) {
  const violations = [];
  const expected = new Map();
  for (const edge of manifest.workspaceEdges) {
    const fromId = rootIds.get(edge.from);
    if (!fromId) {
      addViolation(violations, `workspace edge references unknown root: ${edge.from}`);
      continue;
    }
    const key = workspaceEdgeKey(edge, fromId);
    if (!expected.has(fromId)) expected.set(fromId, new Set());
    expected.get(fromId).add(key);
  }
  for (const rootId of metadata.workspace_members) {
    const root = packagesById.get(rootId);
    const expectedKeys = expected.get(rootId) ?? new Set();
    const observed = edges
      .filter((edge) => edge.from === rootId)
      .map((edge) => workspaceEdgeKey(edge, rootId));
    const observedSet = new Set(observed);
    for (const key of expectedKeys) {
      if (!observedSet.has(key)) {
        addViolation(violations, `missing workspace edge for ${root?.name ?? rootId}: ${key}`);
      }
    }
    for (const key of observedSet) {
      if (!expectedKeys.has(key)) {
        addViolation(violations, `unreviewed workspace edge for ${root?.name ?? rootId}: ${key}`);
      }
    }
  }
  return violations;
}

function verifyWorkspaceFeatures(metadata, manifest, rootIds) {
  const violations = [];
  for (const [name, expected] of manifest.workspaceFeatures) {
    const rootId = rootIds.get(name);
    if (!rootId) {
      addViolation(violations, `workspace feature policy references unknown root: ${name}`);
      continue;
    }
    const node = metadata.resolve.nodes.find((entry) => entry.id === rootId);
    const observed = [...(node?.features ?? [])].sort();
    if (JSON.stringify(observed) !== JSON.stringify(expected)) {
      addViolation(
        violations,
        `workspace feature drift for ${name}: expected ${JSON.stringify(expected)}, observed ${JSON.stringify(observed)}`,
      );
    }
  }
  for (const name of rootIds.keys()) {
    if (!manifest.workspaceFeatures.has(name)) {
      addViolation(violations, `workspace root missing feature policy: ${name}`);
    }
  }
  return violations;
}

function verifyPlatformException(
  metadata,
  packagesById,
  edges,
  manifest,
  platformId,
  rootIds,
) {
  const violations = [];
  const approvedById = approvedPackageMap(manifest);
  const reachability = collectReachability(platformId, edges);
  const presentApproved = [...approvedById.keys()].filter((id) => reachability.reached.has(id));
  if (presentApproved.length === 0) {
    return violations;
  }

  const allowedEdges = new Set(
    manifest.approvedEdges.map((edge) =>
      manifestEdgeKey(edge, platformId, manifest.platformRoot),
    ),
  );
  for (const edge of manifest.workspaceEdges) {
    const fromId = rootIds.get(edge.from);
    if (fromId) allowedEdges.add(workspaceEdgeKey(edge, fromId));
  }
  const observedEdges = edges.filter((edge) => reachability.reached.has(edge.from));
  for (const edge of observedEdges) {
    if (!allowedEdges.has(approvedEdgeKey(edge))) {
      addViolation(
        violations,
        `unapproved platform dependency edge: ${edge.from} -> ${edge.to} ` +
          `alias=${edge.alias} kind=${edge.kind} target=${edge.target ?? 'null'}`,
      );
    }
    if (approvedById.has(edge.to) && edge.optional !== false) {
      addViolation(
        violations,
        `approved edge optional attribution for ${edge.from} -> ${edge.to} ` +
          `must be false; observed=${edge.optional}`,
      );
    }
  }

  for (const approved of manifest.approvedPackages) {
    if (!reachability.reached.has(approved.id)) {
      addViolation(
        violations,
        `approved package not reachable from platform: ${approved.id}`,
      );
      continue;
    }
    verifyPackageRecord(violations, packagesById.get(approved.id), approved);
    verifyFeatures(violations, metadata.resolve.nodes.find((node) => node.id === approved.id), approved);
  }

  for (const id of reachability.reached) {
    if (
      id === platformId ||
      approvedById.has(id) ||
      manifest.structuralPackages.has(id)
    ) {
      continue;
    }
    addViolation(
      violations,
      `unexpected package in platform closure: ${id}; path=${(reachability.pathById.get(id) ?? []).join(' -> ')}`,
    );
  }

  // All paths from the platform root to an approved package must include at
  // least one approved Windows target gate. State is (package, gated).
  const queue = [{ id: platformId, gated: false, path: [platformId] }];
  const visited = new Set();
  while (queue.length > 0) {
    const state = queue.shift();
    const key = `${state.id}|${state.gated}`;
    if (visited.has(key)) continue;
    visited.add(key);
    for (const edge of edges.filter((candidate) => candidate.from === state.id)) {
      const gated = state.gated || manifest.gates.has(edge.target);
      const path = [...state.path, edge.to];
      if (approvedById.has(edge.to) && !gated) {
        addViolation(
          violations,
          `Windows target gate missing on path to ${edge.to}: ${path.join(' -> ')}`,
        );
      }
      queue.push({ id: edge.to, gated, path });
    }
  }
  return violations;
}

export function evaluateDependencyPolicy(metadata, rawManifest) {
  const manifest = validateManifest(rawManifest);
  const packagesById = packageById(metadata);
  const edges = buildEdges(metadata, packagesById);
  const rootIds = new Map();
  for (const memberId of metadata.workspace_members) {
    const member = packagesById.get(memberId);
    if (!member) fail(`workspace member missing package: ${memberId}`);
    if (rootIds.has(member.name)) fail(`duplicate workspace root name: ${member.name}`);
    rootIds.set(member.name, memberId);
  }
  const platformId = rootId(metadata, packagesById, manifest.platformRoot);
  const protectedIds = [...manifest.protectedRoots].map((name) =>
    rootId(metadata, packagesById, name),
  );
  const compositionIds = [...manifest.compositionRoots].map((name) =>
    rootId(metadata, packagesById, name),
  );
  const approvedById = approvedPackageMap(manifest);
  const violations = [];

  violations.push(
    ...verifyWorkspaceEdges(metadata, packagesById, edges, manifest, rootIds),
  );
  violations.push(...verifyWorkspaceFeatures(metadata, manifest, rootIds));

  // Preserve the existing global denylist, except for exact approved package
  // IDs. A name-only path is never sufficient to enter the exception.
  for (const pkg of packagesById.values()) {
    if (
      !approvedById.has(pkg.id) &&
      BANNED_NAME_PATTERNS.some((pattern) => pattern.test(pkg.name))
    ) {
      addViolation(
        violations,
        `prohibited dependency present outside the approved closure: ${pkg.id}`,
      );
    }
  }

  const rootReachability = new Map();
  for (const root of [platformId, ...protectedIds]) {
    rootReachability.set(root, collectReachability(root, edges));
  }

  // Protected roots must never reach approved packages or prohibited names.
  for (const root of protectedIds) {
    const rootPackage = packagesById.get(root);
    const reachability = rootReachability.get(root);
    for (const id of reachability.reached) {
      const pkg = packagesById.get(id);
      if (
        approvedById.has(id) ||
        (pkg && BANNED_NAME_PATTERNS.some((pattern) => pattern.test(pkg.name)))
      ) {
        addViolation(
          violations,
          `protected root ${rootPackage.name} reaches prohibited package ${id}; ` +
            `path=${(reachability.pathById.get(id) ?? []).join(' -> ')}`,
        );
      }
    }
  }

  // No workspace member outside platform/protected roots may inherit the
  // platform exception.
  for (const memberId of metadata.workspace_members) {
    if (
      memberId === platformId ||
      protectedIds.includes(memberId) ||
      compositionIds.includes(memberId)
    ) {
      continue;
    }
    const member = packagesById.get(memberId);
    const reachability = collectReachability(memberId, edges);
    for (const approvedId of approvedById.keys()) {
      if (reachability.reached.has(approvedId)) {
        addViolation(
          violations,
          `unrelated workspace root ${member?.name ?? memberId} reaches approved package ${approvedId}; ` +
            `path=${(reachability.pathById.get(approvedId) ?? []).join(' -> ')}`,
        );
      }
    }
  }

  violations.push(
    ...verifyPlatformException(
      metadata,
      packagesById,
      edges,
      manifest,
      platformId,
      rootIds,
    ),
  );

  return violations;
}
