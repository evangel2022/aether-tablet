/**
 * Backend selection — the single configuration boundary (P0-3, P1-3A-11).
 *
 * Selection happens here and only here. No React page, component or provider
 * decides which backend to use, and there is no automatic switching between
 * them: once `core` is chosen, a Host failure surfaces as a typed error.
 *
 * # Production has exactly one backend (P1-3A-11)
 *
 * A production build can only ever talk to the real Core. `VITE_TASK_BACKEND`
 * must be explicitly `core`; anything else — including leaving it unset, and
 * including asking for `demo` — is refused. There is deliberately no default,
 * because "unset means demo" was exactly how a real install could silently run
 * on simulated data.
 *
 * The demo backend still exists for tests and for `vite dev`, but it is reached
 * through a dynamic `import()` guarded by a compile-time constant. In a
 * production build that branch is dead code and Rollup removes it, so the demo
 * implementation is not even shipped. A test asserts that, rather than trusting
 * the bundler.
 *
 * Configuration:
 * - `VITE_TASK_BACKEND`  `core` in production; `demo` is accepted only outside a
 *                        production build (tests, `vite dev`)
 * - `VITE_CORE_ORIGIN`   `same-origin` (or empty) calls the page's own origin
 *                        through the desktop shell's `/api/*` reverse proxy;
 *                        an absolute loopback URL calls a standalone Host;
 *                        unset uses `http://127.0.0.1:48712`
 */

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
 * Whether this build may contain and use the demo backend.
 *
 * `import.meta.env.PROD` is replaced by the literal `true`/`false` at build
 * time, so in a production bundle the whole demo branch below folds away and the
 * dynamic `import('./demo-backend')` with it. This is the only switch: it is not
 * an environment variable, and nothing a user can set at runtime changes it.
 */
export const DEMO_BACKEND_AVAILABLE: boolean = !import.meta.env.PROD;

/**
 * Resolve the configured Core origin.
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

/**
 * Read the backend selection from a Vite-style env object.
 *
 * In a production build only `core` is accepted. There is no fallback: an
 * unconfigured or demo-configured production build throws, so the application
 * fails to start rather than quietly presenting simulated tasks as real work.
 */
export function readBackendSelection(env: EnvLike): BackendSelection {
  const raw = (env.VITE_TASK_BACKEND ?? '').trim().toLowerCase();

  if (raw === 'core') {
    return { kind: 'core', origin: resolveCoreOrigin(env.VITE_CORE_ORIGIN) };
  }

  // `''` deliberately is NOT a synonym for demo. A build that forgot to say
  // `core` is a configuration bug, and in production it must be loud.
  if (raw === '' || raw === 'demo') {
    if (!DEMO_BACKEND_AVAILABLE) {
      throw new TaskBackendError('NetworkUnavailable', {
        message:
          raw === ''
            ? 'VITE_TASK_BACKEND must be set to "core": a production build has no default backend'
            : 'VITE_TASK_BACKEND=demo is refused: a production build only runs against the Core Host',
      });
    }
    return { kind: 'demo' };
  }

  throw new TaskBackendError('NetworkUnavailable', {
    message: `unknown VITE_TASK_BACKEND value: ${raw}`,
  });
}

/** The backend a production build is allowed to construct: the Core client. */
export function createCoreBackend(
  selection: BackendSelection,
  fetchImpl?: typeof fetch,
): TaskBackend {
  if (selection.kind !== 'core') {
    // Unreachable by construction — `readBackendSelection` never yields `demo`
    // in a production build — but this keeps the invariant local to the factory
    // instead of relying on a caller upstream.
    throw new TaskBackendError('NetworkUnavailable', {
      message: 'only the Core backend can be constructed here',
    });
  }
  return new RustCoreBackend({ origin: selection.origin, fetchImpl });
}

/**
 * Build the backend for the current selection.
 *
 * `createDemoStore` is required for the demo backend because the demo Task
 * store is owned by the task engine, not by this factory.
 *
 * This entry point is for tests and `vite dev` only. It imports the demo
 * implementation eagerly in source but behind `DEMO_BACKEND_AVAILABLE`, so a
 * production bundle drops it.
 */
export async function createTaskBackend(options: {
  env?: EnvLike;
  createDemoStore?: () => import('./demo-backend').DemoTaskStore;
  fetchImpl?: typeof fetch;
}): Promise<TaskBackend> {
  const env = options.env ?? ((import.meta as unknown as { env?: EnvLike }).env ?? {});
  const selection = readBackendSelection(env);

  if (selection.kind === 'core') {
    return createCoreBackend(selection, options.fetchImpl);
  }

  if (!DEMO_BACKEND_AVAILABLE) {
    throw new TaskBackendError('NetworkUnavailable', {
      message: 'the demo backend is not included in this build',
    });
  }
  if (!options.createDemoStore) {
    throw new TaskBackendError('NetworkUnavailable', {
      message: 'the demo backend requires a demo task store',
    });
  }

  const { DemoBackend } = await import('./demo-backend');
  return new DemoBackend(options.createDemoStore());
}

export { TaskBackendError, type TaskBackend };
export type { TaskBackendErrorKind } from './types';

/**
 * One backend instance for the whole page.
 *
 * `createTaskBackend` builds a NEW Core backend on every call, and a Core
 * backend starts unauthenticated: the first request it makes is a bootstrap. The
 * Host rate-limits bootstrap to five per minute, so a page that created a
 * backend per hook -- or per send -- would exhaust that budget on its own and
 * then fail with `RATE_LIMITED` while the Host was perfectly healthy.
 *
 * Sharing one promise fixes the cause rather than the symptom: every caller gets
 * the same authenticated session, and the first bootstrap is the only one.
 *
 * A rejected promise is cleared so a transient failure can be retried instead of
 * poisoning the page for its whole lifetime.
 */
let sharedTaskBackend: Promise<TaskBackend> | null = null;

export async function sharedBackend(options: {
  env?: EnvLike;
  createDemoStore?: () => import('./demo-backend').DemoTaskStore;
  fetchImpl?: typeof fetch;
} = {}): Promise<TaskBackend> {
  if (sharedTaskBackend === null) {
    sharedTaskBackend = createTaskBackend(options).catch((error: unknown) => {
      // Do not cache a failure: the Host may be starting, or the operator may
      // have fixed the origin. The next caller gets a fresh attempt.
      sharedTaskBackend = null;
      throw error;
    });
  }
  return sharedTaskBackend;
}

/** Drop the shared backend. Tests call this between cases. */
export function resetSharedBackend(): void {
  sharedTaskBackend = null;
}

