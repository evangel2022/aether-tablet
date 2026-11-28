/**
 * P0-4B: start the real Rust Host with a strictly isolated data directory.
 *
 * Isolation guarantees:
 * - A brand-new temp directory is created and its exact absolute path, creation
 *   time, purpose and owning process are recorded in a manifest file.
 * - A marker file identifies the directory as belonging to P0-4B.
 * - Only this one process is launched; no other Host is touched.
 * - Nothing is deleted here. Cleanup is a separate, explicitly-scoped step that
 *   refuses to act unless the directory has the matching marker and manifest.
 *
 * The Host itself is unchanged: loopback only, its own Origin/Fetch Metadata/
 * Bearer checks all still apply.
 */
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const HOST_EXE = resolve('crates/target/debug/aether-core.exe');
const PORT = process.env.P04B_CORE_PORT ?? '48712';
/** Root of every P0-4B temp directory; cleanup refuses anything outside it. */
const ROOT = join(tmpdir(), 'aether-tablet-p04b');
const MARKER = 'P04B-MARKER.txt';
const MANIFEST = 'p04b-manifest.json';

mkdirSync(ROOT, { recursive: true });
const stateDir = mkdtempSync(join(ROOT, 'run-'));
const createdAt = new Date().toISOString();

const manifest = {
  task: 'AETHER-TABLET-P0-4B',
  purpose: 'isolated SQLite data + host logs for real-browser E2E',
  stateDir,
  createdAt,
  port: PORT,
  hostExe: HOST_EXE,
  markerFile: MARKER,
};
writeFileSync(join(stateDir, MARKER), `AETHER-TABLET-P0-4B\n${createdAt}\n`, 'utf8');
writeFileSync(join(stateDir, MANIFEST), `${JSON.stringify(manifest, null, 2)}\n`, 'utf8');

// A stable pointer so the tests and the cleaner can find this run.
writeFileSync(join(ROOT, 'current-run.json'), `${JSON.stringify(manifest, null, 2)}\n`, 'utf8');
console.log(`P04B_STATE_DIR=${stateDir}`);

const child = spawn(HOST_EXE, ['serve'], {
  stdio: ['pipe', 'pipe', 'pipe'],
  env: {
    ...process.env,
    AETHER_DATA_DIR: stateDir,
    AETHER_HTTP_PORT: PORT,
  },
});

child.stdout.on('data', (d) => process.stdout.write(`[host] ${d}`));
child.stderr.on('data', (d) => process.stderr.write(`[host!] ${d}`));
child.on('exit', (code, signal) => {
  console.log(`[host] exited code=${code} signal=${signal}`);
  process.exit(typeof code === 'number' ? code : 0);
});

// Forward termination so Playwright teardown stops the Host cleanly (stdin EOF
// is the Host's documented shutdown signal).
for (const sig of ['SIGTERM', 'SIGINT']) {
  process.on(sig, () => {
    try {
      child.stdin.end();
    } catch {
      /* already closed */
    }
  });
}
