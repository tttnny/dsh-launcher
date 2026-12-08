<script setup lang="ts">
import { computed as c, onMounted, reactive, ref, useId, watch } from 'vue'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import { confirm, useAction, useCopy, useProfiles } from '@/composables'
import { useLauncherStore } from '@/stores/launcher'
import type { DshHome } from '@/api/types'
import { B, C, M, H, E, N, type MenuItem } from '@/components/ui'

const store = useLauncherStore()
const { copy } = useCopy()
const pr = useProfiles()
const fid = useId()
const hid = c(() => store.currentHostId)
const hostItems = c(() =>
  store.enabledHosts.map((h) => [h.id, h.display_name] as const),
)
const remote = c(() => store.currentHost?.builtin === false)
const connErr = c(() => store.hostUnavailable(hid.value))
const homeErr = c(
  () => store.homeError || (!store.homesByHost[hid.value] ? connErr.value : ''),
)
const homesLoading = c(
  () =>
    !store.loaded ||
    (!homeErr.value && store.homesByHost[hid.value] === undefined),
)
const selId = ref<string>()
const selHome = c(() => store.homes.find((h) => h.id === selId.value) ?? null)
const homeInsts = c(() =>
  selHome.value ? store.instancesOfHome(selHome.value.id) : [],
)
const usedBy = (id: string) => store.instancesOfHome(id).length
const dlg = reactive({ open: false, name: '', path: '' })
const hValid = c(() => !!dlg.name.trim() && !!dlg.path.trim())
watch(
  () => dlg.open,
  (v) => v && ((dlg.name = ''), (dlg.path = '')),
)
const addHome = useAction(
  (h: string, n: string, p: string) => api.createHome(n, p, h),
  { success: () => '数据目录已创建' },
)
async function pickDir() {
  if (!api.isTauri)
    return Message.info('浏览器预览不支持系统目录选择，请手动输入路径')
  await import('@tauri-apps/plugin-dialog')
    .then((m) => m.open({ directory: true, multiple: false }))
    .then(
      (d) => typeof d === 'string' && (dlg.path = d),
      (e) => Message.error(String(e)),
    )
}
async function onCreateHome() {
  const h = hValid.value
    ? await addHome.run(hid.value, dlg.name.trim(), dlg.path.trim())
    : undefined
  if (!h) return
  await store.refreshHomes(hid.value)
  selId.value = h.id
  dlg.open = false
}
watch(
  [hid, () => store.homes],
  () =>
    (!selId.value || !store.homes.some((h) => h.id === selId.value)) &&
    (selId.value = store.homes[0]?.id),
  { immediate: true },
)
onMounted(() => {
  const id = hid.value
  if (
    !store.homesByHost[id] &&
    !store.homeErrors[id] &&
    !store.homeReadsByHost[id]
  )
    void store.loadHostResources(id, false, 'homes')
})
const dirAct = useAction((id: string) => api.openHomeDirectory(id), {
  key: (id) => id,
  success: (p) => `已打开目录：${p}`,
})
const rmHome = useAction(
  async (id: string, name: string) => (
    await api.removeHome(id, hid.value),
    pr.invalidateHome(id),
    await store.refreshHomes(hid.value),
    name
  ),
  { key: (id) => id, success: (n) => `已移除数据目录「${n}」` },
)
const homeMenu = (h: DshHome): MenuItem[] => [
  remote.value
    ? { icon: 'copy', label: '复制路径', run: () => copy(h.path, '已复制路径') }
    : { icon: 'folder', label: '打开目录', run: () => dirAct.run(h.id) },
  {
    icon: 'trash',
    label: '移除',
    disabled: usedBy(h.id) > 0,
    run: () =>
      confirm(
        `移除数据目录「${h.name}」？`,
        `只删除启动器里的这条记录，磁盘上「${h.path}」里的文件和会话都不会动。`,
        '移除',
        () => rmHome.run(h.id, h.name),
        true,
      ),
  },
]
const profiles = c(() => pr.profilesByHome[selId.value ?? ''] ?? [])
const profBusy = c(
  () => !connErr.value && !!pr.loadingByHome[selId.value ?? ''],
)
const profErr = c(
  () => connErr.value || pr.profilesError[selId.value ?? ''] || '',
)
const ed = ref<{
  mode: 'add' | 'rename' | 'copy'
  target?: string
  value: string
} | null>(null)
const loadProfs = (fresh = false) =>
  selId.value ? pr.loadForHome(selId.value, fresh) : Promise.resolve(undefined)
const retryProfs = () =>
  selId.value && (pr.invalidateHome(selId.value), void loadProfs())
watch(selId, () => (ed.value = null))
watch([selId, connErr], ([, e]) => !e && void loadProfs(true), {
  immediate: true,
})
type ProfMode = 'add' | 'rename' | 'copy' | 'del'
const profAct = useAction(
  async (m: ProfMode, h: string, a: string, b = '') =>
    m === 'add'
      ? ([await api.createProfile(h, a), `Profile「${a}」已创建`] as const)
      : m === 'rename'
        ? ([await api.renameProfile(h, a, b), 'Profile 已重命名'] as const)
        : m === 'copy'
          ? ([await api.copyProfile(h, a, b), `已复制为「${b}」`] as const)
          : (await api.deleteProfile(h, a),
            [a, `Profile「${a}」已删除`] as const),
  {
    key: (m: ProfMode, _: string, a: string, _b?: string) =>
      m === 'add' ? '*' : a,
    success: ([, m]) => m,
  },
)
const usersByProfile = c(() => {
  const m = new Map<string, typeof homeInsts.value>()
  for (const i of homeInsts.value) {
    for (const n of [i.default_profile, i.last_profile]) {
      if (!n) continue
      const arr = m.get(n)
      if (!arr) m.set(n, [i])
      else if (!arr.includes(i)) arr.push(i)
    }
  }
  return m
})
const runImpactByProfile = c(() => {
  const m = new Map<string, string[]>()
  for (const i of homeInsts.value) {
    const s = store.statusOf(i.id)
    if ((s.state === 'starting' || s.state === 'running') && s.profile) {
      const arr = m.get(s.profile)
      arr ? arr.push(i.name) : m.set(s.profile, [i.name])
    }
  }
  const out = new Map<string, string>()
  for (const [p, names] of m)
    out.set(
      p,
      `实例「${names.join('」「')}」正在使用这个 Profile。请先停止这些实例，再重命名或删除。`,
    )
  return out
})
const splitUsers = (n: string) => [
  homeInsts.value.filter((i) => i.default_profile === n),
  homeInsts.value.filter(
    (i) => i.default_profile !== n && i.last_profile === n,
  ),
]
const usersOf = (n: string) => usersByProfile.value.get(n) ?? []
const runImpact = (n: string) => runImpactByProfile.value.get(n) ?? ''
const warnRun = (n: string) => {
  const m = runImpact(n)
  return m ? (Message.warning(m), true) : false
}
const openEd = (mode: 'add' | 'rename' | 'copy', target?: string) =>
  !(mode === 'rename' && target && warnRun(target)) &&
  (ed.value = {
    mode,
    target,
    value: mode === 'copy' ? `${target}-copy` : (target ?? ''),
  })
async function submitEd() {
  const [cur, h] = [ed.value, selId.value]
  const val = cur?.value.trim() ?? ''
  if (!cur || !h || !val || (cur.mode === 'rename' && cur.target === val))
    return void (cur?.mode !== 'add' && (ed.value = null))
  if (cur.mode === 'rename' && cur.target && warnRun(cur.target)) return
  const res =
    cur.mode === 'add'
      ? await profAct.run('add', h, val)
      : await profAct.run(cur.mode, h, cur.target!, val)
  if (res === undefined) return
  pr.invalidateHome(h)
  if (cur.mode === 'rename') await store.refreshInstances()
  ed.value = null
  await loadProfs()
}
function onDelProf(name: string) {
  const h = selId.value
  if (!h || warnRun(name)) return
  const [defs, lasts] = splitUsers(name).map((xs) => xs.map((i) => i.name))
  const parts = [
    defs.length && `实例「${defs.join('」「')}」默认使用它`,
    lasts.length && `实例「${lasts.join('」「')}」上次使用它`,
  ].filter(Boolean)
  const impact = parts.length
    ? `删除后，${parts.join('，')}，这些实例需要重新选择 Profile。`
    : '当前没有实例使用这个 Profile。'
  confirm(
    `删除 Profile「${name}」？`,
    `从数据目录「${selHome.value?.name ?? ''}」删除这个 Profile。${impact}会话数据仍保留在数据目录里，删除后不可恢复。`,
    '删除',
    async () => {
      if (warnRun(name) || (await profAct.run('del', h, name)) === undefined)
        return
      pr.invalidateHome(h)
      await store.refreshInstances()
      await loadProfs()
    },
    true,
  )
}
const profMenu = (p: string): MenuItem[] => {
  const disabled = !!profAct.busy[p]
  return [
    {
      icon: 'settings',
      label: '重命名',
      disabled,
      run: () => openEd('rename', p),
    },
    { icon: 'copy', label: '复制', disabled, run: () => openEd('copy', p) },
    { icon: 'trash', label: '删除', disabled, run: () => onDelProf(p) },
  ]
}
const pickH = (id: string) =>
  id !== hid.value && void store.selectHost(id, 'homes')
</script>

<template>
  <div class="page">
    <H title="数据与配置">
      <template #actions
        ><B v="p" ic="plus" :sz="14" @click="dlg.open = true"
          >新建数据目录</B
        ></template
      >
    </H>
    <C class="machine-bar" :items="hostItems" :cur="hid" @pick="pickH" />
    <N
      v-if="connErr && !homeErr"
      k="warn"
      class="mb-14"
      m="这台机器现在连不上。数据目录是启动器保存的记录，仍会显示；Profile 列表要等它恢复后才能读取。"
    />
    <N
      v-if="homeErr"
      k="danger"
      t="读不到这台机器的数据目录"
      :m="homeErr"
      b="重试"
      bb
      @act="store.refreshHomes(hid)"
    />
    <div v-else-if="homesLoading" class="surface">
      <p class="loading-row">加载中…</p>
    </div>
    <div v-else-if="!store.homes.length" class="surface">
      <E
        ic="data"
        t="还没有数据目录"
        d="DSH_HOME 保存会话、凭据和配置。新建一个，再在里面创建 Profile。"
        b="新建数据目录"
        @act="dlg.open = true"
      />
    </div>
    <div v-else class="data-split">
      <aside class="dir-pane">
        <div class="pane-head"><span class="pane-title">数据目录</span></div>
        <div class="dir-list">
          <div
            v-for="h in store.homes"
            :key="h.id"
            class="dir-item"
            :class="h.id === selId && 'is-selected'"
            role="button"
            tabindex="0"
            @click="selId = h.id"
            @keydown.enter="selId = h.id"
          >
            <div class="row-main">
              <div class="inline">
                <span class="ellipsis dir-name">{{ h.name }}</span
                ><span v-if="usedBy(h.id)" class="tag">使用中</span>
              </div>
              <span class="ellipsis muted sm mono" :title="h.path">{{
                h.path
              }}</span>
            </div>
            <M :items="homeMenu(h)" />
          </div>
        </div>
      </aside>
      <section class="profile-pane">
        <div class="pane-head">
          <span class="pane-title">配置</span>
          <span v-if="selHome" class="ellipsis muted sm">{{
            selHome.name
          }}</span>
          <span class="spacer" />
          <B v-if="ed?.mode !== 'add'" v="q" s ic="plus" @click="openEd('add')"
            >新建配置</B
          >
        </div>
        <div v-if="ed?.mode === 'add'" class="list-row profile-edit">
          <input
            v-model="ed.value"
            class="input"
            placeholder="输入配置名称"
            @keydown.enter="submitEd"
          />
          <div class="row-actions">
            <B v="p" s :off="!ed.value.trim() || profAct.on" @click="submitEd"
              >创建</B
            >
            <B v="q" s @click="ed = null">取消</B>
          </div>
        </div>
        <p v-if="profBusy" class="loading-row">加载中…</p>
        <div v-else-if="profErr" class="loading-row error-text">
          <span>{{ profErr }}</span
          ><B v="q" s @click="retryProfs">重试</B>
        </div>
        <E
          v-else-if="!profiles.length && ed?.mode !== 'add'"
          ic="data"
          t="还没有配置"
          b="新建配置"
          @act="openEd('add')"
        />
        <template v-for="p in profiles" :key="p">
          <div
            v-if="ed && ed.mode !== 'add' && ed.target === p"
            class="list-row profile-edit"
          >
            <input v-model="ed.value" class="input" @keydown.enter="submitEd" />
            <div class="row-actions">
              <B v="p" s :off="profAct.busy[p]" @click="submitEd">保存</B>
              <B v="q" s @click="ed = null">取消</B>
            </div>
          </div>
          <div v-else class="list-row profile-row">
            <div class="row-main">
              <div class="row-title">
                <span class="mono profile-name">{{ p }}</span>
              </div>
              <div v-if="usersOf(p).length" class="row-meta">
                <span v-for="i in usersOf(p)" :key="i.id" class="tag">{{
                  i.name
                }}</span>
              </div>
              <span v-if="runImpact(p)" class="row-meta">{{
                runImpact(p)
              }}</span>
            </div>
            <M :items="profMenu(p)" />
          </div>
        </template>
      </section>
    </div>
    <a-modal v-model:visible="dlg.open" width="480px" title="新建数据目录">
      <div class="field">
        <label :for="fid + '-n'" class="field-label">名称</label>
        <input
          :id="fid + '-n'"
          v-model="dlg.name"
          class="input"
          placeholder="例如：默认数据目录"
          @keydown.enter="onCreateHome"
        />
      </div>
      <div class="field">
        <label :for="fid + '-p'" class="field-label">目录路径</label>
        <div class="inline">
          <input
            :id="fid + '-p'"
            v-model="dlg.path"
            class="input mono spacer"
            :placeholder="
              remote
                ? '那台机器上的路径，例如 /home/me/.dsh'
                : '例如：/Users/me/.dsh'
            "
            @keydown.enter="onCreateHome"
          />
          <B v-if="!remote" v="q" @click="pickDir">选择目录</B>
        </div>
      </div>
      <template #footer>
        <div class="dialog-footer">
          <B v="q" @click="dlg.open = false">取消</B>
          <B v="p" :off="!hValid || addHome.on" @click="onCreateHome">创建</B>
        </div>
      </template>
    </a-modal>
  </div>
</template>
