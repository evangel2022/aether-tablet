/**
 * AETHER-LOCAL-IDENTITY-2B: the authentication gate.
 *
 * # What it does
 *
 * Nothing in the shell renders until the Host has confirmed either "no user
 * exists" (show setup) or "a user exists and you are signed in" (show the app).
 * Everything else shows the sign-in screen.
 *
 * # Why it is above the providers
 *
 * `TaskEngineProvider` starts fetching tasks on mount. Mounting it before a
 * session exists would mean every business request 401s on the first frame and
 * the task engine would paint an error over a screen the person has not been
 * asked to log in on yet. This gate therefore sits *outside* the engine and only
 * mounts it once the Host has said the session is good.
 *
 * # What it does not do
 *
 * No password hashing, no password storage, no "remember me". The password goes
 * to the Tauri command, which forwards it to the Host once; nothing here keeps a
 * copy.
 */

import { useCallback, useEffect, useState } from 'react';
import { AuthResetScreen } from '@/components/auth/AuthResetScreen';
import { Button } from '@/components/ui/Button';
import { useI18n } from '@/i18n';
import {
  currentAuthSnapshot,
  initializeLocalUser,
  login,
  logout,
  refreshAuthState,
  subscribeAuth,
  type AuthSnapshot,
} from '@/state/auth';

/** One of the six avatar tones the schema accepts. */
const AVATAR_TONES = ['blue', 'mint', 'violet', 'amber', 'rose', 'slate'] as const;

/** Which screen the gate is showing. */
type Screen = 'loading' | 'setup' | 'login' | 'reset' | 'app';

/**
 * Whether the shell is present at all.
 *
 * In `vite dev` and in the whole Vitest suite there is no Tauri, so there is no
 * Host to authenticate against. Rather than pretending, the gate passes straight
 * through: those environments are for developing the UI, not for running it.
 */
function hasShell(): boolean {
  if (typeof window === 'undefined') return false;
  const internals = (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  return typeof internals === 'object' && internals !== null;
}

/**
 * Whether the administrator-confirmed reset can actually run in this build.
 *
 * AETHER-PRODUCT-CORE-2. The Host verifies that `aether-reset-helper.exe` carries
 * a valid Authenticode signature in a release build, and no certificate is
 * provisioned yet -- so in a release build the flow will always fail with
 * "helper unsigned". Showing a button that cannot work is worse than showing a
 * sentence that explains why, so the entry point is hidden and replaced by one.
 *
 * The check mirrors the Host's rule rather than duplicating a policy: a debug
 * build has no signature requirement, a release build does. It is a compile-time
 * constant, so it cannot be flipped at runtime.
 */
const RESET_AVAILABLE: boolean = import.meta.env.DEV;

export function AuthGate({ children }: { children: React.ReactNode }) {
  const { t } = useI18n();
  const [snapshot, setSnapshot] = useState<AuthSnapshot>(currentAuthSnapshot);
  const [screen, setScreen] = useState<Screen>(() => (hasShell() ? 'loading' : 'app'));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Mirror the module's auth state into React so a Host-driven sign-out is
  // visible without polling.
  //
  // AETHER-LOCAL-IDENTITY-3: this only copied the snapshot; it did NOT move the
  // screen. So `signOut()` cleared the session, the snapshot said `signedIn:
  // false`, and the shell stayed up -- a signed-out-but-still-visible app. The
  // gate now drives the screen from the snapshot (below), and this subscription
  // is what makes that fire.
  useEffect(() => subscribeAuth(setSnapshot), []);

  // Decide the first screen. This runs once; every later transition is driven by
  // an action the person took, by a 401 the task engine reports through
  // `handleUnauthorized`, or by the snapshot going `signedIn: false` (a logout).
  useEffect(() => {
    if (!hasShell()) return;
    let cancelled = false;
    void (async () => {
      const next = await refreshAuthState();
      if (cancelled) return;
      if (next.signedIn) setScreen('app');
      else if (next.initialized) setScreen('login');
      else setScreen('setup');
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  // A session that ends must take the shell with it.
  //
  // `signedIn` going false is the one signal every exit path shares: an explicit
  // sign-out, a Host restart, an idle timeout, a password change. Whatever the
  // cause, the business surface must not stay mounted over an unauthenticated
  // state. The transition is one-way here: signing *in* is still driven by the
  // action that performed it (`run`), so a stale snapshot cannot log someone in.
  useEffect(() => {
    if (!hasShell()) return;
    if (!snapshot.signedIn && screen === 'app') {
      setScreen(snapshot.initialized ? 'login' : 'setup');
    }
  }, [snapshot.signedIn, snapshot.initialized, screen]);

  const run = useCallback(
    async (action: () => Promise<void>, nextScreen: Screen) => {
      setBusy(true);
      setError(null);
      try {
        await action();
        setScreen(nextScreen);
      } catch (cause) {
        // The Tauri command rejects with the Host's machine-readable code, not a
        // sentence; translate it here so the UI never shows `INVALID_PASSWORD`.
        const code = typeof cause === 'string' ? cause : 'UNKNOWN';
        setError(code);
      } finally {
        setBusy(false);
      }
    },
    [],
  );

  if (screen === 'app') return <>{children}</>;

  if (screen === 'loading') {
    return <Centered data-testid="auth-loading" label={t('auth.loading')} />;
  }

  if (screen === 'setup') {
    return (
      <AuthSetupScreen
        busy={busy}
        error={error}
        onSubmit={(input) => run(() => initializeLocalUser(input), 'app')}
      />
    );
  }

  if (screen === 'reset') {
    return <AuthResetScreen onCancel={() => setScreen('login')} />;
  }

  return (
    <AuthLoginScreen
      busy={busy}
      error={error}
      displayName={snapshot.displayName}
      onSubmit={(password) => run(() => login(password), 'app')}
      onForgot={() => setScreen('reset')}
    />
  );
}

/* -------------------------------------------------------------------------- */
/*  Shared chrome                                                             */
/* -------------------------------------------------------------------------- */

function Centered({ label, ...rest }: { label: string } & Record<string, unknown>) {
  return (
    <div
      className="flex min-h-screen items-center justify-center bg-[var(--surface-app)]"
      {...rest}
    >
      <p className="text-sm text-[var(--text-secondary)]">{label}</p>
    </div>
  );
}

function AuthCard({
  title,
  subtitle,
  children,
  ...rest
}: {
  title: string;
  subtitle: string;
  children: React.ReactNode;
} & Record<string, unknown>) {
  return (
    <div
      className="flex min-h-screen items-center justify-center bg-[var(--surface-app)] p-6"
      {...rest}
    >
      <div className="w-full max-w-sm rounded-2xl border border-[var(--border-subtle)] bg-[var(--surface-raised)] p-8 shadow-xl">
        <h1 className="mb-1 text-xl font-semibold text-[var(--text-primary)]">{title}</h1>
        <p className="mb-6 text-sm text-[var(--text-secondary)]">{subtitle}</p>
        {children}
      </div>
    </div>
  );
}

/** The one place a Host error code becomes a sentence. */
function AuthError({ code }: { code: string | null }) {
  const { t } = useI18n();
  if (!code) return null;
  const known = [
    'INVALID_PASSWORD',
    'PASSWORD_TOO_SHORT',
    'PASSWORD_TOO_LONG',
    'PASSWORD_EMPTY',
    'LOGIN_THROTTLED',
    'ALREADY_INITIALIZED',
    'NOT_INITIALIZED',
    'EMPTY_DISPLAY_NAME',
    'UNKNOWN_AVATAR_TONE',
    'IDENTITY_UNAVAILABLE',
    'host_did_not_return_a_session',
    'shell_unavailable',
  ].includes(code);
  const key = known
    ? (`auth.error.${code}` as const)
    : ('auth.error.UNKNOWN' as const);
  return (
    <p
      data-testid="auth-error"
      className="mb-4 rounded-lg bg-[var(--danger-soft)] px-3 py-2 text-sm text-[var(--danger-text)]"
    >
      {t(key as never)}
    </p>
  );
}

/* -------------------------------------------------------------------------- */
/*  First run                                                                 */
/* -------------------------------------------------------------------------- */

function AuthSetupScreen({
  busy,
  error,
  onSubmit,
}: {
  busy: boolean;
  error: string | null;
  onSubmit: (input: { displayName: string; avatarTone: string; password: string }) => void;
}) {
  const { t } = useI18n();
  const [displayName, setDisplayName] = useState('');
  const [avatarTone, setAvatarTone] = useState<string>(AVATAR_TONES[0]);
  const [password, setPassword] = useState('');
  const [confirm, setConfirm] = useState('');

  // The Host enforces the real rules; this only stops an obviously-doomed round
  // trip. Note what is NOT done: the password is never trimmed, and its length is
  // counted in UTF-8 bytes to match the Host's rule.
  const byteLength = new TextEncoder().encode(password).length;
  const matches = password === confirm;
  const canSubmit = !busy && displayName.trim() !== '' && byteLength >= 8 && matches;

  return (
    <AuthCard
      data-testid="auth-setup"
      title={t('auth.setup.title')}
      subtitle={t('auth.setup.subtitle')}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (!canSubmit) return;
          onSubmit({ displayName: displayName.trim(), avatarTone, password });
        }}
      >
        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.setup.displayName')}
        </label>
        <input
          data-testid="auth-display-name"
          value={displayName}
          onChange={(event) => setDisplayName(event.target.value)}
          autoFocus
          className="mb-4 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
        />

        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.setup.avatar')}
        </label>
        <div className="mb-4 flex gap-2">
          {AVATAR_TONES.map((tone) => (
            <button
              key={tone}
              type="button"
              aria-label={tone}
              aria-pressed={avatarTone === tone}
              onClick={() => setAvatarTone(tone)}
              className={`h-7 w-7 rounded-full border-2 ${
                avatarTone === tone ? 'border-[var(--accent)]' : 'border-transparent'
              }`}
              style={{ background: `var(--avatar-tone-${tone})` }}
            />
          ))}
        </div>

        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.setup.password')}
        </label>
        <input
          data-testid="auth-password"
          type="password"
          value={password}
          onChange={(event) => setPassword(event.target.value)}
          className="mb-1 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
        />
        <p className="mb-3 text-xs text-[var(--text-tertiary)]">{t('auth.setup.passwordRule')}</p>

        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.setup.confirm')}
        </label>
        <input
          data-testid="auth-confirm"
          type="password"
          value={confirm}
          onChange={(event) => setConfirm(event.target.value)}
          className="mb-4 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
        />

        <AuthError code={error} />
        {!matches && confirm !== '' && (
          <p data-testid="auth-mismatch" className="mb-3 text-xs text-[var(--danger-text)]">
            {t('auth.setup.mismatch')}
          </p>
        )}

        <Button data-testid="auth-submit" type="submit" disabled={!canSubmit} className="w-full">
          {busy ? t('auth.setup.creating') : t('auth.setup.create')}
        </Button>
      </form>
    </AuthCard>
  );
}

/* -------------------------------------------------------------------------- */
/*  Sign in                                                                   */
/* -------------------------------------------------------------------------- */

function AuthLoginScreen({
  busy,
  error,
  displayName,
  onSubmit,
  onForgot,
}: {
  busy: boolean;
  error: string | null;
  displayName: string | null;
  onSubmit: (password: string) => void;
  onForgot: () => void;
}) {
  const { t } = useI18n();
  const [password, setPassword] = useState('');

  return (
    <AuthCard
      data-testid="auth-login"
      title={t('auth.login.title')}
      subtitle={displayName ?? t('auth.login.subtitle')}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (busy || password === '') return;
          onSubmit(password);
        }}
      >
        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.login.password')}
        </label>
        <input
          data-testid="auth-password"
          type="password"
          value={password}
          onChange={(event) => setPassword(event.target.value)}
          autoFocus
          className="mb-4 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
        />

        <AuthError code={error} />

        <Button
          data-testid="auth-submit"
          type="submit"
          disabled={busy || password === ''}
          className="w-full"
        >
          {busy ? t('auth.login.signingIn') : t('auth.login.signIn')}
        </Button>
      </form>

      {/* AETHER-PRODUCT-CORE-2: the reset flow needs an Authenticode-signed
          helper, and a release build refuses an unsigned one. Until a signing
          certificate is provisioned the entry point would only lead to a
          guaranteed failure, so it is replaced by a note that says what is
          actually true -- the password can still be changed from Settings. */}
      {RESET_AVAILABLE ? (
        <button
          type="button"
          data-testid="auth-forgot"
          onClick={onForgot}
          className="mt-4 w-full text-center text-xs text-[var(--text-secondary)] underline-offset-2 hover:underline"
        >
          {t('auth.reset.forgot')}
        </button>
      ) : (
        <p
          data-testid="auth-forgot-unavailable"
          className="mt-4 text-center text-xs leading-relaxed text-[var(--text-tertiary)]"
        >
          {t('auth.reset.unavailable')}
        </p>
      )}
    </AuthCard>
  );
}

/**
 * Sign out from anywhere.
 *
 * Exported so the desktop shell's own menu can call it without knowing how the
 * gate is structured.
 */
export async function signOut(): Promise<void> {
  await logout();
}
