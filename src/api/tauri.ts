import type { Listener } from './mock'

export const isTauri =
  typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
export async function call<T>(cmd: string, args?: Record<string, unknown>) {
  if (isTauri)
    return (await import('@tauri-apps/api/core')).invoke<T>(cmd, args)
  if (!import.meta.env.DEV)
    throw new Error(`浏览器预览仅在开发模式可用：${cmd}`)
  return (await import('./mock')).mockCall<T>(cmd, args)
}
export async function subscribeTauri<T>(event: string, cb: Listener<T>) {
  const { listen } = await import('@tauri-apps/api/event')
  return listen<T>(event, (e) => cb(e.payload))
}
