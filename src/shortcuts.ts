export type ShortcutRoute =
  'instances' | 'install' | 'data' | 'machines' | 'settings'
export type ShortcutActions = {
  go: (name: ShortcutRoute) => void
  refresh: () => void
  back: () => void
}
const KEYS: Record<string, ShortcutRoute> = {
  '1': 'instances',
  '2': 'install',
  '3': 'data',
  '4': 'machines',
  ',': 'settings',
}
const ROUTES = new Set<string>(Object.values(KEYS))

export function resolveMenuRoute(payload: unknown): ShortcutRoute | null {
  const o =
    payload && typeof payload === 'object'
      ? (payload as Record<string, unknown>)
      : null
  const raw = o && ('route' in o || 'name' in o) ? (o.route ?? o.name) : payload
  if (typeof raw !== 'string') return null
  const k = raw
    .trim()
    .split('?')[0]
    .replace(/^\/+|\/+$/g, '')
  return !k || /^instances\/[^/]+$/.test(k)
    ? 'instances'
    : ROUTES.has(k)
      ? (k as ShortcutRoute)
      : null
}
export function handleAppKeydown(e: KeyboardEvent, a: ShortcutActions) {
  if (e.defaultPrevented || e.isComposing || e.keyCode === 229) return false
  const el = e.target instanceof HTMLElement ? e.target : null
  const inF =
    el && (el.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName))
  if (e.key === 'Escape') return (inF ? el.blur() : a.back(), true)
  if (!(e.metaKey || e.ctrlKey) || e.altKey || e.shiftKey) return false
  const k = e.key.toLowerCase()
  if (k === 'r') return (a.refresh(), true)
  return KEYS[k] ? (a.go(KEYS[k]), true) : false
}
