import { defineStore } from 'pinia'
import { api } from '@/api'
import { LOCAL_HOST_ID } from '@/api/types'
import type {
  DshHome,
  DshInstance,
  DshVersion,
  HostWithStatus,
  InstanceStatus,
  LauncherSettings,
  RemoteVersion,
  RuntimeStatus,
  TaskInfo,
  TaskProgress,
} from '@/api/types'

export function installKey(
  hostId: string | undefined,
  version: string,
): string {
  return `${hostId ?? LOCAL_HOST_ID}:${version}`
}

let disposers: (() => void)[] = []
let initRun: Promise<void> | null = null
let taskRead = 0
let hostRead = 0

function registrySource(host?: HostWithStatus): string {
  const registry = host?.registry?.trim() ?? ''
  return host && !host.builtin && registry
    ? `remote:${host.id}`
    : `local:${registry}`
}

interface LauncherState {
  hosts: HostWithStatus[]
  currentHostId: string
  allHosts: boolean
  homesByHost: Record<string, DshHome[]>
  homeErrors: Record<string, string>
  versionsByHost: Record<string, DshVersion[]>
  versionErrors: Record<string, string>
  resourceReadsByHost: Record<string, number>
  instances: DshInstance[]
  settings: LauncherSettings
  statusById: Record<string, InstanceStatus>
  installingVersions: Record<string, TaskInfo>
  registryVersions: Record<string, RemoteVersion[]>
  remoteErrors: Record<string, string>
  registryReads: Record<string, number>
  githubVersions: RemoteVersion[] | null
  githubLoading: boolean
  runtime: RuntimeStatus | null
  loaded: boolean
  initErrors: string[]
}

export const useLauncherStore = defineStore('launcher', {
  state: (): LauncherState => ({
    hosts: [],
    currentHostId: LOCAL_HOST_ID,
    allHosts: true,
    homesByHost: {},
    homeErrors: {},
    versionsByHost: {},
    versionErrors: {},
    resourceReadsByHost: {},
    instances: [],
    settings: {
      minimize_to_tray: true,
      autostart: false,
      last_instance_id: null,
      theme: 'system',
      log_level: 'info',
      terminal: 'system',
      proxy_enabled: false,
      proxy_url: 'http://127.0.0.1',
      proxy_port: 7890,
      no_proxy: '127.0.0.1,localhost,::1',
      proxy_apply_dsh: false,
      proxy_status: { state: 'disabled' },
    },
    statusById: {},
    installingVersions: {},
    registryVersions: {},
    remoteErrors: {},
    registryReads: {},
    githubVersions: null,
    githubLoading: false,
    runtime: null,
    loaded: false,
    initErrors: [],
  }),

  getters: {
    currentHost: (s): HostWithStatus | null =>
      s.hosts.find((h) => h.id === s.currentHostId) ?? s.hosts[0] ?? null,
    hostById: (s) => (id?: string | null) =>
      s.hosts.find((h) => h.id === id) ?? null,
    instanceById: (s) => (id: string) => s.instances.find((i) => i.id === id),
    versions: (s) => s.versionsByHost[s.currentHostId] ?? [],
    homes: (s) => s.homesByHost[s.currentHostId] ?? [],
    homeError: (s) => s.homeErrors[s.currentHostId] ?? '',
    versionError: (s) => s.versionErrors[s.currentHostId] ?? '',
    currentRegistrySource: (s) =>
      registrySource(s.hosts.find((host) => host.id === s.currentHostId)),
    remoteVersions(): RemoteVersion[] {
      const registry = this.registryVersions[this.currentRegistrySource]
      if (!registry) return []
      const published = new Set(registry.map((version) => version.version))
      return [
        ...registry,
        ...(this.githubVersions ?? []).filter(
          (release) => !published.has(release.version),
        ),
      ]
    },
    remoteLoading(): boolean {
      return (
        !!this.registryReads[this.currentRegistrySource] || this.githubLoading
      )
    },
    remoteError(): string {
      return this.remoteErrors[this.currentRegistrySource] ?? ''
    },
    versionById: (s) => (id: string) =>
      Object.values(s.versionsByHost)
        .flat()
        .find((v) => v.id === id),
    homeById: (s) => (id: string) =>
      Object.values(s.homesByHost)
        .flat()
        .find((h) => h.id === id),
    instancesOfHost: (s) => (hostId: string) =>
      s.instances.filter((i) => (i.host_id ?? LOCAL_HOST_ID) === hostId),
    visibleInstances: (s) =>
      s.allHosts
        ? s.instances
        : s.instances.filter(
            (i) => (i.host_id ?? LOCAL_HOST_ID) === s.currentHostId,
          ),
    instancesOfHome: (s) => (homeId: string) =>
      s.instances.filter((i) => i.home_id === homeId),
    instancesOfVersion: (s) => (versionId: string) =>
      s.instances.filter((i) => i.version_id === versionId),
    isHomeShared: (s) => (homeId: string) =>
      s.instances.some((i) => i.home_id === homeId) &&
      s.instances.filter((i) => i.home_id === homeId).length > 1,
    statusOf:
      (s) =>
      (id: string): InstanceStatus =>
        s.statusById[id] ?? {
          id,
          state: 'stopped',
          url: null,
          profile: null,
          exit_code: null,
        },
  },

  actions: {
    async init(): Promise<void> {
      if (!initRun) {
        initRun = this.startup().catch((e) => {
          this.dispose()
          throw e
        })
      }
      return initRun
    },

    dispose() {
      taskRead += 1
      for (const un of disposers) un()
      disposers = []
      initRun = null
    },

    async startup() {
      const pending: InstanceStatus[] = []
      let live = false
      const applyStatus = (st: InstanceStatus) => {
        this.statusById[st.id] = st
        if (st.profile && (st.state === 'starting' || st.state === 'running')) {
          const instance = this.instanceById(st.id)
          if (instance) instance.last_profile = st.profile
        }
      }
      const unInstanceStatus = await api.onInstanceStatus((st) => {
        if (live) applyStatus(st)
        else pending.push(st)
      })
      disposers.push(unInstanceStatus)

      const unTaskProgress = await api.onTaskProgress((progress) => {
        void this.applyTaskProgress(progress)
      })
      disposers.push(unTaskProgress)
      const unTaskLog = await api.onTaskLog(({ id, line }) => {
        const entry = Object.entries(this.installingVersions).find(
          ([, task]) => task.id === id,
        )
        if (!entry) return
        const [key, task] = entry
        this.installingVersions[key] = {
          ...task,
          logs: [...task.logs.slice(-49), line],
        }
      })
      disposers.push(unTaskLog)

      const [hosts, instances, settings, statuses, runtime, tasks] =
        await Promise.allSettled([
          api.listHosts(),
          api.listInstances(null, true),
          api.getSettings(),
          api.listInstanceStatus(),
          api.getRuntimeStatus(),
          this.refreshInstallTasks(),
        ])
      const initErrors: string[] = []
      if (hosts.status === 'fulfilled') {
        this.hosts = hosts.value
        if (!hosts.value.some((h) => h.id === this.currentHostId)) {
          this.currentHostId =
            hosts.value.find((h) => h.builtin)?.id ??
            hosts.value[0]?.id ??
            LOCAL_HOST_ID
        }
      } else {
        initErrors.push(`读取主机列表失败：${String(hosts.reason)}`)
      }
      if (instances.status === 'fulfilled') {
        this.instances = instances.value
      } else {
        initErrors.push(`读取实例列表失败：${String(instances.reason)}`)
      }
      if (settings.status === 'fulfilled') {
        this.settings = settings.value
      } else {
        initErrors.push(`读取设置失败：${String(settings.reason)}`)
      }
      if (statuses.status === 'fulfilled') {
        this.statusById = Object.fromEntries(
          statuses.value.map((st) => [st.id, st]),
        )
      } else {
        initErrors.push(`读取实例状态失败：${String(statuses.reason)}`)
      }
      if (runtime.status === 'fulfilled') {
        this.runtime = runtime.value
      } else {
        initErrors.push(`读取运行环境失败：${String(runtime.reason)}`)
      }
      if (tasks.status === 'rejected') {
        initErrors.push(`读取任务列表失败：${String(tasks.reason)}`)
      }
      this.initErrors = initErrors
      this.loaded = true
      live = true
      pending.forEach(applyStatus)

      await this.loadHostResources(this.currentHostId)
      for (const host of this.hosts) {
        if (host.id !== this.currentHostId) void this.loadHostResources(host.id)
      }
    },

    async applyTaskProgress(progress: TaskProgress) {
      const entry = Object.entries(this.installingVersions).find(
        ([, task]) => task.id === progress.id,
      )
      if (entry) {
        const [key, task] = entry
        if (task.state === 'running') {
          this.installingVersions[key] = { ...task, ...progress }
        }
      }
      if (progress.state === 'running') return
      await this.refreshInstallTasks().catch(() => undefined)
      if (progress.instance_id) {
        await this.refreshInstances().catch(() => undefined)
      }
      const task =
        entry?.[1] ??
        Object.values(this.installingVersions).find(
          (candidate) => candidate.id === progress.id,
        )
      const instance = progress.instance_id
        ? this.instanceById(progress.instance_id)
        : undefined
      const hostId =
        task?.host_id ?? (instance && (instance.host_id ?? LOCAL_HOST_ID))
      if (hostId) await this.loadHostResources(hostId)
    },

    async loadHostResources(hostId: string) {
      const request = ++hostRead
      this.resourceReadsByHost[hostId] = request
      const [homes, versions] = await Promise.allSettled([
        api.listHomes(hostId),
        api.listVersions(hostId),
      ])
      if (this.resourceReadsByHost[hostId] !== request) return
      delete this.resourceReadsByHost[hostId]
      if (homes.status === 'fulfilled') {
        this.homesByHost[hostId] = homes.value
        delete this.homeErrors[hostId]
      } else {
        delete this.homesByHost[hostId]
        this.homeErrors[hostId] = String(homes.reason)
      }
      if (versions.status === 'fulfilled') {
        this.versionsByHost[hostId] = versions.value
        delete this.versionErrors[hostId]
      } else {
        delete this.versionsByHost[hostId]
        this.versionErrors[hostId] = String(versions.reason)
      }
    },

    async selectHost(hostId: string) {
      this.currentHostId = hostId
      void this.refreshRemoteVersions()
      if (!this.versionsByHost[hostId] || !this.homesByHost[hostId]) {
        await this.loadHostResources(hostId)
      }
    },

    setAllHosts(value: boolean) {
      this.allHosts = value
    },

    dropHostCache(hostId: string) {
      delete this.resourceReadsByHost[hostId]
      delete this.homesByHost[hostId]
      delete this.versionsByHost[hostId]
      delete this.homeErrors[hostId]
      delete this.versionErrors[hostId]
      this.dropRegistryCache(`remote:${hostId}`)
    },

    dropRegistryCache(source: string) {
      delete this.registryReads[source]
      delete this.registryVersions[source]
      delete this.remoteErrors[source]
    },

    setHosts(hosts: HostWithStatus[]) {
      let currentWentStale = false
      let hostListChanged = hosts.length !== this.hosts.length
      const kept = new Set(hosts.map((h) => h.id))
      for (const before of this.hosts) {
        if (kept.has(before.id)) continue
        this.dropHostCache(before.id)
        for (const inst of this.instances) {
          if ((inst.host_id ?? LOCAL_HOST_ID) === before.id) {
            delete this.statusById[inst.id]
          }
        }
        hostListChanged = true
      }
      for (const host of hosts) {
        const before = this.hosts.find((h) => h.id === host.id)
        if (!before) {
          hostListChanged = true
          continue
        }
        const changed =
          before.ssh_target !== host.ssh_target ||
          before.data_dir !== host.data_dir ||
          before.registry !== host.registry
        if (!changed) continue
        this.dropHostCache(host.id)
        if (host.builtin && registrySource(before) !== registrySource(host)) {
          this.dropRegistryCache(registrySource(before))
          this.dropRegistryCache(registrySource(host))
        }
        if (host.id === this.currentHostId) currentWentStale = true
      }
      this.hosts = hosts
      if (!hosts.some((h) => h.id === this.currentHostId)) {
        this.currentHostId =
          hosts.find((h) => h.builtin)?.id ?? hosts[0]?.id ?? LOCAL_HOST_ID
        currentWentStale = true
      }
      if (currentWentStale) void this.loadHostResources(this.currentHostId)
      if (hostListChanged) void this.refreshInstances()
    },

    async refreshInstances() {
      this.instances = await api.listInstances(null, true)
      const ids = new Set(this.instances.map((i) => i.id))
      for (const id of Object.keys(this.statusById)) {
        if (!ids.has(id)) delete this.statusById[id]
      }
    },
    async refreshVersions(hostId?: string) {
      await this.loadHostResources(hostId ?? this.currentHostId)
    },
    async refreshHomes(hostId?: string) {
      await this.loadHostResources(hostId ?? this.currentHostId)
    },
    async refreshInstallTasks() {
      const request = ++taskRead
      const before = { ...this.installingVersions }
      const tasks = await api.listTasks()
      if (request !== taskRead) return
      const latest: Record<string, TaskInfo> = {}
      for (const task of tasks) {
        if (task.kind !== 'install-version') continue
        const key = installKey(task.host_id, task.version)
        if (!latest[key] || latest[key].created_at < task.created_at)
          latest[key] = task
      }
      for (const [key, current] of Object.entries(this.installingVersions)) {
        const incoming = latest[key]
        if (incoming?.id === current.id) {
          if (
            (incoming.state === 'running' && current.state !== 'running') ||
            (incoming.state === current.state && current !== before[key])
          )
            latest[key] = current
        } else if (
          current !== before[key] &&
          (!incoming || current.created_at > incoming.created_at)
        ) {
          latest[key] = current
        }
      }
      this.installingVersions = latest
    },

    async checkRuntime(force = false) {
      this.runtime = await api.getRuntimeStatus(force)
    },

    async refreshRemoteVersions(force = false) {
      const hostId = this.currentHostId
      const source = this.currentRegistrySource
      void this.refreshGithubVersions(force)
      if (!force && this.registryVersions[source]) return
      if (this.registryReads[source]) return
      const request = ++hostRead
      const hasHost = !!this.hostById(hostId)
      const sourceStillMatches = () => {
        const host = this.hostById(hostId)
        return host ? registrySource(host) === source : !hasHost
      }
      this.registryReads[source] = request
      try {
        const list = await api.fetchAvailableVersions(hostId)
        if (this.registryReads[source] !== request || !sourceStillMatches())
          return
        this.registryVersions[source] = list
        delete this.remoteErrors[source]
      } catch (e) {
        if (this.registryReads[source] !== request || !sourceStillMatches())
          return
        delete this.registryVersions[source]
        this.remoteErrors[source] = String(e)
      } finally {
        if (this.registryReads[source] === request) {
          delete this.registryReads[source]
          if (!sourceStillMatches() && this.currentRegistrySource === source) {
            void this.refreshRemoteVersions()
          }
        }
      }
    },

    async refreshGithubVersions(force: boolean) {
      if (this.githubLoading || (!force && this.githubVersions)) return
      this.githubLoading = true
      try {
        this.githubVersions = await api.fetchGithubVersions()
      } catch {
        return
      } finally {
        this.githubLoading = false
      }
    },
  },
})
