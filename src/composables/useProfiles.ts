import { reactive } from 'vue'
import type { DshInstance } from '@/api/types'
import { api } from '@/api'
import profilePreferenceOrder from '../../shared/profile-preference-order.txt?raw'

const profilesByHome: Record<string, string[] | undefined> = reactive({})
const loadingByHome: Record<string, boolean> = reactive({})
const profilesError: Record<string, string | undefined> = reactive({})

const requestsByHome: Record<
  string,
  Promise<string[] | undefined> | undefined
> = {}
const generations: Record<string, number> = {}

const nonWebTemplates = new Set(['headless', 'sdk', 'sdk-minimal', 'acp'])
const preferenceOrder = profilePreferenceOrder.trim().split(/\r?\n/)

export function preferredProfile(
  inst: DshInstance,
  profiles: string[],
  { bootstrapWeb = false } = {},
) {
  const only = profiles.length === 1 ? profiles[0] : undefined
  const available = (name: string | null) =>
    name && profiles.includes(name) ? name : undefined
  const candidates: Record<string, string | undefined> = {
    default_profile: available(inst.default_profile),
    last_profile: available(inst.last_profile),
    web: available('web'),
    fallback:
      bootstrapWeb &&
      (profiles.length === 0 || (only && nonWebTemplates.has(only)))
        ? 'web'
        : only,
  }
  for (const source of preferenceOrder) {
    const candidate = candidates[source]
    if (candidate !== undefined) return candidate
  }
}

export function useProfiles() {
  async function loadForHome(
    homeId: string,
    fresh = false,
  ): Promise<string[] | undefined> {
    if (fresh && !requestsByHome[homeId]) invalidateHome(homeId)
    const cached = profilesByHome[homeId]
    if (cached) return cached
    const inFlight = requestsByHome[homeId]
    if (inFlight) return inFlight
    loadingByHome[homeId] = true
    const generation = generations[homeId] ?? 0
    const request = api
      .listProfiles(homeId)
      .then((list) => {
        if ((generations[homeId] ?? 0) !== generation)
          return requestsByHome[homeId] ?? profilesByHome[homeId]
        profilesByHome[homeId] = list
        delete profilesError[homeId]
        return list
      })
      .catch((error) => {
        if ((generations[homeId] ?? 0) !== generation)
          return requestsByHome[homeId] ?? profilesByHome[homeId]
        profilesError[homeId] = String(error)
        return undefined
      })
      .finally(() => {
        if (requestsByHome[homeId] === request) {
          delete requestsByHome[homeId]
          loadingByHome[homeId] = false
        }
      })
    requestsByHome[homeId] = request
    return request
  }

  function invalidateHome(homeId: string) {
    delete profilesByHome[homeId]
    delete profilesError[homeId]
    delete requestsByHome[homeId]
    delete loadingByHome[homeId]
    generations[homeId] = (generations[homeId] ?? 0) + 1
  }

  async function refreshLoadedProfiles() {
    const ids = new Set([
      ...Object.keys(profilesByHome),
      ...Object.keys(profilesError),
      ...Object.keys(requestsByHome),
    ])
    await Promise.all(
      [...ids].map((id) => {
        invalidateHome(id)
        return loadForHome(id)
      }),
    )
  }

  return {
    profilesByHome,
    loadingByHome,
    profilesError,
    loadForHome,
    invalidateHome,
    refreshLoadedProfiles,
  }
}
