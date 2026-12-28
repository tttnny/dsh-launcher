import type { LaunchAddressMode } from './api/types'

export type LaunchMode = LaunchAddressMode

export function normalizeLaunchMode(
  mode: string | null | undefined,
  isLocal: boolean,
): LaunchMode {
  const m = mode?.trim() ?? ''
  if (isLocal) {
    if (m === 'lan' || m === 'direct' || m === 'tailscale') return 'lan'
    if (m === 'public') return 'public'
    return 'loopback'
  }
  if (m === 'forward' || m === 'default' || m === 'custom') return 'forward'
  return 'direct'
}

export function needsAddressProbe(mode: LaunchMode): boolean {
  return mode === 'lan' || mode === 'public' || mode === 'direct'
}
