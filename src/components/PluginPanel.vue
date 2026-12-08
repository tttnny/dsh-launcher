<script setup lang="ts">
import { computed as c, onBeforeUnmount, onMounted, reactive, watch } from 'vue'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import { LOCAL_HOST_ID, type BundleItem, type ChangeOutcome } from '@/api/types'
import type { DshInstance, PluginView } from '@/api/types'
import { useLauncherStore } from '@/stores/launcher'
import {
  confirm,
  preferredProfile,
  useAction,
  useProfiles,
} from '@/composables'
import { I, B, N } from '@/components/ui'

const props = defineProps<{ instance: DshInstance }>()
const store = useLauncherStore()
const { loadForHome } = useProfiles()
const s = reactive({
  view: null as PluginView | null,
  loading: false,
  loadErr: '',
  profList: [] as string[],
  profLoaded: false,
  profErr: '',
  shippedOpen: false,
  restartId: null as string | null,
  pending: {} as Record<string, boolean>,
})
let reqSeq = 0
const inst = c(() => props.instance)
const st = c(() => store.statusOf(inst.value.id))
const connErr = c(() =>
  store.hostUnavailable(inst.value.host_id ?? LOCAL_HOST_ID),
)
const mode = c(() => s.view?.mode ?? '')
const managed = c(() => mode.value === 'managed')
const bundles = c(() => s.view?.bundles ?? [])
const own = c(() => bundles.value.filter((b) => b.removable))
const shipped = c(() => bundles.value.filter((b) => !b.removable))
const locked = c(() => Object.keys(s.pending).length > 0)
const needRestart = c(
  () => mode.value === 'adopted' && st.value.state === 'running',
)
const profile = c(() =>
  (st.value.state === 'running' || st.value.state === 'starting') &&
  st.value.profile
    ? st.value.profile
    : s.profLoaded
      ? (preferredProfile(inst.value, s.profList) ?? s.profList[0] ?? '')
      : (inst.value.default_profile ?? inst.value.last_profile ?? ''),
)
async function load(force = false, keepView = false) {
  const req = ++reqSeq
  Object.assign(s, {
    loadErr: '',
    profErr: '',
    ...(keepView ? {} : { view: null }),
  })
  if (st.value.state === 'starting')
    return ((s.view = null), (s.loading = false))
  if (!force && connErr.value)
    return ((s.view = null), (s.loading = false), (s.loadErr = connErr.value))
  s.loading = true
  try {
    const list = await loadForHome(inst.value.home_id)
    if (req !== reqSeq) return
    list
      ? Object.assign(s, { profList: list, profLoaded: true })
      : (s.profErr = '读不到这个数据目录的配置')
    if (!profile.value) return
    const res = await api.listPlugins(
      inst.value.home_id,
      profile.value,
      inst.value.id,
    )
    if (req === reqSeq) s.view = res
  } catch (e) {
    if (req === reqSeq) s.loadErr = String(e)
  } finally {
    if (req === reqSeq) s.loading = false
  }
}
onMounted(() => void load())
onBeforeUnmount(() => reqSeq++)
watch(
  [
    c(() =>
      store
        .instancesOfHome(inst.value.home_id)
        .map((i) => {
          const x = store.statusOf(i.id)
          return `${i.id}:${x.state}:${x.profile ?? ''}:${!!(x.url || x.remote_url)}`
        })
        .join('|'),
    ),
    connErr,
  ],
  () => void load(),
)
const fixAct = useAction(async () => {
  const id = inst.value.id
  if (st.value.state === 'starting') return false
  if (st.value.state === 'unreachable' || mode.value === 'unreachable')
    await api.refreshInstanceStatus(id)
  else if (needRestart.value) await api.restartInstance(id)
  else if (st.value.state !== 'running') {
    if (!profile.value)
      throw new Error('这个数据目录还没有 Profile，先在「数据」页创建配置')
    await api.startInstance(id, profile.value)
  }
  return true
})
const runFix = () => void fixAct.run().then((ok) => ok === true && load(true))
const fixLbl = c(() =>
  needRestart.value
    ? '重启实例'
    : mode.value === 'unreachable' ||
        st.value.state === 'unreachable' ||
        st.value.state === 'running'
      ? '重试'
      : '启动实例',
)
const banTitle = c(() =>
  mode.value === 'unreachable'
    ? '主机不可达'
    : mode.value === 'adopted'
      ? '需要重启实例'
      : st.value.state === 'running'
        ? '补丁层管理尚未就绪'
        : '实例没有在运行',
)
const nameOf = (id?: string | null) =>
  id ? (store.instanceById(id)?.name ?? id) : ''
const responder = c(() =>
  s.view?.instanceId && s.view.instanceId !== inst.value.id
    ? nameOf(s.view.instanceId)
    : '',
)
const restartAct = useAction(
  async (id: string) => (
    await api.restartInstance(id),
    s.restartId === id && (s.restartId = null)
  ),
  { success: () => '已重启提供补丁层管理的实例' },
)
const noRestart = c(
  () =>
    !s.restartId ||
    store.statusOf(s.restartId).state !== 'running' ||
    restartAct.on,
)
function report(o: ChangeOutcome, verb: string, name: string) {
  if (o.changed && o.application === 'restart-required') {
    s.restartId = o.instanceId ?? null
    if (!s.restartId)
      return Message.warning('改动需要重启后生效，未能确认处理改动的实例')
  }
  const d = o.diagnostic?.trim()
  if (!o.changed) return Message.warning(d ? `未能改动：${d}` : '未能改动')
  const a = o.application
  if (a === 'applied') Message.success(`${verb}补丁层「${name}」`)
  else if (a === 'restart-required')
    Message.success(`${verb}补丁层「${name}」，需重启实例后生效`)
  else if (a === 'overridden')
    Message.warning('已被更高优先级的层覆盖，本次改动不生效')
  else if (a === 'cancelled') Message.info('已取消')
  else if (a === 'failed')
    Message.warning(d ? `改动已记录但未能生效：${d}` : '改动已记录但未能生效')
  else Message.warning(`实例返回了未知结果：${a}`)
}
async function mutate(
  b: BundleItem,
  verb: string,
  op: () => Promise<ChangeOutcome>,
) {
  s.pending[b.name] = true
  try {
    report(await op(), verb, b.title?.trim() || b.name)
  } catch (e) {
    Message.error(String(e))
  } finally {
    await load(false, true)
    delete s.pending[b.name]
  }
}
const arg = (b: BundleItem) => ({
  homeId: inst.value.home_id,
  profile: profile.value,
  instanceId: inst.value.id,
  name: b.name,
})
const onToggle = (b: BundleItem, v: unknown) =>
  mutate(b, '已更新', () =>
    api.setBundleEnabled({ ...arg(b), enabled: v === true }),
  )
const askRm = (b: BundleItem) =>
  confirm(
    `移除补丁层「${b.title?.trim() || b.name}」？`,
    '它带来的条目与配置会一起消失，这个 Profile 也不再依赖该包。本地 link 指向的源码目录不受影响。',
    '移除',
    () => mutate(b, '已移除', () => api.removeBundle(arg(b))),
    true,
  )
const groups = c(() =>
  managed.value
    ? [
        { items: own.value, tone: 'own' },
        {
          items: s.shippedOpen ? shipped.value : [],
          tone: 'shipped',
          toggle: true,
        },
      ]
    : [{ items: bundles.value, tone: 'own' }],
)
const roTip = (b: BundleItem) =>
  b.readOnlyReason === 'management-required'
    ? '这个补丁层撑着 DSH 自己的插件管理，只能停用，不能移除'
    : undefined
</script>

<template>
  <section class="section plugin-panel">
    <div v-if="st.state === 'starting'" class="surface pad muted" role="status">
      实例正在启动，启动后会自动读取插件。
    </div>
    <div v-else-if="s.loading && !s.view" class="surface pad muted">
      正在读取插件…
    </div>
    <N
      v-else-if="(s.profErr && !s.view) || s.loadErr"
      k="danger"
      ic="alert"
      :t="s.loadErr ? '读不到插件列表' : '读不到这个数据目录的配置'"
      :m="s.loadErr || s.profErr"
      b="重试"
      @act="load(true)"
    />
    <N
      v-else-if="!s.loading && !s.view && !profile"
      k="info"
      ic="profile"
      t="这个数据目录还没有 Profile"
    />
    <template v-else>
      <N
        v-if="s.view && !managed && !s.loading"
        :k="mode === 'unreachable' ? 'warn' : 'info'"
        ic="alert"
        :t="banTitle"
      >
        <B v="q" s ic="refresh" :off="fixAct.on" @click="runFix">{{
          fixLbl
        }}</B>
      </N>
      <div v-if="managed && responder" class="notice notice--info">
        <span>由实例「{{ responder }}」提供补丁层管理。</span>
      </div>
      <N
        v-if="s.restartId"
        k="info"
        ic="restart"
        :t="`请重启实例「${nameOf(s.restartId)}」以应用补丁层改动。`"
        b="重启实例"
        :off="noRestart"
        @act="restartAct.run(s.restartId)"
      >
        <button class="icon-btn" title="关闭" @click="s.restartId = null">
          <I name="close" :size="12" />
        </button>
      </N>
      <template v-if="managed || bundles.length">
        <div class="section-head">
          <span class="section-title">{{
            managed ? '补丁层' : '这个 Profile 装了什么'
          }}</span>
        </div>
        <div class="surface">
          <template v-if="managed">
            <div class="group-head">
              你添加的<span class="group-count tnum">{{ own.length }}</span>
            </div>
            <div v-if="!own.length" class="group-empty">
              没有你自己添加的补丁层
            </div>
          </template>
          <template v-for="g in groups" :key="g.tone">
            <button
              v-if="g.toggle && shipped.length"
              class="group-head is-toggle"
              @click="s.shippedOpen = !s.shippedOpen"
            >
              <I
                name="chevron-down"
                class="group-chev"
                :class="s.shippedOpen && 'is-open'"
              />随 DSH 发布<span class="group-count tnum">{{
                shipped.length
              }}</span>
            </button>
            <div
              v-for="b in g.items"
              :key="b.name"
              class="list-row bundle-row"
              :class="`is-${g.tone}`"
            >
              <span
                class="bundle-dot"
                :class="{ 'is-on': b.enabled, 'is-bad': !!b.errorCode }"
              />
              <div class="row-main">
                <div class="row-title">
                  <span
                    class="ellipsis bundle-name"
                    :class="!b.title?.trim() && 'mono'"
                    >{{ b.title?.trim() || b.name }}</span
                  >
                  <span v-if="b.version" class="tag mono">{{ b.version }}</span>
                  <span v-if="roTip(b)" class="tag" :title="roTip(b)"
                    >DSH 自身依赖</span
                  >
                  <span v-if="b.availability === 'missing'" class="tag tw"
                    >包文件读不到</span
                  >
                  <span
                    v-else-if="b.errorCode"
                    class="tag tw"
                    :title="b.errorCode"
                    >加载失败</span
                  >
                </div>
              </div>
              <div class="row-actions">
                <a-switch
                  :model-value="b.enabled"
                  :loading="!!s.pending[b.name]"
                  :disabled="!managed || locked"
                  size="small"
                  @change="(v) => onToggle(b, v)"
                />
                <B
                  v-if="managed && b.removable"
                  v="d"
                  s
                  ic="trash"
                  :off="s.pending[b.name] || locked"
                  @click="askRm(b)"
                  >移除</B
                >
              </div>
            </div>
          </template>
        </div>
      </template>
    </template>
  </section>
</template>
