// Public API boundary checks for `aether-platform-api`.
//
// This is intentionally conservative source-level scanning. The stronger
// dependency graph policy prevents Core from depending on the Windows
// implementation; this check prevents the safe API crate from re-exporting or
// naming platform implementation details.

const FORBIDDEN_PATTERNS = [
  { pattern: /\bwindows_sys\b/, reason: 'windows-sys dependency/type reference' },
  { pattern: /\bwindows::/, reason: 'windows crate path' },
  { pattern: /\bwinapi\b/, reason: 'winapi type/path' },
  { pattern: /\bfile_id\b/, reason: 'file-id implementation type/path' },
  {
    pattern: /\baether_platform_windows\b/,
    reason: 'Windows implementation crate reference',
  },
  { pattern: /\b(?:HANDLE|AsRawHandle|RawHandle)\b/, reason: 'raw Windows handle' },
  { pattern: /\*\s*(?:mut|const)\s+[A-Za-z_]/, reason: 'raw pointer in public API source' },
  { pattern: /\bunsafe\b/, reason: 'unsafe code in API source' },
  { pattern: /\bstd::fs\b/, reason: 'filesystem implementation in API source' },
  { pattern: /\bstd::process\b/, reason: 'process implementation in API source' },
];

export function checkPlatformApiSource(source, fileName = '<api>') {
  const violations = [];
  const lines = source.split(/\r?\n/);
  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index];
    for (const { pattern, reason } of FORBIDDEN_PATTERNS) {
      if (pattern.test(line)) {
        violations.push(`${fileName}:${index + 1}: ${reason}: ${line.trim()}`);
      }
    }
  }
  return violations;
}
