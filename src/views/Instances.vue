<script setup lang="ts">
import { computed as c, reactive, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import {
  LOCAL_HOST_ID,
  type DshInstance,
  type DshInstanceView,
} from '@/api/types'
import { useLauncherStore } from '@/stores/launcher'
import {
  preferredProfile,
  useAction,
  useCopy,
  useInstanceActions,
  useProfiles,
} from '@/composables'
import { I, B, C, H, E, M, N, St, PP, type MenuItem } from '@/components/ui'
import avatar from '@/assets/launcher-icon.png'

const zhColl = new Intl.Collator('zh-Hans-CN')
const [store, router, route] = [useLauncherStore(), useRouter(), useRoute()]
const { loadForHome, profilesError } = useProfiles()
const { copy, copyInstanceAddress } = useCopy()
const act = useInstanceActions()
const search = ref('')
const hostFilter = ref(store.allHosts ? 'all' : store.currentHostId)
const picker = reactive({
  open: false,
  inst: null as DshInstance | null,
  profs: [] as string[],
})
const focused = reactive<Record<string, boolean>>({})
watch(
  () => (typeof route.query.focus === 'string' ? route.query.focus : ''),
  (v) => v && (focused[v] = true),
  { immediate: true },
)
const hosts = c(() => store.enabledHosts)
const envOk = c(
  () =>
    store.runtime === null ||
    (!!store.runtime.node?.installed && !!store.runtime.pnpm?.installed),
)
const hostChips = c(() => [
  ['all', '全部机器'] as const,
  ...hosts.value.map((h) => [h.id, h.display_name] as const),
])
function pickHost(id: string) {
  hostFilter.value = id
  store.setAllHosts(id === 'all')
  if (id !== 'all') void store.selectHost(id)
}
watch(
  hosts,
  (list) =>
    hostFilter.value !== 'all' &&
    !list.some((h) => h.id === hostFilter.value) &&
    pickHost('all'),
)
const filtered = c(() => {
  const q = search.value.trim().toLowerCase()
  return store.enabledInstances
    .filter(
      (i) =>
        (hostFilter.value === 'all' ||
          (i.host_id ?? LOCAL_HOST_ID) === hostFilter.value) &&
        (!q ||
          i.name.toLowerCase().includes(q) ||
          i.id.toLowerCase().includes(q) ||
          !!i.version_name?.toLowerCase().includes(q)),
    )
    .sort((a, b) => zhColl.compare(a.name, b.name))
})
const groups = c(() => {
  if (hostFilter.value !== 'all')
    return [{ key: hostFilter.value, label: null, items: filtered.value }]
  const map = new Map(
    hosts.value.map((h) => [
      h.id,
      { key: h.id, label: h.display_name, items: [] as DshInstanceView[] },
    ]),
  )
  for (const i of filtered.value) {
    const k = i.host_id ?? LOCAL_HOST_ID
    const g = map.get(k)
    g
      ? g.items.push(i)
      : map.set(k, {
          key: k,
          label: k === LOCAL_HOST_ID ? '本机' : k,
          items: [i],
        })
  }
  return [...map.values()].filter((g) => g.items.length > 0)
})
const goDetail = (id: string) =>
  void router.push({ name: 'instance-detail', params: { id } })
const st = (id: string) => store.statusOf(id)
const rowBusy = (id: string) =>
  !!(act.open.busy[id] || act.stop.busy[id] || act.restart.busy[id])
const onRowClick = (id: string, e: MouseEvent) =>
  !(e.target as HTMLElement | null)?.closest(
    'button, a, input, .arco-dropdown',
  ) && goDetail(id)
async function onOpen(id: string) {
  if (
    (await act.open.run(id)) !== undefined &&
    store.settings.last_instance_id !== id
  )
    void api
      .updateSettings({ last_instance_id: id })
      .then((s) => (store.settings = s))
}
function rowMenu(i: DshInstanceView): MenuItem[] {
  const s = st(i.id)
  const rem = !store.hostById(i.host_id)?.builtin
  return [
    ...(s.state === 'running' || s.state === 'starting'
      ? [{ icon: 'stop', label: '停止', run: () => act.stop.run(i.id) }]
      : []),
    { icon: 'terminal', label: '打开终端', run: () => act.terminal.run(i.id) },
    { icon: 'log', label: '查看日志', run: () => act.log.run(i.id) },
    ...(s.url
      ? [
          {
            icon: 'copy',
            label: '复制地址',
            run: () => copyInstanceAddress(i.id),
          },
        ]
      : []),
    rem
      ? {
          icon: 'copy',
          label: '复制数据目录',
          run: () =>
            copy(store.homeById(i.home_id)?.path ?? '', '数据目录路径已复制'),
        }
      : { icon: 'folder', label: '打开数据目录', run: () => act.dir.run(i.id) },
    { icon: 'settings', label: '实例设置', run: () => goDetail(i.id) },
    { icon: 'copy', label: '复制实例', run: () => openNew(i) },
    {
      icon: 'trash',
      label: '删除实例',
      danger: true,
      run: () => act.confirmDelete(i),
    },
  ]
}
const nf = reactive({
  open: false,
  host: store.currentHostId,
  ver: undefined as string | undefined,
  home: undefined as string | undefined,
  name: '',
  loadingHost: null as string | null,
})
let nfSeq = 0
const nfConnErr = c(() => store.hostUnavailable(nf.host))
const nfLoading = c(
  () =>
    !nfConnErr.value &&
    (nf.loadingHost === nf.host || !!store.resourceReadsByHost[nf.host]),
)
const nfVers = c(() => store.versionsByHost[nf.host] ?? [])
const nfHomes = c(() => store.homesByHost[nf.host] ?? [])
const nfErr = c(
  () =>
    store.versionErrors[nf.host] ||
    store.homeErrors[nf.host] ||
    nfConnErr.value,
)
const nfReady = c(
  () =>
    !nfLoading.value &&
    !nfErr.value &&
    nfVers.value.length > 0 &&
    nfHomes.value.length > 0,
)
const nfValid = c(
  () =>
    !!nf.name.trim() &&
    nfReady.value &&
    nfVers.value.some((v) => v.id === nf.ver) &&
    nfHomes.value.some((h) => h.id === nf.home),
)
const nfHostOpts = c(() =>
  hosts.value.map((h) => ({ value: h.id, label: h.display_name })),
)
const nfVerOpts = c(() =>
  nfVers.value.map((v) => ({ value: v.id, label: v.version })),
)
const nfHomeOpts = c(() =>
  nfHomes.value.map((h) => ({ value: h.id, label: `${h.name} — ${h.path}` })),
)
async function loadNfHost() {
  const [id, req] = [nf.host, ++nfSeq]
  nf.loadingHost = id
  await store
    .loadHostResources(id)
    .finally(() => req === nfSeq && (nf.loadingHost = null))
}
function uniqueName(base: string) {
  const used = new Set(store.instancesOfHost(nf.host).map((i) => i.name))
  if (!used.has(base)) return base
  let n = 2
  while (used.has(`${base} ${n}`)) n++
  return `${base} ${n}`
}
const loadNfIfNeeded = () =>
  !nfErr.value &&
  !nfLoading.value &&
  (!store.versionsByHost[nf.host] || !store.homesByHost[nf.host]) &&
  void loadNfHost()
function chooseNfHost(id: string) {
  if (nf.host === id) return
  nf.host = id
  Object.assign(nf, {
    ver: nfVers.value[0]?.id,
    home: nfHomes.value[0]?.id,
    name: uniqueName('新实例'),
  })
  loadNfIfNeeded()
}
function openNew(i?: DshInstance) {
  nf.host = i ? (i.host_id ?? LOCAL_HOST_ID) : store.currentHostId
  Object.assign(nf, {
    open: true,
    ver: i?.version_id ?? nfVers.value[0]?.id,
    home: i?.home_id ?? nfHomes.value[0]?.id,
    name: uniqueName(i ? `${i.name} 副本` : '新实例'),
  })
  loadNfIfNeeded()
}
watch(nfVers, (l) => (nf.ver ??= l[0]?.id))
watch(nfHomes, (l) => (nf.home ??= l[0]?.id))
const createAct = useAction(
  () => api.createInstance(nf.name.trim(), nf.ver!, nf.home!, nf.host),
  { success: () => '实例已创建' },
)
async function onCreate() {
  const inst = nfValid.value ? await createAct.run() : undefined
  if (!inst) return
  nf.open = false
  await store.refreshInstances()
  goDetail(inst.id)
}
const goFromDlg = (path: string) => (
  void store.selectHost(nf.host),
  (nf.open = false),
  void router.push(path)
)
const goInstall = () => void router.push('/install')
const goLocal = () => (
  void store.selectHost(LOCAL_HOST_ID),
  void router.push(`/machines/${LOCAL_HOST_ID}`)
)
async function startWith(i: DshInstance, prof: string) {
  try {
    await api.startInstance(i.id, prof)
    if (store.settings.last_instance_id !== i.id)
      store.settings = await api.updateSettings({ last_instance_id: i.id })
    Message.success(`正在启动「${i.name}」`)
  } catch (e) {
    Message.error(String(e))
  }
}
async function startInst(i: DshInstance) {
  const list = await loadForHome(i.home_id, true)
  if (!list)
    return Message.error(
      `读取配置失败：${profilesError[i.home_id] ?? '请稍后重试'}`,
    )
  const cur = store.instanceById(i.id)
  if (!cur || cur.home_id !== i.home_id) return
  const prof = preferredProfile(cur, list)
  if (!prof && list.length > 1)
    return void Object.assign(picker, { inst: i, profs: list, open: true })
  if (!prof)
    return Message.warning(
      '这个数据目录里没有可用的 Profile，请先在「数据」页创建一个',
    )
  await startWith(i, prof)
}
async function onPick(prof: string) {
  if (!picker.inst) return
  await startWith(picker.inst, prof)
  picker.inst = null
}
</script>

<template>
  <div class="page">
    <H title="实例">
      <template #actions>
        <B v="q" ic="download" :sz="14" @click="goInstall">安装版本</B>
        <B v="p" ic="plus" :sz="14" @click="openNew()">新建实例</B>
      </template>
    </H>
    <div
      v-if="!envOk && store.enabledInstances.length"
      class="notice notice--warn ai-c mb-14"
    >
      <span class="notice-title">本机环境未就绪</span
      ><B v="q" s @click="goLocal">检查环境</B>
    </div>
    <div v-if="!store.enabledInstances.length" class="surface">
      <div v-if="!envOk" class="startup-note">
        <span class="notice-title">本机环境未就绪</span
        ><B v="q" s @click="goLocal">检查环境</B>
      </div>
      <E
        ic="instance"
        t="还没有 DSH 实例"
        d="安装一个 DSH 版本，安装完成后会自动创建第一个实例。"
      >
        <B v="p" ic="download" :sz="14" @click="goInstall"
          >安装第一个 DSH 版本</B
        >
        <B v="q" @click="openNew()">新建实例</B>
      </E>
    </div>
    <template v-else>
      <div class="board-toolbar">
        <C
          v-if="hosts.length > 1"
          class="host-chips"
          :items="hostChips"
          :cur="hostFilter"
          @pick="pickHost"
        />
        <div class="spacer" />
        <label class="search-box">
          <I name="search" :size="14" />
          <input v-model="search" class="search-input" placeholder="搜索实例" />
          <button
            v-if="search"
            class="icon-btn search-clear"
            @click="search = ''"
          >
            <I name="close" :size="12" />
          </button>
        </label>
      </div>
      <div v-if="!filtered.length" class="surface">
        <E
          ic="search"
          t="没有匹配的实例"
          d="换个关键词，或者切换到「全部机器」。"
        />
      </div>
      <section v-for="g in groups" v-else :key="g.key" class="instance-group">
        <div v-if="g.label" class="group-head">
          <span class="group-title">{{ g.label }}</span
          ><span class="group-count mono">{{ g.items.length }}</span>
        </div>
        <div class="surface">
          <div
            v-for="i in g.items"
            :key="i.id"
            class="instance-row"
            :class="{
              'is-live': st(i.id).state === 'running',
              'is-focus': focused[i.id],
            }"
            @click="onRowClick(i.id, $event)"
          >
            <img
              class="dl-avatar"
              :src="avatar"
              width="32"
              height="32"
              alt=""
            />
            <div class="row-main">
              <div class="row-title">
                <St :state="st(i.id).state" dot-only />
                <span class="ellipsis inst-name" :title="i.name">{{
                  i.name
                }}</span>
              </div>
              <div class="row-meta">
                <span class="ellipsis mono" :title="i.version_id">{{
                  i.version_name ?? '未知版本'
                }}</span>
              </div>
            </div>
            <div class="row-actions" @click.stop>
              <template v-if="st(i.id).state === 'running'">
                <B v="q" :off="rowBusy(i.id)" @click="act.restart.run(i.id)"
                  >重启</B
                >
                <B v="r" :off="rowBusy(i.id)" @click="onOpen(i.id)">打开</B>
              </template>
              <B v-else-if="st(i.id).state === 'starting'" v="q" off
                ><span class="spinner" />启动中</B
              >
              <B
                v-else-if="st(i.id).state === 'unreachable'"
                v="q"
                :off="act.retry.busy[i.id]"
                @click="act.retry.run(i.id)"
                >重试</B
              >
              <B v-else v="p" @click="startInst(i)">启动</B>
              <M title="更多操作" :size="16" :items="rowMenu(i)" />
            </div>
          </div>
        </div>
      </section>
    </template>
    <a-modal v-model:visible="nf.open" width="480px" title="新建实例">
      <div v-if="hosts.length > 1" class="field">
        <label class="field-label">机器</label>
        <a-select
          :model-value="nf.host"
          :options="nfHostOpts"
          style="width: 100%"
          @change="(v) => chooseNfHost(String(v))"
        />
      </div>
      <N
        v-if="nfErr && !nfLoading"
        k="warn"
        t="读不到这台机器的资源"
        :m="nfErr"
        b="重新读取"
        bb
        @act="loadNfHost"
      />
      <div v-if="nfLoading" class="notice notice--info">
        正在读取这台机器的资源…
      </div>
      <template v-else-if="!nfErr">
        <N
          v-if="!nfVers.length"
          k="info"
          t="这台机器还没有安装 DSH 版本"
          m="先安装一个版本，安装完成后会自动创建它专用的数据目录和第一个实例。"
          b="去安装"
          bb
          p
          @act="goFromDlg('/install')"
        />
        <template v-else>
          <div class="field">
            <label class="field-label">DSH 版本</label>
            <a-select
              v-model="nf.ver"
              :options="nfVerOpts"
              style="width: 100%"
            />
          </div>
          <N
            v-if="!nfHomes.length"
            k="info"
            t="这台机器还没有数据目录"
            m="实例需要绑定一个 DSH_HOME 来保存会话、凭据和配置。"
            b="去创建数据目录"
            bb
            p
            @act="goFromDlg('/data')"
          />
          <div v-else class="field">
            <label class="field-label">数据目录（DSH_HOME）</label>
            <a-select
              v-model="nf.home"
              :options="nfHomeOpts"
              style="width: 100%"
            />
          </div>
          <div class="field">
            <label class="field-label">实例名称</label>
            <input
              v-model="nf.name"
              class="input"
              placeholder="例如：主实例"
              @keydown.enter="onCreate"
            />
          </div>
        </template>
      </template>
      <template #footer>
        <div class="dialog-footer">
          <B v="q" @click="nf.open = false">取消</B>
          <B
            v-if="nfReady"
            v="p"
            :off="!nfValid || createAct.on"
            @click="onCreate"
            >创建实例</B
          >
        </div>
      </template>
    </a-modal>
    <PP
      v-model:visible="picker.open"
      :instance="picker.inst"
      :profiles="picker.profs"
      @pick="onPick"
    />
  </div>
</template>
