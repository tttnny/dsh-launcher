<script setup lang="ts">
import { computed as c, ref, watch } from 'vue'
import { api } from '@/api'
import { LOCAL_HOST_ID, type LaunchAddressPreview } from '@/api/types'
import { needsAddressProbe, type LaunchMode } from '@/launchAddress'

const props = defineProps<{
  mode: LaunchMode
  local: boolean
  hostId?: string
  port: string
  disabled?: boolean
}>()
const emit = defineEmits<{
  'update:mode': [LaunchMode]
  'update:validity': [boolean]
}>()

const modeOpts = c(() =>
  props.local
    ? [
        { value: 'loopback', label: '回环' },
        { value: 'lan', label: '局域网' },
        { value: 'public', label: '公网' },
      ]
    : [
        { value: 'forward', label: '端口转发' },
        { value: 'direct', label: 'IP 直连' },
      ],
)

const preview = ref<LaunchAddressPreview | null>(null)
const loading = ref(false)
let seq = 0

const numPort = c(() => {
  const t = props.port.trim()
  if (!t) return null
  const n = Number(t)
  return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : null
})

const probeable = c(() => needsAddressProbe(props.mode))

function emitValidity() {
  if (!probeable.value) return emit('update:validity', true)
  if (!preview.value) return emit('update:validity', false)
  emit('update:validity', !preview.value.error && !!preview.value.access_host)
}

async function runPreview(expectedSeq?: number) {
  const s = typeof expectedSeq === 'number' ? expectedSeq : ++seq
  loading.value = true
  try {
    const p = await api.previewLaunchAddress(
      props.hostId,
      props.mode,
      numPort.value,
    )
    if (s === seq) {
      preview.value = p
      emitValidity()
    }
  } catch (e) {
    if (s === seq) {
      preview.value = {
        mode: props.mode,
        address_kind: null,
        bind_host: null,
        access_host: null,
        listen_port: null,
        error: String(e).replace(/^Error:\s*/, ''),
      }
      emitValidity()
    }
  } finally {
    if (s === seq) loading.value = false
  }
}

watch(
  () => [props.mode, props.local, props.hostId, props.port] as const,
  () => {
    const s = ++seq
    if (!probeable.value) {
      preview.value = null
      loading.value = false
      emit('update:validity', true)
      return
    }
    void runPreview(s)
  },
  { immediate: true },
)

const errorMsg = c(() => (probeable.value ? (preview.value?.error ?? '') : ''))

const accessUrl = c(() => {
  const ah = preview.value?.access_host
  if (!ah) return ''
  const p = preview.value?.listen_port
  const host = ah.includes(':') ? '[' + ah + ']' : ah
  return p ? `http://${host}:${p}/?token=…` : `http://${host}/?token=…`
})

const kindLabel = c(() => {
  if (props.mode === 'lan') return '局域网地址'
  if (props.mode === 'public') return '公网地址'
  return preview.value?.address_kind || '连接地址'
})

const previewText = c(() => {
  if (!probeable.value || errorMsg.value) return ''
  if (loading.value && !preview.value) return ''
  if (!accessUrl.value) return ''
  return `${kindLabel.value} · 访问 ${accessUrl.value}`
})
</script>

<template>
  <div class="field-row launch-addr-row">
    <span class="field-label">启动地址</span>
    <div class="field-value launch-addr-value">
      <a-select
        :model-value="mode"
        :options="modeOpts"
        style="width: 240px"
        :disabled="disabled"
        @change="(v) => emit('update:mode', v as LaunchMode)"
      />
    </div>
    <div
      v-if="probeable && (loading || errorMsg || previewText || preview)"
      class="launch-addr-sub addr-preview"
    >
      <span v-if="loading && !errorMsg && !previewText" class="muted sm"
        >正在探测…</span
      >
      <span v-if="errorMsg" class="error-text">{{ errorMsg }}</span>
      <span v-else-if="previewText" class="muted sm addr-preview-text">{{
        previewText
      }}</span>
      <button
        type="button"
        class="btn-text"
        :disabled="loading"
        @click="() => runPreview()"
      >
        重新探测
      </button>
    </div>
  </div>
</template>

<style scoped>
.launch-addr-row {
  flex-wrap: wrap;
  align-items: center;
  column-gap: 20px;
  row-gap: 6px;
}
.launch-addr-value {
  max-width: none;
  flex: 0 0 auto;
}
.launch-addr-sub {
  flex: 0 0 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
  text-align: left;
  font-size: 12px;
  line-height: 1.5;
}
.addr-preview-text {
  min-width: 0;
  overflow-wrap: anywhere;
}
.btn-text {
  flex-shrink: 0;
  margin-left: auto;
  border: none;
  background: transparent;
  color: var(--dl-accent-ink);
  cursor: pointer;
  font-size: 12px;
  padding: 0 2px;
  line-height: 1.5;
}
.btn-text:hover:not(:disabled) {
  text-decoration: underline;
}
.btn-text:disabled {
  opacity: 0.5;
  cursor: default;
}
</style>
