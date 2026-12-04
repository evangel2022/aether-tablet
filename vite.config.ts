import path from 'node:path';
import type { ConfigEnv } from 'vite';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vitest/config';

/**
 * P1-3A-11: refuse to produce a production bundle that could run on DEMO.
 *
 * This is the build-time half of the guarantee; `src/core/backend/index.ts`
 * carries the runtime half. Both exist because they fail at different moments:
 * this one stops a bad artifact from ever being created, and the runtime one
 * catches a post-build tamper. Neither is sufficient alone.
 *
 * # Why `command` alone decides
 *
 * The first version of this check exempted `mode === 'test'`, intending to spare
 * Vitest. That was wrong: `vite build --mode test` also reports `mode === 'test'`
 * AND `command === 'build'`, so the exemption opened a way to produce a real
 * artifact without ever consulting the backend configuration.
 *
 * `command` is the honest discriminator: it names what Vite is *doing*, not what
 * labels it carries. Only `build` writes files, so only `build` is gated. Vitest
 * and `vite dev` both resolve the config with `command === 'serve'` (verified
 * against this file's own function, not assumed), which is why they keep the
 * demo backend without needing an exception of their own.
 */
function assertProductionBackend(env: ConfigEnv): 'core' | undefined {
  // Not a build: nothing can be shipped, so nothing to refuse.
  if (env.command !== 'build') return undefined;

  const raw = (process.env.VITE_TASK_BACKEND ?? '').trim().toLowerCase();

  if (raw === 'core') return 'core';

  const reason =
    raw === ''
      ? 'VITE_TASK_BACKEND is not set. A production build has no default backend and must be built with VITE_TASK_BACKEND=core.'
      : raw === 'demo'
        ? 'VITE_TASK_BACKEND=demo is refused. The demo backend exists for tests and `vite dev`; it must never ship in a production bundle.'
        : `VITE_TASK_BACKEND=${raw} is not a recognised value. The only accepted production value is "core".`;

  throw new Error(`\n[P1-3A-11] Production build refused.\n  ${reason}\n`);
}

export default defineConfig((env) => {
  assertProductionBackend(env);

  return {
    plugins: [react()],
    resolve: {
      alias: {
        '@': path.resolve(__dirname, './src'),
      },
    },
    server: {
      port: 5173,
      watch: {
        ignored: ['**/.tmp/**', '**/*.tmpdir', '**/*.tmpdir/**', '**/*.tmp'],
      },
    },
    preview: {
      port: 4173,
    },
    build: {
      rollupOptions: {
        output: {
          manualChunks: {
            'react-vendor': ['react', 'react-dom'],
            motion: ['framer-motion'],
            icons: ['lucide-react'],
          },
        },
      },
    },
    test: {
      environment: 'jsdom',
      environmentOptions: {
        jsdom: {
          url: 'http://localhost:5173/',
        },
      },
      globals: true,
      setupFiles: './src/test/setup.ts',
      css: false,
      include: ['src/**/*.test.{ts,tsx}'],
    },
  };
});
