/**
 * A license name is a label the account owner gives a key to tell several
 * keys apart ("Office server", "Laptop Anna"). It is display-only: nothing
 * in activation or heartbeat reads it.
 */
export const LICENSE_NAME_MAX_LENGTH = 60;

const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** Postgres rejects a malformed uuid with an error; check before querying. */
export function isUuid(value: unknown): value is string {
  return typeof value === 'string' && UUID_RE.test(value);
}

export type LicenseNameResult =
  | { ok: true; name: string | null }
  | { ok: false; error: string };

/**
 * Trims, collapses whitespace and control characters, and enforces the length
 * limit. Empty input (null, undefined, blank string) clears the name.
 */
export function normalizeLicenseName(input: unknown): LicenseNameResult {
  if (input === null || input === undefined) return { ok: true, name: null };
  if (typeof input !== 'string') return { ok: false, error: 'name must be a string' };

  // eslint-disable-next-line no-control-regex
  const name = input.replace(/[\u0000-\u001f\u007f]/g, ' ').replace(/\s+/g, ' ').trim();
  if (name.length === 0) return { ok: true, name: null };

  if ([...name].length > LICENSE_NAME_MAX_LENGTH) {
    return { ok: false, error: `name must be at most ${LICENSE_NAME_MAX_LENGTH} characters` };
  }
  return { ok: true, name };
}
