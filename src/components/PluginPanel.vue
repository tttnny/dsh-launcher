<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import { LOCAL_HOST_ID } from '@/api/types'
import type {
  BundleItem,
  ChangeOutcome,
  DshInstance,
  PluginView,
} from '@/api/types'
import { useLauncherStore } from '@/stores/launcher'
import { preferredProfile, useProfiles } from '@/composables/useProfiles'
import { useAction } from '@/composables/useAction'
import DlIcon from '@/components/DlIcon.vue'
import BundleRow from '@/components/BundleRow.vue'

const props = defineProps<{ instance: DshInstance }>()

const store = useLauncherStore()
const { loadForHome } = useProfiles()

const view = ref<PluginView | null>(null)
const loading = ref(false)
const loadError = ref('')
const profileList = ref<string[]>([])
const profilesLoaded = ref(false)
const profileError = ref('')

const status = computed(() => store.statusOf(props.instance.id))
const connectionError = computed(() =>
  store.hostUnavailable(props.instance.host_id ?? LOCAL_HOST_ID),
)
const starting = computed(() => status.value.state === 'starting')
const mode = computed(() => view.value?.mode ?? '')
const managed = computed(() => mode.value === 'managed')
const bundles = computed<BundleItem[]>(() => view.value?.bundles ?? [])
const reason = computed(() => view.value?.reason ?? '')

const currentProfile = computed(() => {
  const st = status.value
  if ((st.state === 'running' || st.state === 'starting') && st.profile)
    return st.profile
  const inst = props.instance
  const list = profileList.value
  if (profilesLoaded.value) {
    return preferredProfile(inst, list) ?? list[0] ?? ''
  }
  return inst.default_profile ?? inst.last_profile ?? ''
})

let loadRequest = 0

async function load(force = false) {
  const request = ++loadRequest
  loadError.value = ''
  profileError.value = ''
  view.value = null
  if (starting.value) {
    loading.value = false
    return
  }
  if (!force && connectionError.value) {
    loading.value = false
    loadError.value = connectionError.value
    return
  }
  loading.value = true
  try {
    const list = await loadForHome(props.instance.home_id)
    if (request !== loadRequest) return
    if (list) {
      profileList.value = list
      profilesLoaded.value = true
    } else {
      profileError.value = '读不到这个数据目录的配置'
    }
    if (!currentProfile.value) return
    const result = await api.listPlugins(
      props.instance.home_id,
      currentProfile.value,
      props.instance.id,
    )
    if (request === loadRequest) view.value = result
  } catch (e) {
    if (request === loadRequest) loadError.value = String(e)
  } finally {
    if (request === loadRequest) loading.value = false
  }
}

onMounted(() => void load())
onBeforeUnmount(() => {
  loadRequest++
})

const statusKey = computed(() =>
  store
    .instancesOfHome(props.instance.home_id)
    .map((instance) => {
      const status = store.statusOf(instance.id)
      return `${instance.id}:${status.state}:${status.profile ?? ''}:${!!(status.url || status.remote_url)}`
    })
    .join('|'),
)
watch([statusKey, connectionError], () => void load())

const restartForManagement = computed(
  () => mode.value === 'adopted' && status.value.state === 'running',
)

const fixAction = useAction(async () => {
  const st = status.value
  const id = props.instance.id
  if (st.state === 'starting') return false
  if (st.state === 'unreachable' || mode.value === 'unreachable') {
    await api.refreshInstanceStatus(id)
    return true
  }
  if (restartForManagement.value) {
    await api.restartInstance(id)
    return true
  }
  if (st.state === 'running') {
    return true
  }
  const profile = currentProfile.value
  if (!profile)
    throw new Error('这个数据目录还没有 Profile，先在「数据」页创建配置')
  await api.startInstance(id, profile)
  return true
})

async function fix() {
  const ok = await fixAction.run()
  if (ok !== true) return
  await load(true)
}

const fixLabel = computed(() => {
  const st = status.value
  if (restartForManagement.value) return '重启实例'
  if (
    mode.value === 'unreachable' ||
    st.state === 'unreachable' ||
    st.state === 'running'
  )
    return '重试'
  return '启动实例'
})

const bannerTitle = computed(() => {
  switch (mode.value) {
    case 'unreachable':
      return '主机不可达'
    case 'adopted':
      return '需要重启实例'
    default:
      return status.value.state === 'running'
        ? '补丁层管理尚未就绪'
        : '实例没有在运行'
  }
})

const bannerText = computed(() => {
  if (reason.value) return reason.value
  switch (mode.value) {
    case 'unreachable':
      return '这台机器现在连不上，读不到这个实例的插件；恢复连接后点「重试」。'
    case 'adopted':
      return '这个实例的插件管理还没有交给启动器，重启一次即可接管。'
    default:
      return '启动这个实例后，才能在这里管理它的补丁层。'
  }
})

const showBanner = computed(
  () => !!view.value && !managed.value && !loading.value,
)

const noProfile = computed(
  () =>
    !loading.value &&
    !view.value &&
    !loadError.value &&
    !profileError.value &&
    !currentProfile.value,
)

type Tone = 'success' | 'warning' | 'info'

function applicationOutcome(application: string): {
  tone: Tone
  label: string
} {
  switch (application) {
    case 'applied':
      return { tone: 'success', label: '已生效' }
    case 'restart-required':
      return { tone: 'success', label: '需重启该实例后生效' }
    case 'overridden':
      return {
        tone: 'warning',
        label: '已被更高优先级的层覆盖，本次改动不生效',
      }
    case 'failed':
      return { tone: 'warning', label: '改动已记录但未能生效' }
    case 'cancelled':
      return { tone: 'info', label: '已取消' }
    default:
      return { tone: 'warning', label: `实例返回了未知结果：${application}` }
  }
}

function renderOutcome(
  o: ChangeOutcome,
  success?: { applied: string; restartRequired: string },
): { tone: Tone; message: string } {
  if (!o.changed) {
    const why = o.diagnostic?.trim()
    return { tone: 'warning', message: why ? `未能改动：${why}` : '未能改动' }
  }
  const { tone, label } = applicationOutcome(o.application)
  if (o.application === 'applied' && success)
    return { tone, message: success.applied }
  if (o.application === 'restart-required' && success) {
    return { tone, message: success.restartRequired }
  }
  if (o.application === 'failed') {
    const detail = o.diagnostic?.trim()
    if (detail) return { tone, message: `${label}：${detail}` }
  }
  return { tone, message: label }
}

function showOutcome({ tone, message }: { tone: Tone; message: string }) {
  if (tone === 'success') Message.success(message)
  else if (tone === 'info') Message.info(message)
  else Message.warning(message)
}

const responderName = computed(() => {
  const id = view.value?.instanceId
  return id && id !== props.instance.id
    ? (store.instanceById(id)?.name ?? id)
    : ''
})
const restartTarget = ref<string | null>(null)
const restartTargetName = computed(() => {
  const id = restartTarget.value
  return id ? (store.instanceById(id)?.name ?? id) : ''
})
const restartTargetRunning = computed(
  () =>
    !!restartTarget.value &&
    store.statusOf(restartTarget.value).state === 'running',
)
const restartResponderAction = useAction(
  async (instanceId: string) => {
    await api.restartInstance(instanceId)
    if (restartTarget.value === instanceId) restartTarget.value = null
    return true
  },
  { success: () => '已重启提供补丁层管理的实例' },
)

function reportOutcome(
  outcome: ChangeOutcome,
  success?: { applied: string; restartRequired: string },
) {
  if (outcome.changed && outcome.application === 'restart-required') {
    restartTarget.value = outcome.instanceId ?? null
    if (!restartTarget.value) {
      Message.warning('改动需要重启后生效，未能确认处理改动的实例')
      return
    }
  }
  showOutcome(renderOutcome(outcome, success))
}

const ownLayers = computed(() => bundles.value.filter((b) => b.removable))
const shippedLayers = computed(() => bundles.value.filter((b) => !b.removable))
const mountedCount = computed(
  () => bundles.value.filter((b) => b.enabled).length,
)
const shippedOpen = ref(false)

const bundlePending = ref<Record<string, boolean>>({})
const locked = computed(() => Object.keys(bundlePending.value).length > 0)

function bundleName(b: BundleItem): string {
  return b.title?.trim() || b.name
}

async function toggleBundle(b: BundleItem, enabled: boolean) {
  bundlePending.value = { ...bundlePending.value, [b.name]: true }
  try {
    const outcome = await api.setBundleEnabled({
      homeId: props.instance.home_id,
      profile: currentProfile.value,
      instanceId: props.instance.id,
      name: b.name,
      enabled,
    })
    reportOutcome(outcome, {
      applied: `已更新补丁层「${bundleName(b)}」`,
      restartRequired: `已更新补丁层「${bundleName(b)}」，需重启实例后生效`,
    })
    await load()
  } catch (e) {
    Message.error(String(e))
    await load()
  } finally {
    const next = { ...bundlePending.value }
    delete next[b.name]
    bundlePending.value = next
  }
}

async function removeBundle(b: BundleItem) {
  bundlePending.value = { ...bundlePending.value, [b.name]: true }
  try {
    const outcome = await api.removeBundle({
      homeId: props.instance.home_id,
      profile: currentProfile.value,
      instanceId: props.instance.id,
      name: b.name,
    })
    reportOutcome(outcome, {
      applied: `已移除补丁层「${bundleName(b)}」`,
      restartRequired: `已移除补丁层「${bundleName(b)}」，需重启实例后生效`,
    })
    await load()
  } catch (e) {
    Message.error(String(e))
    await load()
  } finally {
    const next = { ...bundlePending.value }
    delete next[b.name]
    bundlePending.value = next
  }
}
</script>

<template>
  <section class="section plugin-panel">
    <div v-if="starting" class="surface surface--pad muted" role="status">
      实例正在启动，启动后会自动读取插件。
    </div>

    <div v-else-if="loading && !view" class="surface surface--pad muted">
      正在读取插件…
    </div>

    <div v-else-if="profileError && !view" class="notice notice--danger">
      <DlIcon name="alert" :size="14" />
      <div class="notice-body">
        <div class="notice-title">读不到这个数据目录的配置</div>
        <div>{{ profileError }}</div>
      </div>
      <button class="btn btn--quiet btn--sm" @click="load(true)">重试</button>
    </div>

    <div v-else-if="loadError" class="notice notice--danger">
      <DlIcon name="alert" :size="14" />
      <div class="notice-body">
        <div class="notice-title">读不到插件列表</div>
        <div>{{ loadError }}</div>
      </div>
      <button class="btn btn--quiet btn--sm" @click="load(true)">重试</button>
    </div>

    <div v-else-if="noProfile" class="notice notice--info">
      <DlIcon name="profile" :size="14" />
      <div class="notice-body">
        <div class="notice-title">这个数据目录还没有 Profile</div>
      </div>
    </div>

    <template v-else>
      <div
        v-if="showBanner"
        class="notice"
        :class="mode === 'unreachable' ? 'notice--warn' : 'notice--info'"
      >
        <DlIcon name="alert" :size="14" />
        <div class="notice-body">
          <div class="notice-title">{{ bannerTitle }}</div>
        </div>
        <button
          class="btn btn--quiet btn--sm"
          :disabled="fixAction.busy['*']"
          @click="fix"
        >
          <DlIcon name="refresh" :size="13" />
          {{ fixLabel }}
        </button>
      </div>

      <div v-if="managed && responderName" class="notice notice--info">
        <span>由实例「{{ responderName }}」提供补丁层管理。</span>
      </div>

      <div v-if="restartTarget" class="notice notice--info">
        <DlIcon name="restart" :size="14" />
        <div class="notice-body">
          <div class="notice-title">
            请重启实例「{{ restartTargetName }}」以应用补丁层改动。
          </div>
        </div>
        <button
          class="btn btn--quiet btn--sm"
          :disabled="
            !restartTargetRunning || !!restartResponderAction.busy['*']
          "
          @click="restartResponderAction.run(restartTarget)"
        >
          重启实例
        </button>
        <button class="icon-btn" title="关闭" @click="restartTarget = null">
          <DlIcon name="close" :size="12" />
        </button>
      </div>

      <template v-if="managed">
        <div class="section-head">
          <span class="section-title">补丁层</span>
          <span class="section-hint tnum">
            已启用 {{ mountedCount }} / {{ bundles.length }}
          </span>
        </div>

        <div class="surface">
          <div class="group-head">
            你添加的
            <span class="group-count tnum">{{ ownLayers.length }}</span>
          </div>
          <div v-if="ownLayers.length === 0" class="group-empty">
            没有你自己添加的补丁层
          </div>
          <BundleRow
            v-for="b in ownLayers"
            :key="b.name"
            tone="own"
            :bundle="b"
            :pending="!!bundlePending[b.name]"
            :managed="managed"
            :locked="locked"
            @toggle="(on) => toggleBundle(b, on)"
            @remove="removeBundle(b)"
          />

          <template v-if="shippedLayers.length">
            <button
              class="group-head is-toggle"
              type="button"
              @click="shippedOpen = !shippedOpen"
            >
              <DlIcon
                name="chevron-down"
                :size="13"
                class="group-chev"
                :class="{ 'is-open': shippedOpen }"
              />
              随 DSH 发布
              <span class="group-count tnum">{{ shippedLayers.length }}</span>
            </button>
            <template v-if="shippedOpen">
              <BundleRow
                v-for="b in shippedLayers"
                :key="b.name"
                tone="shipped"
                :bundle="b"
                :pending="!!bundlePending[b.name]"
                :managed="managed"
                :locked="locked"
                @toggle="(on) => toggleBundle(b, on)"
                @remove="removeBundle(b)"
              />
            </template>
          </template>
        </div>
      </template>

      <template v-else-if="bundles.length">
        <div class="section-head">
          <span class="section-title">这个 Profile 装了什么</span>
          <span class="section-hint tnum">
            已启用 {{ mountedCount }} / {{ bundles.length }}
          </span>
        </div>
        <div class="surface">
          <BundleRow
            v-for="b in bundles"
            :key="b.name"
            tone="own"
            :bundle="b"
            :pending="false"
            :managed="false"
            :locked="false"
          />
        </div>
      </template>
    </template>
  </section>
</template>

<style lang="scss" scoped>
.plugin-panel .notice + .notice {
  margin-top: 12px;
}

.plugin-panel .notice + .section-head,
.plugin-panel .notice + .surface {
  margin-top: 16px;
}

.group-head {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  padding: 9px 16px;
  border: none;
  border-top: 1px solid var(--dl-line);
  background: var(--dl-surface-2);
  color: var(--dl-ink-3);
  font-family: inherit;
  font-size: var(--dl-text-sm);
  font-weight: 600;
  text-align: left;

  &:first-child {
    border-top: none;
  }
}

.group-head.is-toggle {
  cursor: pointer;

  &:hover {
    color: var(--dl-ink);
  }
}

.group-count {
  color: var(--dl-ink-4);
  font-weight: 400;
}

.group-chev {
  flex-shrink: 0;
  transition: transform var(--dl-slow) var(--dl-ease);

  &.is-open {
    transform: rotate(180deg);
  }
}

.group-empty {
  padding: 12px 16px;
  border-top: 1px solid var(--dl-line);
  color: var(--dl-ink-4);
  font-size: var(--dl-text-sm);
}

.plugin-hint {
  margin: 8px 2px 0;
  font-size: var(--dl-text-sm);
  line-height: 1.5;
  color: var(--dl-ink-3);
}
</style>
