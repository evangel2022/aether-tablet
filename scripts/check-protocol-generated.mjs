#!/usr/bin/env node
/**
 * Generate protocol artifacts in place, then compare their hashes with the
 * hashes observed before generation. Fails if generation is not reproducible.
 *
 * This intentionally does not rely on git, because B1 artifacts are new and
 * uncommitted while under review.
 */
import { createHash } from 'node:crypto';
import { readFileSync, existsSync, readdirSync } from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const watchedDirs = [
  path.join(root, 'crates', 'aether-protocol', 'schema'),
  path.join(root, 'src', 'core', 'generated'),
];

function listFiles(dir) {
  if (!existsSync(dir)) return [];
  const files = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) files.push(...listFiles(full));
    else files.push(full);
  }
  return files.sort();
}

function hashFiles() {
  const map = new Map();
  for (const dir of watchedDirs) {
    for (const file of listFiles(dir)) {
      map.set(file, createHash('sha256').update(readFileSync(file)).digest('hex'));
    }
  }
  return map;
}

const before = hashFiles();
if (before.size === 0) {
  console.error('No generated protocol artifacts found; run npm run protocol:generate first.');
  process.exit(1);
}

const result = spawnSync('npm run protocol:generate', {
  cwd: root,
  stdio: 'inherit',
  shell: true,
});

if (result.error) {
  console.error(result.error);
  process.exit(1);
}
if (result.status !== 0) {
  console.error(`protocol:generate failed with exit code ${result.status ?? 'null'}`);
  process.exit(result.status ?? 1);
}

const after = hashFiles();
const allFiles = [...new Set([...before.keys(), ...after.keys()])].sort();
const changed = allFiles.filter((file) => before.get(file) !== after.get(file));

if (changed.length > 0) {
  console.error('Generated protocol artifacts are not reproducible or not up to date:');
  for (const file of changed) {
    console.error(`- ${path.relative(root, file).replaceAll('\\', '/')}`);
  }
  process.exit(1);
}

console.log(
  `protocol generation check PASS: ${after.size} files unchanged after regeneration`,
);
