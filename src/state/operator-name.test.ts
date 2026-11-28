/**
 * P1-2E-B2-8.1: local operator display-name storage.
 *
 * The display name is a SELF-DESCRIPTION, not an identity: nothing verifies it,
 * and it is never a credential. These tests pin the cleaning rules and the
 * storage behaviour, including the failure paths.
 *
 * Kept out of `src/core/backend` on purpose: that layer must not depend on the
 * React state modules, and the architecture check enforces it.
 */

import { describe, expect, it, vi } from 'vitest';
import {
  MAX_OPERATOR_NAME_LENGTH,
  loadOperatorName,
  normalizeOperatorName,
  saveOperatorName,
} from '@/state/settings';

class OperatorStorage implements Storage {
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

describe('normalizeOperatorName', () => {
  it('trims surrounding whitespace and collapses internal runs', () => {
    expect(normalizeOperatorName('  Ada   Lovelace  ')).toBe('Ada Lovelace');
  });

  it('returns an empty string for blank input', () => {
    expect(normalizeOperatorName('')).toBe('');
    expect(normalizeOperatorName('   ')).toBe('');
    expect(normalizeOperatorName('\t\n ')).toBe('');
  });

  it('removes control characters', () => {
    expect(normalizeOperatorName('Ada\u0000\u001bLovelace')).toBe('AdaLovelace');
    expect(normalizeOperatorName('a\u007fb')).toBe('ab');
  });

  it('caps the length in code points, not UTF-16 units', () => {
    const long = 'x'.repeat(MAX_OPERATOR_NAME_LENGTH + 20);
    expect(Array.from(normalizeOperatorName(long))).toHaveLength(MAX_OPERATOR_NAME_LENGTH);
  });

  it('caps non-ASCII names by code point', () => {
    const long = '陈'.repeat(MAX_OPERATOR_NAME_LENGTH + 10);
    expect(Array.from(normalizeOperatorName(long))).toHaveLength(MAX_OPERATOR_NAME_LENGTH);
  });

  it('preserves non-ASCII names', () => {
    expect(normalizeOperatorName('陈艾薇')).toBe('陈艾薇');
  });

  it('turns a controls-only value into an empty string', () => {
    expect(normalizeOperatorName('\u0000\u0001\u0002')).toBe('');
  });

  it('does not treat the name as anything but text', () => {
    // A value that looks like a secret is stored as a plain label.
    expect(normalizeOperatorName('deadbeefdeadbeef')).toBe('deadbeefdeadbeef');
    // A value that looks like markup stays text.
    expect(normalizeOperatorName('<b>x</b>')).toBe('<b>x</b>');
  });
});

describe('operator display-name storage', () => {
  it('loads an empty name when nothing is stored', () => {
    vi.stubGlobal('localStorage', new OperatorStorage());
    expect(loadOperatorName()).toBe('');
    vi.unstubAllGlobals();
  });

  it('round-trips a saved name', () => {
    vi.stubGlobal('localStorage', new OperatorStorage());
    saveOperatorName('  Ada   Lovelace ');
    expect(loadOperatorName()).toBe('Ada Lovelace');
    vi.unstubAllGlobals();
  });

  it('normalizes a name that was written raw', () => {
    const storage = new OperatorStorage();
    storage.setItem('aether-os-operator-name-v1', '  Ada   Lovelace  ');
    vi.stubGlobal('localStorage', storage);
    expect(loadOperatorName()).toBe('Ada Lovelace');
    vi.unstubAllGlobals();
  });

  it('clears the stored name when saving a blank value', () => {
    vi.stubGlobal('localStorage', new OperatorStorage());
    saveOperatorName('Ada');
    expect(loadOperatorName()).toBe('Ada');
    saveOperatorName('   ');
    expect(loadOperatorName()).toBe('');
    vi.unstubAllGlobals();
  });

  it('drops control characters on the way in', () => {
    vi.stubGlobal('localStorage', new OperatorStorage());
    saveOperatorName('Ada\u0000Lovelace');
    expect(loadOperatorName()).toBe('AdaLovelace');
    vi.unstubAllGlobals();
  });

  it('survives a storage that throws on read and write', () => {
    const throwing = new OperatorStorage();
    throwing.getItem = () => {
      throw new Error('denied');
    };
    throwing.setItem = () => {
      throw new Error('denied');
    };
    throwing.removeItem = () => {
      throw new Error('denied');
    };
    vi.stubGlobal('localStorage', throwing);
    expect(() => saveOperatorName('Ada')).not.toThrow();
    expect(loadOperatorName()).toBe('');
    vi.unstubAllGlobals();
  });

  it('does not leak the name into any other storage key', () => {
    const storage = new OperatorStorage();
    vi.stubGlobal('localStorage', storage);
    saveOperatorName('Ada');
    const keys = Array.from({ length: storage.length }, (_, index) => storage.key(index));
    expect(keys).toEqual(['aether-os-operator-name-v1']);
    vi.unstubAllGlobals();
  });
});
