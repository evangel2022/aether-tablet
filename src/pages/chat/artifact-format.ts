/**
 * P1-5C: how a delivered file is described in the chat.
 *
 * Kept out of the component file so that module exports only a component --
 * fast refresh works on component modules, and re-exporting helpers from one
 * turns every edit into a full reload.
 */

/**
 * A human-readable size.
 *
 * Binary units, matching what a file manager shows, and one decimal below ten
 * so "1.5 MB" and "1.2 KB" both read naturally without a column of noise.
 */
export function formatBytes(size: number): string {
  if (!Number.isFinite(size) || size < 0) return '\u2014';
  if (size < 1024) return `${size} B`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let value = size / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const rounded = value >= 10 ? Math.round(value).toString() : value.toFixed(1);
  return `${rounded} ${units[unit]}`;
}

/**
 * The short type label for a media type.
 *
 * `text/markdown; charset=utf-8` becomes `MARKDOWN`: the parameters describe how
 * the bytes are encoded, not what the file is, and a chip that repeats the
 * charset everywhere is noise.
 */
export function formatMediaType(mediaType: string): string {
  const essence = mediaType.split(';')[0]?.trim().toLowerCase() ?? '';
  if (essence === '') return 'FILE';
  const subtype = essence.includes('/') ? essence.split('/')[1] : essence;
  if (subtype === '') return 'FILE';
  const alias: Record<string, string> = {
    'octet-stream': 'BINARY',
    'x-ndjson': 'NDJSON',
    plain: 'TEXT',
  };
  return (alias[subtype] ?? subtype).toUpperCase();
}
