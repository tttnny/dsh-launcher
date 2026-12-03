<script setup lang="ts">
import { nextTick, onMounted, onUnmounted, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { Message } from '@arco-design/web-vue'
import { useLauncherStore } from '@/stores/launcher'
import { api } from '@/api'
import {
  LOCAL_HOST_ID,
  type DshInstance,
  type InstanceStatus,
  type ThemeMode,
} from '@/api/types'
import {
  handleAppKeydown,
  resolveMenuRoute,
  type ShortcutRoute,
} from '@/shortcuts'
import AppRail from '@/components/AppRail.vue'
import DlIcon from '@/components/DlIcon.vue'
import { preferredProfile, useProfiles } from '@/composables/useProfiles'
import { useLauncherUpdate } from '@/composables/useLauncherUpdate'
import launcherIcon from '../src-tauri/icons/128x128@2x.png'

const route = useRoute()
const router = useRouter()
const store = useLauncherStore()
watch(
  () => route.name,
  (name) => {
    store.resourcePage =
      name === 'install' ? 'versions' : name === 'data' ? 'homes' : null
  },
  { immediate: true },
)
const { loadForHome, profilesError, refreshLoadedProfiles } = useProfiles()
const isTauri = api.isTauri
const contentEl = ref<HTMLElement | null>(null)
const {
  updateInfo,
  checkUpdate,
  startUpdate,
  downloadPercent,
  readyToRestart,
  restarting,
  updateLabel,
} = useLauncherUpdate()

watch(
  () => route.fullPath,
  async () => {
    await nextTick()
    contentEl.value?.scrollTo({ top: 0 })
  },
)

const themeMedia = window.matchMedia('(prefers-color-scheme: dark)')

function applyTheme(mode: ThemeMode) {
  const dark = mode === 'dark' || (mode === 'system' && themeMedia.matches)
  if (dark) document.body.setAttribute('arco-theme', 'dark')
  else document.body.removeAttribute('arco-theme')
  void applyNativeTheme(mode)
}

async function applyNativeTheme(mode: ThemeMode) {
  if (!appWindow) return
  try {
    const win = await appWindow
    await win.setTheme(mode === 'system' ? null : mode)
  } catch {}
}

function onSystemThemeChange() {
  if (store.settings.theme === 'system') applyTheme('system')
}

onMounted(async () => {
  await store.init()
  if (windowActionsDisposed) return
  if (store.initErrors.length) {
    Message.error(`启动时有数据读取失败：${store.initErrors.join('；')}`)
  }
  applyTheme(store.settings.theme || 'system')
  themeMedia.addEventListener('change', onSystemThemeChange)
  void checkUpdate(false)

  window.addEventListener('keydown', onAppKeydown)
  await setupWindowActions()
})

function goShortcut(name: ShortcutRoute) {
  const target: Record<ShortcutRoute, string> = {
    instances: '/',
    install: '/install',
    data: '/data',
    machines: '/machines',
    settings: '/settings',
  }
  void router.push(target[name]).catch(() => undefined)
}

async function refreshAll() {
  await Promise.allSettled([
    store.refreshInstances(),
    store.loadHostResources(store.currentHostId),
    store.checkRuntime(),
    refreshLoadedProfiles(),
  ])
}

function onAppKeydown(e: KeyboardEvent) {
  if (
    handleAppKeydown(e, {
      go: goShortcut,
      refresh: () => void refreshAll(),
      back: backShortcut,
    })
  ) {
    e.preventDefault()
  }
}

function backShortcut() {
  if (route.name === 'instances') return
  router.back()
}

let unlistenWindowActions: (() => void) | undefined
let windowActionsDisposed = false
let windowActionsPending = false
let drainingWindowActions = false

async function setupWindowActions() {
  if (!isTauri) return
  try {
    const unlisten = await api.subscribeWindowActions(requestWindowActions)
    if (windowActionsDisposed) {
      unlisten()
      return
    }
    unlistenWindowActions = unlisten
    requestWindowActions()
  } catch (error) {
    Message.error(`无法接收菜单操作和启动请求：${error}`)
  }
}

function requestWindowActions() {
  windowActionsPending = true
  if (!drainingWindowActions) void drainWindowActions()
}

async function drainWindowActions() {
  drainingWindowActions = true
  try {
    while (windowActionsPending && !windowActionsDisposed) {
      windowActionsPending = false
      const queued = await api.peekWindowAction()
      if (!queued || windowActionsDisposed) continue
      windowActionsPending = true
      const { action, id } = queued
      switch (action.kind) {
        case 'navigate': {
          const target = resolveMenuRoute(action.value)
          if (target) goShortcut(target)
          break
        }
        case 'open_help':
          void onMenuOpenHelp()
          break
        case 'check_update':
          void checkUpdate()
          break
        case 'deep_link':
          handleDeepLink(action.value)
          break
        case 'health': {
          const { instance_id, profile, findings } = action.value
          const name = store.instanceById(instance_id)?.name ?? instance_id
          const message = `实例「${name}」的 Profile「${profile}」依赖自检：${findings.map((finding) => finding.message).join('；')}`
          if (findings.some((finding) => finding.level === 'error')) {
            Message.error(message)
          } else {
            Message.warning(message)
          }
          break
        }
        case 'local_instance_port': {
          const { instance_id, message } = action.value
          const name = store.instanceById(instance_id)?.name ?? instance_id
          Message.warning(`实例「${name}」：${message}`)
          break
        }
      }
      await api.acknowledgeWindowAction(id)
    }
  } catch (error) {
    Message.error(`读取菜单操作和启动请求失败：${error}`)
  } finally {
    drainingWindowActions = false
  }
}

async function onMenuOpenHelp() {
  try {
    await api.openExternal('https://github.com/tttnny/dsh-launcher')
  } catch (e) {
    Message.error(String(e))
  }
}

function handleDeepLink(raw: string) {
  try {
    const u = new URL(raw)
    if (u.protocol !== 'dsh-launcher:') return
    if (u.host === 'launch') void launchFromDeepLink(u)
  } catch {}
}

function launchTarget(ref: string): DshInstance | undefined {
  const byId = store.instanceById(ref)
  if (byId) return byId
  return store.instancesOfHost(store.currentHostId).find((i) => i.name === ref)
}

async function launchFromDeepLink(u: URL) {
  const ref = u.searchParams.get('instance')
  if (!ref) return
  const inst = launchTarget(ref)
  if (!inst) {
    Message.error(`这台机器上没有名为「${ref}」的实例`)
    return
  }
  try {
    const previous = store.statusById[inst.id]
    if (previous?.state !== 'running' && previous?.state !== 'starting') {
      const requested = u.searchParams.get('profile')
      let profile = requested || undefined
      if (!profile) {
        const profiles = await loadForHome(inst.home_id, true)
        if (!profiles)
          throw new Error(profilesError[inst.home_id] ?? '读取 Profile 失败')
        const current = store.instanceById(inst.id)
        if (!current || current.home_id !== inst.home_id)
          throw new Error('实例的数据目录已更改，请重新打开启动链接')
        profile = preferredProfile(current, profiles, { bootstrapWeb: true })
        if (!profile)
          throw new Error(
            '请在启动链接中指定 Profile，或先为实例设置默认 Profile',
          )
      }
      await api.startInstance(inst.id, profile)
    }
    await openBrowserWhenReady(inst.id, previous)
  } catch (e) {
    Message.error(String(e))
  }
}

async function openBrowserWhenReady(id: string, previous?: InstanceStatus) {
  const deadline = Date.now() + 120_000
  while (Date.now() < deadline) {
    const status = store.statusById[id]
    if (status?.state === 'running' && (status.url || status.remote_url)) {
      await api.openInstanceWindow(id)
      return
    }
    if (status && status !== previous) {
      if (status.state === 'exited') {
        const code =
          status.exit_code == null ? '' : `（退出码 ${status.exit_code}）`
        throw new Error(`实例在可以打开之前已退出${code}`)
      }
      if (status.state === 'stopped')
        throw new Error('实例在可以打开之前已停止')
      if (status.state === 'unreachable')
        throw new Error('实例所在的主机无法连接')
    }
    await new Promise((resolve) => setTimeout(resolve, 500))
  }
  throw new Error('等待实例可以打开超时，请查看实例状态和日志')
}

onUnmounted(() => {
  themeMedia.removeEventListener('change', onSystemThemeChange)
  window.removeEventListener('keydown', onAppKeydown)
  windowActionsDisposed = true
  unlistenWindowActions?.()
  store.dispose()
})

watch(
  () => store.settings.theme,
  (v) => {
    if (v) applyTheme(v)
  },
)

const appWindow = (() => {
  return (window as unknown as { __TAURI_INTERNALS__?: unknown })
    .__TAURI_INTERNALS__
    ? loadWindowApi()
    : null
})()

async function loadWindowApi() {
  const { getCurrentWindow } = await import('@tauri-apps/api/window')
  return getCurrentWindow()
}

let dragArmed: { x: number; y: number; started: boolean } | null = null

function onTitlebarMouseDown(e: MouseEvent) {
  if (!isTauri || e.button !== 0) return
  const el = e.target as HTMLElement | null
  if (el?.closest('button, a, input, [data-no-drag]')) return
  dragArmed = { x: e.screenX, y: e.screenY, started: false }
  window.addEventListener('mousemove', onDragThresholdMove)
  window.addEventListener('mouseup', onDragFinish, { once: true })
}

function onDragThresholdMove(e: MouseEvent) {
  if (!dragArmed || dragArmed.started) return
  const dx = e.screenX - dragArmed.x
  const dy = e.screenY - dragArmed.y
  if (dx * dx + dy * dy > 25) {
    dragArmed.started = true
    void Promise.resolve(appWindow).then((w) => w?.startDragging())
  }
}

function onDragFinish() {
  dragArmed = null
  window.removeEventListener('mousemove', onDragThresholdMove)
}

async function onTitlebarDoubleClick(e: MouseEvent) {
  if (!isTauri || e.button !== 0) return
  const el = e.target as HTMLElement | null
  if (el?.closest('button, a, input, [data-no-drag]')) return
  try {
    const w = await appWindow
    if (!w) return
    if (await w.isMaximized()) await w.unmaximize()
    else await w.maximize()
  } catch {}
}
</script>

<template>
  <div v-if="!store.loaded" class="app-boot">
    <img class="app-boot-mark" :src="launcherIcon" alt="" />
    <span class="app-boot-title">DSH Launcher</span>
    <span class="app-boot-hint">正在读取启动器数据…</span>
  </div>

  <div v-else class="app-shell">
    <AppRail />
    <main class="app-main">
      <div
        class="app-titlebar"
        @mousedown="onTitlebarMouseDown"
        @dblclick="onTitlebarDoubleClick"
      >
        <div v-if="updateInfo?.latest" class="titlebar-action" data-no-drag>
          <button
            type="button"
            class="btn btn--sm titlebar-update"
            :class="{ 'is-ready': readyToRestart && !restarting }"
            :title="'v' + updateInfo.latest"
            :disabled="downloadPercent !== null || restarting"
            @click="startUpdate"
          >
            <span v-if="restarting" class="spinner" />
            <DlIcon
              v-else-if="downloadPercent === null"
              :name="
                readyToRestart
                  ? 'restart'
                  : updateInfo.has_installer
                    ? 'download'
                    : 'external'
              "
              :size="14"
            />
            {{ restarting ? '正在重启…' : updateLabel }}
          </button>
          <progress
            v-if="downloadPercent !== null"
            class="titlebar-progress"
            :value="downloadPercent"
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

<style lang="scss" scoped>
.app-boot {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 6px;
  width: 100%;
  height: 100%;
  background: var(--dl-bg);
  color: var(--dl-ink);
}

.app-boot-mark {
  width: 48px;
  height: 48px;
  margin-bottom: 8px;
  border-radius: 12px;
}

.app-boot-title {
  font-family: var(--dl-font-display);
  font-size: 20px;
  font-weight: 600;
}

.app-boot-hint {
  color: var(--dl-ink-3);
  font-size: var(--dl-text-sm);
}

.app-shell {
  display: flex;
  width: 100%;
  height: 100%;
  overflow: hidden;
  background: var(--dl-bg);
}

.app-main {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-width: 0;
  height: 100%;
}

.app-titlebar {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  height: 52px;
  flex-shrink: 0;
  padding-inline: 24px;
  user-select: none;
}

.titlebar-action {
  position: relative;
}

.titlebar-update {
  width: 108px;
  height: 30px;
  border-color: var(--dl-accent-line);
  border-radius: 8px;
  color: var(--dl-accent-ink);
  background: var(--dl-accent-soft);
  font-variant-numeric: tabular-nums;

  &:hover:not(:disabled),
  &.is-ready {
    border-color: var(--dl-accent);
    background: var(--dl-accent);
    color: #fff;
  }

  &.is-ready:hover {
    filter: brightness(0.94);
  }

  &:disabled {
    border-color: var(--dl-line);
    background: var(--dl-surface-2);
    color: var(--dl-ink-2);
    opacity: 1;
  }
}

.titlebar-progress {
  position: absolute;
  inset: auto 8px 3px;
  width: calc(100% - 16px);
  height: 2px;
  accent-color: var(--dl-accent);
  pointer-events: none;
}

.app-scroll {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
}
</style>
