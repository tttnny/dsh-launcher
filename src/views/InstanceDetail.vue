<script setup lang="ts">
import { computed as c, reactive, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import { LOCAL_HOST_ID, type DoctorReport, type DshInstance } from '@/api/types'
import { useLauncherStore } from '@/stores/launcher'
import {
  preferredProfile,
  useAction,
  useCopy,
  useInstanceActions,
  useProfiles,
} from '@/composables'
import { I, B, C, S, R, M, N, E, St, PP, type MenuItem } from '@/components/ui'
import PluginPanel from '@/components/PluginPanel.vue'
import LaunchAddressField from '@/components/LaunchAddressField.vue'
import avatar from '@/assets/launcher-icon.png'

const [route, router, store] = [useRoute(), useRouter(), useLauncherStore()]
const { copy, copyInstanceAddress } = useCopy()
const pr = useProfiles()
const id = c(() => String(route.params.id ?? ''))
const inst = c(() => store.enabledInstances.find((x) => x.id === id.value))
const st = c(() => store.statusOf(id.value))
const hid = c(() => inst.value?.host_id ?? LOCAL_HOST_ID)
const host = c(() => store.hostById(hid.value))
const home = c(() =>
  inst.value ? store.homeById(inst.value.home_id) : undefined,
)
const remote = c(() => !!host.value && !host.value.builtin)
const connErr = c(() => store.hostUnavailable(hid.value))
const stTitle = c(() =>
  st.value.state === 'unreachable'
    ? (host.value?.status?.message ?? '主机没有回应')
    : '',
)
const remoteAddr = c(() => {
  const raw = st.value.remote_url?.trim()
  if (!remote.value || !raw) return ''
  try {
    const u = new URL(raw)
    if (!/^https?:$/.test(u.protocol)) return ''
    const p = u.port
      ? ''
      : (raw.match(/^https?:\/\/[^/?#\\]+(:\d+)(?=[/?#\\]|$)/i)?.[1] ?? '')
    return `${u.origin}${p}${u.pathname}`
  } catch {
    return ''
  }
})
watch(
  [() => inst.value?.home_id, connErr],
  ([h, e]) => h && !e && void pr.loadForHome(h, true),
  { immediate: true },
)
const runProf = c(() =>
  st.value.state === 'running' || st.value.state === 'starting'
    ? st.value.profile
    : null,
)
const activeProf = c(
  () =>
    runProf.value ??
    inst.value?.default_profile ??
    inst.value?.last_profile ??
    '',
)
const TABS = [
  ['overview', '概览'],
  ['settings', '设置'],
  ['plugins', '插件'],
  ['diagnostics', '诊断'],
] as const
const tab = ref('overview')
const goBack = () => void router.push({ name: 'instances' })
const act = useInstanceActions({
  openSuccess: '已在浏览器打开实例',
  onDeleted: goBack,
})
const startAct = useAction((p: string) => api.startInstance(id.value, p))
const bindKey = c(() =>
  JSON.stringify([
    inst.value?.id,
    inst.value?.home_id,
    inst.value?.version_id,
    host.value?.id,
    host.value?.ssh_target,
    home.value?.path ?? '',
  ]),
)
const copyRem = (k: 'path' | 'command', msg: string) =>
  useAction(
    async (curId: string) => {
      const b = bindKey.value
      const loc = await api.instanceRemoteLocation(curId)
      if (bindKey.value !== b) throw new Error('实例绑定已更改，请重新复制')
      await copy(loc[k], msg)
    },
    { key: (x) => x },
  )
const [copyRemPath, copyRemCmd] = [
  copyRem('path', '远端路径已复制'),
  copyRem('command', '远端命令已复制'),
]
const copyUrl = () => {
  const cur = id.value
  void copyInstanceAddress(cur, () => cur === id.value)
}
const headBtns = c(() =>
  st.value.state === 'running'
    ? ([
        ['r', 'external', '打开', act.open],
        ['q', 'stop', '停止', act.stop],
        ['q', 'restart', '重启', act.restart],
      ] as const)
    : st.value.state === 'unreachable'
      ? ([['q', 'refresh', '重试', act.retry]] as const)
      : [],
)
const ops = c(() => [
  ['terminal', '打开终端', act.terminal] as const,
  ['log', '查看日志', act.log] as const,
  ...(remote.value
    ? ([
        ['copy', '复制远端路径', copyRemPath],
        ['terminal', '复制远端命令', copyRemCmd],
      ] as const)
    : ([['folder', '打开数据目录', act.dir]] as const)),
])
const menuItems = c<MenuItem[]>(() => [
  ...ops.value.map(([icon, label, a]) => ({
    icon,
    label,
    run: () => a.run(id.value),
  })),
  ...(st.value.url ? [{ icon: 'copy', label: '复制地址', run: copyUrl }] : []),
  { icon: 'settings', label: '实例设置', run: () => (tab.value = 'settings') },
  {
    icon: 'trash',
    label: '删除实例',
    danger: true,
    run: () => act.confirmDelete(inst.value),
  },
])
const launchAddrLabel = c(() => {
  const i = inst.value
  if (!i || !i.launch_address_mode || i.launch_address_mode === 'default')
    return ''
  const v = i.launch_address_value?.trim()
  if (i.launch_address_mode === 'tailscale')
    return v ? `Tailscale（${v}）` : 'Tailscale（自动探测）'
  return `自定义（${v ?? ''}）`
})
const infoRows = c(() => [
  ['端口', String(inst.value?.port ?? '自动分配'), '', 'mono'],
  ...(launchAddrLabel.value
    ? [['启动地址', launchAddrLabel.value, '', 'mono']]
    : []),
  ['Profile', activeProf.value || '未选择', '', 'mono'],
  [
    '机器',
    host.value?.display_name ?? '本机',
    remote.value ? (host.value?.ssh_target ?? '') : '',
    '',
  ],
  ['版本', inst.value?.version_name ?? '未知版本', '', 'mono'],
  ['数据目录', home.value?.path ?? '', '', 'mono ellipsis path'],
])
const picker = reactive({ open: false, profs: [] as string[] })
async function requestStart() {
  const i = inst.value
  if (!i) return
  const b = bindKey.value
  const list = await pr.loadForHome(i.home_id, true)
  if (b !== bindKey.value) return
  if (!list)
    return Message.error('读不到这个数据目录的配置，无法选择启动用的 Profile')
  if (!list.length)
    return Message.error('这个数据目录还没有 Profile，先在「数据」页创建配置')
  const pref = preferredProfile(inst.value ?? i, list)
  if (pref) return void startAct.run(pref)
  Object.assign(picker, { profs: list, open: true })
}
const f = reactive({
  name: '',
  ver: '',
  home: '',
  prof: undefined as string | undefined,
  port: '',
  laMode: 'default' as 'default' | 'tailscale' | 'custom',
  laValue: '',
  laValid: true,
  env: [] as { key: string; value: string }[],
})
const baseSnap = ref('')
const envErr = (r: { key: string; value: string }) => {
  const k = r.key.trim()
  if (!k) return null
  if (k === 'DSH_HOME') return 'DSH_HOME 由启动器管理，不可覆写'
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(k))
    return '变量名需匹配 [A-Za-z_][A-Za-z0-9_]*'
  return f.env.some((o) => o !== r && o.key.trim() === k) ? '变量名重复' : null
}
const envValid = c(() => f.env.every((r) => !envErr(r)))
const envObj = () =>
  Object.fromEntries(
    f.env.filter((r) => r.key.trim()).map((r) => [r.key.trim(), r.value]),
  )
const snap = () =>
  JSON.stringify([
    f.name.trim(),
    f.ver,
    f.home,
    f.prof || null,
    f.port.trim(),
    f.laMode,
    f.laMode === 'default' ? '' : f.laValue.trim(),
    Object.entries(envObj()).sort(([a], [b]) => a.localeCompare(b)),
  ])
const dirty = c(() => snap() !== baseSnap.value)
const opts = <T,>(xs: T[] | undefined, v: (x: T) => string, l = v) =>
  (xs ?? []).map((x) => ({ value: v(x), label: l(x) }))
const verOpts = c(() =>
  opts(
    store.versionsByHost[hid.value],
    (v) => v.id,
    (v) => v.version,
  ),
)
const hmOpts = c(() =>
  opts(
    store.homesByHost[hid.value],
    (h) => h.id,
    (h) => `${h.name} — ${h.path}`,
  ),
)
const profOpts = c(() => opts(pr.profilesByHome[f.home], (p) => p))
function resetForm() {
  const i = inst.value
  if (!i) return
  Object.assign(f, {
    name: i.name,
    ver: i.version_id,
    home: i.home_id,
    prof: i.default_profile ?? undefined,
    port: i.port != null ? String(i.port) : '',
    laMode:
      i.launch_address_mode === 'tailscale' ||
      i.launch_address_mode === 'custom'
        ? i.launch_address_mode
        : 'default',
    laValue: i.launch_address_value ?? '',
    laValid: true,
    env: Object.entries(i.env_overrides ?? {}).map(([key, value]) => ({
      key,
      value,
    })),
  })
  baseSnap.value = snap()
}
watch(
  () => inst.value?.id,
  (v) => v && resetForm(),
  { immediate: true },
)
watch([() => f.home, connErr], ([h, e]) => h && !e && void pr.loadForHome(h))
const saveAct = useAction(async () => {
  const i = inst.value
  if (!i) return undefined
  const name = f.name.trim()
  if (!name) throw new Error('实例名称不能为空')
  if (!envValid.value) throw new Error('请修正环境变量后再保存')
  if (!f.laValid)
    throw new Error(
      '请检查启动地址配置（Tailscale 地址不可用时请手填 100.x.x.x）',
    )
  const port = f.port.trim() ? Number(f.port.trim()) : null
  if (port !== null && (!Number.isInteger(port) || port < 1 || port > 65535))
    throw new Error('端口需在 1–65535 之间，留空表示自动分配')
  const { version_name: _, ...rest } = i
  const inp: DshInstance = {
    ...rest,
    name,
    version_id: f.ver,
    home_id: f.home,
    default_profile: f.prof || null,
    port,
    launch_address_mode: f.laMode === 'default' ? null : f.laMode,
    launch_address_value:
      f.laMode === 'default' ? null : f.laValue.trim() || null,
    env_overrides: envObj(),
  }
  const out = await api.updateInstance(inp, i.host_id)
  await store.refreshInstances()
  Message.success('设置已保存')
  return out
})
async function save() {
  if (!dirty.value) return
  const [curId, sent] = [id.value, snap()]
  if ((await saveAct.run()) && id.value === curId) baseSnap.value = sent
}
const diag = reactive({
  report: null as DoctorReport | null,
  busy: false,
  err: '',
})
const diagKey = c(() =>
  JSON.stringify([
    bindKey.value,
    remote.value,
    activeProf.value,
    inst.value?.env_overrides,
    inst.value?.port,
  ]),
)
let diagSeq = 0
async function runDiag() {
  const i = inst.value
  if (!i || remote.value) return
  const [seq, key] = [++diagSeq, diagKey.value]
  const ok = () => seq === diagSeq && key === diagKey.value
  Object.assign(diag, { report: null, busy: true, err: '' })
  try {
    const ps = await pr.loadForHome(i.home_id)
    if (!ok()) return
    if (!ps)
      throw new Error(pr.profilesError[i.home_id] ?? '读不到这个数据目录的配置')
    const p = runProf.value || preferredProfile(i, ps) || ps[0]
    if (!p)
      throw new Error('这个实例还没有可用的 Profile，先在「数据」页创建配置')
    const res = await api.checkInstanceHealth(i.id, p)
    if (ok()) diag.report = res
  } catch (e) {
    if (ok()) diag.err = String(e)
  } finally {
    if (ok()) diag.busy = false
  }
}
watch(diagKey, () => {
  diagSeq++
  Object.assign(diag, { report: null, err: '', busy: false })
  picker.open = false
  if (tab.value === 'diagnostics') void runDiag()
})
watch(
  tab,
  (t) =>
    t === 'diagnostics' &&
    !diag.report &&
    !diag.err &&
    !diag.busy &&
    void runDiag(),
)
</script>

<template>
  <div class="page detail-page">
    <template v-if="inst">
      <header class="page-head detail-head">
        <div class="page-head-main">
          <button class="page-back" @click="goBack">
            <I name="arrow-left" />返回实例列表
          </button>
          <div class="detail-id">
            <img
              class="dl-avatar"
              :src="avatar"
              width="46"
              height="46"
              alt=""
            />
            <div class="row-main">
              <div class="detail-name-row">
                <h1 class="page-title">{{ inst.name }}</h1>
                <St :state="st.state" :title="stTitle" />
              </div>
              <div class="detail-meta">
                <span>{{ host?.display_name ?? '本机' }}</span
                ><span class="meta-sep">·</span>
                <span class="mono">{{ inst.version_name ?? '未知版本' }}</span
                ><span class="meta-sep">·</span>
                <span>{{ home?.name ?? '未知数据目录' }}</span>
              </div>
            </div>
          </div>
        </div>
        <div class="page-actions" style="padding-top: 2px">
          <B
            v-for="[v, ic, l, a] in headBtns"
            :key="l"
            :v="v"
            :ic="ic"
            :off="a.busy[id]"
            @click="a.run(id)"
            >{{ l }}</B
          >
          <template v-if="st.state === 'starting'">
            <B v="q" off><span class="spinner" />启动中</B>
            <B
              v="q"
              ic="stop"
              :off="act.stop.busy[id]"
              @click="act.stop.run(id)"
              >停止</B
            >
          </template>
          <B
            v-else-if="!headBtns.length"
            v="p"
            ic="play"
            :off="startAct.on"
            @click="requestStart"
            >启动</B
          >
          <M title="更多操作" :size="16" :items="menuItems" />
        </div>
      </header>
      <C
        class="tabs"
        item="tab"
        :items="TABS"
        :cur="tab"
        @pick="tab = $event"
      />
      <div v-if="tab === 'overview'" class="detail-body">
        <N
          v-if="st.state === 'unreachable'"
          k="warn"
          ic="alert"
          t="主机现在连不上"
          :m="
            stTitle ||
            '读不到这个实例的运行状态。等这台机器恢复连接后点「重试」。'
          "
          b="重试"
          :off="act.retry.busy[id]"
          @act="act.retry.run(id)"
        />
        <S t="运行状态">
          <R v-if="remoteAddr" l="远端位置" val
            ><span class="mono conn-value">{{ remoteAddr }}</span></R
          >
          <R :l="remote ? '本机可达的地址' : '地址'" val>
            <template v-if="st.url">
              <span class="mono ellipsis addr">{{ st.url }}</span>
              <button class="icon-btn" title="复制地址" @click="copyUrl">
                <I name="copy" />
              </button>
              <button class="icon-btn" title="打开" @click="act.open.run(id)">
                <I name="external" :size="14" />
              </button>
            </template>
            <span v-else class="muted">{{ remote ? '不可用' : '—' }}</span>
          </R>
          <R v-for="[l, val, sub, cls] in infoRows" :key="l" :l="l" val>
            <span :class="cls">{{ val }}</span
            ><span v-if="sub" class="mono dim">{{ sub }}</span>
          </R>
        </S>
        <S t="机器操作" raw>
          <div class="btn-row">
            <B
              v-for="[ic, l, a] in ops"
              :key="l"
              v="q"
              :ic="ic"
              :sz="14"
              :off="a.busy[id]"
              @click="a.run(id)"
              >{{ l }}</B
            >
          </div>
          <p v-if="connErr || pr.profilesError[f.home]" class="muted sm mt-12">
            {{ connErr || pr.profilesError[f.home] }}
          </p>
        </S>
      </div>
      <div v-else-if="tab === 'settings'" class="detail-body settings-body">
        <div class="surface">
          <R l="名称" val
            ><input
              v-model="f.name"
              class="input name-input"
              placeholder="实例名称"
          /></R>
          <R l="版本" val
            ><a-select v-model="f.ver" :options="verOpts" style="width: 240px"
          /></R>
          <R l="DSH_HOME" val
            ><a-select
              v-model="f.home"
              :options="hmOpts"
              style="width: 300px"
              @change="f.prof = undefined"
          /></R>
          <R l="默认 Profile" val>
            <a-select
              v-model="f.prof"
              :options="profOpts"
              allow-clear
              placeholder="跟随上次使用"
              :loading="!!pr.loadingByHome[f.home]"
              style="width: 240px"
            />
            <span v-if="pr.profilesError[f.home]" class="error-text">{{
              pr.profilesError[f.home]
            }}</span>
          </R>
          <R l="端口" val
            ><input
              v-model="f.port"
              class="input mono port-input"
              inputmode="numeric"
              placeholder="自动分配"
          /></R>
          <LaunchAddressField
            v-model:mode="f.laMode"
            v-model:value="f.laValue"
            v-model:validity="f.laValid"
            :host-id="hid"
            :port="f.port"
          />
          <R l="环境变量覆写" class="env-row">
            <div class="field-value env-field">
              <div v-for="(r, idx) in f.env" :key="idx" class="env-line">
                <input
                  v-model="r.key"
                  class="input mono env-key"
                  :class="envErr(r) && 'is-err'"
                  placeholder="KEY"
                />
                <span class="dim">=</span>
                <input
                  v-model="r.value"
                  class="input mono env-value"
                  placeholder="VALUE"
                />
                <button
                  class="icon-btn"
                  title="删除这一行"
                  @click="f.env.splice(idx, 1)"
                >
                  <I name="close" />
                </button>
                <span v-if="envErr(r)" class="error-text env-error">{{
                  envErr(r)
                }}</span>
              </div>
              <span v-if="!envValid" class="error-text"
                >先修正上面标红的环境变量名</span
              >
              <B
                v="g"
                s
                ic="plus"
                style="align-self: flex-end"
                @click="f.env.push({ key: '', value: '' })"
                >添加变量</B
              >
            </div>
          </R>
        </div>
        <div class="save-bar" :class="dirty && 'is-dirty'">
          <span class="save-hint">{{
            dirty ? '有未保存的改动' : '没有改动'
          }}</span>
          <div class="inline">
            <B v="q" :off="!dirty || saveAct.on" @click="resetForm">还原</B>
            <B
              v="p"
              :off="!dirty || saveAct.on || !envValid || !f.laValid"
              @click="save"
              >保存</B
            >
          </div>
        </div>
        <S t="删除实例" cls="danger-card" style="margin-top: 34px">
          <span class="field-label">删除这个实例</span>
          <B v="ds" ic="trash" @click="act.confirmDelete(inst)">删除实例</B>
        </S>
      </div>
      <div v-else-if="tab === 'plugins'" class="detail-body">
        <PluginPanel :key="bindKey" :instance="inst" />
      </div>
      <S v-else t="依赖自检" raw class="detail-body">
        <template v-if="!remote" #actions
          ><B v="q" s ic="refresh" :off="diag.busy" @click="runDiag"
            >重新检查</B
          ></template
        >
        <div
          v-if="remote || diag.busy || (!diag.err && !diag.report)"
          class="surface pad muted"
        >
          {{
            remote
              ? '远程实例未执行依赖自检。'
              : diag.busy
                ? '正在检查…'
                : '还没有运行自检。'
          }}
        </div>
        <N
          v-else-if="diag.err"
          k="danger"
          ic="alert"
          t="自检未能完成"
          :m="diag.err"
        />
        <N
          v-else-if="diag.report && !diag.report.findings.length"
          k="ok"
          ic="check"
          t="没有发现异常"
          :m="`这个实例（${diag.report.profile}）的依赖完整。`"
        />
        <div v-else-if="diag.report" class="surface">
          <div
            v-for="(fd, idx) in diag.report.findings"
            :key="idx"
            class="list-row"
          >
            <span class="tag" :class="fd.level === 'error' ? 'td' : 'tw'">{{
              fd.level === 'error' ? '错误' : '警告'
            }}</span>
            <div class="row-main">
              <span class="field-label">{{ fd.message }}</span
              ><span class="row-meta mono">{{ fd.code }}</span>
            </div>
          </div>
        </div>
      </S>
    </template>
    <div v-else-if="!store.loaded" class="surface pad muted">正在读取实例…</div>
    <E
      v-else
      ic="instance"
      t="找不到这个实例"
      d="它可能已经被删除。返回实例列表看看还有哪些实例。"
      b="返回实例列表"
      @act="goBack"
    />
    <PP
      v-model:visible="picker.open"
      :instance="inst ?? null"
      :profiles="picker.profs"
      @pick="(p) => void startAct.run(p)"
    />
  </div>
</template>
