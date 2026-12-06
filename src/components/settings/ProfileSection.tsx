import { Check, RotateCcw, UserRound, X } from 'lucide-react';
import { useCallback, useId, useState } from 'react';
import { Avatar } from '@/components/ui/Avatar';
import { Button } from '@/components/ui/Button';
import { SettingsCard } from '@/components/settings/SettingsCard';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import {
  AVATAR_TONES,
  DEFAULT_AVATAR_TONE,
  MAX_OPERATOR_NAME_LENGTH,
  normalizeOperatorName,
  useSettings,
  type LocalAvatarTone,
} from '@/state/settings';

/**
 * The person at this machine, as they described themselves.
 *
 * # One machine, one person
 *
 * Aether Tablet has no accounts, no sign-in and no switching. This section is
 * therefore the whole of identity management: a name, an avatar colour, and a
 * button to forget both. Nothing here is a credential -- the name is a label the
 * person typed, and the Host records it as such.
 *
 * # First run
 *
 * With no stored profile the section opens in create mode rather than showing an
 * empty form beside a made-up name. A profile only exists once a valid name is
 * saved, so there is no placeholder record to confuse with a real one.
 *
 * # Reset is scoped
 *
 * Resetting clears two localStorage keys and nothing else. Sessions, messages,
 * tasks, agent results, artifacts and appearance settings live elsewhere and are
 * not reachable from here; the confirmation says so explicitly.
 */
export function ProfileSection() {
  const { t, locale } = useI18n();
  const { profile, updateProfile, resetProfile } = useSettings();
  const nameFieldId = useId();
  const errorId = useId();

  const [editing, setEditing] = useState(false);
  const [draftName, setDraftName] = useState(profile?.displayName ?? '');
  const [draftTone, setDraftTone] = useState<LocalAvatarTone>(
    profile?.avatarTone ?? DEFAULT_AVATAR_TONE,
  );
  const [error, setError] = useState<'empty' | 'saveFailed' | null>(null);
  const [confirmingReset, setConfirmingReset] = useState(false);
  const [resetDone, setResetDone] = useState(false);

  const isCreating = profile === null;

  const beginEdit = useCallback(() => {
    setDraftName(profile?.displayName ?? '');
    setDraftTone(profile?.avatarTone ?? DEFAULT_AVATAR_TONE);
    setError(null);
    setEditing(true);
  }, [profile]);

  const cancelEdit = useCallback(() => {
    setEditing(false);
    setError(null);
  }, []);

  const submit = useCallback(() => {
    const cleaned = normalizeOperatorName(draftName);
    if (cleaned === '') {
      setError('empty');
      return;
    }
    const saved = updateProfile({ displayName: cleaned, avatarTone: draftTone });
    if (saved === null) {
      setError('saveFailed');
      return;
    }
    setError(null);
    setEditing(false);
  }, [draftName, draftTone, updateProfile]);

  const confirmReset = useCallback(() => {
    resetProfile();
    setConfirmingReset(false);
    setEditing(false);
    setDraftName('');
    setDraftTone(DEFAULT_AVATAR_TONE);
    setError(null);
    setResetDone(true);
  }, [resetProfile]);

  const previewName = normalizeOperatorName(draftName) || profile?.displayName || '';

  // A profile carried over from the legacy operator key has no recorded
  // creation instant; `null` means "unknown", and the row is simply omitted
  // rather than printed as a date the app cannot actually vouch for.
  const createdAtLabel =
    profile !== null && profile.createdAtMs !== null
      ? new Intl.DateTimeFormat(locale, {
          year: 'numeric',
          month: 'short',
          day: 'numeric',
        }).format(new Date(profile.createdAtMs))
      : null;

  /* ---------------------------------------------------------------- */
  /*  Read-only summary (profile exists, not editing)                  */
  /* ---------------------------------------------------------------- */
  if (!isCreating && !editing) {
    return (
      <div className="space-y-3.5" data-testid="profile-section">
        <SettingsCard
          title={t('settings.profile.cardTitle')}
          description={t('settings.profile.cardDescription')}
        >
          <div className="flex items-center gap-3.5" data-testid="profile-summary">
            <span data-testid="profile-avatar">
              <Avatar name={profile.displayName} tone={profile.avatarTone} size="xl" />
            </span>
            <div className="min-w-0 flex-1">
              <p
                className="truncate text-[15px] font-semibold tracking-[-0.012em] text-ink"
                data-testid="profile-display-name"
              >
                {profile.displayName}
              </p>
              <p className="mt-0.5 text-[10.5px] text-muted">
                {t('settings.profile.localAccountNote')}
              </p>
              {createdAtLabel && (
                <p className="mt-1 text-[10px] text-muted" data-testid="profile-created-at">
                  {t('settings.profile.createdAt', { date: createdAtLabel })}
                </p>
              )}
            </div>
          </div>

          <div className="mt-3.5 flex flex-wrap gap-2">
            <Button
              variant="secondary"
              size="sm"
              data-testid="profile-edit"
              onClick={beginEdit}
            >
              {t('settings.profile.edit')}
            </Button>
            <Button
              variant="ghost"
              size="sm"
              leadingIcon={<RotateCcw className="size-3.5" />}
              data-testid="profile-reset"
              onClick={() => {
                setResetDone(false);
                setConfirmingReset(true);
              }}
            >
              {t('settings.profile.reset')}
            </Button>
          </div>

          {confirmingReset && (
            <div
              className="mt-3 rounded-[14px] border border-warning/25 bg-warning/[0.06] p-3"
              data-testid="profile-reset-confirm"
            >
              <p className="text-[11.5px] font-semibold text-ink">
                {t('settings.profile.resetConfirmTitle')}
              </p>
              <p className="mt-1 text-[10.5px] leading-relaxed text-ink-2">
                {t('settings.profile.resetConfirmBody')}
              </p>
              <div className="mt-2.5 flex flex-wrap gap-2">
                <Button
                  variant="primary"
                  size="sm"
                  data-testid="profile-reset-confirm-yes"
                  onClick={confirmReset}
                >
                  {t('settings.profile.resetConfirmAction')}
                </Button>
                <Button
                  variant="ghost"
                  size="sm"
                  data-testid="profile-reset-confirm-no"
                  onClick={() => setConfirmingReset(false)}
                >
                  {t('settings.profile.cancel')}
                </Button>
              </div>
            </div>
          )}

          {resetDone && (
            <p
              className="mt-3 text-[10.5px] text-positive"
              data-testid="profile-reset-done"
            >
              {t('settings.profile.resetDone')}
            </p>
          )}
        </SettingsCard>
      </div>
    );
  }

  /* ---------------------------------------------------------------- */
  /*  Create / edit form                                               */
  /* ---------------------------------------------------------------- */
  return (
    <div className="space-y-3.5" data-testid="profile-section">
      <SettingsCard
        title={
          isCreating
            ? t('settings.profile.createTitle')
            : t('settings.profile.editTitle')
        }
        description={
          isCreating
            ? t('settings.profile.createDescription')
            : t('settings.profile.editDescription')
        }
      >
        {isCreating && (
          <p
            className="mb-3.5 rounded-[12px] border border-line/[0.08] bg-surface/45 p-3 text-[11px] leading-relaxed text-ink-2"
            data-testid="profile-welcome"
          >
            {t('settings.profile.welcome')}
          </p>
        )}

        <div className="flex items-start gap-3.5">
          <Avatar name={previewName || '?'} tone={draftTone} size="xl" />

          <div className="min-w-0 flex-1 space-y-3">
            <div>
              <label
                htmlFor={nameFieldId}
                className="block text-[11px] font-medium text-ink-2"
              >
                {t('settings.profile.nameLabel')}
              </label>
              <input
                id={nameFieldId}
                type="text"
                value={draftName}
                maxLength={MAX_OPERATOR_NAME_LENGTH}
                onChange={(event) => {
                  setDraftName(event.target.value);
                  if (error === 'empty') setError(null);
                }}
                onKeyDown={(event) => {
                  if (event.key === 'Enter') submit();
                  if (event.key === 'Escape' && !isCreating) cancelEdit();
                }}
                placeholder={t('settings.profile.namePlaceholder')}
                aria-invalid={error !== null}
                aria-describedby={error ? errorId : undefined}
                data-testid="profile-name-input"
                className={cn(
                  'mt-1.5 w-full rounded-[11px] border bg-surface px-3 py-2 text-[12.5px] text-ink outline-none transition-colors',
                  error
                    ? 'border-warning/40 focus:border-warning/60'
                    : 'border-line/[0.12] focus:border-accent/45',
                )}
              />
              {error === 'empty' && (
                <p id={errorId} className="mt-1 text-[10.5px] text-warning" role="alert" data-testid="profile-error-empty">
                  {t('settings.profile.errorEmpty')}
                </p>
              )}
              {error === 'saveFailed' && (
                <p id={errorId} className="mt-1 text-[10.5px] text-warning" role="alert" data-testid="profile-error-save">
                  {t('settings.profile.errorSaveFailed')}
                </p>
              )}
            </div>

            <div>
              <p className="text-[11px] font-medium text-ink-2">
                {t('settings.profile.avatarColorLabel')}
              </p>
              <div
                className="mt-1.5 flex flex-wrap gap-2"
                role="radiogroup"
                aria-label={t('settings.profile.avatarColorLabel')}
                data-testid="profile-tone-group"
              >
                {AVATAR_TONES.map((tone) => {
                  const selected = draftTone === tone;
                  return (
                    <button
                      key={tone}
                      type="button"
                      role="radio"
                      aria-checked={selected}
                      aria-label={t(`settings.profile.avatarTone.${tone}`)}
                      data-testid={`profile-tone-${tone}`}
                      onClick={() => setDraftTone(tone)}
                      className={cn(
                        'relative rounded-full p-[2px] transition-all duration-150',
                        selected
                          ? 'ring-2 ring-accent ring-offset-2 ring-offset-surface'
                          : 'ring-1 ring-transparent hover:ring-line/20',
                      )}
                    >
                      <Avatar name={previewName || '?'} tone={tone} size="md" />
                      {selected && (
                        <span className="absolute -bottom-0.5 -right-0.5 flex size-3.5 items-center justify-center rounded-full bg-accent text-white">
                          <Check className="size-2.5" strokeWidth={3} />
                        </span>
                      )}
                    </button>
                  );
                })}
              </div>
            </div>
          </div>
        </div>

        <div className="mt-4 flex flex-wrap gap-2">
          <Button
            variant="primary"
            size="sm"
            leadingIcon={<UserRound className="size-3.5" />}
            data-testid="profile-save"
            onClick={submit}
          >
            {isCreating ? t('settings.profile.create') : t('settings.profile.save')}
          </Button>
          {!isCreating && (
            <Button
              variant="ghost"
              size="sm"
              leadingIcon={<X className="size-3.5" />}
              data-testid="profile-cancel"
              onClick={cancelEdit}
            >
              {t('settings.profile.cancel')}
            </Button>
          )}
        </div>
      </SettingsCard>
    </div>
  );
}
