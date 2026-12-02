<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import type { FullDiskAccessStatus, ThemeMode } from '@/api/types'
import { useLauncherUpdate } from '@/composables/useLauncherUpdate'
import { useLauncherStore } from '@/stores/launcher'
import { useCopy } from '@/composables/useCopy'
import PageHeader from '@/components/PageHeader.vue'
import DlIcon from '@/components/DlIcon.vue'
import FullDiskAccessDialog from '@/components/FullDiskAccessDialog.vue'

const store = useLauncherStore()
const { copy } = useCopy()

const reloadError = ref('')
const settingsError = computed(
  () =>
    reloadError.value ||
    (store.initErrors.find((e) => e.startsWith('读取设置失败')) ?? ''),
)

async function reloadSettings() {
  try {
    store.settings = await api.getSettings()
    store.initErrors = store.initErrors.filter(
      (e) => !e.startsWith('读取设置失败'),
    )
    reloadError.value = ''
    Message.success('已重新读取设置')
  } catch (e) {
    reloadError.value = `读取设置失败：${String(e)}`
    Message.error(String(e))
  }
}

let saveTimer: ReturnType<typeof setTimeout> | undefined

function persist() {
  if (saveTimer) clearTimeout(saveTimer)
  saveTimer = setTimeout(() => {
    saveTimer = undefined
    void flushSave()
  }, 420)
}

async function flushSave() {
  const snapshot = { ...store.settings }
  const { proxy_status: _proxyStatus, ...editable } = snapshot
  try {
    const saved = await api.updateSettings(editable)
    if (JSON.stringify({ ...store.settings }) === JSON.stringify(snapshot)) {
      store.settings = saved
    }
    Message.success('设置已保存')
  } catch (e) {
    Message.error(String(e))
    try {
      store.settings = await api.getSettings()
    } catch {}
  }
}

function setTheme(mode: ThemeMode) {
  if (store.settings.theme === mode) return
  store.settings.theme = mode
  persist()
}

const THEME_OPTIONS: { value: ThemeMode; label: string }[] = [
  { value: 'light', label: '浅色' },
  { value: 'dark', label: '深色' },
  { value: 'system', label: '跟随系统' },
]

const LOG_LEVELS = [
  { value: 'debug', label: '调试' },
  { value: 'info', label: '信息' },
  { value: 'warn', label: '警告' },
  { value: 'error', label: '错误' },
]

function onPortChange(e: Event) {
  const input = e.target as HTMLInputElement
  const parsed = Number(input.value)
  if (!Number.isFinite(parsed) || parsed < 1) {
    input.value = String(store.settings.proxy_port)
    return
  }
  store.settings.proxy_port = Math.min(65535, Math.round(parsed))
  input.value = String(store.settings.proxy_port)
  persist()
}

const launcherVersion = ref('')
const versionLoading = ref(true)
const versionError = ref('')
const {
  updateInfo,
  checking,
  checkUpdate,
  startUpdate,
  downloadPercent,
  readyToRestart,
  restarting,
  updateLabel,
} = useLauncherUpdate()
const previewChannel = computed(() =>
  updateInfo.value
    ? updateInfo.value.channel === 'dev'
    : launcherVersion.value.split('+')[0]?.includes('-'),
)
const channelLabel = computed(() =>
  previewChannel.value ? '预览版' : '正式版',
)

async function loadVersion() {
  versionLoading.value = true
  versionError.value = ''
  try {
    launcherVersion.value = await api.getLauncherVersion()
  } catch (e) {
    versionError.value = String(e)
  } finally {
    versionLoading.value = false
  }
}

const fdaStatus = ref<FullDiskAccessStatus | null>(null)
const fdaLoading = ref(true)
const fdaError = ref('')
const fdaDialogVisible = ref(false)
const fdaSettingsOpened = ref(false)
const fdaEnabled = computed(() => fdaStatus.value?.supported !== false)
const fdaLabel = computed(() => {
  if (!fdaStatus.value) return fdaError.value ? '无法确认' : '检测中…'
  if (fdaStatus.value.error) return '无法确认'
  return fdaStatus.value.granted ? '已授权' : '未授权'
})
const fdaTagClass = computed(() => {
  if (!fdaStatus.value) return 'tag--muted'
  if (fdaStatus.value.error) return 'tag--warn'
  return fdaStatus.value.granted ? 'tag--run' : 'tag--muted'
})

let fdaRequest = 0
let lastFdaCheck = 0
let fdaGuideToken = 0
let fdaPollTimer: ReturnType<typeof setInterval> | undefined
let fdaPollBusy = false
let fdaDisposed = false
let stopFdaFocus: (() => void) | undefined

async function loadFdaStatus(force = false): Promise<void> {
  if (!force && Date.now() - lastFdaCheck < 800) return
  const request = ++fdaRequest
  if (!fdaStatus.value) fdaLoading.value = true
  try {
    const status = await api.fullDiskAccessStatus()
    if (request !== fdaRequest) return
    fdaStatus.value = status
    fdaError.value = ''
    lastFdaCheck = Date.now()
  } catch (e) {
    if (request === fdaRequest) fdaError.value = String(e)
  } finally {
    if (request === fdaRequest) fdaLoading.value = false
  }
}

function refreshFdaStatus() {
  void loadFdaStatus(true)
}

function stopFdaPoll() {
  if (fdaPollTimer === undefined) return
  clearInterval(fdaPollTimer)
  fdaPollTimer = undefined
}

async function pollFda() {
  if (fdaDisposed || !fdaDialogVisible.value || !fdaEnabled.value) {
    stopFdaPoll()
    return
  }
  if (fdaPollBusy) return
  fdaPollBusy = true
  try {
    await loadFdaStatus()
  } finally {
    fdaPollBusy = false
  }
  if (fdaStatus.value?.granted || !fdaDialogVisible.value) stopFdaPoll()
}

function startFdaPoll() {
  stopFdaPoll()
  if (!api.isTauri || !fdaDialogVisible.value || !fdaEnabled.value) return
  if (fdaStatus.value?.granted) return
  fdaPollTimer = setInterval(() => void pollFda(), 1500)
}

function closeFdaDragPanel() {
  void api.closeFullDiskAccessDragPanel().catch(() => {})
}

const fdaAuthorizing = ref(false)

async function startFdaAuthorization() {
  if (fdaAuthorizing.value) return
  const token = ++fdaGuideToken
  fdaAuthorizing.value = true
  fdaDialogVisible.value = true
  fdaSettingsOpened.value = false
  try {
    await loadFdaStatus(true)
    if (token !== fdaGuideToken) return
    if (fdaStatus.value?.supported === false) return
    if (!fdaStatus.value?.granted) {
      try {
        await api.showFullDiskAccessDragPanel()
      } catch (e) {
        if (fdaStatus.value?.app_path) Message.error(String(e))
      }
      if (token !== fdaGuideToken) return
    }
    await api.openFullDiskAccessSettings()
    if (token !== fdaGuideToken) return
    fdaSettingsOpened.value = true
    if (!api.isTauri) Message.info('浏览器预览不会打开 macOS 的系统设置')
  } catch (e) {
    Message.error(String(e))
  } finally {
    if (token === fdaGuideToken) fdaAuthorizing.value = false
  }
}

function onFdaFocus() {
  void loadFdaStatus()
}

function onFdaVisibility() {
  if (document.visibilityState === 'visible') void loadFdaStatus()
}

async function watchFdaFocus() {
  if (api.isTauri) {
    let stop: (() => void) | undefined
    try {
      const { getCurrentWindow } = await import('@tauri-apps/api/window')
      stop = await getCurrentWindow().onFocusChanged(({ payload }) => {
        if (payload && !fdaDisposed) onFdaFocus()
      })
    } catch {}
    if (fdaDisposed) {
      stop?.()
      return
    }
    stopFdaFocus = stop
    return
  }
  window.addEventListener('focus', onFdaFocus)
  document.addEventListener('visibilitychange', onFdaVisibility)
  stopFdaFocus = () => {
    window.removeEventListener('focus', onFdaFocus)
    document.removeEventListener('visibilitychange', onFdaVisibility)
  }
}

watch(fdaDialogVisible, (visible) => {
  if (visible) {
    startFdaPoll()
    return
  }
  fdaGuideToken += 1
  fdaAuthorizing.value = false
  fdaSettingsOpened.value = false
  stopFdaPoll()
  closeFdaDragPanel()
  refreshFdaStatus()
})

watch(
  () => fdaStatus.value?.granted,
  (granted) => {
    if (granted) {
      stopFdaPoll()
      fdaSettingsOpened.value = false
      if (fdaDialogVisible.value) closeFdaDragPanel()
      return
    }
    if (fdaDialogVisible.value) startFdaPoll()
  },
)

const launcherDir = ref('')
const dirLoading = ref(true)
const dirError = ref('')

async function loadLauncherDir() {
  dirLoading.value = true
  dirError.value = ''
  try {
    launcherDir.value = await api.getLauncherDirectory()
  } catch (e) {
    dirError.value = String(e)
  } finally {
    dirLoading.value = false
  }
}

async function copyDir() {
  if (!launcherDir.value) return
  await copy(launcherDir.value, '已复制数据目录路径')
}

async function openDir() {
  try {
    await api.openLauncherDirectory()
    Message.success('已打开数据目录')
  } catch (e) {
    Message.error(String(e))
  }
}

async function openLog() {
  try {
    await api.openLauncherLog()
    Message.success('已打开运行日志')
  } catch (e) {
    Message.error(String(e))
  }
}

onMounted(() => {
  void loadVersion()
  void loadLauncherDir()
  void loadFdaStatus(true)
  void watchFdaFocus()
})

onUnmounted(() => {
  fdaDisposed = true
  fdaGuideToken += 1
  stopFdaPoll()
  stopFdaFocus?.()
  stopFdaFocus = undefined
  closeFdaDragPanel()
  if (!saveTimer) return
  clearTimeout(saveTimer)
  saveTimer = undefined
  void flushSave()
})
</script>

<template>
  <div class="page">
    <PageHeader
      title="设置"
      description="调整启动器的外观、启动行为、网络和更新。"
    />

    <div v-if="!store.loaded" class="surface surface--pad">
      <div class="inline muted"><span class="spinner" /> 正在读取设置…</div>
    </div>

    <div v-else-if="settingsError" class="notice notice--danger">
      <div class="notice-body">
        <span class="notice-title">设置读取失败</span>
        <div class="mono">{{ settingsError }}</div>
      </div>
      <button class="btn btn--quiet btn--sm" @click="reloadSettings">
        重试
      </button>
    </div>

    <template v-else>
      <section class="section">
        <div class="section-head">
          <span class="section-title">外观</span>
          <span class="section-rule" />
        </div>
        <div class="surface">
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">主题</span>
              <span class="field-hint">
                跟随系统时，随 macOS 的外观自动切换深浅色。
              </span>
            </div>
            <div class="seg" role="group" aria-label="主题">
              <button
                v-for="opt in THEME_OPTIONS"
                :key="opt.value"
                type="button"
                class="seg-item"
                :class="{ 'is-active': store.settings.theme === opt.value }"
                @click="setTheme(opt.value)"
              >
                {{ opt.label }}
              </button>
            </div>
          </div>
        </div>
      </section>

      <section class="section">
        <div class="section-head">
          <span class="section-title">窗口与启动</span>
          <span class="section-rule" />
        </div>
        <div class="surface">
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">关闭主窗口时最小化到系统托盘</span>
              <span class="field-hint">
                关闭窗口后启动器仍在托盘运行，已启动的实例不受影响。
              </span>
            </div>
            <a-switch
              v-model="store.settings.minimize_to_tray"
              @change="persist"
            />
          </div>
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">开机自动启动</span>
              <span class="field-hint">登录系统后自动打开启动器。</span>
            </div>
            <a-switch v-model="store.settings.autostart" @change="persist" />
          </div>
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">外部终端</span>
              <span class="field-hint">
                在实例上打开终端时使用的终端程序。
              </span>
            </div>
            <a-select
              v-model="store.settings.terminal"
              style="width: 200px"
              @change="persist"
            >
              <a-option value="system">系统终端（Terminal）</a-option>
              <a-option value="ghostty">Ghostty</a-option>
            </a-select>
          </div>
        </div>
      </section>

      <section v-if="fdaEnabled" class="section">
        <div class="section-head">
          <span class="section-title">权限</span>
          <span class="section-rule" />
        </div>
        <div class="surface">
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">完全磁盘访问</span>
              <span class="field-hint">授权后可读取 macOS 保护的文件。</span>
            </div>
            <span
              class="tag"
              :class="fdaTagClass"
              :title="fdaStatus?.error || fdaError || undefined"
            >
              {{ fdaLabel }}
            </span>
            <button
              class="btn btn--quiet"
              :disabled="fdaAuthorizing"
              @click="startFdaAuthorization"
            >
              设置…
            </button>
          </div>
        </div>
      </section>

      <section class="section">
        <div class="section-head">
          <span class="section-title">日志</span>
          <span class="section-rule" />
        </div>
        <div class="surface">
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">日志等级</span>
              <span class="field-hint">
                启动器写入运行日志的详细程度，等级越高记录越少。
              </span>
            </div>
            <a-select
              v-model="store.settings.log_level"
              style="width: 160px"
              @change="persist"
            >
              <a-option
                v-for="lv in LOG_LEVELS"
                :key="lv.value"
                :value="lv.value"
              >
                {{ lv.label }}
              </a-option>
            </a-select>
          </div>
        </div>
      </section>

      <section class="section">
        <div class="section-head">
          <span class="section-title">网络代理</span>
          <span class="section-rule" />
        </div>
        <div class="surface">
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">启用代理</span>
              <span class="field-hint">
                启动器访问网络时走下面的 HTTP 代理。
              </span>
            </div>
            <a-switch
              v-model="store.settings.proxy_enabled"
              @change="persist"
            />
          </div>

          <div class="proxy-body">
            <div
              v-if="
                store.settings.proxy_enabled &&
                store.settings.proxy_status.state === 'invalid'
              "
              class="error-text"
              role="alert"
            >
              {{ store.settings.proxy_status.message }}
            </div>
            <div class="proxy-grid">
              <label class="proxy-field proxy-field--grow">
                <span class="field-label">代理地址</span>
                <input
                  v-model="store.settings.proxy_url"
                  class="input input--mono"
                  type="text"
                  spellcheck="false"
                  placeholder="http://127.0.0.1"
                  :disabled="!store.settings.proxy_enabled"
                  @change="persist"
                />
                <span class="field-hint">只填协议和主机，不含端口。</span>
              </label>
              <label class="proxy-field proxy-field--port">
                <span class="field-label">端口</span>
                <input
                  class="input input--mono"
                  type="number"
                  min="1"
                  max="65535"
                  inputmode="numeric"
                  :value="store.settings.proxy_port"
                  :disabled="!store.settings.proxy_enabled"
                  @change="onPortChange"
                />
              </label>
            </div>
            <label class="proxy-field">
              <span class="field-label">绕过列表</span>
              <input
                v-model="store.settings.no_proxy"
                class="input input--mono"
                type="text"
                spellcheck="false"
                placeholder="127.0.0.1,localhost,::1"
                :disabled="!store.settings.proxy_enabled"
                @change="persist"
              />
              <span class="field-hint">用逗号分隔，这些地址不走代理。</span>
            </label>
          </div>

          <div class="field-row field-row--after-body">
            <div class="field-row-info">
              <span class="field-label">在 DSH 中生效</span>
              <span class="field-hint">
                启动 DSH 实例时也注入同一份代理设置，下次启动生效。
              </span>
            </div>
            <a-switch
              v-model="store.settings.proxy_apply_dsh"
              :disabled="!store.settings.proxy_enabled"
              @change="persist"
            />
          </div>
        </div>
      </section>

      <section class="section">
        <div class="section-head">
          <span class="section-title">启动器更新</span>
          <span class="section-rule" />
        </div>
        <div class="surface">
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">当前版本</span>
            </div>
            <span v-if="versionLoading" class="muted">读取中…</span>
            <span v-else-if="versionError" class="error-text"> 读取失败 </span>
            <span v-else class="mono version-value">
              v{{ launcherVersion }}
            </span>
          </div>
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">更新渠道</span>
              <span class="field-hint">由当前安装的版本决定。</span>
            </div>
            <span
              class="tag"
              :class="previewChannel ? 'tag--warn' : 'tag--muted'"
            >
              {{ channelLabel }}
            </span>
          </div>
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">检查更新</span>
              <span class="field-hint">
                从 GitHub 检查 {{ channelLabel }}渠道是否发布了新版本。
              </span>
            </div>
            <button
              class="btn btn--quiet"
              :disabled="checking"
              @click="checkUpdate()"
            >
              <span v-if="checking" class="spinner" />
              {{ checking ? '检查中…' : '检查更新' }}
            </button>
          </div>
          <div
            v-if="updateInfo"
            class="update-result"
            :class="{ 'is-ok': updateInfo.up_to_date }"
          >
            <template v-if="updateInfo.up_to_date"> 当前已是最新版本 </template>
            <template v-else>
              <span>
                发现新版本
                <span class="mono">v{{ updateInfo.latest ?? '' }}</span>
              </span>
              <button
                v-if="updateInfo.has_installer || updateInfo.url"
                class="btn btn--primary btn--sm"
                :disabled="downloadPercent !== null || restarting"
                @click="startUpdate"
              >
                <DlIcon
                  v-if="downloadPercent === null && !readyToRestart"
                  name="download"
                  :size="14"
                />
                {{ updateLabel }}
              </button>
            </template>
          </div>
        </div>
      </section>

      <section class="section">
        <div class="section-head">
          <span class="section-title">数据</span>
          <span class="section-rule" />
        </div>
        <div class="surface">
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">启动器数据目录</span>
              <span class="field-hint">
                启动器的日志和本地状态保存在这个目录。
              </span>
            </div>
            <div class="data-actions">
              <span v-if="dirLoading" class="muted">读取中…</span>
              <span v-else-if="dirError" class="error-text">读取失败</span>
              <span v-else class="mono path-text" :title="launcherDir">
                {{ launcherDir }}
              </span>
              <button
                class="icon-btn"
                title="复制路径"
                :disabled="!launcherDir"
                @click="copyDir"
              >
                <DlIcon name="copy" :size="15" />
              </button>
              <button class="btn btn--quiet btn--sm" @click="openDir">
                <DlIcon name="folder" :size="14" />
                打开目录
              </button>
            </div>
          </div>
          <div class="field-row">
            <div class="field-row-info">
              <span class="field-label">运行日志</span>
              <span class="field-hint">查看启动器最近的运行日志。</span>
            </div>
            <button class="btn btn--quiet btn--sm" @click="openLog">
              <DlIcon name="log" :size="14" />
              查看运行日志
            </button>
          </div>
        </div>
      </section>
    </template>

    <FullDiskAccessDialog
      v-model:visible="fdaDialogVisible"
      :status="fdaStatus"
      :loading="fdaLoading"
      :error="fdaError"
      :settings-opened="fdaSettingsOpened"
      @refresh="refreshFdaStatus"
    />
  </div>
</template>

<style lang="scss" scoped>
.seg {
  display: inline-flex;
  gap: 2px;
  padding: 3px;
  border: none;
  border-radius: 8px;
  background: var(--dl-surface-3);
}

.seg-item {
  height: 26px;
  padding: 0 12px;
  border: none;
  border-radius: 6px;
  background: transparent;
  color: var(--dl-ink-3);
  font-family: inherit;
  font-size: var(--dl-text-sm);
  font-weight: 550;
  cursor: pointer;
  transition:
    background-color var(--dl-fast) var(--dl-ease),
    color var(--dl-fast) var(--dl-ease);

  &:hover {
    color: var(--dl-ink);
  }

  &.is-active {
    background: var(--dl-surface);
    color: var(--dl-ink);
    box-shadow: var(--dl-lift-1);
  }
}

.proxy-body {
  display: flex;
  flex-direction: column;
  gap: 14px;
  padding: 14px 16px;
  border-top: 1px solid var(--dl-line);
}

.field-row--after-body {
  border-top: 1px solid var(--dl-line);
}

.proxy-grid {
  display: flex;
  gap: 14px;
}

.proxy-field {
  display: flex;
  flex-direction: column;
  gap: 6px;
  min-width: 0;
}

.proxy-field--grow {
  flex: 1;
}

.proxy-field--port {
  width: 132px;
  flex: none;
}

.version-value {
  color: var(--dl-ink-2);
  font-size: var(--dl-text-md);
}

.update-result {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 12px 16px;
  border-top: 1px solid var(--dl-line);
  color: var(--dl-ink-2);
  font-size: var(--dl-text-sm);

  &.is-ok {
    color: var(--dl-run);
  }
}

.data-actions {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}

.path-text {
  max-width: 320px;
  overflow: hidden;
  color: var(--dl-ink-2);
  font-size: var(--dl-text-sm);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.shortcut-row {
  min-height: 46px;
}

.shortcut-label {
  color: var(--dl-ink);
  font-size: var(--dl-text-md);
}

.shortcut-keys {
  display: flex;
  align-items: center;
  gap: 5px;
  flex-shrink: 0;
}

.kbd {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-width: 22px;
  height: 22px;
  padding: 0 6px;
  border: 1px solid var(--dl-line-strong);
  border-bottom-width: 2px;
  border-radius: 5px;
  background: var(--dl-surface-2);
  color: var(--dl-ink-2);
  font-family: var(--dl-font-mono);
  font-size: 11px;
}

.kbd-plus {
  color: var(--dl-ink-4);
  font-size: 11px;
}
</style>
