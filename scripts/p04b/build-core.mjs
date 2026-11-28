/**
 * P0-4B-R1: build the production bundle with the Core backend selected.
 *
 * Core mode is a *build-time* selection (`VITE_TASK_BACKEND`), read by
 * `readBackendSelection` through `import.meta.env`. Vite inlines `VITE_*`
 * variables from the build environment, so the variable must be set for the
 * build itself.
 *
 * This wrapper exists instead of a shell-embedded `VAR=value cmd` so it behaves
 * identically on Windows and POSIX without a cross-env dependency (none is
 * installed, and adding one would require network access).
 */
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// This file lives in `scripts/p04b/`, so the project root is two levels up.
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

const result = spawnSync(
  process.execPath,
  [path.join(root, 'scripts', 'build.mjs')],
  {
    cwd: root,
    stdio: 'inherit',
    env: {
      ...process.env,
      VITE_TASK_BACKEND: 'core',
      // The browser page and the API must share ONE origin, because the Host
      // sends no `Access-Control-Allow-Origin` and its Origin allowlist is
      // exactly `http://127.0.0.1:4173`. Requests therefore go to the page's own
      // origin and the preview server's `/api` proxy forwards them to the Host.
      VITE_CORE_ORIGIN: 'http://127.0.0.1:4173',
    },
  },
);

if (result.error) {
  console.error(result.error);
  process.exit(1);
}
process.exit(result.status ?? 1);
