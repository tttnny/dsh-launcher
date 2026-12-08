<script setup lang="ts">
import {
  computed as c,
  nextTick,
  onMounted,
  onUnmounted,
  ref,
  watch,
} from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { Message } from '@arco-design/web-vue'
import { useLauncherStore } from '@/stores/launcher'
import { api } from '@/api'
import type { InstanceStatus, ThemeMode } from '@/api/types'
import {
  handleAppKeydown,
  resolveMenuRoute,
  type ShortcutRoute,
} from '@/shortcuts'
import { I } from '@/components/ui'
import { preferredProfile, useLauncherUpdate, useProfiles } from '@/composables'
import icon from '../src-tauri/icons/128x128@2x.png'

const [route, router, store] = [useRoute(), useRouter(), useLauncherStore()]
const { loadForHome, profilesError, refreshLoadedProfiles } = useProfiles()
const u = useLauncherUpdate()
const contentEl = ref<HTMLElement | null>(null)
const media = window.matchMedia('(prefers-color-scheme: dark)')
const appWin =
  '__TAURI_INTERNALS__' in window
    ? import('@tauri-apps/api/window').then((m) => m.getCurrentWindow())
    : null
const PATHS: Record<ShortcutRoute, string> = {
  instances: '/',
  install: '/install',
  data: '/data',
  machines: '/machines',
  settings: '/settings',
}
const NAV = [
  ['instances', '实例', 'instances'],
  ['install', '安装', 'download'],
  ['data', '数据', 'database'],
  ['machines', '机器', 'host'],
] as const
const live = c(
  () =>
    store.enabledInstances.filter(
      (i) => store.statusOf(i.id).state === 'running',
    ).length,
)
const navAct = c(() => {
  const n = String(route.name ?? '')
  return n === 'machine-detail'
    ? 'machines'
    : n === 'instance-detail' || !n
      ? 'instances'
      : n
})
const goPath = (p: string) =>
  route.path !== p && void router.push(p).catch(() => {})
const goRoute = (n: ShortcutRoute) => void router.push(PATHS[n]).catch(() => {})
watch(
  () => route.name,
  (n) =>
    (store.resourcePage =
      n === 'install' ? 'versions' : n === 'data' ? 'homes' : null),
  { immediate: true },
)
watch(
  () => route.fullPath,
  async () => (await nextTick(), contentEl.value?.scrollTo({ top: 0 })),
)
function applyTheme(mode: ThemeMode) {
  const dark = mode === 'dark' || (mode === 'system' && media.matches)
  dark
    ? document.body.setAttribute('arco-theme', 'dark')
    : document.body.removeAttribute('arco-theme')
  void appWin
    ?.then((w) => w.setTheme(mode === 'system' ? null : mode))
    .catch(() => {})
}
const onMedia = () => store.settings.theme === 'system' && applyTheme('system')
watch(
  () => store.settings.theme,
  (v) => v && applyTheme(v),
)
const onKey = (e: KeyboardEvent) =>
  handleAppKeydown(e, {
    go: goRoute,
    refresh: () =>
      void Promise.allSettled([
        store.refreshInstances(),
        store.loadHostResources(store.currentHostId),
        store.checkRuntime(),
        refreshLoadedProfiles(),
      ]),
    back: () => route.name !== 'instances' && router.back(),
  }) && e.preventDefault()
let unlisten: (() => void) | undefined
let [disposed, pending, draining] = [false, false, false]
const instName = (id: string) => store.instanceById(id)?.name ?? id
async function drain() {
  draining = true
  try {
    while (pending && !disposed) {
      pending = false
      const q = await api.peekWindowAction()
      if (!q || disposed) continue
      pending = true
      const a = q.action
      if (a.kind === 'navigate') {
        const t = resolveMenuRoute(a.value)
        if (t) goRoute(t)
      } else if (a.kind === 'open_help')
        void api
          .openExternal('https://github.com/tttnny/dsh-launcher')
          .catch((e) => Message.error(String(e)))
      else if (a.kind === 'check_update') void u.check()
      else if (a.kind === 'deep_link') {
        try {
          const url = new URL(a.value)
          if (url.protocol === 'dsh-launcher:' && url.host === 'launch')
            void launchDeepLink(url)
        } catch {}
      } else if (a.kind === 'health') {
        const { instance_id, profile, findings } = a.value
        const msg = `实例「${instName(instance_id)}」的 Profile「${profile}」依赖自检：${findings.map((f) => f.message).join('；')}`
        findings.some((f) => f.level === 'error')
          ? Message.error(msg)
          : Message.warning(msg)
      } else if (a.kind === 'local_instance_port')
        Message.warning(
          `实例「${instName(a.value.instance_id)}」：${a.value.message}`,
        )
      await api.acknowledgeWindowAction(q.id)
    }
  } catch (e) {
    Message.error(`读取菜单操作和启动请求失败：${e}`)
  } finally {
    draining = false
  }
}
const requestActions = () => ((pending = true), !draining && void drain())
async function launchDeepLink(url: URL) {
  const refName = url.searchParams.get('instance')
  if (!refName) return
  const inst =
    store.instanceById(refName) ??
    store.instancesOfHost(store.currentHostId).find((i) => i.name === refName)
  if (!inst) return Message.error(`这台机器上没有名为「${refName}」的实例`)
  try {
    const prev = store.statusById[inst.id]
    if (prev?.state !== 'running' && prev?.state !== 'starting') {
      let prof = url.searchParams.get('profile') || undefined
      if (!prof) {
        const list = await loadForHome(inst.home_id, true)
        if (!list)
          throw new Error(profilesError[inst.home_id] ?? '读取 Profile 失败')
        const cur = store.instanceById(inst.id)
        if (!cur || cur.home_id !== inst.home_id)
          throw new Error('实例的数据目录已更改，请重新打开启动链接')
        prof = preferredProfile(cur, list, { bootstrapWeb: true })
        if (!prof)
          throw new Error(
            '请在启动链接中指定 Profile，或先为实例设置默认 Profile',
          )
      }
      await api.startInstance(inst.id, prof)
    }
    await waitReady(inst.id, prev)
  } catch (e) {
    Message.error(String(e))
  }
}
async function waitReady(id: string, prev?: InstanceStatus) {
  const end = Date.now() + 120_000
  const check = (s?: InstanceStatus): 'open' | Error | null => {
    if (s?.state === 'running' && (s.url || s.remote_url)) return 'open'
    if (s && s !== prev) {
      if (s.state === 'exited')
        return new Error(
          `实例在可以打开之前已退出${s.exit_code == null ? '' : `（退出码 ${s.exit_code}）`}`,
        )
      if (s.state === 'stopped') return new Error('实例在可以打开之前已停止')
      if (s.state === 'unreachable') return new Error('实例所在的主机无法连接')
    }
    return null
  }
  const immediate = check(store.statusById[id])
  if (immediate === 'open') return api.openInstanceWindow(id)
  if (immediate) throw immediate
  await new Promise<void>((resolve, reject) => {
    let stop: (() => void) | undefined
    const timer = setInterval(() => {
      if (Date.now() >= end) {
        done()
        reject(new Error('等待实例可以打开超时，请查看实例状态和日志'))
      }
    }, 500)
    const done = () => {
      clearInterval(timer)
      stop?.()
    }
    stop = watch(
      () => store.statusById[id],
      (s) => {
        const res = check(s)
        if (!res) return
        done()
        res === 'open' ? resolve() : reject(res)
      },
    )
  })
  return api.openInstanceWindow(id)
}
let drag: { x: number; y: number; go: boolean } | null = null
const canDrag = (e: MouseEvent) =>
  api.isTauri &&
  e.button === 0 &&
  !(e.target as HTMLElement | null)?.closest('button, a, input, [data-no-drag]')
const onMove = (e: MouseEvent) =>
  drag &&
  !drag.go &&
  (e.screenX - drag.x) ** 2 + (e.screenY - drag.y) ** 2 > 25 &&
  ((drag.go = true), void appWin?.then((w) => w.startDragging()))
function onDown(e: MouseEvent) {
  if (!canDrag(e)) return
  drag = { x: e.screenX, y: e.screenY, go: false }
  window.addEventListener('mousemove', onMove)
  window.addEventListener(
    'mouseup',
    () => ((drag = null), window.removeEventListener('mousemove', onMove)),
    { once: true },
  )
}
async function onDbl(e: MouseEvent) {
  if (!canDrag(e) || !appWin) return
  try {
    const w = await appWin
    ;(await w.isMaximized()) ? await w.unmaximize() : await w.maximize()
  } catch {}
}
onMounted(async () => {
  await store.init()
  if (disposed) return
  if (store.initErrors.length)
    Message.error(`启动时有数据读取失败：${store.initErrors.join('；')}`)
  applyTheme(store.settings.theme || 'system')
  media.addEventListener('change', onMedia)
  void u.check(false)
  window.addEventListener('keydown', onKey)
  if (!api.isTauri) return
  await api.subscribeWindowActions(requestActions).then(
    (un) => (disposed ? un() : ((unlisten = un), requestActions())),
    (e) => Message.error(`无法接收菜单操作和启动请求：${e}`),
  )
})
onUnmounted(() => {
  media.removeEventListener('change', onMedia)
  window.removeEventListener('keydown', onKey)
  disposed = true
  unlisten?.()
  store.dispose()
})
</script>

<template>
  <div v-if="!store.loaded" class="app-boot">
    <img class="app-boot-mark" :src="icon" alt="" />
    <span class="app-boot-title">DSH Launcher</span>
    <span class="muted sm">正在读取启动器数据…</span>
  </div>
  <div v-else class="app-shell">
    <aside class="rail">
      <div class="rail-drag" data-tauri-drag-region />
      <div class="rail-brand">
        <img class="rail-mark" :src="icon" alt="" /><span class="rail-name"
          >DSH Launcher</span
        >
      </div>
      <nav class="rail-nav" aria-label="主导航">
        <button
          v-for="[k, l, ic] in NAV"
          :key="k"
          class="rail-item"
          :class="navAct === k && 'is-active'"
          @click="goPath(PATHS[k])"
        >
          <I :name="ic" :size="16" /><span class="rail-label">{{ l }}</span>
          <span v-if="k === 'instances' && live" class="rail-count">{{
            live
          }}</span>
        </button>
      </nav>
      <div class="spacer" />
      <button
        class="rail-item rail-settings"
        :class="navAct === 'settings' && 'is-active'"
        @click="goPath('/settings')"
      >
        <I name="settings" :size="16" /><span class="rail-label">设置</span>
      </button>
    </aside>
    <main class="app-main">
      <div class="app-titlebar" @mousedown="onDown" @dblclick="onDbl">
        <div v-if="u.info?.latest" class="titlebar-action" data-no-drag>
          <button
            type="button"
            class="btn bs titlebar-update"
            :class="u.ready && !u.restarting && 'is-ready'"
            :title="'v' + u.info.latest"
            :disabled="u.pct !== null || u.restarting"
            @click="u.start"
          >
            <span v-if="u.restarting" class="spinner" />
            <I
              v-else-if="u.pct === null"
              :name="
                u.ready
                  ? 'restart'
                  : u.info.has_installer
                    ? 'download'
                    : 'external'
              "
              :size="14"
            />
            {{ u.restarting ? '正在重启…' : u.label }}
          </button>
          <progress
            v-if="u.pct !== null"
            class="titlebar-progress"
            :value="u.pct"
            max="100"
            aria-label="启动器更新下载进度"
          />
        </div>
      </div>
      <div ref="contentEl" class="app-scroll">
        <router-view :key="String(route.name)" />
      </div>
    </main>
  </div>
</template>
