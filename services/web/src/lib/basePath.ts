/**
 * Path prefix this UI is served under.
 *
 * The same image runs at the root of its own origin (http://host:3001/) and
 * behind a reverse proxy that mounts it on a sub-path (https://host/gctrl/).
 * The proxy names the prefix in `X-Forwarded-Prefix`; nginx writes it into
 * `<meta name="gctrl-base">` of index.html (see nginx.conf). Without the header
 * the meta stays "/", and everything below is a no-op.
 *
 * Every URL the app builds itself has to go through here: API calls, files from
 * public/, plain <a href>, redirects and the endpoints shown to the user.
 * Router links are covered by the `basename` on <BrowserRouter>.
 */

function readBasePath(): string {
  if (typeof document === 'undefined') return ''
  const raw = document.querySelector('meta[name="gctrl-base"]')?.getAttribute('content') ?? '/'
  // Only a plain path is accepted. Anything else means the root.
  if (!/^(\/[A-Za-z0-9._~-]+)+\/?$/.test(raw)) return ''
  return raw.replace(/\/$/, '')
}

/** '' at the root, otherwise the prefix without trailing slash, e.g. '/gctrl'. */
export const BASE_PATH = readBasePath()

/** Prefixes an absolute in-app path: '/api/x' -> '/gctrl/api/x'. */
export function withBase(path: string): string {
  return `${BASE_PATH}${path}`
}

/** Origin plus prefix, the address users and agents reach this install under. */
export function appOrigin(): string {
  const origin =
    typeof window !== 'undefined' && window.location?.origin
      ? window.location.origin
      : 'http://localhost'
  return `${origin}${BASE_PATH}`
}

/** `window.location.pathname` as the app sees it, without the prefix. */
export function appPathname(): string {
  const p = typeof window !== 'undefined' ? window.location.pathname : '/'
  if (BASE_PATH && (p === BASE_PATH || p.startsWith(`${BASE_PATH}/`))) {
    return p.slice(BASE_PATH.length) || '/'
  }
  return p
}
