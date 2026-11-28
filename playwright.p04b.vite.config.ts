/**
 * P0-4B: dedicated Vite config for real-browser E2E.
 *
 * Why a separate config rather than editing `vite.config.ts`:
 * - The project config belongs to the product; P0-4B must not alter it.
 * - The E2E needs one specific thing the product config does not declare:
 *   a same-origin `/api` proxy so a real browser page can reach the Rust Host.
 *
 * Why a proxy at all (evidence, not preference):
 * - `ALLOWED_ORIGIN` is exactly `http://127.0.0.1:4173` and is compared exactly
 *   (`crates/aether-host/src/http_api/security.rs:148,155`).
 * - The Host never emits `Access-Control-Allow-Origin`, and its OPTIONS
 *   preflight sends only Allow-Methods/Allow-Headers (`routes.rs:554`).
 *   A cross-origin fetch from a `:4173` page to the `:48712` API would
 *   therefore have its response blocked by the browser.
 * - So the page and the API must share one origin. The page is served here on
 *   `127.0.0.1:4173` (the allowlisted origin) and `/api/*` is forwarded to the
 *   real Host.
 *
 * The proxy does not weaken anything:
 * - It forwards the browser's own `Origin` unchanged, so the Host's exact
 *   allowlist check still runs against the real browser origin.
 * - `changeOrigin` rewrites only the `Host` header to the bound authority,
 *   which is exactly what `host_allowed` expects (`security.rs:178`).
 * - It does not inject Authorization, does not mint or replay tokens, does not
 *   answer bootstrap itself, and does not skip any Host check.
 * - `Sec-Fetch-Site` is produced by the browser itself (same-origin here) and
 *   passes through untouched.
 */
import path from 'node:path';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';

/** Real Host the proxy forwards to; must match the E2E host process port. */
const CORE_TARGET = process.env.P04B_CORE_ORIGIN ?? 'http://127.0.0.1:48712';

export default defineConfig({
  plugins: [react()],
  resolve: {
    alias: {
      '@': path.resolve(__dirname, './src'),
    },
  },
  preview: {
    host: '127.0.0.1',
    port: 4173,
    strictPort: true,
    proxy: {
      // Same-origin surface for the Rust Host. Only /api is forwarded.
      '/api': {
        target: CORE_TARGET,
        // Rewrite Host -> bound authority so host_allowed() accepts it.
        changeOrigin: true,
        // Keep the browser's Origin so origin_allowed() sees the real page origin.
        ws: false,
      },
    },
  },
});
