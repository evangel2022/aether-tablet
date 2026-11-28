/**
 * P0-4B: Playwright config for real-browser Core integration.
 *
 * Two managed processes:
 * 1. the real Rust Host (`aether-core serve`) on loopback with an isolated
 *    temporary data directory and its own SQLite file;
 * 2. the production build served by Vite preview on `127.0.0.1:4173`, with
 *    `/api` proxied to the Host (see `playwright.p04b.vite.config.ts`).
 *
 * Ordering note: Vite preview serves `dist/`, so `dist` is built by the
 * `p04b:e2e` npm script before Playwright starts. Playwright's `webServer`
 * entries start in order and wait for each URL.
 */
import { defineConfig, devices } from '@playwright/test';

const CORE_PORT = 48712;

export default defineConfig({
  testDir: './tests/e2e-p04b',
  // These tests share one Host process and one store; strict serial execution
  // keeps the created task deterministic.
  fullyParallel: false,
  workers: 1,
  retries: 0,
  forbidOnly: true,
  reporter: [['list'], ['json', { outputFile: 'test-results/p04b-report.json' }]],
  timeout: 60_000,
  expect: { timeout: 15_000 },
  use: {
    baseURL: 'http://127.0.0.1:4173',
    channel: 'msedge',
    viewport: { width: 1440, height: 900 },
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
  },
  projects: [{ name: 'p04b-edge', use: { ...devices['Desktop Edge'] } }],
  webServer: [
    {
      // The real Host, started by the P0-4B launcher (isolated temp data dir).
      command: 'node scripts/p04b/start-host.mjs',
      // Playwright's built-in probe sends no Origin and would be 403'd forever
      // (`origin_allowed(None) == false`), so readiness is checked by a probe
      // that issues the same real request a browser would.
      url: `http://127.0.0.1:${CORE_PORT}/api/v1/health`,
      reuseExistingServer: false,
      timeout: 90_000,
      stdout: 'pipe',
      stderr: 'pipe',
    },
    {
      command:
        'npx vite preview --config playwright.p04b.vite.config.ts --host 127.0.0.1 --port 4173',
      url: 'http://127.0.0.1:4173',
      reuseExistingServer: false,
      timeout: 60_000,
      env: { P04B_CORE_ORIGIN: `http://127.0.0.1:${CORE_PORT}` },
    },
  ],
});
