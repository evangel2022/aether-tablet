/**
 * AETHER-LOCAL-IDENTITY-2B: the renderer's view of who is signed in.
 *
 * # What lives here
 *
 * The session id, in **memory only**. It is never written to `localStorage`,
 * `sessionStorage`, IndexedDB, or any file, and it never appears in a URL. A
 * page reload keeps it because the renderer is not re-created; a Host restart,
 * a logout, a timeout, or a password change all make the Host refuse it, and
 * {@link refreshAuthState} then drops it here too.
 *
 * # Why the renderer holds it at all
 *
 * The Host requires `X-Aether-Session` on bootstrap and on every business route,
 * and the renderer issues those requests itself. Keeping the id inside Rust
 * would mean proxying every business call through IPC, which is a much larger
 * change; `src-tauri/src/auth_ipc.rs` records the tradeoff.
 *
 * # What is authoritative
 *
 * The Host. Every field below is a cache of something the Host said, and
 * {@link refreshAuthState} is the only thing that writes it.
 */

import { isDesktopShell } from '@/state/desktop-bridge';

/**
 * Call one Tauri command.
 *
 * # Why `__TAURI_INTERNALS__` and not `@tauri-apps/api/core`
 *
 * The package's `invoke` is re-exported from a bare specifier. Vite rewrites it
 * at build time when the import is static, but a *dynamic* `import('@tauri-apps/api/core')`
 * survives into the bundle as a runtime `import()` of a bare specifier, which a
 * browser has no way to resolve -- so every call failed with
 * "Failed to resolve module specifier". The shell installs
 * `window.__TAURI_INTERNALS__` in the page before any script runs, and its
 * `invoke` is the same function the package wraps, so calling it directly is
 * both simpler and the only form that actually works from a bundled renderer.
 */
async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  const internals = (window as { __TAURI_INTERNALS__?: { invoke?: unknown } })
    .__TAURI_INTERNALS__;
  if (!internals || typeof internals.invoke !== 'function') {
    throw new Error('shell_unavailable');
  }
  const invoke = internals.invoke as (cmd: string, a?: Record<string, unknown>) => Promise<T>;
  return invoke(command, args);
}

/** The Host's answer to "what is the state of local authentication". */
export interface AuthSnapshot {
  /** Whether a local user exists on this machine. */
  initialized: boolean;
  /** Whether this process holds a session the Host still accepts. */
  signedIn: boolean;
  /** The local user's display name, when known. */
  displayName: string | null;
  /** The avatar tone token, when known. */
  avatarTone: string | null;
  /** A machine-readable reason the state could not be read. */
  problem: string | null;
}

/** The answer when nothing is known yet. */
export const UNKNOWN_AUTH: AuthSnapshot = {
  initialized: false,
  signedIn: false,
  displayName: null,
  avatarTone: null,
  problem: null,
};

/**
 * The session id, or `null`.
 *
 * A module-level `let` rather than React state because the backend reads it on
 * every request, outside any render.
 */
let sessionId: string | null = null;

/** The latest snapshot the Host reported. */
let snapshot: AuthSnapshot = UNKNOWN_AUTH;

/**
 * Callbacks the app wires up so a Host-driven sign-out is visible to React.
 *
 * Kept as a plain listener set rather than a context so this module has no
 * React dependency: `rust-core-backend.ts` and `task-engine.tsx` both read it.
 */
type Listener = (next: AuthSnapshot) => void;
const listeners = new Set<Listener>();

/** Subscribe to auth changes. Returns the unsubscribe function. */
export function subscribeAuth(listener: Listener): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function publish(next: AuthSnapshot): void {
  snapshot = next;
  for (const listener of listeners) listener(next);
}

/**
 * The session id for the backend to send, or `null`.
 *
 * Read per request so a logout takes effect on the very next call.
 */
export function currentSession(): string | null {
  return sessionId;
}

/** The last snapshot, without asking the Host. */
export function currentAuthSnapshot(): AuthSnapshot {
  return snapshot;
}

/** Record a session the shell just obtained. */
export function adoptSession(id: string, next: Partial<AuthSnapshot>): void {
  sessionId = id;
  publish({ ...snapshot, ...next, signedIn: true });
}

/** Forget the session locally. Does not call the Host. */
export function forgetSession(): void {
  sessionId = null;
  publish({ ...snapshot, signedIn: false, displayName: null, avatarTone: null });
}

/**
 * Ask the shell (and through it the Host) for the current state.
 *
 * Outside the desktop shell -- `vite dev`, Vitest -- there is no shell to ask,
 * so this reports an honest "unknown" rather than inventing a signed-in user.
 */
export async function refreshAuthState(): Promise<AuthSnapshot> {
  if (!isDesktopShell()) {
    return snapshot;
  }
  try {
    const view = await call<{
      initialized: boolean;
      signedIn: boolean;
      displayName: string | null;
      avatarTone: string | null;
      session: string | null;
      problem: string | null;
    }>('auth_get_state');
    sessionId = view.session ?? null;
    publish({
      initialized: view.initialized,
      signedIn: view.signedIn && view.session !== null,
      displayName: view.displayName,
      avatarTone: view.avatarTone,
      problem: view.problem,
    });
    return snapshot;
  } catch {
    // A shell that cannot answer is not a signed-in shell.
    sessionId = null;
    publish({ ...UNKNOWN_AUTH, problem: 'shell_unavailable' });
    return snapshot;
  }
}

/** Create the local user, then sign in. */
export async function initializeLocalUser(input: {
  displayName: string;
  avatarTone: string;
  password: string;
}): Promise<void> {
  const view = await call<{
    initialized: boolean;
    signedIn: boolean;
    displayName: string | null;
    avatarTone: string | null;
    session: string | null;
  }>('auth_initialize', {
    displayName: input.displayName,
    avatarTone: input.avatarTone,
    password: input.password,
  });
  if (!view.session) throw new Error('shell_did_not_return_a_session');
  adoptSession(view.session, {
    initialized: true,
    displayName: view.displayName,
    avatarTone: view.avatarTone,
  });
}

/** Sign in with a password. */
export async function login(password: string): Promise<void> {
  const view = await call<{
    initialized: boolean;
    signedIn: boolean;
    displayName: string | null;
    avatarTone: string | null;
    session: string | null;
  }>('auth_login', { password });
  if (!view.session) throw new Error('shell_did_not_return_a_session');
  adoptSession(view.session, {
    initialized: true,
    displayName: view.displayName,
    avatarTone: view.avatarTone,
  });
}

/**
 * Sign out: the shell asks the Host to revoke, then forgets locally.
 *
 * The local forget happens even when the Host cannot be reached, because a
 * renderer that still believes it is signed in is worse than one that has to
 * type a password again.
 */
export async function logout(): Promise<void> {
  try {
    await call('auth_logout');
  } finally {
    forgetSession();
  }
}

/**
 * Whether `value` means "this request was refused because nobody is signed in".
 *
 * The Host answers 401 for both a bad bearer token and a dead session, so the
 * caller has to decide what to do; {@link handleUnauthorized} resolves it by
 * asking the shell.
 */
export function isUnauthorizedStatus(status: number): boolean {
  return status === 401;
}

/**
 * Resolve a 401 by asking the shell whether the session is really gone.
 *
 * Returns `true` when the caller should re-render the sign-in screen.
 */
export async function handleUnauthorized(): Promise<boolean> {
  const next = await refreshAuthState();
  return !next.signedIn;
}


/* -------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2C: reset and password change                       */
/* -------------------------------------------------------------------------- */

/**
 * Ask for administrator confirmation, then return the confirmed challenge.
 *
 * Resolves only when the shell has seen an **elevated** process echo the
 * challenge back. Every failure mode -- declined prompt, timeout, non-elevated
 * impostor -- rejects, and in each of those cases no challenge stays usable.
 *
 * The UAC prompt is raised by the shell, not by this call, so the renderer
 * cannot fake it: there is no code path here that produces a confirmed result
 * without Windows having shown a prompt.
 */
export async function beginPasswordReset(): Promise<string> {
  const view = await call<{ confirmed: boolean; challenge: string }>('auth_reset_begin');
  if (!view.confirmed) throw new Error('UAC_NOT_VERIFIED');
  return view.challenge;
}

/**
 * Commit a confirmed reset.
 *
 * The Host consumes the challenge and revokes every session and token, so the
 * caller must return to the sign-in screen.
 */
export async function completePasswordReset(
  challenge: string,
  newPassword: string,
): Promise<void> {
  await call('auth_reset_complete', { challenge, newPassword });
  // The Host revoked our session; drop the local mirror too.
  forgetSession();
}

/**
 * Change the password from inside a live session.
 *
 * The Host verifies the current password and revokes the session on success, so
 * the caller must sign in again.
 */
export async function changePassword(
  currentPassword: string,
  newPassword: string,
): Promise<void> {
  await call('auth_change_password', { currentPassword, newPassword });
  forgetSession();
}

/** Test seam: reset all module state. */
export function resetAuthForTests(): void {
  sessionId = null;
  snapshot = UNKNOWN_AUTH;
  listeners.clear();
}
