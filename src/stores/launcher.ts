import { computed as c, reactive, toRefs } from 'vue'
import { defineStore } from 'pinia'
import { api } from '@/api'
import { LOCAL_HOST_ID as LOCAL } from '@/api/types'
import type * as T from '@/api/types'

type D<V> = Record<string, V>
const BADGES: D<[string, string]> = {
  reachable: ['ok', '可达'],
  unreachable: ['unreachable', '主机不可达'],
  connecting: ['starting', '连接中'],
}
export const installKey = (h: string | undefined, v: string) =>
  `${h ?? LOCAL}:${v}`
export const hostBadge = (h: T.HostWithStatus): [string, string] =>
  h.auto_connect === false
    ? ['idle', '已停用']
    : h.builtin
      ? ['ok', '正常']
      : [...(BADGES[h.status?.state ?? ''] ?? ['idle', '未测试'])]
let disposers: (() => void)[] = []
let initRun: Promise<void> | null = null
let [taskRead, hostRead, hostStatusRead] = [0, 0, 0]
const unavail = (h?: T.HostWithStatus) =>
  h?.auto_connect === false
    ? '机器已停用'
    : h?.status?.state === 'unreachable'
      ? h.status.message?.trim() || '主机不可达'
      : h?.status?.state === 'connecting'
        ? '正在测试机器连接'
        : ''
const regSrc = (h?: T.HostWithStatus) =>
  h && !h.builtin && h.registry?.trim()
    ? `remote:${h.id}`
    : `local:${h?.registry?.trim() ?? ''}`
const DEF = JSON.parse(
  '{"s":{"minimize_to_tray":true,"autostart":false,"last_instance_id":null,"theme":"system","log_level":"info","terminal":"system","proxy_enabled":false,"proxy_url":"http://127.0.0.1","proxy_port":7890,"no_proxy":"127.0.0.1,localhost,::1","proxy_apply_dsh":false,"proxy_status":{"state":"disabled"}},"st":{"state":"stopped","url":null,"profile":null,"exit_code":null}}',
) as { s: T.LauncherSettings; st: Omit<T.InstanceStatus, 'id'> }
const del = (k: string, ...ms: D<unknown>[]) => ms.forEach((m) => delete m[k])

const CATALOG_CACHE_KEY = 'dsh-launcher.catalog.v1'
type CatalogCache = {
  reg?: D<T.RemoteVersion[]>
  gh?: T.RemoteVersion[] | null
}
function readCatalogCache(): CatalogCache {
  try {
    const raw =
      typeof localStorage !== 'undefined'
        ? localStorage.getItem(CATALOG_CACHE_KEY)
        : null
    if (!raw) return {}
    const parsed = JSON.parse(raw)
    return parsed && typeof parsed === 'object' ? (parsed as CatalogCache) : {}
  } catch {
    return {}
  }
}
function writeCatalogCache(
  reg: D<T.RemoteVersion[]>,
  gh: T.RemoteVersion[] | null,
) {
  try {
    if (typeof localStorage !== 'undefined')
      localStorage.setItem(CATALOG_CACHE_KEY, JSON.stringify({ reg, gh }))
  } catch {}
}
export const useLauncherStore = defineStore('launcher', () => {
  const cached = readCatalogCache()
  const staleReg = new Set(Object.keys(cached.reg ?? {}))
  let githubStale = !!cached.gh
  const s = reactive({
    hosts: [] as T.HostWithStatus[],
    currentHostId: LOCAL,
    resourcePage: null as 'versions' | 'homes' | null,
    allHosts: true,
    homesByHost: {} as D<T.DshHome[]>,
    homeErrors: {} as D<string>,
    versionsByHost: {} as D<T.DshVersion[]>,
    versionErrors: {} as D<string>,
    homeReadsByHost: {} as D<number>,
    versionReadsByHost: {} as D<number>,
    instances: [] as T.DshInstanceView[],
    settings: { ...DEF.s },
    statusById: {} as D<T.InstanceStatus>,
    installingVersions: {} as D<T.TaskInfo>,
    registryVersions: { ...(cached.reg ?? {}) } as D<T.RemoteVersion[]>,
    remoteErrors: {} as D<string>,
    registryReads: {} as D<number>,
    githubVersions: (cached.gh ?? null) as T.RemoteVersion[] | null,
    githubLoading: false,
    runtime: null as T.RuntimeStatus | null,
    runtimeByHost: {} as D<T.RuntimeStatus>,
    loaded: false,
    initErrors: [] as string[],
  })
  const hostMap = c(() => new Map(s.hosts.map((h) => [h.id, h])))
  const instanceMap = c(() => new Map(s.instances.map((i) => [i.id, i])))
  const homeMap = c(() => {
    const m = new Map<string, T.DshHome>()
    for (const list of Object.values(s.homesByHost))
      for (const h of list) m.set(h.id, h)
    return m
  })
  const instancesByHostMap = c(() => {
    const m = new Map<string, T.DshInstanceView[]>()
    for (const i of s.instances) {
      const k = i.host_id ?? LOCAL
      const arr = m.get(k)
      arr ? arr.push(i) : m.set(k, [i])
    }
    return m
  })
  const instancesByHomeMap = c(() => {
    const m = new Map<string, T.DshInstanceView[]>()
    for (const i of s.instances) {
      const arr = m.get(i.home_id)
      arr ? arr.push(i) : m.set(i.home_id, [i])
    }
    return m
  })
  const instancesByVersionMap = c(() => {
    const m = new Map<string, T.DshInstanceView[]>()
    for (const i of s.instances) {
      const arr = m.get(i.version_id)
      arr ? arr.push(i) : m.set(i.version_id, [i])
    }
    return m
  })
  const hostById = (id?: string | null) =>
    id ? (hostMap.value.get(id) ?? null) : null
  const hostUnavailable = (id: string) => unavail(hostById(id) ?? undefined)
  const instanceById = (id: string) => instanceMap.value.get(id)
  const enabledHosts = c(() => s.hosts.filter((h) => h.auto_connect !== false))
  const currentRegistrySource = c(() =>
    regSrc(hostById(s.currentHostId) ?? undefined),
  )
  function ensureEnabledHost() {
    const en = enabledHosts.value
    if (en.some((h) => h.id === s.currentHostId)) return false
    s.currentHostId = en.find((h) => h.builtin)?.id ?? en[0]?.id ?? LOCAL
    return true
  }
  const dropReg = (src: string) => (
    staleReg.delete(src),
    del(src, s.registryReads, s.registryVersions, s.remoteErrors),
    writeCatalogCache(s.registryVersions, s.githubVersions)
  )
  const dropHost = (id: string) => (
    del(
      id,
      s.homeReadsByHost,
      s.versionReadsByHost,
      s.homesByHost,
      s.versionsByHost,
      s.homeErrors,
      s.versionErrors,
    ),
    dropReg(`remote:${id}`)
  )
  async function refreshInstances() {
    s.instances = await api.listInstances(null, true)
    const ids = new Set(s.instances.map((i) => i.id))
    for (const id in s.statusById) if (!ids.has(id)) delete s.statusById[id]
  }
  async function refreshInstallTasks() {
    const [req, before] = [++taskRead, { ...s.installingVersions }]
    const tasks = await api.listTasks()
    if (req !== taskRead) return
    const latest: D<T.TaskInfo> = {}
    for (const t of tasks) {
      if (t.kind !== 'install-version') continue
      const k = installKey(t.host_id, t.version)
      if (!latest[k] || latest[k].created_at < t.created_at) latest[k] = t
    }
    for (const [k, cur] of Object.entries(s.installingVersions)) {
      const inc = latest[k]
      const keep =
        inc?.id === cur.id
          ? (inc.state === 'running' && cur.state !== 'running') ||
            (inc.state === cur.state && cur !== before[k])
          : cur !== before[k] && (!inc || cur.created_at > inc.created_at)
      if (keep) latest[k] = cur
    }
    s.installingVersions = latest
  }
  async function loadHostResources(
    id: string,
    force = false,
    only?: 'homes' | 'versions',
  ) {
    const regOnly = !force && !!hostUnavailable(id)
    const [hr, vr] = [s.homeReadsByHost, s.versionReadsByHost]
    const readH =
      only !== 'versions' && (!regOnly || (!s.homesByHost[id] && !hr[id]))
    const readV = only !== 'homes' && !regOnly
    if (!readH && !readV) return
    const req = ++hostRead
    if (readH) hr[id] = req
    if (readV) vr[id] = req
    const [hs, vs] = await Promise.allSettled([
      readH ? api.listHomes(id, regOnly) : undefined,
      readV ? api.listVersions(id) : undefined,
    ])
    const done = <V>(
      r: PromiseSettledResult<V | undefined>,
      rd: D<number>,
      da: D<V>,
      er: D<string>,
    ) => {
      if (rd[id] !== req) return
      delete rd[id]
      r.status === 'fulfilled'
        ? r.value !== undefined && ((da[id] = r.value), delete er[id])
        : (delete da[id], (er[id] = String(r.reason)))
    }
    done(hs, hr, s.homesByHost, s.homeErrors)
    done(vs, vr, s.versionsByHost, s.versionErrors)
  }
  async function refreshRemoteVersions(force = false, hostId?: string) {
    const hid = hostId ?? s.currentHostId
    const src = regSrc(hostById(hid) ?? undefined)
    const [rd, rv, re] = [s.registryReads, s.registryVersions, s.remoteErrors]
    const ghNeed = force || !s.githubVersions || githubStale
    if (!s.githubLoading && ghNeed) {
      githubStale = false
      s.githubLoading = true
      void api
        .fetchGithubVersions()
        .then(
          (v) => (
            (s.githubVersions = v),
            writeCatalogCache(s.registryVersions, s.githubVersions)
          ),
          () => {},
        )
        .finally(() => (s.githubLoading = false))
    }
    const regStale = staleReg.has(src)
    if (
      (!force &&
        ((src.startsWith('remote:') && hostUnavailable(hid)) ||
          (rv[src] && !regStale))) ||
      rd[src]
    )
      return
    staleReg.delete(src)
    const [req, had] = [++hostRead, !!hostById(hid)]
    const ok = () => {
      const h = hostById(hid)
      return h ? regSrc(h) === src : !had
    }
    rd[src] = req
    try {
      const list = await api.fetchAvailableVersions(hid)
      if (rd[src] === req && ok())
        ((rv[src] = list),
          delete re[src],
          writeCatalogCache(s.registryVersions, s.githubVersions))
    } catch (e) {
      if (rd[src] === req && ok())
        (delete rv[src],
          (re[src] = String(e)),
          writeCatalogCache(s.registryVersions, s.githubVersions))
    } finally {
      if (rd[src] === req) {
        delete rd[src]
        if (!ok() && currentRegistrySource.value === src)
          void refreshRemoteVersions()
      }
    }
  }
  function setHosts(hosts: T.HostWithStatus[], verifiedId?: string) {
    hostStatusRead++
    let [stale, changed] = [false, hosts.length !== s.hosts.length]
    const kept = new Set(hosts.map((h) => h.id))
    const [reload, recovered] = [new Set<string>(), new Set<string>()]
    for (const prev of s.hosts) {
      if (kept.has(prev.id)) continue
      dropHost(prev.id)
      s.instances.forEach(
        (i) => (i.host_id ?? LOCAL) === prev.id && delete s.statusById[i.id],
      )
      changed = true
    }
    for (const h of hosts) {
      const prev = hostById(h.id)
      if (!prev) {
        changed = true
        continue
      }
      if (h.auto_connect === false) {
        if (prev.auto_connect !== false) dropHost(h.id)
        continue
      }
      const [st, pst] = [h.status?.state, prev.status?.state]
      if (st === 'unreachable' && pst !== 'unreachable') {
        del(h.id, s.homeReadsByHost, s.versionReadsByHost, s.versionsByHost)
        if (h.registry) dropReg(regSrc(h))
        reload.add(h.id)
      }
      if (
        st === 'reachable' &&
        (pst !== 'reachable' ||
          prev.auto_connect === false ||
          h.id === verifiedId)
      )
        recovered.add(h.id)
      if (
        prev.ssh_target === h.ssh_target &&
        prev.data_dir === h.data_dir &&
        prev.registry === h.registry
      )
        continue
      dropHost(h.id)
      if (h.builtin && regSrc(prev) !== regSrc(h))
        [regSrc(prev), regSrc(h)].forEach(dropReg)
      if (h.id === s.currentHostId) stale = true
    }
    s.hosts = hosts
    if (ensureEnabledHost() || stale) reload.add(s.currentHostId)
    for (const id of recovered) {
      reload.delete(id)
      dropHost(id)
      if (id === s.currentHostId && s.resourcePage) {
        void loadHostResources(id, false, s.resourcePage)
        if (s.resourcePage === 'versions') void refreshRemoteVersions()
      }
    }
    reload.forEach((id) => void loadHostResources(id))
    if (changed) void refreshInstances()
  }
  async function refreshHosts(verifiedId?: string) {
    const req = ++hostStatusRead
    const hosts = await api.listHosts()
    if (req === hostStatusRead) setHosts(hosts, verifiedId)
  }
  const dispose = () => (
    taskRead++,
    hostStatusRead++,
    disposers.forEach((u) => u()),
    (disposers = []),
    (initRun = null)
  )
  async function startup() {
    const pending: T.InstanceStatus[] = []
    let live = false
    const applySt = (st: T.InstanceStatus) => {
      const prev = s.statusById[st.id]?.state
      s.statusById[st.id] = st
      if (
        prev !== st.state &&
        (prev === 'unreachable' || st.state === 'unreachable')
      )
        void refreshHosts().catch(() => {})
      if (st.profile && (st.state === 'starting' || st.state === 'running')) {
        const i = instanceById(st.id)
        if (i) i.last_profile = st.profile
      }
    }
    disposers.push(
      await api.onInstanceStatus((x) => (live ? applySt(x) : pending.push(x))),
      await api.onHostStatus(() => live && void refreshHosts().catch(() => {})),
      await api.onTaskProgress(async (p) => {
        const iv = s.installingVersions
        const hit = Object.entries(iv).find(([, t]) => t.id === p.id)
        if (hit && hit[1].state === 'running') iv[hit[0]] = { ...hit[1], ...p }
        if (p.state === 'running') return
        await refreshInstallTasks().catch(() => {})
        if (p.instance_id) await refreshInstances().catch(() => {})
        const task =
          hit?.[1] ??
          Object.values(s.installingVersions).find((t) => t.id === p.id)
        const inst = p.instance_id ? instanceById(p.instance_id) : undefined
        const hid = task?.host_id ?? (inst && (inst.host_id ?? LOCAL))
        if (hid) await loadHostResources(hid)
      }),
      await api.onTaskLog(({ id, line }) => {
        const h = Object.entries(s.installingVersions).find(
          ([, t]) => t.id === id,
        )
        if (h)
          s.installingVersions[h[0]] = {
            ...h[1],
            logs: [...h[1].logs.slice(-49), line],
          }
      }),
    )
    const jobs: [string, Promise<any>, (v: any) => void][] = [
      [
        '主机列表',
        api.listHosts(),
        (v) => ((s.hosts = v), ensureEnabledHost()),
      ],
      ['实例列表', api.listInstances(null, true), (v) => (s.instances = v)],
      ['设置', api.getSettings(), (v) => (s.settings = v)],
      [
        '实例状态',
        api.listInstanceStatus(),
        (v: T.InstanceStatus[]) =>
          (s.statusById = Object.fromEntries(v.map((x) => [x.id, x]))),
      ],
      ['任务列表', refreshInstallTasks(), () => {}],
    ]
    const rtJob = api.getRuntimeStatus().then(
      (v) => ((s.runtime = v), (s.runtimeByHost[LOCAL] = v)),
      (e) => s.initErrors.push(`读取运行环境失败：${e}`),
    )
    const res = await Promise.allSettled(jobs.map((j) => j[1]))
    s.initErrors = res.flatMap((r, i) =>
      r.status === 'fulfilled'
        ? (jobs[i][2](r.value), [])
        : [`读取${jobs[i][0]}失败：${r.reason}`],
    )
    s.loaded = live = true
    pending.forEach(applySt)
    void rtJob
    await loadHostResources(s.currentHostId)
    enabledHosts.value.forEach(
      (h) => h.id !== s.currentHostId && void loadHostResources(h.id),
    )
  }
  return {
    ...toRefs(s),
    currentHost: c(() => hostById(s.currentHostId) ?? s.hosts[0] ?? null),
    enabledHosts,
    enabledInstances: c(() => {
      const off = new Set(
        s.hosts.filter((h) => h.auto_connect === false).map((h) => h.id),
      )
      return s.instances.filter((i) => !off.has(i.host_id ?? LOCAL))
    }),
    versions: c(() => s.versionsByHost[s.currentHostId] ?? []),
    homes: c(() => s.homesByHost[s.currentHostId] ?? []),
    resourceReadsByHost: c(() => ({
      ...s.homeReadsByHost,
      ...s.versionReadsByHost,
    })),
    homeError: c(() => s.homeErrors[s.currentHostId] ?? ''),
    versionError: c(
      () =>
        s.versionErrors[s.currentHostId] ??
        (s.versionsByHost[s.currentHostId]
          ? ''
          : hostUnavailable(s.currentHostId)),
    ),
    currentRegistrySource,
    remoteVersions: c(() => {
      const reg = s.registryVersions[currentRegistrySource.value]
      if (!reg) return []
      const seen = new Set(reg.map((v) => v.version))
      return [
        ...reg,
        ...(s.githubVersions ?? []).filter((r) => !seen.has(r.version)),
      ]
    }),
    remoteLoading: c(
      () => !!s.registryReads[currentRegistrySource.value] || s.githubLoading,
    ),
    remoteError: c(() => {
      const src = currentRegistrySource.value
      return (
        s.remoteErrors[src] ??
        (src.startsWith('remote:') && !s.registryVersions[src]
          ? hostUnavailable(s.currentHostId)
          : '')
      )
    }),
    hostById,
    hostUnavailable,
    instanceById,
    homeById: (id: string) => homeMap.value.get(id),
    instancesOfHost: (id: string) => instancesByHostMap.value.get(id) ?? [],
    instancesOfHome: (id: string) => instancesByHomeMap.value.get(id) ?? [],
    instancesOfVersion: (id: string) =>
      instancesByVersionMap.value.get(id) ?? [],
    statusOf: (id: string): T.InstanceStatus =>
      s.statusById[id] ?? { id, ...DEF.st },
    init: () =>
      (initRun ??= startup().catch((e) => (dispose(), Promise.reject(e)))),
    dispose,
    loadHostResources,
    async selectHost(id: string, only?: 'homes' | 'versions') {
      if (hostById(id)?.auto_connect === false) return
      s.currentHostId = id
      if (only !== 'homes') void refreshRemoteVersions()
      const miss = (rd: D<number>, da: D<unknown>) => !rd[id] && !da[id]
      if (
        (only !== 'homes' && miss(s.versionReadsByHost, s.versionsByHost)) ||
        (only !== 'versions' && miss(s.homeReadsByHost, s.homesByHost))
      )
        await loadHostResources(id, false, only)
    },
    setAllHosts: (v: boolean) => (s.allHosts = v),
    refreshHosts,
    setHosts,
    refreshInstances,
    refreshVersions: (id?: string) => loadHostResources(id ?? s.currentHostId),
    refreshHomes: (id?: string) =>
      loadHostResources(id ?? s.currentHostId, true),
    refreshInstallTasks,
    checkRuntime: async (force = false) => {
      const rt = await api.getRuntimeStatus(force)
      s.runtime = rt
      s.runtimeByHost[LOCAL] = rt
      return rt
    },
    refreshRemoteVersions,
  }
})
