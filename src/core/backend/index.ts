/**
 * Backend selection — the single configuration boundary (P0-3).
 *
 * Selection happens here and only here. No React page, component or provider
 * decides which backend to use, and there is no automatic switching between
 * them: once `core` is chosen, a Host failure surfaces as a typed error.
 *
 * Configuration:
 * - `VITE_TASK_BACKEND`  `demo` (default) | `core`
 * - `VITE_CORE_ORIGIN`   `same-origin` (or empty) calls the page's own origin
 *                        through the desktop shell's `/api/*` reverse proxy;
 *                        an absolute loopback URL calls a standalone Host;
 *                        unset uses `http://127.0.0.1:48712`
 *
 * Default remains `demo` so existing behaviour is unchanged unless explicitly
 * configured otherwise.
 */

import { DemoBackend, type DemoTaskStore } from './demo-backend';
import { DEFAULT_CORE_ORIGIN, RustCoreBackend, SAME_ORIGIN } from './rust-core-backend';
import { TaskBackendError, type TaskBackend } from './types';

export type TaskBackendKind = 'demo' | 'core';

export interface BackendSelection {
  kind: TaskBackendKind;
  origin?: string;
}

interface EnvLike {
  VITE_TASK_BACKEND?: string;
  VITE_CORE_ORIGIN?: string;
}

/**
 * Resolve the configured core origin.
 *
 * - unset           -> `DEFAULT_CORE_ORIGIN` (the long-standing default)
 * - `same-origin`   -> `SAME_ORIGIN`: relative paths against the page's origin
 * - empty string    -> `SAME_ORIGIN` too, so a blank build-time value cannot
 *                      silently produce a cross-port URL again
 * - anything else   -> used verbatim
 */
export function resolveCoreOrigin(configured: string | undefined): string {
  if (configured === undefined) return DEFAULT_CORE_ORIGIN;
  const trimmed = configured.trim();
  if (trimmed === '' || trimmed.toLowerCase() === 'same-origin') return SAME_ORIGIN;
  return trimmed;
}

/** Read selection from a Vite-style env object. Unknown values are refused. */
export function readBackendSelection(env: EnvLike): BackendSelection {
  const raw = (env.VITE_TASK_BACKEND ?? 'demo').trim().toLowerCase();
  if (raw === '' || raw === 'demo') return { kind: 'demo' };
  if (raw === 'core') {
    return { kind: 'core', origin: resolveCoreOrigin(env.VITE_CORE_ORIGIN) };
  }
  throw new TaskBackendError('NetworkUnavailable', {
    message: `unknown VITE_TASK_BACKEND value: ${raw}`,
  });
}

/**
 * Build the backend for the current selection.
 *
 * `createDemoStore` is required for the demo backend because the demo Task
 * store is owned by the task engine, not by this factory.
 */
export function createTaskBackend(options: {
  env?: EnvLike;
  createDemoStore?: () => DemoTaskStore;
  fetchImpl?: typeof fetch;
}): TaskBackend {
  const env = options.env ?? ((import.meta as unknown as { env?: EnvLike }).env ?? {});
  const selection = readBackendSelection(env);

  if (selection.kind === 'core') {
    return new RustCoreBackend({
      origin: selection.origin,
      fetchImpl: options.fetchImpl,
    });
  }

  if (!options.createDemoStore) {
    throw new TaskBackendError('NetworkUnavailable', {
      message: 'the demo backend requires a demo task store',
    });
  }
  return new DemoBackend(options.createDemoStore());
}
