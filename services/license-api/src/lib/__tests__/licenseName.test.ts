import { normalizeLicenseName, isUuid, LICENSE_NAME_MAX_LENGTH } from '../licenseName.js';

test('keeps a plain name', () => {
  expect(normalizeLicenseName('Office server')).toEqual({ ok: true, name: 'Office server' });
});

test('trims and collapses whitespace and control characters', () => {
  expect(normalizeLicenseName('  Laptop\t\n Anna  ')).toEqual({ ok: true, name: 'Laptop Anna' });
  expect(normalizeLicenseName('a\u0000b')).toEqual({ ok: true, name: 'a b' });
});

test('empty input clears the name', () => {
  expect(normalizeLicenseName('')).toEqual({ ok: true, name: null });
  expect(normalizeLicenseName('   ')).toEqual({ ok: true, name: null });
  expect(normalizeLicenseName(null)).toEqual({ ok: true, name: null });
  expect(normalizeLicenseName(undefined)).toEqual({ ok: true, name: null });
});

test('rejects non-strings', () => {
  expect(normalizeLicenseName(42).ok).toBe(false);
  expect(normalizeLicenseName({ a: 1 }).ok).toBe(false);
  expect(normalizeLicenseName(['x']).ok).toBe(false);
});

test('enforces the length limit on characters, not bytes', () => {
  expect(normalizeLicenseName('x'.repeat(LICENSE_NAME_MAX_LENGTH)).ok).toBe(true);
  expect(normalizeLicenseName('x'.repeat(LICENSE_NAME_MAX_LENGTH + 1)).ok).toBe(false);
  expect(normalizeLicenseName('ü'.repeat(LICENSE_NAME_MAX_LENGTH)).ok).toBe(true);
});

test('isUuid accepts uuids only', () => {
  expect(isUuid('90d9a162-0000-4000-8000-000000000000')).toBe(true);
  expect(isUuid('abc')).toBe(false);
  expect(isUuid("' OR 1=1 --")).toBe(false);
  expect(isUuid(undefined)).toBe(false);
});
