import { computed, reactive, type VNode } from 'vue'
import { Message, Modal } from '@arco-design/web-vue'
import { api } from '@/api'
import type { DshInstance, LauncherUpdateInfo } from '@/api/types'
import { useLauncherStore } from '@/stores/launcher'
import orderRaw from '../../shared/profile-preference-order.txt?raw'
export { useCopy } from './useCopy'

type M<V> = Record<string, V>
export const confirm = (
  title: string,
  content: string | (() => VNode),
  okText: string,
  onOk: () => unknown,
  danger = false,
) =>
  Modal.confirm({
    title,
    content,
    okText,
    cancelText: '取消',
    ...(danger && { okButtonProps: { status: 'danger' as const } }),
    onOk: () => void onOk(),
  })
export function useAction<T, A extends unknown[]>(
  op: (...args: A) => Promise<T>,
  opt: { key?: (...args: A) => string; success?: (r: T) => string } = {},
) {
  const busy = reactive<M<boolean>>({})
  const run = async (...args: A): Promise<T | undefined> => {
    const k = opt.key ? opt.key(...args) : '*'
    if (busy[k]) return undefined
    busy[k] = true
    try {
      const res = await op(...args)
      if (opt.success) Message.success(opt.success(res))
      return res
    } catch (e) {
      return (Message.error(String(e)), undefined)
    } finally {
      busy[k] = false
    }
  }
  return {
    busy,
    run,
    get on() {
      return !!busy['*']
    },
  }
}
export function useInstanceActions(
  opts: { openSuccess?: string; onDeleted?: () => void } = {},
) {
  const store = useLauncherStore()
  const ok = (s?: string) => (s ? () => s : undefined)
  const act = <T>(fn: (id: string) => Promise<T>, success?: (r: T) => string) =>
    useAction(fn, { key: (id) => id, success })
  const del = act(
    async (id) => (
      await api.deleteInstance(id, store.instanceById(id)?.host_id),
      await store.refreshInstances(),
      true
    ),
  )
  return {
    open: act(api.openInstanceWindow, ok(opts.openSuccess)),
    stop: act(api.stopInstance, ok('实例已停止')),
    restart: act(api.restartInstance, ok('实例已重启')),
    retry: act(
      async (id) => (
        await api.refreshInstanceStatus(id),
        await store.refreshHosts()
      ),
    ),
    terminal: act(api.openInstanceTerminal, (l) => `已打开终端：${l}`),
    log: act(api.openInstanceLog, (p) => `已在访达中定位日志：${p}`),
    dir: act(api.openInstanceDirectory, ok('已在访达中打开数据目录')),
    confirmDelete(i?: DshInstance) {
      if (!i) return
      const hm = store.homeById(i.home_id)?.name ?? '未知数据目录'
      confirm(
        `删除实例「${i.name}」？`,
        `启动器会删除实例记录。DSH 版本和数据目录「${hm}」都会保留。`,
        '删除',
        async () =>
          (await del.run(i.id)) &&
          (Message.success(`已删除实例「${i.name}」`), opts.onDeleted?.()),
        true,
      )
    },
  }
}
const reqs: M<Promise<string[] | undefined> | undefined> = {}
const gens: M<number> = {}
const nonWeb = new Set(['headless', 'sdk', 'sdk-minimal', 'acp'])
const order = orderRaw.trim().split(/\r?\n/)
export function preferredProfile(
  i: DshInstance,
  list: string[],
  { bootstrapWeb = false } = {},
) {
  const only = list.length === 1 ? list[0] : undefined
  const has = (n: string | null) => (n && list.includes(n) ? n : undefined)
  const map: M<string | undefined> = {
    default_profile: has(i.default_profile),
    last_profile: has(i.last_profile),
    web: has('web'),
    fallback:
      bootstrapWeb && (!list.length || (only && nonWeb.has(only)))
        ? 'web'
        : only,
  }
  return order.map((k) => map[k]).find((v) => v !== undefined)
}
const prof = {
  profilesByHome: reactive<M<string[] | undefined>>({}),
  loadingByHome: reactive<M<boolean>>({}),
  profilesError: reactive<M<string | undefined>>({}),
  invalidateHome(id: string) {
    for (const m of [
      prof.profilesByHome,
      prof.profilesError,
      reqs,
      prof.loadingByHome,
    ])
      delete m[id]
    gens[id] = (gens[id] ?? 0) + 1
  },
  async loadForHome(id: string, fresh = false) {
    if (!fresh && (prof.profilesByHome[id] || reqs[id]))
      return prof.profilesByHome[id] ?? reqs[id]
    if (fresh && reqs[id]) return reqs[id]
    if (fresh) {
      delete prof.profilesError[id]
      gens[id] = (gens[id] ?? 0) + 1
    }
    if (!prof.profilesByHome[id]) prof.loadingByHome[id] = true
    const g = gens[id] ?? 0
    const st = () => (gens[id] ?? 0) !== g
    const req = api
      .listProfiles(id)
      .then(
        (l) =>
          st()
            ? (reqs[id] ?? prof.profilesByHome[id])
            : (delete prof.profilesError[id], (prof.profilesByHome[id] = l)),
        (e) =>
          st()
            ? (reqs[id] ?? prof.profilesByHome[id])
            : (delete prof.profilesByHome[id],
              (prof.profilesError[id] = String(e)),
              undefined),
      )
      .finally(
        () =>
          reqs[id] === req &&
          (delete reqs[id], (prof.loadingByHome[id] = false)),
      )
    return (reqs[id] = req)
  },
  refreshLoadedProfiles: () =>
    Promise.all(
      [
        ...new Set(
          [prof.profilesByHome, prof.profilesError, reqs].flatMap(Object.keys),
        ),
      ].map((id) => (prof.invalidateHome(id), prof.loadForHome(id))),
    ),
}
export const useProfiles = () => prof
let pending: Promise<LauncherUpdateInfo> | undefined
const u = reactive({
  info: null as LauncherUpdateInfo | null,
  checking: false,
  pct: null as number | null,
  ready: false,
  restarting: false,
  label: computed((): string =>
    u.restarting
      ? '正在安装并重启…'
      : u.ready
        ? '重启'
        : u.pct !== null
          ? `下载中 ${u.pct}%`
          : u.info?.has_installer
            ? '更新'
            : '查看版本',
  ),
  async check(notify = true) {
    if (!pending) {
      u.checking = true
      pending = api
        .checkLauncherUpdate()
        .then((info) => {
          if (u.pct === null && !u.ready)
            Object.assign(u, { info, ready: info.ready_to_restart })
          return info
        })
        .finally(() => ((u.checking = false), (pending = undefined)))
    }
    await pending.then(
      (i) =>
        notify &&
        (i.up_to_date
          ? Message.success('当前已是最新版本')
          : Message.info(`发现新版本 v${i.latest}`)),
      (e) => notify && Message.error(String(e)),
    )
  },
  async start() {
    const info = u.info
    if (!info?.latest || u.pct !== null || u.restarting) return
    if (u.ready) {
      u.restarting = true
      await api
        .restartLauncherUpdate()
        .then(
          () => !api.isTauri && Object.assign(u, { ready: false, info: null }),
          (e) => {
            const o = e && typeof e === 'object' ? (e as M<unknown>) : null
            if (o?.action === 'download' || o?.action === 'manual')
              u.ready = false
            if (o?.action === 'manual')
              u.info = { ...info, has_installer: false }
            Message.error(String(o?.message ?? e))
          },
        )
        .finally(() => (u.restarting = false))
      return
    }
    try {
      if (!info.has_installer)
        return info.url ? await api.openExternal(info.url) : undefined
      u.pct = 0
      await api.downloadLauncherUpdate(
        info.latest,
        (p) => u.pct !== null && p > u.pct && (u.pct = p),
      )
      u.ready = true
      Message.success('更新已下载，点击「重启」安装新版本')
    } catch (e) {
      Message.error(String(e))
    } finally {
      u.pct = null
    }
  },
})
export const useLauncherUpdate = () => u
