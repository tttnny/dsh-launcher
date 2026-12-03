import { defineStore } from 'pinia'
import { api } from '@/api'
import { LOCAL_HOST_ID } from '@/api/types'
import type {
  DshHome,
  DshInstanceView,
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
let hostStatusRead = 0

function unavailableReason(host?: HostWithStatus): string {
  if (host?.auto_connect === false) return '机器已停用'
  if (host?.status?.state === 'unreachable')
    return host.status.message?.trim() || '主机不可达'
  if (host?.status?.state === 'connecting') return '正在测试机器连接'
  return ''
}

function registrySource(host?: HostWithStatus): string {
  const registry = host?.registry?.trim() ?? ''
  return host && !host.builtin && registry
    ? `remote:${host.id}`
    : `local:${registry}`
}

interface LauncherState {
  hosts: HostWithStatus[]
  currentHostId: string
  resourcePage: 'versions' | 'homes' | null
  allHosts: boolean
  homesByHost: Record<string, DshHome[]>
  homeErrors: Record<string, string>
  versionsByHost: Record<string, DshVersion[]>
  versionErrors: Record<string, string>
  homeReadsByHost: Record<string, number>
  versionReadsByHost: Record<string, number>
  instances: DshInstanceView[]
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
    resourcePage: null,
    allHosts: true,
    homesByHost: {},
    homeErrors: {},
    versionsByHost: {},
    versionErrors: {},
    homeReadsByHost: {},
    versionReadsByHost: {},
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
    enabledHosts: (s) => s.hosts.filter((host) => host.auto_connect !== false),
    enabledInstances(): DshInstanceView[] {
      const disabled = new Set(
        this.hosts
          .filter((host) => host.auto_connect === false)
          .map((host) => host.id),
      )
      return this.instances.filter(
        (i) => !disabled.has(i.host_id ?? LOCAL_HOST_ID),
      )
    },
    hostById: (s) => (id?: string | null) =>
      s.hosts.find((h) => h.id === id) ?? null,
    hostUnavailable: (s) => (id: string) =>
      unavailableReason(s.hosts.find((h) => h.id === id)),
    instanceById: (s) => (id: string) => s.instances.find((i) => i.id === id),
    versions: (s) => s.versionsByHost[s.currentHostId] ?? [],
    homes: (s) => s.homesByHost[s.currentHostId] ?? [],
    resourceReadsByHost: (s) => ({
      ...s.homeReadsByHost,
      ...s.versionReadsByHost,
    }),
    homeError: (s) => s.homeErrors[s.currentHostId] ?? '',
    versionError(): string {
      return (
        this.versionErrors[this.currentHostId] ??
        (this.versionsByHost[this.currentHostId]
          ? ''
          : this.hostUnavailable(this.currentHostId))
      )
    },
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
      const source = this.currentRegistrySource
      return (
        this.remoteErrors[source] ??
        (source.startsWith('remote:') && !this.registryVersions[source]
          ? this.hostUnavailable(this.currentHostId)
          : '')
      )
    },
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
      hostStatusRead += 1
      for (const un of disposers) un()
      disposers = []
      initRun = null
    },

    async startup() {
      const pending: InstanceStatus[] = []
      let live = false
      const applyStatus = (st: InstanceStatus) => {
        const before = this.statusById[st.id]?.state
        this.statusById[st.id] = st
        if (
          before !== st.state &&
          (before === 'unreachable' || st.state === 'unreachable')
        ) {
          void this.refreshHosts().catch(() => undefined)
        }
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
      const unHostStatus = await api.onHostStatus(() => {
        if (live) void this.refreshHosts().catch(() => undefined)
      })
      disposers.push(unHostStatus)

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
        if (!this.enabledHosts.some((h) => h.id === this.currentHostId)) {
          this.currentHostId =
            this.enabledHosts.find((h) => h.builtin)?.id ??
            this.enabledHosts[0]?.id ??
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
      for (const host of this.enabledHosts) {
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

    async loadHostResources(
      hostId: string,
      force = false,
      only?: 'homes' | 'versions',
    ) {
      const registeredOnly = !force && !!this.hostUnavailable(hostId)
      const readHomes =
        only !== 'versions' &&
        (!registeredOnly ||
          (!this.homesByHost[hostId] && !this.homeReadsByHost[hostId]))
      const readVersions = only !== 'homes' && !registeredOnly
      if (!readHomes && !readVersions) return
      const request = ++hostRead
      if (readHomes) this.homeReadsByHost[hostId] = request
      if (readVersions) this.versionReadsByHost[hostId] = request
      const [homes, versions] = await Promise.allSettled([
        readHomes ? api.listHomes(hostId, registeredOnly) : undefined,
        readVersions ? api.listVersions(hostId) : undefined,
      ])
      if (this.homeReadsByHost[hostId] === request) {
        delete this.homeReadsByHost[hostId]
        if (homes.status === 'fulfilled' && homes.value !== undefined) {
          this.homesByHost[hostId] = homes.value
          delete this.homeErrors[hostId]
        } else if (homes.status === 'rejected') {
          delete this.homesByHost[hostId]
          this.homeErrors[hostId] = String(homes.reason)
        }
      }
      if (this.versionReadsByHost[hostId] !== request) return
      delete this.versionReadsByHost[hostId]
      if (versions.status === 'fulfilled') {
        if (versions.value === undefined) return
        this.versionsByHost[hostId] = versions.value
        delete this.versionErrors[hostId]
      } else {
        delete this.versionsByHost[hostId]
        this.versionErrors[hostId] = String(versions.reason)
      }
    },

    async selectHost(hostId: string, only?: 'homes' | 'versions') {
      if (this.hostById(hostId)?.auto_connect === false) return
      this.currentHostId = hostId
      if (only !== 'homes') void this.refreshRemoteVersions()
      if (
        (only !== 'homes' &&
          !this.versionReadsByHost[hostId] &&
          !this.versionsByHost[hostId]) ||
        (only !== 'versions' &&
          !this.homeReadsByHost[hostId] &&
          !this.homesByHost[hostId])
      ) {
        await this.loadHostResources(hostId, false, only)
      }
    },

    setAllHosts(value: boolean) {
      this.allHosts = value
    },

    dropHostCache(hostId: string) {
      delete this.homeReadsByHost[hostId]
      delete this.versionReadsByHost[hostId]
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

    async refreshHosts(verifiedHostId?: string) {
      const request = ++hostStatusRead
      const hosts = await api.listHosts()
      if (request === hostStatusRead) this.setHosts(hosts, verifiedHostId)
    },

    setHosts(hosts: HostWithStatus[], verifiedHostId?: string) {
      hostStatusRead += 1
      let currentWentStale = false
      let hostListChanged = hosts.length !== this.hosts.length
      const kept = new Set(hosts.map((h) => h.id))
      const reload = new Set<string>()
      const recovered = new Set<string>()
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
        if (host.auto_connect === false) {
          if (before.auto_connect !== false) this.dropHostCache(host.id)
          continue
        }
        if (
          host.status?.state === 'unreachable' &&
          before.status?.state !== 'unreachable'
        ) {
          delete this.homeReadsByHost[host.id]
          delete this.versionReadsByHost[host.id]
          delete this.versionsByHost[host.id]
          if (host.registry) this.dropRegistryCache(registrySource(host))
          reload.add(host.id)
        }
        if (
          host.status?.state === 'reachable' &&
          (before.status?.state !== 'reachable' ||
            before.auto_connect === false ||
            host.id === verifiedHostId)
        ) {
          recovered.add(host.id)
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
      if (!this.enabledHosts.some((h) => h.id === this.currentHostId)) {
        this.currentHostId =
          this.enabledHosts.find((h) => h.builtin)?.id ??
          this.enabledHosts[0]?.id ??
          LOCAL_HOST_ID
        currentWentStale = true
      }
      if (currentWentStale) reload.add(this.currentHostId)
      for (const hostId of recovered) {
        reload.delete(hostId)
        this.dropHostCache(hostId)
        if (hostId === this.currentHostId && this.resourcePage) {
          void this.loadHostResources(hostId, false, this.resourcePage)
          if (this.resourcePage === 'versions')
            void this.refreshRemoteVersions()
        }
      }
      for (const hostId of reload) void this.loadHostResources(hostId)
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
      await this.loadHostResources(hostId ?? this.currentHostId, true)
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

    async refreshRemoteVersions(force = false, requestedHostId?: string) {
      const hostId = requestedHostId ?? this.currentHostId
      const source = registrySource(this.hostById(hostId) ?? undefined)
      void this.refreshGithubVersions(force)
      if (
        !force &&
        source.startsWith('remote:') &&
        this.hostUnavailable(hostId)
      )
        return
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
