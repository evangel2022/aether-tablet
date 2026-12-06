/**
 * AETHER-LOCAL-IDENTITY-2C: the forgot-password flow.
 *
 * # The shape of it
 *
 * Four states, and the person can leave at any of them:
 *
 *   explain  -> they read what the admin prompt means
 *   waiting  -> the shell has raised the UAC prompt and is waiting
 *   newpass  -> Windows said yes, an elevated process was verified, set a password
 *   done     -> the Host revoked everything, back to sign in
 *
 * # What this screen deliberately does not do
 *
 * * It never sees or shows the challenge's siblings (nonce, pipe name).
 * * It never lets "confirmed" be a local flag: `waiting` only advances because
 *   `beginPasswordReset()` resolved, which requires the shell to have verified
 *   an elevated client.
 * * It keeps the new password in component state only, never storage.
 */

import { useCallback, useState } from 'react';
import { Button } from '@/components/ui/Button';
import { useI18n } from '@/i18n';
import { beginPasswordReset, completePasswordReset } from '@/state/auth';

type Stage = 'explain' | 'waiting' | 'newpass' | 'done';

/**
 * Turn a Host or shell error code into a translation key.
 *
 * The codes come from two places -- the shell prefixes its own with `UAC_`, the
 * Host's are bare -- and neither is a sentence. This is the only place that
 * maps one to the other.
 */
function errorKey(code: string): string {
  if (code.startsWith('UAC_DECLINED')) return 'auth.reset.declined';
  if (code.startsWith('UAC_CANCELLED')) return 'auth.reset.cancelled';
  if (code.startsWith('UAC_NOT_VERIFIED')) return 'auth.reset.notVerified';
  if (code.startsWith('UAC_CHALLENGE_MISMATCH')) return 'auth.reset.challengeMismatch';
  if (code.startsWith('UAC_FAILED') || code.startsWith('no_exe')) return 'auth.reset.failed';
  if (code.startsWith('RESET_HELPER_MISSING')) return 'auth.reset.helperMissing';
  if (code.startsWith('RESET_PIPE_UNAVAILABLE')) return 'auth.reset.pipeUnavailable';
  if (code === 'RESET_CHALLENGE_INVALID') return 'auth.reset.challengeInvalid';
  if (code === 'NOT_INITIALIZED' || code === 'IDENTITY_INCONSISTENT') {
    return 'auth.reset.resetFailed';
  }
  if (code === 'PASSWORD_EMPTY') return 'auth.error.PASSWORD_EMPTY';
  if (code === 'PASSWORD_TOO_SHORT') return 'auth.error.PASSWORD_TOO_SHORT';
  if (code === 'PASSWORD_TOO_LONG') return 'auth.error.PASSWORD_TOO_LONG';
  return 'auth.reset.resetFailed';
}

export function AuthResetScreen({ onCancel }: { onCancel: () => void }) {
  const { t } = useI18n();
  const [stage, setStage] = useState<Stage>('explain');
  const [challenge, setChallenge] = useState<string | null>(null);
  const [errorKeyName, setErrorKeyName] = useState<string | null>(null);
  const [password, setPassword] = useState('');
  const [confirm, setConfirm] = useState('');
  const [busy, setBusy] = useState(false);

  const begin = useCallback(async () => {
    setBusy(true);
    setErrorKeyName(null);
    setStage('waiting');
    try {
      const confirmed = await beginPasswordReset();
      setChallenge(confirmed);
      setStage('newpass');
    } catch (cause) {
      const code = typeof cause === 'string' ? cause : 'UNKNOWN';
      setErrorKeyName(errorKey(code));
      setStage('explain');
    } finally {
      setBusy(false);
    }
  }, []);

  const commit = useCallback(async () => {
    if (challenge === null) return;
    setBusy(true);
    setErrorKeyName(null);
    try {
      await completePasswordReset(challenge, password);
      setStage('done');
    } catch (cause) {
      const code = typeof cause === 'string' ? cause : 'UNKNOWN';
      setErrorKeyName(errorKey(code));
      // A dead challenge cannot be retried: send them back to the start.
      setStage(code === 'RESET_CHALLENGE_INVALID' ? 'explain' : 'newpass');
    } finally {
      setBusy(false);
    }
  }, [challenge, password]);

  // Byte length, matching the Host's rule. The password is never trimmed.
  const byteLength = new TextEncoder().encode(password).length;
  const matches = password === confirm && password !== '';

  return (
    <AuthCard title={t('auth.reset.title')} subtitle={t('auth.reset.explain')} data-testid="auth-reset">
      {errorKeyName && (
        <p
          data-testid="auth-reset-error"
          className="mb-4 rounded-lg bg-[var(--danger-soft)] px-3 py-2 text-sm text-[var(--danger-text)]"
        >
          {t(errorKeyName as never)}
        </p>
      )}

      {stage === 'explain' && (
        <>
          <p className="mb-4 text-xs text-[var(--text-tertiary)]">
            {t('auth.reset.requirement')}
          </p>
          <Button
            data-testid="auth-reset-begin"
            disabled={busy}
            onClick={() => void begin()}
            className="mb-2 w-full"
          >
            {t('auth.reset.continue')}
          </Button>
          <Button variant="ghost" onClick={onCancel} className="w-full">
            {t('auth.reset.back')}
          </Button>
        </>
      )}

      {stage === 'waiting' && (
        <div data-testid="auth-reset-waiting" className="py-4 text-center">
          <p className="mb-2 text-sm font-medium text-[var(--text-primary)]">
            {t('auth.reset.waiting')}
          </p>
          <p className="text-xs text-[var(--text-secondary)]">{t('auth.reset.waitingDetail')}</p>
        </div>
      )}

      {stage === 'newpass' && (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (busy || !matches || byteLength < 8) return;
            void commit();
          }}
        >
          <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
            {t('auth.reset.newPassword')}
          </label>
          <input
            data-testid="auth-reset-password"
            type="password"
            value={password}
            onChange={(event) => setPassword(event.target.value)}
            autoFocus
            className="mb-1 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
          />
          <p className="mb-3 text-xs text-[var(--text-tertiary)]">{t('auth.setup.passwordRule')}</p>

          <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
            {t('auth.reset.confirm')}
          </label>
          <input
            data-testid="auth-reset-confirm"
            type="password"
            value={confirm}
            onChange={(event) => setConfirm(event.target.value)}
            className="mb-4 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
          />

          {!matches && confirm !== '' && (
            <p data-testid="auth-reset-mismatch" className="mb-3 text-xs text-[var(--danger-text)]">
              {t('auth.reset.mismatch')}
            </p>
          )}

          <Button
            data-testid="auth-reset-submit"
            type="submit"
            disabled={busy || !matches || byteLength < 8}
            className="w-full"
          >
            {busy ? t('auth.reset.submitting') : t('auth.reset.submit')}
          </Button>
        </form>
      )}

      {stage === 'done' && (
        <div data-testid="auth-reset-done" className="text-center">
          <p className="mb-4 text-sm text-[var(--text-primary)]">{t('auth.reset.success')}</p>
          <Button onClick={onCancel} className="w-full">
            {t('auth.reset.back')}
          </Button>
        </div>
      )}
    </AuthCard>
  );
}

/* -------------------------------------------------------------------------- */
/*  Shared chrome (mirrors AuthGate's card so the two flows look identical)   */
/* -------------------------------------------------------------------------- */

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
