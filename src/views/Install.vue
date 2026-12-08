<script setup lang="ts">
import { computed as c, onMounted, reactive, ref, watch } from 'vue'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import { installKey, useLauncherStore } from '@/stores/launcher'
import { confirm, useAction } from '@/composables'
import type { DshVersion, RemoteVersion, TaskInfo } from '@/api/types'
import { I, B, C, S, H, E, N } from '@/components/ui'

const store = useLauncherStore()
const coll = new Intl.Collator('en', { numeric: true })
const noMotion = window.matchMedia?.('(prefers-reduced-motion: reduce)').matches
const isPre = (v: string) => v.includes('-')
const hid = c(() => store.currentHostId)
const hostItems = c(() =>
  store.enabledHosts.map(
    (h) => [h.id, h.builtin ? '本机' : h.display_name] as const,
  ),
)
const hostLabel = c(() =>
  store.currentHost?.builtin
    ? '本机'
    : (store.currentHost?.display_name ?? hid.value),
)
const busy = ref(false)
const spin = reactive({ inst: false, rem: false })
const installedLoading = c(
  () => busy.value || spin.inst || !!store.versionReadsByHost[hid.value],
)
async function runSpin(k: 'inst' | 'rem', fn: () => Promise<unknown>) {
  if (spin[k]) return
  spin[k] = true
  const t0 = performance.now()
  await fn().catch(() => {})
  if (!noMotion) {
    const dt = performance.now() - t0
    const w = Math.max(1, Math.ceil(dt / 700)) * 700 - dt
    if (w > 0) await new Promise((r) => setTimeout(r, w))
  }
  spin[k] = false
}
const refreshInstalled = () =>
  runSpin('inst', () => store.loadHostResources(hid.value, true, 'versions'))
const refreshRem = () => runSpin('rem', () => store.refreshRemoteVersions(true))
const loadHost = (fn: () => Promise<unknown>) => (
  (busy.value = true),
  void fn().finally(() => (busy.value = false))
)
const pickHost = (id: string) =>
  id !== hid.value && loadHost(() => store.selectHost(id, 'versions'))
watch(
  () => store.currentRegistrySource,
  () => void store.refreshRemoteVersions(),
  { immediate: true },
)
onMounted(
  () =>
    !store.versionError &&
    !store.versionReadsByHost[hid.value] &&
    loadHost(() => store.loadHostResources(hid.value, false, 'versions')),
)
const installed = c(() =>
  [...store.versions].sort((a, b) => coll.compare(b.version, a.version)),
)
const installedSet = c(() => new Set(store.versions.map((v) => v.version)))
const installable = c(() => {
  const entries = [
    ...Object.values(store.installingVersions)
      .filter((t) => t.host_id === hid.value && t.state !== 'done')
      .map(
        (t) => [t.version, { version: t.version, released_at: null }] as const,
      ),
    ...store.remoteVersions.map((v) => [v.version, v] as const),
  ]
  return [...new Map<string, RemoteVersion>(entries).values()]
    .sort((a, b) => coll.compare(b.version, a.version))
    .filter((v) => !installedSet.value.has(v.version))
})
const CHANNELS = 'all:全部 stable:正式版 prerelease:预览版'
  .split(' ')
  .map((s) => s.split(':') as [string, string])
const [channel, search] = [ref('all'), ref('')]
const openLogs = ref<Record<string, boolean>>({})
const availRows = c(() => {
  const q = search.value.trim().toLowerCase()
  return installable.value
    .filter(
      (v) =>
        !(channel.value === 'stable' && isPre(v.version)) &&
        !(channel.value === 'prerelease' && !isPre(v.version)) &&
        (!q || v.version.toLowerCase().includes(q)),
    )
    .map((v) => ({
      ...v,
      task: store.installingVersions[installKey(hid.value, v.version)] ?? null,
    }))
})
const installAct = useAction(
  async (ver: string) => {
    const [h, host] = [hid.value, hostLabel.value]
    await api.startInstallVersionTask(ver, h)
    return `已开始在「${host}」上安装 DSH ${ver}`
  },
  { key: (v) => v, success: (m) => m },
)
const cancelAct = useAction((id: string) => api.cancelTask(id), {
  key: (id) => id,
  success: () => '已取消安装',
})
const removeAct = useAction(
  async (v: DshVersion, h: string) => (
    await api.removeVersion(
      v.id,
      h,
      v.dedicated_home,
      !!v.dedicated_home_users?.length,
    ),
    await Promise.all([
      store.refreshVersions(h),
      store.refreshInstances(),
      store.refreshHomes(h),
    ]),
    v.version
  ),
  { key: (v) => v.id, success: (ver) => `版本 ${ver} 已删除` },
)
const linkAct = useAction(
  async (v: DshVersion) => {
    const [h, linked] = [hid.value, v.path_linked]
    await api.setVersionPathLink(linked ? null : v.id, h)
    await store.refreshVersions(h)
    return linked
      ? `已取消版本 ${v.version} 的 dsh 命令`
      : `已把版本 ${v.version} 设为 dsh 命令`
  },
  { key: (v) => v.id, success: (m) => m },
)
function onInstall(r: RemoteVersion) {
  if (installedSet.value.has(r.version))
    return Message.info(`版本 ${r.version} 已经安装`)
  const body =
    r.source === 'github'
      ? `在「${hostLabel.value}」上安装 DSH ${r.version}？该版本会从 GitHub 源码构建，完成后自动创建实例。`
      : `在「${hostLabel.value}」上下载并安装 DSH ${r.version}？完成后会自动创建实例。`
  confirm(
    `安装版本并创建实例（${hostLabel.value}）`,
    body,
    '安装',
    async () =>
      (await installAct.run(r.version)) !== undefined &&
      store.refreshInstallTasks().catch((e) => Message.error(String(e))),
  )
}
function onRemove(v: DshVersion) {
  const h = hid.value
  const names = store.instancesOfVersion(v.id).map((i) => i.name)
  const kept = v.dedicated_home_users ?? []
  const eff = kept.length
    ? `专属数据目录「${v.dedicated_home}」仍被实例「${kept.join('」「')}」使用，会保留该目录、会话历史和凭据。`
    : `这个版本的专属数据目录「${v.dedicated_home}」也会一起删除，其中包含会话历史和凭据，删除后无法恢复。`
  const pre = names.length ? `实例「${names.join('」「')}」会一并移除，` : ''
  confirm(
    `删除版本 ${v.version}`,
    `在「${hostLabel.value}」上删除版本 ${v.version}？${pre}${eff}`,
    '删除',
    () => removeAct.run(v, h),
    true,
  )
}
function onToggleLink(v: DshVersion) {
  const cur = store.versions.find((x) => x.path_linked && x.id !== v.id)
  if (v.path_linked || !cur) return void linkAct.run(v)
  confirm(
    `把 dsh 命令切换到 ${v.version}`,
    `「${hostLabel.value}」上的 dsh 命令现在指向版本 ${cur.version}。切换后，终端里的 dsh 会改用 ${v.version}，版本 ${cur.version} 不再作为命令使用。`,
    `设为 ${v.version}`,
    () => linkAct.run(v),
  )
}
const lastLog = (t: TaskInfo) =>
  t.logs[t.logs.length - 1] ?? t.message ?? '正在准备…'
const linkOff = (v: DshVersion) =>
  (!v.path_linked && !v.bin_ready) || !!linkAct.busy[v.id]
</script>

<template>
  <div class="page">
    <H title="安装 DSH" />
    <C class="host-bar" :items="hostItems" :cur="hid" @pick="pickHost" />
    <S t="已安装" raw>
      <template #actions>
        <button
          class="icon-btn"
          :disabled="spin.inst"
          title="刷新已安装版本"
          @click="refreshInstalled"
        >
          <I name="refresh" :class="spin.inst && 'is-spinning'" />
        </button>
      </template>
      <N
        v-if="store.versionError"
        k="danger"
        t="读不到这台机器的已安装版本"
        :m="store.versionError"
        :b="spin.inst ? '正在重试…' : '重试'"
        :off="spin.inst"
        @act="refreshInstalled"
      />
      <div v-else-if="installedLoading" class="surface loading-state">
        <span class="spinner" /><span>正在读取这台机器的版本…</span>
      </div>
      <div v-else-if="!installed.length" class="surface">
        <E
          ic="version"
          t="还没有安装任何版本"
          d="从下面的「可安装」里挑一个版本安装，装好就能创建实例。"
        />
      </div>
      <div v-else class="surface">
        <div v-for="v in installed" :key="v.id" class="list-row">
          <div class="row-main">
            <div class="row-title">
              <span class="mono version-name">{{ v.version }}</span>
              <span
                v-if="!v.bin_ready"
                class="tag tw"
                title="这个版本的启动文件不在，重新安装一次才算装好。"
                >安装不完整</span
              >
              <span
                v-if="v.path_linked"
                class="tag ta"
                title="终端里的 dsh 命令指向这个版本。"
                >当前 dsh 命令</span
              >
            </div>
          </div>
          <div class="row-actions">
            <B v="q" s :off="linkOff(v)" @click="onToggleLink(v)">{{
              v.path_linked ? '取消 dsh 命令' : '设为 dsh 命令'
            }}</B>
            <B
              v="d"
              s
              ic="trash"
              :off="removeAct.busy[v.id]"
              @click="onRemove(v)"
              >删除</B
            >
          </div>
        </div>
      </div>
    </S>
    <S t="可安装" raw>
      <template #actions>
        <div class="avail-toolbar inline">
          <C
            class="avail-filters"
            :items="CHANNELS"
            :cur="channel"
            @pick="channel = $event"
          />
          <input
            v-model="search"
            class="input mono avail-search"
            placeholder="搜索版本号"
          />
          <B
            v="q"
            ic="refresh"
            :spin="spin.rem"
            :off="store.remoteLoading"
            @click="refreshRem"
            >刷新</B
          >
        </div>
      </template>
      <N
        v-if="store.remoteError"
        k="danger"
        t="读不到可安装的版本"
        :m="store.remoteError"
        b="重试"
        @act="store.refreshRemoteVersions(true)"
      />
      <div
        v-if="store.remoteLoading && !installable.length"
        class="surface loading-state"
      >
        <span class="spinner" /><span>正在向这台机器查询可安装的版本…</span>
      </div>
      <div v-else-if="!availRows.length && !store.remoteError" class="surface">
        <E
          ic="search"
          :t="installable.length ? '没有匹配的版本' : '所有版本都已安装'"
          :d="
            installable.length
              ? '换一个关键词或筛选条件再试。'
              : '这台机器上已经没有可再安装的版本。'
          "
        />
      </div>
      <div v-else-if="availRows.length" class="surface">
        <div v-for="r in availRows" :key="r.version" class="install-item">
          <div class="list-row">
            <div class="row-main">
              <div class="row-title">
                <span class="mono version-name">{{ r.version }}</span>
                <span v-if="isPre(r.version)" class="tag ta">预览版</span>
                <span v-if="r.source === 'github'" class="tag">源码构建</span>
              </div>
            </div>
            <div class="row-actions">
              <span v-if="r.task?.state === 'running'" class="tag tw"
                >安装中</span
              >
              <B
                v-else
                v="q"
                ic="download"
                :off="installAct.busy[r.version]"
                @click="onInstall(r)"
                >安装</B
              >
            </div>
          </div>
          <div v-if="r.task && r.task.state !== 'done'" class="install-block">
            <template v-if="r.task.state === 'running'">
              <div class="install-head">
                <span class="spinner" /><span>正在安装…</span>
                <span class="tnum" style="font-weight: 600"
                  >{{ r.task.percent }}%</span
                >
                <span class="spacer" />
                <B
                  v="d"
                  s
                  :off="cancelAct.busy[r.task.id]"
                  @click="cancelAct.run(r.task.id)"
                  >取消安装</B
                >
              </div>
              <div class="track">
                <div
                  class="fill"
                  :style="{ width: Math.max(3, r.task.percent) + '%' }"
                />
              </div>
              <div class="ellipsis muted sm mono">{{ lastLog(r.task) }}</div>
            </template>
            <N
              v-else
              k="danger"
              :t="r.task.state === 'cancelled' ? '安装已取消' : '安装失败'"
              :m="r.task.message || '可以重试一次。'"
            />
            <div v-if="r.task.state === 'running' || r.task.logs.length">
              <B v="g" s @click="openLogs[r.task.id] = !openLogs[r.task.id]">{{
                openLogs[r.task.id] ? '收起日志' : '查看日志'
              }}</B>
            </div>
            <pre v-if="openLogs[r.task.id]" class="install-log mono">{{
              r.task.logs.length ? r.task.logs.join('\n') : '（还没有日志）'
            }}</pre>
          </div>
        </div>
      </div>
    </S>
  </div>
</template>
