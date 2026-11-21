import assert from 'node:assert/strict';
import { test } from 'node:test';

import { checkPlatformApiSource } from './api_boundary.mjs';

test('positive: safe platform API source is accepted', () => {
  const source = [
    'pub trait WriterLockGuard: Send {',
    '    fn lock_path(&self) -> &std::path::Path;',
    '}',
    'pub enum PlatformError { UnsupportedPlatform }',
  ].join('\n');
  assert.deepEqual(checkPlatformApiSource(source), []);
});

test('negative: raw Windows handle is rejected', () => {
  const violations = checkPlatformApiSource('pub fn raw() -> HANDLE { }');
  assert.ok(violations.some((message) => message.includes('raw Windows handle')));
});

test('negative: Windows implementation reference is rejected', () => {
  const violations = checkPlatformApiSource(
    'pub use aether_platform_windows::WindowsPlatform;',
  );
  assert.ok(
    violations.some((message) => message.includes('Windows implementation crate')),
  );
});

test('negative: unsafe and raw pointers are rejected', () => {
  const violations = checkPlatformApiSource(
    'pub unsafe fn f(value: *const u8) -> *mut u8 { value as *mut u8 }',
  );
  assert.ok(violations.some((message) => message.includes('unsafe')));
  assert.ok(violations.some((message) => message.includes('raw pointer')));
});

test('negative: filesystem implementation is rejected', () => {
  const violations = checkPlatformApiSource(
    'pub fn f() { let _ = std::fs::File::open("x"); }',
  );
  assert.ok(violations.some((message) => message.includes('filesystem')));
});
