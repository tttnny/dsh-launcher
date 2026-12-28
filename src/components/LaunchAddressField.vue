<script setup lang="ts">
import { computed as c, ref, watch } from 'vue'
import { api } from '@/api'
import type { LaunchAddressPreview } from '@/api/types'
import { R } from '@/components/ui'

type LaunchAddrMode = 'default' | 'direct'

const props = defineProps<{
  mode: LaunchAddrMode
  hostId?: string
  port: string
  disabled?: boolean
}>()
const emit = defineEmits<{
  'update:mode': [LaunchAddrMode]
  'update:validity': [boolean]
}>()

const modeOpts = [
  { value: 'default', label: '端口转发' },
  { value: 'direct', label: 'IP 直连' },
]

const preview = ref<LaunchAddressPreview | null>(null)
const loading = ref(false)
let seq = 0

const numPort = c(() => {
  const t = props.port.trim()
  if (!t) return null
  const n = Number(t)
  return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : null
})

function emitValidity() {
  if (props.mode === 'default') return emit('update:validity', true)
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

function schedule() {
  const s = ++seq
  if (props.mode === 'default') {
    preview.value = null
    loading.value = false
    emit('update:validity', true)
    return
  }
  void runPreview(s)
}

watch(
  () => [props.mode, props.hostId, props.port] as const,
  () => schedule(),
  { immediate: true },
)

const errorMsg = c(() =>
  props.mode === 'default' ? '' : (preview.value?.error ?? ''),
)

const listenDesc = c(() => {
  if (props.mode === 'default') return '127.0.0.1（回环监听，经端口转发访问）'
  const b = preview.value?.bind_host
  const p = preview.value?.listen_port
  if (b) return p ? `${b}:${p}（--host）` : b
  return ''
})
const accessDesc = c(() => {
  if (props.mode === 'default')
    return '127.0.0.1（经端口转发访问，含启动 token）'
  const ah = preview.value?.access_host
  const p = preview.value?.listen_port
  if (ah && p)
    return `http://${ah.includes(':') ? '[' + ah + ']' : ah}:${p}/?token=…`
  return ah ? `http://${ah}/?token=…` : ''
})
</script>

<template>
  <R l="启动地址" class="launch-addr-row" val>
    <div class="addr-box">
      <a-select
        :model-value="mode"
        :options="modeOpts"
        style="width: 280px"
        :disabled="disabled"
        @change="(v) => emit('update:mode', v as LaunchAddrMode)"
      />
      <template v-if="mode === 'direct'">
        <div v-if="loading" class="muted sm addr-preview">
          正在根据连接配置探测直连 IP…
        </div>
        <div v-if="errorMsg" class="error-text">{{ errorMsg }}</div>
        <div v-if="!errorMsg && preview" class="addr-preview muted sm">
          <div>
            连接地址类型：{{ preview.address_kind || 'IP 直连' }}
            <button type="button" class="btn-text" @click="() => runPreview()">
              重新探测
            </button>
          </div>
          <div>监听地址：{{ listenDesc }}</div>
          <div>
            访问地址：<span class="mono">{{ accessDesc }}</span>
            <span class="muted">（启动后自动生成带真实 token 的完整链接）</span>
          </div>
        </div>
      </template>
      <p class="muted sm addr-hint">
        {{
          mode === 'default'
            ? '沿用 127.0.0.1 回环监听与端口转发访问。'
            : '自动使用当前连接该机器所用的 IP（Tailscale、局域网或公网 IP）绑定并生成访问链接。'
        }}
      </p>
    </div>
  </R>
</template>

<style scoped>
.addr-box {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 8px;
  width: 320px;
  max-width: 100%;
  text-align: left;
}
.btn-text {
  border: none;
  background: transparent;
  color: inherit;
  text-decoration: underline;
  cursor: pointer;
  font-size: inherit;
  padding: 0;
  margin-left: 8px;
}
.addr-preview {
  line-height: 1.5;
  font-size: 12px;
  word-break: break-all;
}
.addr-hint {
  margin: 0;
  line-height: 1.5;
  font-size: 12px;
}
</style>
