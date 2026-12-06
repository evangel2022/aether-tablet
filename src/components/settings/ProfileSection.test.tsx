import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ProfileSection } from '@/components/settings/ProfileSection';
import { I18nProvider } from '@/i18n/I18nProvider';
import {
  clearLocalProfile,
  loadLocalProfile,
  loadOperatorName,
  saveLocalProfile,
  SettingsProvider,
} from '@/state/settings';

function renderProfile() {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <ProfileSection />
      </I18nProvider>
    </SettingsProvider>,
  );
}

const PROFILE_KEY = 'aether-os-local-profile-v1';
const OPERATOR_KEY = 'aether-os-operator-name-v1';
const SETTINGS_KEY = 'aether-os-demo-settings-v1';

/**
 * An in-memory `Storage`.
 *
 * The test environment provides no `localStorage`, and a profile is only
 * meaningful when it can actually be read back — so the store is real (as far as
 * these tests can tell), not a mock of the read/write calls.
 */
class MemoryStorage implements Storage {
  private store = new Map<string, string>();
  get length(): number {
    return this.store.size;
  }
  clear(): void {
    this.store.clear();
  }
  getItem(key: string): string | null {
    return this.store.get(key) ?? null;
  }
  key(index: number): string | null {
    return [...this.store.keys()][index] ?? null;
  }
  removeItem(key: string): void {
    this.store.delete(key);
  }
  setItem(key: string, value: string): void {
    this.store.set(key, value);
  }
}

let storage: MemoryStorage;

beforeEach(() => {
  storage = new MemoryStorage();
  vi.stubGlobal('localStorage', storage);
});

afterEach(() => {
  vi.unstubAllGlobals();
  window.localStorage?.clear();
});

/** Read a key from the storage this test installed. */
function stored(key: string): string | null {
  return storage.getItem(key);
}

describe('LocalProfile storage', () => {
  it('reports no profile for an empty store', () => {
    expect(loadLocalProfile()).toBeNull();
    expect(loadOperatorName()).toBe('');
  });

  it('round-trips a created profile', () => {
    const saved = saveLocalProfile({ displayName: 'Ada Lovelace', avatarTone: 'iris' });
    expect(saved).not.toBeNull();
    expect(loadLocalProfile()).toEqual({
      displayName: 'Ada Lovelace',
      avatarTone: 'iris',
      createdAtMs: expect.any(Number),
    });
  });

  it('updates the name without changing createdAtMs', () => {
    const first = saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    expect(first).not.toBeNull();
    const created = first!.createdAtMs;

    const second = saveLocalProfile({ displayName: 'Grace', avatarTone: 'blue' });
    expect(second).not.toBeNull();
    expect(second!.displayName).toBe('Grace');
    expect(second!.createdAtMs).toBe(created);
  });

  it('updates the avatar tone', () => {
    saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    saveLocalProfile({ displayName: 'Ada', avatarTone: 'teal' });
    expect(loadLocalProfile()?.avatarTone).toBe('teal');
  });

  it('rejects a blank name and keeps the previous profile', () => {
    saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    expect(saveLocalProfile({ displayName: '   ', avatarTone: 'teal' })).toBeNull();
    expect(loadLocalProfile()?.displayName).toBe('Ada');
  });

  it('survives corrupt JSON', () => {
    storage.setItem(PROFILE_KEY, '{not json');
    expect(() => loadLocalProfile()).not.toThrow();
    expect(loadLocalProfile()).toBeNull();
  });

  it('falls back when the stored tone is not one Avatar renders', () => {
    storage.setItem(
      PROFILE_KEY,
      JSON.stringify({ displayName: 'Ada', avatarTone: 'neon', createdAtMs: 1 }),
    );
    expect(loadLocalProfile()?.avatarTone).toBe('blue');
  });

  it('keeps the operator label in step with the profile', () => {
    saveLocalProfile({ displayName: 'Ada Lovelace', avatarTone: 'blue' });
    expect(stored(OPERATOR_KEY)).toBe('Ada Lovelace');
    expect(loadOperatorName()).toBe('Ada Lovelace');
  });

  it('migrates a legacy operator name into a profile', () => {
    storage.setItem(OPERATOR_KEY, '  Legacy   Name  ');
    const migrated = loadLocalProfile();
    expect(migrated?.displayName).toBe('Legacy Name');
  });

  it('migrates a legacy operator name with an unknown creation date', () => {
    storage.setItem(OPERATOR_KEY, 'Legacy Name');
    expect(loadLocalProfile()?.createdAtMs).toBeNull();
  });

  it('keeps the creation date unknown when a legacy profile is edited', () => {
    storage.setItem(OPERATOR_KEY, 'Legacy Name');
    const migrated = loadLocalProfile();
    expect(migrated?.createdAtMs).toBeNull();

    // Re-saving carries the profile forward; it must not acquire a birth date.
    const saved = saveLocalProfile({
      displayName: 'Renamed',
      avatarTone: 'teal',
      createdAtMs: migrated!.createdAtMs,
    });
    expect(saved?.createdAtMs).toBeNull();
    expect(loadLocalProfile()?.createdAtMs).toBeNull();
  });

  it('edits a legacy profile without stamping a creation date', () => {
    storage.setItem(OPERATOR_KEY, 'Legacy Name');
    // The UI edit path saves without passing createdAtMs.
    saveLocalProfile({ displayName: 'Renamed', avatarTone: 'iris' });
    expect(loadLocalProfile()?.displayName).toBe('Renamed');
    expect(loadLocalProfile()?.createdAtMs).toBeNull();
  });

  it('stamps a real creation time for a brand new profile', () => {
    const before = Date.now();
    const saved = saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    expect(saved?.createdAtMs).not.toBeNull();
    expect(saved!.createdAtMs!).toBeGreaterThanOrEqual(before);
    expect(saved!.createdAtMs!).toBeLessThanOrEqual(Date.now());
  });

  it('treats a stored zero creation time as unknown, not as 1970', () => {
    // Older builds wrote 0 for "no timestamp"; it must not render as the epoch.
    storage.setItem(
      PROFILE_KEY,
      JSON.stringify({ displayName: 'Ada', avatarTone: 'blue', createdAtMs: 0 }),
    );
    expect(loadLocalProfile()?.createdAtMs).toBeNull();
  });

  it('treats a non-numeric creation time as unknown', () => {
    storage.setItem(
      PROFILE_KEY,
      JSON.stringify({ displayName: 'Ada', avatarTone: 'blue', createdAtMs: 'soon' }),
    );
    expect(loadLocalProfile()?.createdAtMs).toBeNull();
  });

  it('clears both keys on reset', () => {
    saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    clearLocalProfile();
    expect(loadLocalProfile()).toBeNull();
    expect(stored(OPERATOR_KEY)).toBeNull();
  });
});

describe('ProfileSection', () => {
  it('opens in create mode with no stored profile', () => {
    renderProfile();
    expect(screen.getByTestId('profile-welcome')).toBeTruthy();
    expect(screen.getByTestId('profile-name-input')).toBeTruthy();
    expect(screen.queryByTestId('profile-summary')).toBeNull();
  });

  it('refuses to create a profile from a blank name', async () => {
    const user = userEvent.setup();
    renderProfile();
    await user.click(screen.getByTestId('profile-save'));
    expect(screen.getByTestId('profile-error-empty')).toBeTruthy();
    expect(loadLocalProfile()).toBeNull();
  });

  it('creates a profile and shows it afterwards', async () => {
    const user = userEvent.setup();
    renderProfile();
    await user.type(screen.getByTestId('profile-name-input'), '测试用户');
    await user.click(screen.getByTestId('profile-tone-teal'));
    await user.click(screen.getByTestId('profile-save'));

    await waitFor(() => {
      expect(screen.getByTestId('profile-display-name').textContent).toBe('测试用户');
    });
    expect(loadLocalProfile()?.avatarTone).toBe('teal');
  });

  it('shows no creation date for a legacy profile', () => {
    storage.setItem(OPERATOR_KEY, 'Legacy Name');
    renderProfile();
    expect(screen.getByTestId('profile-display-name').textContent).toBe('Legacy Name');
    expect(screen.queryByTestId('profile-created-at')).toBeNull();
  });

  it('shows the creation date for a profile created here', async () => {
    const user = userEvent.setup();
    renderProfile();
    await user.type(screen.getByTestId('profile-name-input'), 'Ada');
    await user.click(screen.getByTestId('profile-save'));

    await waitFor(() => {
      expect(screen.getByTestId('profile-created-at')).toBeTruthy();
    });
  });

  it('keeps the creation date after an edit', async () => {
    saveLocalProfile({ displayName: 'Old', avatarTone: 'blue' });
    const createdAt = loadLocalProfile()!.createdAtMs;
    const user = userEvent.setup();
    renderProfile();

    await user.click(screen.getByTestId('profile-edit'));
    const input = screen.getByTestId('profile-name-input');
    await user.clear(input);
    await user.type(input, 'New');
    await user.click(screen.getByTestId('profile-save'));

    await waitFor(() => {
      expect(screen.getByTestId('profile-display-name').textContent).toBe('New');
    });
    expect(loadLocalProfile()!.createdAtMs).toBe(createdAt);
  });

  it('edits an existing profile', async () => {
    saveLocalProfile({ displayName: 'Old Name', avatarTone: 'blue' });
    const user = userEvent.setup();
    renderProfile();

    await user.click(screen.getByTestId('profile-edit'));
    const input = screen.getByTestId('profile-name-input');
    await user.clear(input);
    await user.type(input, 'New Name');
    await user.click(screen.getByTestId('profile-save'));

    await waitFor(() => {
      expect(screen.getByTestId('profile-display-name').textContent).toBe('New Name');
    });
  });

  it('requires confirmation before resetting', async () => {
    saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    const user = userEvent.setup();
    renderProfile();

    await user.click(screen.getByTestId('profile-reset'));
    expect(screen.getByTestId('profile-reset-confirm')).toBeTruthy();
    // Still intact until the confirmation is accepted.
    expect(loadLocalProfile()?.displayName).toBe('Ada');

    await user.click(screen.getByTestId('profile-reset-confirm-no'));
    expect(screen.queryByTestId('profile-reset-confirm')).toBeNull();
    expect(loadLocalProfile()?.displayName).toBe('Ada');
  });

  it('clears the profile on a confirmed reset and returns to create mode', async () => {
    saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    const user = userEvent.setup();
    renderProfile();

    await user.click(screen.getByTestId('profile-reset'));
    await user.click(screen.getByTestId('profile-reset-confirm-yes'));

    await waitFor(() => {
      expect(screen.getByTestId('profile-welcome')).toBeTruthy();
    });
    expect(loadLocalProfile()).toBeNull();
    expect(stored(OPERATOR_KEY)).toBeNull();
  });

  it('leaves appearance settings untouched on reset', async () => {
    // A reset must not be a back door into `resetSettings()`.
    storage.setItem(
      SETTINGS_KEY,
      JSON.stringify({ appearance: 'dark', language: 'en-US' }),
    );
    saveLocalProfile({ displayName: 'Ada', avatarTone: 'blue' });
    const user = userEvent.setup();
    renderProfile();

    await user.click(screen.getByTestId('profile-reset'));
    await user.click(screen.getByTestId('profile-reset-confirm-yes'));

    const persisted = JSON.parse(stored(SETTINGS_KEY) ?? '{}') as {
      appearance?: string;
      language?: string;
    };
    expect(persisted.appearance).toBe('dark');
    expect(persisted.language).toBe('en-US');
  });
});
