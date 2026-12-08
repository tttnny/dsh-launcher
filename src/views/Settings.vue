<script setup lang="ts">
import {
  computed as c,
  onMounted,
  onUnmounted,
  reactive,
  ref,
  toRef,
  watch,
} from 'vue'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import type { FullDiskAccessStatus, ThemeMode } from '@/api/types'
import { useCopy, useLauncherUpdate } from '@/composables'
import { useLauncherStore } from '@/stores/launcher'
import { I, B, C, S, R, H, N } from '@/components/ui'
import icon from '../../src-tauri/icons/128x128@2x.png'

let cachedVer = ''
let cachedDir = ''
let cachedFda: FullDiskAccessStatus | null = null
const store = useLauncherStore()
const s = toRef(store, 'settings')
const { copy } = useCopy()
const u = useLauncherUpdate()
const reloadErr = ref('')
const setErr = c(
  () =>
    reloadErr.value ||
    (store.initErrors.find((e) => e.startsWith('读取设置失败')) ?? ''),
)
async function reloadSettings() {
  try {
    store.settings = await api.getSettings()
    store.initErrors = store.initErrors.filter(
      (e) => !e.startsWith('读取设置失败'),
    )
    reloadErr.value = ''
    Message.success('已重新读取设置')
  } catch (e) {
    reloadErr.value = `读取设置失败：${e}`
    Message.error(String(e))
  }
}
let timer: ReturnType<typeof setTimeout> | undefined
async function flushSave() {
  const { proxy_status: _, ...ed } = { ...s.value }
  const snap = JSON.stringify({ ...s.value })
  try {
    const saved = await api.updateSettings(ed)
    if (JSON.stringify({ ...s.value }) === snap) store.settings = saved
    Message.success('设置已保存')
  } catch (e) {
    Message.error(String(e))
    store.settings = await api.getSettings().catch(() => store.settings)
  }
}
const persist = () => (
  clearTimeout(timer),
  (timer = setTimeout(() => ((timer = undefined), void flushSave()), 420))
)
const saveNow = () => (
  clearTimeout(timer),
  (timer = undefined),
  void flushSave()
)
const setTheme = (v: string) =>
  s.value.theme !== v && ((s.value.theme = v as ThemeMode), saveNow())
const pairs = (x: string) =>
  x.split(' ').map((p) => p.split(':') as [string, string])
const opts = (x: string) => pairs(x).map(([value, label]) => ({ value, label }))
const THEMES = pairs('light:浅色 dark:深色 system:跟随系统')
const TERMS = opts('system:系统终端（Terminal） ghostty:Ghostty')
const LEVELS = opts('debug:调试 info:信息 warn:警告 error:错误')
const SWITCHES = [
  ['关闭主窗口时最小化到系统托盘', 'minimize_to_tray'],
  ['开机自动启动', 'autostart'],
] as const
function onPort(e: Event) {
  const el = e.target as HTMLInputElement
  const n = Number(el.value)
  if (!Number.isFinite(n) || n < 1)
    return (el.value = String(s.value.proxy_port))
  s.value.proxy_port = Math.min(65535, Math.round(n))
  el.value = String(s.value.proxy_port)
  persist()
}
const meta = reactive({
  ver: { v: cachedVer, err: '', loading: !cachedVer },
  dir: { v: cachedDir, err: '', loading: !cachedDir },
})
const mCls = (m: typeof meta.ver, ok: string) =>
  m.loading ? 'muted' : m.err ? 'error-text' : ok
const mTxt = (m: typeof meta.ver, pre = '') =>
  m.loading ? '读取中…' : m.err ? '读取失败' : pre + m.v
const preview = c(() =>
  u.info ? u.info.channel === 'dev' : meta.ver.v.split('+')[0]?.includes('-'),
)
const proxyOff = c(() => !s.value.proxy_enabled)
const fda = reactive({
  st: cachedFda as FullDiskAccessStatus | null,
  busy: !cachedFda,
  err: '',
  open: false,
  opened: false,
  auth: false,
  nat: '' as '' | 'drag' | 'reveal',
})
const granted = c(() => !!fda.st?.granted)
const appPath = c(() => fda.st?.app_path ?? '')
const fdaProb = c(() => fda.err || fda.st?.error || '')
const fdaTag = c(() =>
  !fda.st
    ? [fda.err ? '无法确认' : '检测中…', '']
    : fda.st.error
      ? ['无法确认', 'tw']
      : granted.value
        ? ['已授权', 'tr']
        : ['未授权', ''],
)
const fdaSub = c(() =>
  granted.value
    ? '启动器现在可以读取 macOS 保护的文件。'
    : fdaProb.value ||
      '读取 macOS 保护的文件（例如其他应用的数据库）时会被系统拦下。',
)
const fdaTip = c(() =>
  fda.opened
    ? '已打开系统设置。把拖动面板里的应用图标拖进列表，再打开开关，状态会自动更新。'
    : '请先在系统设置里打开「完全磁盘访问」，再把拖动面板里的应用图标拖进列表，状态会自动更新。',
)
let [fdaSeq, lastFda, fdaTok] = [0, 0, 0]
let poll: ReturnType<typeof setInterval> | undefined
let [pollBusy, dead] = [false, false]
let stopFocus: (() => void) | undefined
async function loadFda(force = false) {
  if (!force && Date.now() - lastFda < 800) return
  const seq = ++fdaSeq
  if (!fda.st) fda.busy = true
  await api
    .fullDiskAccessStatus()
    .then(
      (st) =>
        seq === fdaSeq &&
        (Object.assign(fda, { st, err: '' }),
        (cachedFda = st),
        (lastFda = Date.now())),
      (e) => seq === fdaSeq && (fda.err = String(e)),
    )
    .finally(() => seq === fdaSeq && (fda.busy = false))
}
const stopPoll = () => (clearInterval(poll), (poll = undefined))
function startPoll() {
  stopPoll()
  if (!api.isTauri || !fda.open || fda.st?.supported === false || granted.value)
    return
  poll = setInterval(async () => {
    if (dead || !fda.open || fda.st?.supported === false) return stopPoll()
    if (pollBusy) return
    pollBusy = true
    await loadFda().finally(() => (pollBusy = false))
    if (granted.value || !fda.open) stopPoll()
  }, 1500)
}
const closeDrag = () => void api.closeFullDiskAccessDragPanel().catch(() => {})
const runNat = (k: 'drag' | 'reveal', op: () => Promise<void>, msg: string) =>
  fda.nat !== k &&
  appPath.value &&
  ((fda.nat = k),
  void op()
    .then(
      () => !api.isTauri && Message.info(msg),
      (e) => Message.error(String(e)),
    )
    .finally(() => fda.nat === k && (fda.nat = '')))
const openDrag = () =>
  runNat('drag', api.showFullDiskAccessDragPanel, '浏览器预览不会打开拖动面板')
const revealApp = () =>
  runNat('reveal', api.revealAppBundle, '浏览器预览不会打开访达')
async function startFda() {
  if (fda.auth) return
  const tok = ++fdaTok
  Object.assign(fda, { auth: true, open: true, opened: false })
  try {
    await loadFda(true)
    if (tok !== fdaTok || fda.st?.supported === false) return
    if (!granted.value) {
      await api
        .showFullDiskAccessDragPanel()
        .catch((e) => appPath.value && Message.error(String(e)))
      if (tok !== fdaTok) return
    }
    await api.openFullDiskAccessSettings()
    if (tok !== fdaTok) return
    fda.opened = true
    if (!api.isTauri) Message.info('浏览器预览不会打开 macOS 的系统设置')
  } catch (e) {
    Message.error(String(e))
  } finally {
    if (tok === fdaTok) fda.auth = false
  }
}
watch(
  () => fda.open,
  (v) =>
    v
      ? startPoll()
      : (fdaTok++,
        Object.assign(fda, { auth: false, opened: false }),
        stopPoll(),
        closeDrag(),
        void loadFda(true)),
)
watch(granted, (g) =>
  g
    ? (stopPoll(), (fda.opened = false), fda.open && closeDrag())
    : fda.open && startPoll(),
)
const openOp = (op: () => Promise<string>, msg: string) =>
  void op().then(
    () => Message.success(msg),
    (e) => Message.error(String(e)),
  )
onMounted(async () => {
  const fill = (
    t: typeof meta.ver,
    p: Promise<string>,
    onVal: (v: string) => void,
  ) =>
    void p
      .then(
        (v) => ((t.v = v), onVal(v)),
        (e) => (t.err = String(e)),
      )
      .finally(() => (t.loading = false))
  if (!cachedVer)
    fill(meta.ver, api.getLauncherVersion(), (v) => (cachedVer = v))
  if (!cachedDir)
    fill(meta.dir, api.getLauncherDirectory(), (v) => (cachedDir = v))
  void loadFda(true)
  if (api.isTauri) {
    const un = await import('@tauri-apps/api/window')
      .then((m) =>
        m
          .getCurrentWindow()
          .onFocusChanged(({ payload }) => payload && !dead && void loadFda()),
      )
      .catch(() => undefined)
    dead ? un?.() : (stopFocus = un)
  } else {
    const f = () => void loadFda()
    const v = () => document.visibilityState === 'visible' && f()
    window.addEventListener('focus', f)
    document.addEventListener('visibilitychange', v)
    stopFocus = () => (
      window.removeEventListener('focus', f),
      document.removeEventListener('visibilitychange', v)
    )
  }
})
onUnmounted(() => {
  dead = true
  fdaTok++
  stopPoll()
  stopFocus?.()
  closeDrag()
  if (timer) (clearTimeout(timer), (timer = undefined), void flushSave())
})
</script>

<template>
  <div class="page">
    <H title="设置" />
    <div v-if="!store.loaded" class="surface pad inline muted">
      <span class="spinner" /> 正在读取设置…
    </div>
    <N
      v-else-if="setErr"
      k="danger"
      t="设置读取失败"
      b="重试"
      @act="reloadSettings"
    >
      <template #body
        ><div class="mono">{{ setErr }}</div></template
      >
    </N>
    <template v-else>
      <S t="外观">
        <R l="主题"
          ><C
            class="seg"
            item="seg-item"
            role="group"
            aria-label="主题"
            :items="THEMES"
            :cur="s.theme"
            @pick="setTheme"
        /></R>
      </S>
      <S t="窗口与启动">
        <R v-for="[l, k] in SWITCHES" :key="k" :l="l"
          ><a-switch v-model="s[k]" @change="saveNow"
        /></R>
        <R l="外部终端"
          ><a-select
            v-model="s.terminal"
            :options="TERMS"
            style="width: 200px"
            @change="saveNow"
        /></R>
      </S>
      <S v-if="fda.st?.supported !== false" t="权限">
        <R l="完全磁盘访问">
          <span class="tag" :class="fdaTag[1]" :title="fdaProb || undefined">{{
            fdaTag[0]
          }}</span>
          <B v="q" :off="fda.auth" @click="startFda">设置…</B>
        </R>
      </S>
      <S t="日志">
        <R l="日志等级"
          ><a-select
            v-model="s.log_level"
            :options="LEVELS"
            style="width: 160px"
            @change="saveNow"
        /></R>
      </S>
      <S t="网络代理">
        <R l="启用代理"
          ><a-switch v-model="s.proxy_enabled" @change="saveNow"
        /></R>
        <div class="proxy-body">
          <div
            v-if="s.proxy_enabled && s.proxy_status.state === 'invalid'"
            class="error-text"
            role="alert"
          >
            {{ s.proxy_status.message }}
          </div>
          <div class="proxy-grid">
            <label class="proxy-field spacer">
              <span class="field-label">代理地址</span>
              <input
                v-model="s.proxy_url"
                class="input mono"
                spellcheck="false"
                placeholder="http://127.0.0.1"
                :disabled="proxyOff"
                @change="persist"
              />
            </label>
            <label class="proxy-field" style="width: 132px; flex: none">
              <span class="field-label">端口</span>
              <input
                class="input mono"
                type="number"
                min="1"
                max="65535"
                inputmode="numeric"
                :value="s.proxy_port"
                :disabled="proxyOff"
                @change="onPort"
              />
            </label>
          </div>
          <label class="proxy-field">
            <span class="field-label">绕过列表</span>
            <input
              v-model="s.no_proxy"
              class="input mono"
              spellcheck="false"
              placeholder="127.0.0.1,localhost,::1"
              :disabled="proxyOff"
              @change="persist"
            />
          </label>
        </div>
        <R l="在 DSH 中生效" style="border-top: 1px solid var(--dl-line)">
          <a-switch
            v-model="s.proxy_apply_dsh"
            :disabled="proxyOff"
            @change="saveNow"
          />
        </R>
      </S>
      <S t="启动器更新">
        <R l="当前版本"
          ><span :class="mCls(meta.ver, 'mono')">{{
            mTxt(meta.ver, 'v')
          }}</span></R
        >
        <R l="更新渠道"
          ><span class="tag" :class="preview && 'tw'">{{
            preview ? '预览版' : '正式版'
          }}</span></R
        >
        <R l="检查更新">
          <B v="q" :off="u.checking" @click="u.check()"
            ><span v-if="u.checking" class="spinner" />{{
              u.checking ? '检查中…' : '检查更新'
            }}</B
          >
        </R>
        <div
          v-if="u.info"
          class="update-result"
          :class="u.info.up_to_date && 'is-ok'"
        >
          <template v-if="u.info.up_to_date">当前已是最新版本</template>
          <template v-else>
            <span
              >发现新版本
              <span class="mono">v{{ u.info.latest ?? '' }}</span></span
            >
            <B
              v-if="u.info.has_installer || u.info.url"
              v="p"
              s
              :ic="u.pct === null && !u.ready ? 'download' : undefined"
              :sz="14"
              :off="u.pct !== null || u.restarting"
              @click="u.start"
              >{{ u.label }}</B
            >
          </template>
        </div>
      </S>
      <S t="数据">
        <R l="启动器数据目录">
          <div class="inline">
            <span
              :class="mCls(meta.dir, 'mono ellipsis sm')"
              style="max-width: 320px"
              :title="meta.dir.v || undefined"
              >{{ mTxt(meta.dir) }}</span
            >
            <button
              class="icon-btn"
              title="复制路径"
              :disabled="!meta.dir.v"
              @click="meta.dir.v && copy(meta.dir.v, '已复制数据目录路径')"
            >
              <I name="copy" :size="15" />
            </button>
            <B
              v="q"
              s
              ic="folder"
              :sz="14"
              @click="openOp(api.openLauncherDirectory, '已打开数据目录')"
              >打开目录</B
            >
          </div>
        </R>
        <R l="运行日志"
          ><B
            v="q"
            s
            ic="log"
            :sz="14"
            @click="openOp(api.openLauncherLog, '已打开运行日志')"
            >查看运行日志</B
          ></R
        >
      </S>
    </template>
    <a-modal v-model:visible="fda.open" width="480px" title="完全磁盘访问权限">
      <div class="fda-status" :class="granted && 'is-granted'">
        <span class="fda-dot" style="margin-top: 6px" />
        <div class="row-main">
          <span class="field-label">{{
            fda.busy && !fda.st && !fda.err
              ? '正在检查…'
              : granted
                ? '已授权'
                : fdaProb
                  ? '无法确认'
                  : '未授权'
          }}</span
          ><span class="sm muted">{{ fdaSub }}</span>
        </div>
        <B v="q" s @click="loadFda(true)">重新检查</B>
      </div>
      <template v-if="!granted">
        <p style="margin: 16px 0 12px">{{ fdaTip }}</p>
        <button
          class="fda-app"
          :disabled="!appPath || fda.nat === 'drag'"
          :title="appPath || '当前构建没有可拖动的 .app 包'"
          @click="openDrag"
        >
          <img :src="icon" width="52" height="52" alt="" />
          <span class="row-main">
            <span class="version-name">DSH Launcher</span>
            <span class="sm muted">{{
              appPath ? '打开拖动面板' : '当前构建没有可拖动的应用包'
            }}</span>
          </span>
        </button>
        <N
          v-if="!appPath"
          k="warn"
          class="mt-12"
          m="开发构建没有 .app 包，无法拖动授权。请使用安装后的启动器操作。"
        />
        <p v-else class="sm muted mt-12" style="margin-bottom: 0">
          拖不过去时，点「在访达中显示」，从访达把应用拖进列表。
        </p>
      </template>
      <template #footer>
        <div class="inline" style="width: 100%">
          <B v="q" :off="!appPath || fda.nat === 'reveal'" @click="revealApp"
            >在访达中显示</B
          >
          <span class="spacer" />
          <B v="q" @click="fda.open = false">关闭</B>
        </div>
      </template>
    </a-modal>
  </div>
</template>
