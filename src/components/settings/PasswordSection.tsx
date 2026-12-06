/**
 * AETHER-LOCAL-IDENTITY-2C: change the local password from inside a session.
 *
 * # What it is not
 *
 * Not an account screen: there is one local user on this machine and no
 * switching. This card changes that user's password and nothing else -- no
 * field here renames them, no button deletes anything, and no value is written
 * to storage.
 *
 * # Why the session dies
 *
 * The Host revokes every session and token when the password changes, so the
 * caller has to sign in again. That is deliberate: a password change should not
 * leave an attacker's stolen session alive. The succeed message says so before
 * the gate sends them back to the sign-in screen.
 */

import { useCallback, useState } from 'react';
import { Button } from '@/components/ui/Button';
import { SettingsCard } from '@/components/settings/SettingsCard';
import { useI18n } from '@/i18n';
import { changePassword } from '@/state/auth';

/** Map a Host error code to a translation key. Same table shape as the reset flow. */
function errorKey(code: string): string {
  if (code === 'INVALID_PASSWORD') return 'auth.error.INVALID_PASSWORD';
  if (code === 'LOGIN_THROTTLED') return 'auth.error.LOGIN_THROTTLED';
  if (code === 'PASSWORD_EMPTY') return 'auth.error.PASSWORD_EMPTY';
  if (code === 'PASSWORD_TOO_SHORT') return 'auth.error.PASSWORD_TOO_SHORT';
  if (code === 'PASSWORD_TOO_LONG') return 'auth.error.PASSWORD_TOO_LONG';
  if (code === 'SESSION_REQUIRED') return 'auth.error.NOT_INITIALIZED';
  if (code === 'NOT_INITIALIZED') return 'auth.error.NOT_INITIALIZED';
  return 'auth.reset.resetFailed';
}

export function PasswordSection() {
  const { t } = useI18n();
  const [current, setCurrent] = useState('');
  const [next, setNext] = useState('');
  const [confirm, setConfirm] = useState('');
  const [busy, setBusy] = useState(false);
  const [errorKeyName, setErrorKeyName] = useState<string | null>(null);
  const [done, setDone] = useState(false);

  const submit = useCallback(async () => {
    setBusy(true);
    setErrorKeyName(null);
    try {
      await changePassword(current, next);
      setDone(true);
      // Clear the fields immediately: the values are no longer needed and
      // leaving them in component state is the only way they could linger.
      setCurrent('');
      setNext('');
      setConfirm('');
    } catch (cause) {
      setErrorKeyName(errorKey(typeof cause === 'string' ? cause : 'UNKNOWN'));
    } finally {
      setBusy(false);
    }
  }, [current, next]);

  // Byte length, matching the Host's rule. Never trimmed.
  const byteLength = new TextEncoder().encode(next).length;
  const matches = next === confirm && next !== '';
  const canSubmit = !busy && current !== '' && matches && byteLength >= 8;

  return (
    <SettingsCard title={t('auth.account.changeTitle')} data-testid="settings-password">
      <p className="mb-4 text-xs text-[var(--text-tertiary)]">{t('auth.account.hint')}</p>

      {errorKeyName && (
        <p
          data-testid="settings-password-error"
          className="mb-3 rounded-lg bg-[var(--danger-soft)] px-3 py-2 text-sm text-[var(--danger-text)]"
        >
          {t(errorKeyName as never)}
        </p>
      )}
      {done && (
        <p
          data-testid="settings-password-done"
          className="mb-3 rounded-lg bg-[var(--success-soft)] px-3 py-2 text-sm text-[var(--success-text)]"
        >
          {t('auth.account.success')}
        </p>
      )}

      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (canSubmit) void submit();
        }}
      >
        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.account.current')}
        </label>
        <input
          data-testid="settings-password-current"
          type="password"
          value={current}
          onChange={(event) => setCurrent(event.target.value)}
          className="mb-3 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
        />

        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.account.new')}
        </label>
        <input
          data-testid="settings-password-new"
          type="password"
          value={next}
          onChange={(event) => setNext(event.target.value)}
          className="mb-1 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
        />
        <p className="mb-3 text-xs text-[var(--text-tertiary)]">{t('auth.account.rule')}</p>

        <label className="mb-1 block text-xs font-medium text-[var(--text-secondary)]">
          {t('auth.account.confirm')}
        </label>
        <input
          data-testid="settings-password-confirm"
          type="password"
          value={confirm}
          onChange={(event) => setConfirm(event.target.value)}
          className="mb-3 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2 text-sm text-[var(--text-primary)] outline-none focus:border-[var(--accent)]"
        />

        {!matches && confirm !== '' && (
          <p
            data-testid="settings-password-mismatch"
            className="mb-3 text-xs text-[var(--danger-text)]"
          >
            {t('auth.reset.mismatch')}
          </p>
        )}

        <Button data-testid="settings-password-submit" type="submit" disabled={!canSubmit}>
          {busy ? t('auth.account.submitting') : t('auth.account.submit')}
        </Button>
      </form>
    </SettingsCard>
  );
}
