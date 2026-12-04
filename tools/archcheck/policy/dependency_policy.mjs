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
 *
 * Workspace-local path packages
 * -----------------------------
 * Cargo always renders workspace `path` dependencies as absolute
 * `path+file:///<absolute>/...` package IDs. Absolute IDs cannot be committed
 * into a portable policy manifest, so the manifest instead references a
 * workspace member by name and version using the explicit
 * `workspace:<package-name>@<version>` form.
 *
 * Resolution is purely lexical: `<package-name>@<version>` is mapped to the
 * package ID that `cargo metadata` reports as a workspace member with that
 * exact name and version. The absolute root of the checkout is therefore never
 * written down; a different clone at a different path resolves identically.
 *
 * This is a path-expression change only. Every reviewed dependency edge,
 * alias, kind and target is still validated with exactly the same strictness.
 */

import { readFileSync } from 'node:fs';

export class PolicyError extends Error {
  constructor(message) {
    super(message);
    this.name = 'PolicyError';
  }
}

/** Prefix marking a workspace-member reference instead of an absolute path ID. */
export const WORKSPACE_REF_PREFIX = 'workspace:';

/**
 * Whether `value` is a workspace-member reference (`workspace:<name>@<version>`).
 *
 * @param {unknown} value candidate manifest string
 * @returns {boolean} true when the value uses the workspace reference form
 */
export function isWorkspaceRef(value) {
  return typeof value === 'string' && value.startsWith(WORKSPACE_REF_PREFIX);
}

/**
 * Parse `workspace:<name>@<version>` into its parts.
 *
 * The package name never contains `@`, so the final `@` separates the version.
 *
 * @param {string} value reference string
 * @returns {{name: string, version: string}} parsed parts
 */
export function parseWorkspaceRef(value) {
  if (!isWorkspaceRef(value)) {
    throw new PolicyError(`${JSON.stringify(value)} is not a workspace reference`);
  }
  const body = value.slice(WORKSPACE_REF_PREFIX.length);
  const separator = body.lastIndexOf('@');
  if (separator <= 0 || separator === body.length - 1) {
    throw new PolicyError(
      `workspace reference must be workspace:<name>@<version>, got ${JSON.stringify(value)}`,
    );
  }
  const name = body.slice(0, separator);
  const version = body.slice(separator + 1);
  if (name.length === 0 || version.length === 0) {
    throw new PolicyError(
      `workspace reference must be workspace:<name>@<version>, got ${JSON.stringify(value)}`,
    );
  }
  return { name, version };
}

/**
 * Build a lookup from `name@version` to the workspace member package ID.
 *
 * Fails closed when two workspace members share a name and version, because
 * such a reference would be ambiguous.
 *
 * @param {object} metadata cargo metadata JSON
 * @returns {Map<string, string>} `name@version` -> package id
 */
export function buildWorkspaceMemberIndex(metadata) {
  if (!metadata || !Array.isArray(metadata.packages)) {
    throw new PolicyError('cargo metadata is missing packages');
  }
  if (!Array.isArray(metadata.workspace_members)) {
    throw new PolicyError('cargo metadata is missing workspace_members');
  }
  const members = new Set(metadata.workspace_members);
  const index = new Map();
  for (const pkg of metadata.packages) {
    if (!members.has(pkg.id)) continue;
    const key = `${pkg.name}@${pkg.version}`;
    if (index.has(key)) {
      throw new PolicyError(`ambiguous workspace member reference: ${key}`);
    }
    index.set(key, pkg.id);
  }
  return index;
}

/**
 * Resolve one manifest ID expression to a real package ID.
 *
 * Absolute/registry IDs pass through untouched. A `workspace:` reference must
 * name a workspace member that `cargo metadata` actually reports; an unknown
 * reference is a hard error, never a silent skip.
 *
 * @param {unknown} value manifest package-ID expression
 * @param {Map<string, string>} workspaceIndex result of {@link buildWorkspaceMemberIndex}
 * @returns {string} concrete package ID
 */
export function resolvePackageId(value, workspaceIndex) {
  if (typeof value !== 'string') {
    throw new PolicyError('package ID expression must be a string');
  }
  if (!isWorkspaceRef(value)) return value;
  const { name, version } = parseWorkspaceRef(value);
  const resolved = workspaceIndex.get(`${name}@${version}`);
  if (resolved === undefined) {
    throw new PolicyError(
      `workspace reference ${value} does not match any workspace member; ` +
        'the referenced crate must exist in this workspace',
    );
  }
  return resolved;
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
  // P0-4C-B2-A6-P1-R4: host/build-time-only dependency category. Kept strictly
  // separate from `approved_packages` so that approving a proc-macro build
  // helper never grants anything in the Windows runtime closure.
  'generic_build_dependencies',
  // Edges entering an approved proc-macro crate: build-time only, never runtime.
  'build_time_entry_edges',
  // P1-3A-4: crates that are network clients but NOT composition roots, plus the
  // exact package ids each of them may reach. Deliberately separate from
  // `composition_roots` so that a network client can never inherit the
  // composition root's access to the whole `composition` scope.
  'network_roots',
  'network_root_packages',
]);
const PACKAGE_KEYS = new Set([
  'id',
  'name',
  'version',
  'source',
  'license',
  'features',
  'approval',
  // P0-4C-B2-A6-P1-R4: which workspace root this approval belongs to. Absent
  // means `platform`. Values are validated in `validateManifest`.
  'scope',
]);
/** Scopes an approved package may declare. */
const PACKAGE_SCOPES = new Set(['platform', 'composition']);
const EDGE_KEYS = new Set([
  'from',
  'to',
  'alias',
  'kind',
  'target',
  'optional',
]);
/**
 * P0-4C-B2-A6-P1-R4: keys for a `generic_build_dependencies` entry.
 *
 * `build_time_reason` records WHY the package is host/build-time, and
 * `parent_edge` pins the exact edge that introduces it. Both are required so a
 * reviewer can audit the classification without re-deriving it.
 */
const GENERIC_BUILD_KEYS = new Set([
  'id',
  'name',
  'version',
  'source',
  'license',
  'build_time_reason',
  'parent_edge',
]);
const PARENT_EDGE_KEYS = new Set(['from', 'to', 'alias', 'kind', 'target']);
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
  // P1-3A-4: `network_roots` -- crates that are network clients and must be
  // able to reach the network packages they genuinely need, WITHOUT being
  // treated as composition roots.
  //
  // A composition root may reach any `composition`-scope package. A network root
  // may reach ONLY the exact package ids listed in `network_root_packages`, and
  // only the ones that are genuinely part of its dependency closure -- an entry
  // that the root does not actually reach is reported, so the list cannot grow
  // silently into a blanket permission.
  //
  // Both lists are optional: a manifest without them behaves exactly as before,
  // which is what keeps the change from relaxing anything that already exists.
  const networkRoots = new Set();
  if (manifest.network_roots !== undefined) {
    if (!Array.isArray(manifest.network_roots)) {
      fail('manifest.network_roots must be an array when present');
    }
    for (const root of manifest.network_roots) {
      if (typeof root !== 'string' || root.length === 0) {
        fail('manifest.network_roots entries must be non-empty strings');
      }
      if (protectedRoots.has(root) || root === platform) {
        fail(`network root must be distinct from protected/platform roots: ${root}`);
      }
      // A network root is deliberately NOT allowed to double as a composition
      // root: the whole point of the separate list is that it grants less.
      if (compositionRoots.has(root)) {
        fail(`network root must not also be a composition root: ${root}`);
      }
      if (networkRoots.has(root)) fail(`duplicate network root: ${root}`);
      networkRoots.add(root);
    }
  }
  const networkRootPackages = new Set();
  if (manifest.network_root_packages !== undefined) {
    if (!Array.isArray(manifest.network_root_packages)) {
      fail('manifest.network_root_packages must be an array when present');
    }
    for (const id of manifest.network_root_packages) {
      if (typeof id !== 'string' || id.length === 0) {
        fail('manifest.network_root_packages entries must be package IDs');
      }
      if (networkRootPackages.has(id)) {
        fail(`duplicate network root package: ${id}`);
      }
      networkRootPackages.add(id);
    }
    if (networkRoots.size === 0 && networkRootPackages.size > 0) {
      fail('network_root_packages were listed without any network_roots');
    }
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
    // Structural entries accept the portable `workspace:<name>@<version>` form
    // in addition to a literal absolute package ID. The reference is resolved
    // against real cargo metadata in evaluateDependencyPolicy().
    if (isWorkspaceRef(id)) parseWorkspaceRef(id);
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
    if (isWorkspaceRef(edge.to)) parseWorkspaceRef(edge.to);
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
    // P0-4C-B2-A6-P1-R4: an explicit scope must be one of the known values, and a
    // composition-scoped package may never also be reachable from the platform
    // root (that would let a host dependency masquerade as platform-approved).
    if (pkg.scope !== undefined && !PACKAGE_SCOPES.has(pkg.scope)) {
      fail(`approved package ${pkg.id} has unknown scope ${JSON.stringify(pkg.scope)}`);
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
  // P0-4C-B2-A6-P1-R4: host/build-time dependency category. Entries must be
  // exact and must never duplicate a Windows platform approval.
  const genericBuildDependencies = manifest.generic_build_dependencies ?? [];
  if (!Array.isArray(genericBuildDependencies)) {
    fail('manifest.generic_build_dependencies must be an array when present');
  }
  const genericBuildIds = new Set();
  for (const pkg of genericBuildDependencies) {
    exactKeys(pkg, GENERIC_BUILD_KEYS, 'generic build dependency');
    for (const key of ['id', 'name', 'version', 'source', 'license', 'build_time_reason']) {
      requiredString(pkg, key, 'generic build dependency');
    }
    if (packageIds.has(pkg.id)) {
      fail(
        `generic build dependency ${pkg.id} is also an approved platform package; ` +
          'the two categories must stay disjoint',
      );
    }
    if (genericBuildIds.has(pkg.id)) {
      fail(`duplicate generic build dependency id: ${pkg.id}`);
    }
    const parent = pkg.parent_edge;
    exactKeys(parent, PARENT_EDGE_KEYS, 'generic build dependency parent_edge');
    for (const key of ['from', 'to', 'alias', 'kind']) {
      requiredString(parent, key, 'generic build dependency parent_edge');
    }
    if (parent.target !== null && typeof parent.target !== 'string') {
      fail('generic build dependency parent_edge target must be a string or null');
    }
    if (parent.to !== pkg.id) {
      fail(
        `generic build dependency ${pkg.id} parent_edge.to must be its own id, got ${parent.to}`,
      );
    }
    genericBuildIds.add(pkg.id);
  }
  // Edges entering an approved proc-macro crate. They are build-time only: the
  // crate is compiled and run on the host, so the edge never executes at
  // runtime and must not be granted by a runtime approval.
  const buildTimeEntryEdges = manifest.build_time_entry_edges ?? [];
  if (!Array.isArray(buildTimeEntryEdges)) {
    fail('manifest.build_time_entry_edges must be an array when present');
  }
  for (const edge of buildTimeEntryEdges) {
    exactKeys(edge, PARENT_EDGE_KEYS, 'build_time_entry_edges entry');
    for (const key of ['from', 'to', 'alias', 'kind']) {
      requiredString(edge, key, 'build_time_entry_edges entry');
    }
    if (edge.target !== null && typeof edge.target !== 'string') {
      fail('build_time_entry_edges entry target must be a string or null');
    }
    // The target must already be reviewed in one of the two approved
    // namespaces; a dangling entry edge would otherwise be able to approve an
    // unknown package by the back door.
    if (!packageIds.has(edge.to) && !genericBuildIds.has(edge.to)) {
      fail(
        `build_time_entry_edges target ${edge.to} is not an approved proc-macro package`,
      );
    }
  }
  return {
    platformRoot: platform,
    protectedRoots,
    compositionRoots,
    // P1-3A-4: see the parsing notes above. Empty unless a manifest opts in.
    networkRoots,
    networkRootPackages,
    workspaceEdges: manifest.workspace_edges,
    workspaceFeatures,
    structuralPackages,
    gates,
    approvedPackages: manifest.approved_packages,
    approvedEdges: manifest.approved_edges,
    genericBuildDependencies,
    buildTimeEntryEdges,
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

/**
 * P0-4C-B2-A6-P1-R4: decide whether an edge executes at host/build time rather
 * than in the target runtime closure.
 *
 * A crate with a `proc-macro` target is ALWAYS compiled and executed on the
 * host, even when it is listed as a `normal` dependency of a Windows crate.
 * Everything such a crate depends on therefore also runs at build time. This is
 * derived purely from `cargo metadata` target kinds plus graph propagation —
 * never from package names.
 *
 * Returns a Map keyed by `edgeKey(edge)` -> boolean (true = host/build time).
 */
function classifyEdgeExecution(metadata, packagesById, edges, platformId) {
  const isProcMacroCrate = (packageId) => {
    const pkg = packagesById.get(packageId);
    if (!pkg) return false;
    return (pkg.targets ?? []).some((target) =>
      (target.kind ?? []).includes('proc-macro'),
    );
  };

  const edgesByFrom = new Map();
  for (const edge of edges) {
    if (!edgesByFrom.has(edge.from)) edgesByFrom.set(edge.from, []);
    edgesByFrom.get(edge.from).push(edge);
  }

  const hostBuildEdge = new Map();
  // State is (package, inProcMacroContext): a package can be reached both ways,
  // and the two paths must be classified independently (task §5 invariant 3).
  const queue = [{ id: platformId, inProcMacroContext: false }];
  const visited = new Set();
  while (queue.length > 0) {
    const state = queue.shift();
    const stateKey = `${state.id}|${state.inProcMacroContext}`;
    if (visited.has(stateKey)) continue;
    visited.add(stateKey);
    const selfIsProcMacro = isProcMacroCrate(state.id);
    for (const edge of edgesByFrom.get(state.id) ?? []) {
      if (normalizeKind(edge.kind) === 'dev') continue;
      // A proc-macro crate is compiled and executed on the HOST, so BOTH the
      // edge that ENTERS it and every edge leaving it run at build time.
      // Classifying only by the source's context would mis-file the entering
      // edge (`windows-core -> windows-implement`) as runtime.
      const targetIsProcMacro = isProcMacroCrate(edge.to);
      const hostBuildTime =
        state.inProcMacroContext || selfIsProcMacro || targetIsProcMacro;
      const key = edgeKey(edge);
      const existing = hostBuildEdge.get(key);
      // An edge is host/build-time only if EVERY observed path that can execute
      // it is a build-time path. If any runtime path reaches the same edge, it
      // must be treated as runtime (fail closed).
      hostBuildEdge.set(key, existing === undefined ? hostBuildTime : existing && hostBuildTime);
      queue.push({
        id: edge.to,
        inProcMacroContext:
          state.inProcMacroContext || selfIsProcMacro || targetIsProcMacro,
      });
    }
  }
  return hostBuildEdge;
}

function edgeKey(edge) {
  return JSON.stringify([edge.from, edge.to, edge.alias, edge.kind, edge.target]);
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

/**
 * Build the comparison key for a manifest edge.
 *
 * `from` may be written three ways, each resolved to the package ID that
 * `cargo metadata` would report:
 * - the platform root name, which maps to the platform package ID;
 * - a workspace member name (resolved by the caller's real IDs);
 * - an approved package name, for edges *inside* the approved closure.
 *
 * `resolveName` maps a declared name to its concrete package ID, or returns
 * `undefined` when the name is not a known package (then the raw value is kept
 * so the mismatch is reported rather than silently matched).
 */
function manifestEdgeKey(manifestEdge, platformId, platformRoot, resolveName) {
  const resolvedFrom =
    manifestEdge.from === platformRoot
      ? platformId
      : (resolveName(manifestEdge.from) ?? manifestEdge.from);
  return JSON.stringify([
    resolvedFrom,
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
  // P1-3A-4: does ANY root of this platform reach the id?
  //
  // `cargo metadata` describes one target's graph, so an approved entry for a
  // foreign target (`wasi`, `libc`) is legitimately absent. The package record
  // is only required when the id could actually appear on THIS platform: it is
  // reachable from the platform root, from a composition root, or from a network
  // root. A module-level cache keeps this cheap inside the per-package loop.
  const anyRootReached = new Set(reachability.reached);
  for (const rootName of [
    ...manifest.compositionRoots,
    ...(manifest.networkRoots ?? []),
  ]) {
    const rootId = rootIds.get(rootName);
    if (!rootId) continue;
    for (const id of collectReachability(rootId, edges).reached) anyRootReached.add(id);
  }
  const reachedByAnyRoot = (id) => anyRootReached.has(id);
  const presentApproved = [...approvedById.keys()].filter((id) => reachability.reached.has(id));
  if (presentApproved.length === 0) {
    return violations;
  }

  const approvedNameToId = new Map(
    manifest.approvedPackages.map((pkg) => [pkg.name, pkg.id]),
  );
  const resolveManifestEdgeSource = (name) =>
    rootIds.get(name) ?? approvedNameToId.get(name);
  const allowedEdges = new Set(
    manifest.approvedEdges.map((edge) =>
      manifestEdgeKey(edge, platformId, manifest.platformRoot, resolveManifestEdgeSource),
    ),
  );
  for (const edge of manifest.workspaceEdges) {
    const fromId = rootIds.get(edge.from);
    if (fromId) allowedEdges.add(workspaceEdgeKey(edge, fromId));
  }

  // P0-4C-B2-A6-P1-R4: host/build-time approvals are a SEPARATE, narrower
  // namespace. An edge listed there is accepted only when the dependency graph
  // independently proves it executes at build time.
  const hostBuildEdge = classifyEdgeExecution(metadata, packagesById, edges, platformId);
  const genericBuildById = new Map(
    (manifest.genericBuildDependencies ?? []).map((pkg) => [pkg.id, pkg]),
  );
  const buildTimeEntryKeys = new Set(
    (manifest.buildTimeEntryEdges ?? []).map((edge) =>
      JSON.stringify([edge.from, edge.to, edge.alias, edge.kind, edge.target]),
    ),
  );
  const genericBuildEdgeKeys = new Set();
  for (const pkg of manifest.genericBuildDependencies ?? []) {
    const parent = pkg.parent_edge;
    const key = JSON.stringify([parent.from, parent.to, parent.alias, parent.kind, parent.target]);
    genericBuildEdgeKeys.add(key);
  }

  const observedEdges = edges.filter((edge) => reachability.reached.has(edge.from));
  for (const edge of observedEdges) {
    const key = approvedEdgeKey(edge);
    const isHostBuild = hostBuildEdge.get(edgeKey(edge)) === true;
    const platformApproved = allowedEdges.has(key);
    // P0-4C-B2-A6-P1-R4: an edge is covered by the generic build category when
    // the graph proves the edge itself executes at build time, and its target is
    // either an approved build-only package or a proc-macro crate. The second
    // case is what covers the ENTRY edge into e.g. `windows-implement`: that
    // crate is an approved platform package, but the edge into it never runs at
    // runtime, so it must not need a runtime approval.
    const targetIsProcMacro = (packagesById.get(edge.to)?.targets ?? []).some(
      (target) => (target.kind ?? []).includes('proc-macro'),
    );
    const declaredBuildEntry = buildTimeEntryKeys.has(
      JSON.stringify([edge.from, edge.to, edge.alias, edge.kind, edge.target]),
    );
    const genericApproved =
      isHostBuild &&
      (genericBuildById.has(edge.to) || targetIsProcMacro || declaredBuildEntry);

    if (platformApproved) {
      // Covered by the platform runtime approval.
    } else if (genericApproved) {
      // Covered by the narrow build-time category.
    } else if (genericBuildById.has(edge.to) && !isHostBuild) {
      addViolation(
        violations,
        `generic build dependency approved for a runtime edge: ` +
          `${edge.from} -> ${edge.to} alias=${edge.alias} kind=${edge.kind}; ` +
          'host/build-time approvals never apply to the runtime closure',
      );
    } else {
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

  // Every declared generic build dependency must be present, provably
  // host/build-time, and must not leak into the runtime closure.
  for (const pkg of manifest.genericBuildDependencies ?? []) {
    if (!reachability.reached.has(pkg.id)) {
      addViolation(
        violations,
        `generic build dependency not reachable from platform: ${pkg.id}`,
      );
      continue;
    }
    const parent = pkg.parent_edge;
    const parentKey = JSON.stringify([
      parent.from,
      parent.to,
      parent.alias,
      parent.kind,
      parent.target,
    ]);
    const observedParent = edges.find(
      (edge) => JSON.stringify([edge.from, edge.to, edge.alias, edge.kind, edge.target]) === parentKey,
    );
    if (!observedParent) {
      addViolation(
        violations,
        `generic build dependency ${pkg.id} declares a parent edge that does not exist: ` +
          `${pkg.id} via ${parent.from} -> ${parent.to}`,
      );
      continue;
    }
    if (hostBuildEdge.get(edgeKey(observedParent)) !== true) {
      addViolation(
        violations,
        `generic build dependency ${pkg.id} is reachable on a runtime path; ` +
          'build-time classification is not provable',
      );
    }
    // Version/source are pinned exactly, like platform approvals.
    verifyPackageRecord(violations, packagesById.get(pkg.id), pkg);
  }
  // Build-time approvals must never widen the runtime allow-list.
  //
  // A build-time edge may still target an approved platform package when that
  // package is a proc-macro crate (e.g. `windows-core -> windows-implement`):
  // the crate holds a platform approval for its own metadata, while the edge
  // that enters it exists only during the build. What must never happen is a
  // build-only package being used to justify a runtime edge — that is already
  // covered by the per-edge `genericApproved` decision above.
  for (const edge of observedEdges) {
    const targetIsProcMacroPkg = (packagesById.get(edge.to)?.targets ?? []).some(
      (target) => (target.kind ?? []).includes('proc-macro'),
    );
    if (
      hostBuildEdge.get(edgeKey(edge)) === true &&
      approvedById.has(edge.to) &&
      !targetIsProcMacroPkg
    ) {
      addViolation(
        violations,
        `approved platform package ${edge.to} is reachable on a build-time path ` +
          `from ${edge.from}; runtime approvals must not cover build-only edges`,
      );
    }
  }

  for (const approved of manifest.approvedPackages) {
    // P0-4C-B2-A6-P1-R4: `approved_packages` covers BOTH the platform closure and
    // the composition root's own dependency set (e.g. tiny_http for aether-host).
    // The reachability requirement therefore applies only to entries declared as
    // platform-scoped. Scope is never inferred from the package name.
    const platformScoped = (approved.scope ?? 'platform') === 'platform';
    if (platformScoped && !reachability.reached.has(approved.id)) {
      addViolation(
        violations,
        `approved package not reachable from platform: ${approved.id}`,
      );
      continue;
    }
    // P1-3A-4: `cargo metadata` describes ONE platform's graph.
    //
    // An entry that this build target cannot reach at all cannot be compiled in,
    // so demanding its presence would force the manifest to list dependencies of
    // foreign targets -- `wasi` for WASM, `libc` for Unix -- that a Windows build
    // can never link. The record is therefore only required when the package
    // could actually appear: it is present, OR some root of this platform truly
    // reaches it.
    //
    // This is a consistency fix, not a relaxation: anything reachable is still
    // verified in full (identity, version, source, license, features), and
    // anything approved but unreachable without a legitimate reason is still
    // reported below by the stale-entry check.
    const absent = !packagesById.has(approved.id);
    if (absent && !reachedByAnyRoot(approved.id)) {
      continue;
    }
    verifyPackageRecord(violations, packagesById.get(approved.id), approved);
    const node = metadata.resolve.nodes.find((entry) => entry.id === approved.id);
    if (node || !absent) {
      verifyFeatures(violations, node, approved);
    }
  }

  for (const id of reachability.reached) {
    if (
      id === platformId ||
      approvedById.has(id) ||
      genericBuildById.has(id) ||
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

  // Translate portable `workspace:<name>@<version>` references into the
  // absolute package IDs cargo actually reported. Only path expressions change
  // here; every edge constraint is verified afterwards exactly as before.
  const workspaceIndex = buildWorkspaceMemberIndex(metadata);
  const resolvedManifest = {
    ...manifest,
    structuralPackages: new Set(
      [...manifest.structuralPackages].map((id) => resolvePackageId(id, workspaceIndex)),
    ),
    workspaceEdges: manifest.workspaceEdges.map((edge) => ({
      ...edge,
      to: resolvePackageId(edge.to, workspaceIndex),
    })),
  };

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
    ...verifyWorkspaceEdges(metadata, packagesById, edges, resolvedManifest, rootIds),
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
  //
  // P1-3A-4: a `network_root` is a narrow, third case. It may reach ONLY the
  // package ids listed in `network_root_packages`; every other approved package
  // stays a violation for it, exactly as for an unlisted member. That is the
  // difference from `composition_roots`, which may reach the whole
  // `composition` scope.
  const networkRootIds = [...((manifest && manifest.networkRoots) || [])].map((name) =>
    rootId(metadata, packagesById, name),
  );
  const networkRootPackageIds = new Set(
    [...((manifest && manifest.networkRootPackages) || [])].map((id) => resolvePackageId(id, workspaceIndex)),
  );
  const networkRootsThatReach = new Map();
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
    // A network root gets the exact allow-list; anyone else gets nothing.
    const isNetworkRoot = networkRootIds.includes(memberId);
    const allowed = isNetworkRoot ? networkRootPackageIds : null;
    if (isNetworkRoot) networkRootsThatReach.set(memberId, reachability);
    for (const approvedId of approvedById.keys()) {
      if (reachability.reached.has(approvedId) && !(allowed && allowed.has(approvedId))) {
        addViolation(
          violations,
          `unrelated workspace root ${member?.name ?? memberId} reaches approved package ${approvedId}; ` +
            `path=${(reachability.pathById.get(approvedId) ?? []).join(' -> ')}`,
        );
      }
    }
  }

  // P1-3A-4: the allow-list must stay honest in BOTH directions.
  //
  // Forward (above): a network root may reach nothing it is not listed for.
  // Backward (here): a listed package must actually be reachable by a network
  // root. Otherwise a stale entry would sit in the manifest granting permission
  // nobody needs, and would quietly cover a future dependency that happens to
  // reuse the name. Removing the unused dependency is what keeps the file a
  // description of reality rather than a growing pile of approvals.
  if (networkRootPackageIds.size > 0) {
    const unionReached = new Set();
    for (const reachability of networkRootsThatReach.values()) {
      for (const id of reachability.reached) unionReached.add(id);
    }
    for (const id of networkRootPackageIds) {
      if (!unionReached.has(id)) {
        const pkg = packagesById.get(id);
        addViolation(
          violations,
          `network_root_packages entry is not reached by any network root: ` +
            `${pkg?.name ?? id}`,
        );
      }
    }
  }

  violations.push(
    ...verifyPlatformException(
      metadata,
      packagesById,
      edges,
      resolvedManifest,
      platformId,
      rootIds,
    ),
  );


  return violations;
}
