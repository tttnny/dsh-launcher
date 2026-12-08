<script setup lang="ts">
import {
  computed as c,
  h,
  onMounted,
  onUnmounted,
  reactive,
  ref,
  watch,
} from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import {
  LOCAL_HOST_ID,
  type ConnectionTest,
  type RemoteTool,
  type RuntimeStatus,
  type SkippedCandidate,
} from '@/api/types'
import { confirm, useAction, useCopy } from '@/composables'
import { hostBadge, useLauncherStore } from '@/stores/launcher'
import { I, B, S, R, H, St, E, N } from '@/components/ui'
import MachineFormDialog from '@/components/MachineFormDialog.vue'

type ToolId = 'node' | 'pnpm'
const TOOL_LBL: Record<ToolId, string> = { node: 'Node.js', pnpm: 'pnpm' }
let cachedLocalDir = ''
const [route, router, store] = [useRoute(), useRouter(), useLauncherStore()]
const { copy } = useCopy()
const hostId = c(() => String(route.params.id ?? ''))
const host = c(() => store.hostById(hostId.value))
const hostAvail = c(() => !!host.value && !store.hostUnavailable(host.value.id))
const localDir = ref(cachedLocalDir)
const dlgOpen = ref(false)
const tst = reactive({
  busy: false,
  res: null as ConnectionTest | null,
  err: '',
})
watch(
  () => host.value?.builtin,
  async (b) => {
    if (!b || cachedLocalDir) return
    const dir = await api.getLauncherDirectory().catch(() => '')
    if (dir) cachedLocalDir = localDir.value = dir
  },
  { immediate: true },
)
watch(hostId, () => ((tst.res = null), (tst.err = '')))
const envPairs = c(() => Object.entries(host.value?.extra_env ?? {}))
const toolStr = (t: RemoteTool | null) =>
  !t ? '没有这个命令' : t.version ? `${t.version} · ${t.path}` : t.path
const facts = c(() => {
  const t = tst.res
  if (!t?.ok || !t.system) return []
  const dir =
    t.data_dir_problem ||
    `${t.data_dir ?? '—'}${t.data_dir_exists ? '' : '（还不存在，第一次写入时会创建）'}`
  return [
    ['系统', `${t.system.os} ${t.system.release}（${t.system.arch}）`],
    ['家目录', t.home ?? '—'],
    ['数据目录', dir],
    ['Node', toolStr(t.node)],
    ['pnpm', toolStr(t.pnpm)],
  ]
})
const connRows = c(() => {
  const v = host.value
  return v
    ? [
        [
          '位置',
          v.builtin ? '这台 Mac' : v.ssh_target,
          v.builtin ? '' : 'mono',
          v.ssh_target,
        ],
        [
          '数据目录',
          v.builtin
            ? localDir.value || '启动器数据目录'
            : v.data_dir || '默认目录',
          'mono',
          '',
        ],
        ['registry', v.registry || '跟随启动器默认', 'mono', ''],
      ]
    : []
})
const showDown = c(
  () =>
    !!host.value &&
    !host.value.builtin &&
    host.value.auto_connect !== false &&
    host.value.status?.state === 'unreachable',
)
async function refreshHosts(verifiedId?: string) {
  try {
    await store.refreshHosts(verifiedId)
    const v = host.value
    if (
      v &&
      v.auto_connect !== false &&
      !store.resourceReadsByHost[v.id] &&
      ((!store.versionsByHost[v.id] && !store.versionErrors[v.id]) ||
        (!store.homesByHost[v.id] && !store.homeErrors[v.id]))
    )
      void store.loadHostResources(v.id)
  } catch (e) {
    Message.error(String(e))
  }
}
async function testConn() {
  if (!host.value || host.value.builtin) return
  const id = host.value.id
  Object.assign(tst, { busy: true, err: '' })
  try {
    tst.res = await api.testHostConnection(id)
    await refreshHosts(tst.res.ok ? id : undefined)
  } catch (e) {
    tst.err = String(e)
  } finally {
    tst.busy = false
  }
}
const autoAct = useAction(
  async (id: string, on: boolean) => (
    await api.setHostAutoConnect(id, on),
    Object.assign(tst, { res: null, err: '' }),
    await store.refreshHosts()
  ),
)
const rmAct = useAction(
  async (id: string) => (await api.deleteHost(id), true),
  { success: () => '主机记录已删除' },
)
const goMachines = () => void router.push({ name: 'machines' })
const count = (m: Record<string, unknown[]>, e: Record<string, string>) =>
  !host.value || e[host.value.id] || !m[host.value.id]
    ? '—'
    : String(m[host.value.id].length)
const resources = c(
  () =>
    [
      [
        'instances',
        host.value ? store.instancesOfHost(host.value.id).length : 0,
        '实例',
      ],
      ['install', count(store.versionsByHost, store.versionErrors), '版本'],
      ['data', count(store.homesByHost, store.homeErrors), '数据目录'],
    ] as const,
)
const liveNames = c(() =>
  host.value
    ? store
        .instancesOfHost(host.value.id)
        .filter((i) =>
          ['running', 'starting', 'unreachable'].includes(
            store.statusOf(i.id).state,
          ),
        )
        .map((i) => i.name)
    : [],
)
function goRes(name: 'instances' | 'install' | 'data') {
  if (!host.value) return
  void store.selectHost(host.value.id)
  if (name === 'instances') store.setAllHosts(false)
  void router.push({ name })
}
function askDelete() {
  const v = host.value
  if (!v) return
  const lines = [
    '只删除启动器里的这条记录：机器上的版本、数据目录和正在运行的进程都不受影响。',
    ...(liveNames.value.length
      ? [
          `仍在那台机器上运行：${liveNames.value.join('、')}。启动器里将看不到它们，要停只能在服务器上停。`,
        ]
      : []),
    '启动器里归属这台机器的版本与数据目录记录会一起消失。',
  ]
  confirm(
    `删除主机「${v.display_name}」？`,
    () =>
      h(
        'div',
        null,
        lines.map((l) => h('p', { style: 'margin:0 0 8px' }, l)),
      ),
    '删除',
    async () => (await rmAct.run(v.id)) === true && goMachines(),
    true,
  )
}
const env = reactive({
  rt: null as RuntimeStatus | null,
  err: '',
  checking: false,
  picking: null as ToolId | null,
  copied: '',
  manual: { node: '', pnpm: '' } as Record<ToolId, string>,
})
let envSeq = 0
const envPending = c(() => !env.rt && !env.err)
const envRows = c(() =>
  (['node', 'pnpm'] as ToolId[]).map((id) => {
    const t = env.rt?.[id]
    return {
      id,
      name: TOOL_LBL[id],
      ok: !!t?.installed,
      ver: t?.version ?? null,
      path: t?.path ?? null,
      src: t?.source ?? null,
      man: t?.manual_path ?? null,
      broken: !!t?.manual_path && t?.source !== 'manual',
    }
  }),
)
const envAllOk = c(() => envRows.value.every((r) => r.ok))
const envBadge = c(() =>
  env.err
    ? ['无法检测', 'tw']
    : !env.rt
      ? ['检测中…', '']
      : envAllOk.value
        ? ['环境已就绪', 'tr']
        : ['环境未就绪', 'td'],
)
const envMissing = c(() =>
  envPending.value ? [] : envRows.value.filter((r) => !r.ok),
)
const envManual = c(() =>
  envPending.value
    ? []
    : envRows.value.filter((r) => !r.ok || r.src !== 'system' || !!r.man),
)
const cmdOf = (id: ToolId) =>
  env.rt?.requirements[
    id === 'node' ? 'node_install_command' : 'pnpm_install_command'
  ] ?? ''
const skipText = (x: SkippedCandidate) =>
  ({
    'invalid-path-directory': `${x.path} 的所在目录无法加入 PATH，已跳过`,
    'nvm-alias-unresolved': `无法解析 nvm 默认别名：${x.path}`,
    'below-minimum': `${x.path} 的 ${x.version ?? ''} 低于 ${x.major ?? ''}，已跳过`,
    unparsable: `${x.path} 的版本号「${x.version ?? ''}」读不出来，已跳过`,
  })[x.reason] ?? `${x.path} 用不了，已跳过`
let lastEnvAt = 0
async function loadEnv(force = false) {
  const tok = ++envSeq
  lastEnvAt = Date.now()
  await api.getRuntimeStatus(force, hostId.value).then(
    (ans) =>
      tok === envSeq &&
      (Object.assign(env, { err: '', rt: ans }),
      (store.runtimeByHost[ans.host_id] = ans),
      ans.host_id === LOCAL_HOST_ID && (store.runtime = ans)),
    (e) => tok === envSeq && Object.assign(env, { err: String(e), rt: null }),
  )
}
watch(
  [hostId, hostAvail],
  ([hid, ok]) => {
    envSeq++
    const cached =
      store.runtimeByHost[hid] ?? (hid === LOCAL_HOST_ID ? store.runtime : null)
    Object.assign(env, { rt: ok ? cached : null, err: '' })
    if (ok) void loadEnv()
  },
  { immediate: true },
)
async function recheckEnv() {
  env.checking = true
  await loadEnv(true).finally(() => (env.checking = false))
  if (envAllOk.value) Message.success('环境已就绪')
}
async function copyCmd(id: ToolId) {
  const txt = cmdOf(id)
  if (!txt || !(await copy(txt, '安装命令已复制'))) return
  env.copied = id
  setTimeout(() => env.copied === id && (env.copied = ''), 2000)
}
async function setOverride(id: ToolId, path: string | null) {
  try {
    const ans = await api.setToolchainOverride(id, path, hostId.value)
    env.rt = ans
    store.runtimeByHost[ans.host_id] = ans
    if (ans.host_id === LOCAL_HOST_ID) store.runtime = ans
    env.manual[id] = ''
    Message.success((path ? '已指定 ' : '已取消指定 ') + TOOL_LBL[id])
  } catch (e) {
    Message.error(String(e))
  }
}
const applyManual = (id: ToolId) =>
  env.manual[id].trim() && void setOverride(id, env.manual[id].trim())
async function pickFile(id: ToolId) {
  if (!api.isTauri)
    return Message.info('浏览器预览不支持系统文件选择，请在桌面版里指定')
  env.picking = id
  try {
    const p = await (
      await import('@tauri-apps/plugin-dialog')
    ).open({ multiple: false })
    if (typeof p === 'string') await setOverride(id, p)
  } catch (e) {
    Message.error(String(e))
  } finally {
    env.picking = null
  }
}
const onFocus = () =>
  !env.checking &&
  hostAvail.value &&
  Date.now() - lastEnvAt > 10_000 &&
  void loadEnv()
onMounted(() => {
  if (store.loaded) void refreshHosts()
  window.addEventListener('focus', onFocus)
})
onUnmounted(() => window.removeEventListener('focus', onFocus))
</script>

<template>
  <div class="page">
    <H
      :title="host?.display_name ?? '机器'"
      back-to="/machines"
      back-label="返回机器"
    >
      <template v-if="host" #actions>
        <St :state="hostBadge(host)[0]" :label="hostBadge(host)[1]" />
        <B
          v-if="!host.builtin"
          v="q"
          :off="autoAct.on"
          @click="autoAct.run(host.id, host.auto_connect === false)"
          >{{ host.auto_connect === false ? '启用机器' : '停用机器' }}</B
        >
        <B
          v-if="!host.builtin && host.auto_connect !== false"
          v="q"
          ic="refresh"
          :off="tst.busy"
          @click="testConn"
          >{{ tst.busy ? '测试中…' : '测试连接' }}</B
        >
        <B v="q" @click="dlgOpen = true">编辑</B>
        <B v-if="!host.builtin" v="d" ic="trash" @click="askDelete">删除</B>
      </template>
    </H>
    <div v-if="!store.loaded" class="surface pad reading">
      <span class="spinner" />正在读取机器信息…
    </div>
    <div v-else-if="!host" class="surface">
      <E
        ic="machine"
        t="找不到这台机器"
        d="它可能已经被删除了。"
        b="返回机器列表"
        @act="goMachines"
      />
    </div>
    <template v-else>
      <S t="连接" raw>
        <div class="surface">
          <R v-for="[l, val, cls, tip] in connRows" :key="l" :l="l"
            ><span class="conn-value" :class="cls" :title="tip || undefined">{{
              val
            }}</span></R
          >
          <R l="额外环境变量">
            <div v-if="envPairs.length" class="env-col">
              <span
                v-for="[k, v] in envPairs"
                :key="k"
                class="test-value sm mono"
                >{{ k }}={{ v }}</span
              >
            </div>
            <span v-else class="conn-value muted">无</span>
          </R>
        </div>
        <N
          v-if="tst.err"
          k="danger"
          class="mt-12"
          t="测试连接失败"
          :m="tst.err"
        />
        <div v-else-if="tst.res" class="surface pad mt-12">
          <div class="inline">
            <St
              :state="tst.res.ok ? 'ok' : 'unreachable'"
              :label="tst.res.ok ? '可达' : '不可达'"
            />
            <span v-if="tst.res.message" class="sm muted">{{
              tst.res.message
            }}</span>
          </div>
          <div v-if="tst.res.ok" class="test-facts">
            <div v-for="[l, val] in facts" :key="l" class="test-fact">
              <span class="test-label">{{ l }}</span
              ><span class="test-value mono">{{ val }}</span>
            </div>
          </div>
        </div>
        <N
          v-else-if="showDown"
          k="warn"
          class="mt-12"
          t="这台机器现在连不上"
          :m="host.status?.message ?? ''"
          b="重试"
          :off="tst.busy"
          @act="testConn"
        />
      </S>
      <section v-if="hostAvail" class="section">
        <div class="section-head">
          <span class="section-title">运行环境</span>
          <span class="tag" :class="envBadge[1]">{{ envBadge[0] }}</span>
          <span class="section-actions"
            ><B
              v="q"
              s
              ic="refresh"
              :sz="12"
              :off="env.checking"
              @click="recheckEnv"
              >重新检测</B
            ></span
          >
        </div>
        <N
          v-if="env.err"
          k="warn"
          class="ai-c env-error"
          t="无法检测"
          :m="env.err"
          b="重试"
          :off="env.checking"
          @act="recheckEnv"
        />
        <template v-else>
          <div class="surface">
            <div v-for="t in envRows" :key="t.id" class="list-row">
              <span
                class="tool-state"
                :class="envPending ? 'is-pending' : t.ok ? 'is-on' : 'is-off'"
                ><I :name="envPending ? 'refresh' : t.ok ? 'check' : 'alert'"
              /></span>
              <div class="row-main">
                <div class="row-title">
                  <span>{{ t.name }}</span>
                  <span v-if="t.ok && t.ver" class="tag mono">{{ t.ver }}</span>
                  <span v-else-if="!envPending" class="tag td">未安装</span>
                </div>
                <div v-if="t.ok && t.path" class="field-hint">
                  <div class="env-path ellipsis mono" :title="t.path">
                    {{ t.path }}
                  </div>
                </div>
                <div v-if="t.broken" class="error-text">
                  指定的路径已不可用，已改回自动检测
                </div>
              </div>
              <B
                v-if="t.man"
                v="g"
                s
                :off="env.picking === t.id"
                @click="setOverride(t.id, null)"
                >取消指定</B
              >
            </div>
          </div>
          <p
            v-if="env.rt?.node.installed && env.rt?.node_below_recommended"
            class="inline sm mt-12"
            style="color: var(--dl-warn)"
          >
            <I name="alert" />建议升级到 Node.js
            {{ env.rt.requirements.recommended_node_major }} 或更高
          </p>
          <div
            v-for="t in envMissing"
            :key="'g-' + t.id"
            class="surface pad mt-12"
          >
            <div class="field-label" style="margin-bottom: 10px">
              安装 {{ t.name }}
            </div>
            <div class="cmd-row">
              <code class="cmd mono">{{ cmdOf(t.id) }}</code>
              <B v="q" s ic="copy" :sz="12" @click="copyCmd(t.id)">{{
                env.copied === t.id ? '已复制' : '复制'
              }}</B>
            </div>
          </div>
          <div
            v-for="t in envManual"
            :key="'m-' + t.id"
            class="surface pad mt-12"
          >
            <div class="field-label" style="margin-bottom: 10px">
              指定 {{ t.name }} 的可执行文件
            </div>
            <div class="manual-actions">
              <template v-if="!host.builtin">
                <input
                  v-model="env.manual[t.id]"
                  class="input mono"
                  placeholder="/usr/local/bin/node"
                  @keyup.enter="applyManual(t.id)"
                />
                <B
                  v="q"
                  s
                  :off="!env.manual[t.id].trim()"
                  @click="applyManual(t.id)"
                  >使用这个路径</B
                >
              </template>
              <B
                v-else
                v="q"
                s
                ic="folder"
                :sz="12"
                :off="env.picking === t.id"
                @click="pickFile(t.id)"
                >选择可执行文件</B
              >
              <B
                v-if="t.man"
                v="g"
                s
                :off="env.picking === t.id"
                @click="setOverride(t.id, null)"
                >取消指定</B
              >
            </div>
          </div>
          <div
            v-if="!envPending && env.rt?.skipped_candidates.length"
            class="surface pad mt-12"
          >
            <div class="field-label" style="margin-bottom: 8px">
              被跳过的候选
            </div>
            <div
              v-for="x in env.rt.skipped_candidates"
              :key="x.tool + x.path"
              class="skipped-row"
            >
              <span class="tag">{{ x.tool }}</span
              ><span class="muted sm">{{ skipText(x) }}</span>
            </div>
          </div>
        </template>
      </section>
      <S t="资源" cls="resource-grid">
        <button
          v-for="[name, num, l] in resources"
          :key="name"
          class="resource-card"
          :disabled="host.auto_connect === false"
          @click="goRes(name)"
        >
          <span class="resource-num tnum">{{ num }}</span
          ><span class="field-label">{{ l }}</span>
        </button>
      </S>
      <S v-if="!host.builtin" t="删除" cls="danger-zone">
        <div class="row-main">
          <span class="field-label">删除这台机器</span>
          <span v-if="liveNames.length" class="error-text"
            >仍在那台机器上运行：{{ liveNames.join('、') }}</span
          >
        </div>
        <B v="ds" ic="trash" @click="askDelete">删除机器</B>
      </S>
      <MachineFormDialog
        v-model:visible="dlgOpen"
        :host="host"
        @saved="refreshHosts"
      />
    </template>
  </div>
</template>
