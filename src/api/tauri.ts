import type { Listener } from './mock'

export const isTauri =
  typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
let coreMod: Promise<typeof import('@tauri-apps/api/core')> | null = null
let eventMod: Promise<typeof import('@tauri-apps/api/event')> | null = null
let mockMod: Promise<typeof import('./mock')> | null = null
let invokeFn:
  (<T>(cmd: string, args?: Record<string, unknown>) => Promise<T>) | null = null
if (isTauri) {
  coreMod = import('@tauri-apps/api/core').then(
    (m) => ((invokeFn = m.invoke), m),
  )
}
export async function call<T>(cmd: string, args?: Record<string, unknown>) {
  if (isTauri) {
    if (invokeFn) return invokeFn<T>(cmd, args)
    return (await (coreMod ??= import('@tauri-apps/api/core'))).invoke<T>(
      cmd,
      args,
    )
  }
  if (!import.meta.env.DEV)
    throw new Error(`浏览器预览仅在开发模式可用：${cmd}`)
  return (await (mockMod ??= import('./mock'))).mockCall<T>(cmd, args)
}
export async function subscribeTauri<T>(event: string, cb: Listener<T>) {
  const { listen } = await (eventMod ??= import('@tauri-apps/api/event'))
  return listen<T>(event, (e) => cb(e.payload))
}
