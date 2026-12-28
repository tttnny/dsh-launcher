<script setup lang="ts">
import { computed as c, ref, watch } from 'vue'
import { api } from '@/api'
import type { LaunchAddressPreview } from '@/api/types'
import { R } from '@/components/ui'

const props = defineProps<{
  mode: 'default' | 'tailscale' | 'custom'
  value: string
  hostId?: string
  port: string
  disabled?: boolean
}>()
const emit = defineEmits<{
  'update:mode': ['default' | 'tailscale' | 'custom']
  'update:value': [string]
  'update:validity': [boolean]
}>()

const modeOpts = [
  { value: 'default', label: '默认（本机回环 127.0.0.1）' },
  { value: 'tailscale', label: 'Tailscale 局域网地址' },
  { value: 'custom', label: '公网 / 自定义地址' },
]

function isTailscaleIpv4Input(raw: string): boolean {
  const m = raw.trim().match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/)
  if (!m) return false
  const octets = [Number(m[1]), Number(m[2]), Number(m[3]), Number(m[4])]
  if (octets.some((n) => n > 255)) return false
  return octets[0] === 100 && octets[1] >= 64 && octets[1] <= 127
}

function onModeChange(v: unknown) {
  const next = v as 'default' | 'tailscale' | 'custom'
  emit('update:mode', next)
  if (
    next === 'tailscale' &&
    props.value.trim() &&
    !isTailscaleIpv4Input(props.value)
  ) {
    emit('update:value', '')
  }
}

const preview = ref<LaunchAddressPreview | null>(null)
const loading = ref(false)
let seq = 0
let timer: ReturnType<typeof setTimeout> | undefined

const numPort = c(() => {
  const t = props.port.trim()
  if (!t) return null
  const n = Number(t)
  return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : null
})

const tsMissing = c(
  () => props.mode === 'tailscale' && !preview.value?.tailscale_ip,
)

function emitValidity() {
  if (props.mode === 'default') return emit('update:validity', true)
  if (!preview.value) return emit('update:validity', false)
  emit('update:validity', !preview.value.error && !tsMissing.value)
}

async function runPreview() {
  const s = ++seq
  loading.value = true
  try {
    const p = await api.previewLaunchAddress(
      props.hostId,
      props.mode,
      props.value.trim() || null,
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
        tailscale_ip: null,
        tailscale_error: null,
        bind_host: null,
        public_url: null,
        trusted_hosts: [],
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

function schedule(immediate = false) {
  if (timer) clearTimeout(timer)
  if (props.mode === 'default') {
    preview.value = null
    emit('update:validity', true)
    return
  }
  if (immediate) void runPreview()
  else timer = setTimeout(() => void runPreview(), 250)
}

watch(
  () => [props.mode, props.value, props.hostId, props.port] as const,
  (cur, prev) => schedule(cur.join('|') !== (prev ?? []).join('|')),
  { immediate: true },
)

const errorMsg = c(() => {
  if (props.mode === 'default') return ''
  if (preview.value?.error) return preview.value.error
  if (
    props.mode === 'tailscale' &&
    preview.value?.tailscale_error &&
    !preview.value?.tailscale_ip
  )
    return ''
  return ''
})

const showManualInput = c(
  () => props.mode === 'custom' || props.mode === 'tailscale',
)

const listenDesc = c(() => {
  if (props.mode === 'default') return '沿用默认（通常为 127.0.0.1）'
  const b = preview.value?.bind_host
  const p = preview.value?.listen_port
  if (b) return p ? `${b}:${p}（--host）` : b
  if (
    preview.value?.public_url ||
    (preview.value?.trusted_hosts?.length ?? 0) > 0
  )
    return '本机默认监听地址（用 --public-url / --trusted-host 宣告对外入口）'
  return ''
})
const accessDesc = c(() => {
  if (props.mode === 'default') return '默认回环地址（含 token）'
  const pub = preview.value?.public_url
  if (pub) return (pub.endsWith('/') ? pub : pub + '/') + '?token=…'
  const ah = preview.value?.access_host
  const p = preview.value?.listen_port
  if (ah && p)
    return `http://${ah.includes(':') ? '[' + ah + ']' : ah}:${p}/?token=…`
  return ah ? `${ah}/?token=…` : ''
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
        @change="onModeChange"
      />
      <template v-if="mode !== 'default'">
        <input
          v-if="showManualInput"
          :value="value"
          class="input mono addr-input"
          :placeholder="
            mode === 'tailscale'
              ? '自动探测失败时手动填写 100.x.x.x'
              : '公网 IP、域名:端口 或 https://域名/前缀'
          "
          @input="
            (e) => emit('update:value', (e.target as HTMLInputElement).value)
          "
        />
        <div v-if="mode === 'tailscale'" class="addr-status muted sm">
          <span v-if="loading">正在探测 Tailscale IPv4 地址…</span>
          <template v-else>
            <span v-if="preview?.tailscale_ip && !value">
              已自动探测：<span class="mono">{{ preview.tailscale_ip }}</span>
            </span>
            <button type="button" class="btn-text" @click="schedule(true)">
              重新探测
            </button>
          </template>
        </div>
        <div
          v-if="mode === 'tailscale' && preview?.tailscale_error && !value"
          class="error-text"
        >
          {{ preview.tailscale_error }}
        </div>
        <div v-if="errorMsg" class="error-text">{{ errorMsg }}</div>
        <div
          v-if="!errorMsg && !(mode === 'tailscale' && tsMissing)"
          class="addr-preview muted sm"
        >
          <div>监听地址：{{ listenDesc }}</div>
          <div>
            访问地址：<span class="mono">{{ accessDesc }}</span>
            <span class="muted">（启动后自动生成带真实 token 的完整链接）</span>
          </div>
        </div>
      </template>
      <p class="muted sm addr-hint">
        IP 直接作为 --host 监听；域名或 http(s):// 地址用 --public-url
        对外宣告。底层不支持 0.0.0.0 监听。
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
.addr-box :deep(.input) {
  width: 100%;
}
.addr-status {
  display: flex;
  gap: 8px;
  align-items: center;
  font-size: 12px;
}
.btn-text {
  border: none;
  background: transparent;
  color: inherit;
  text-decoration: underline;
  cursor: pointer;
  font-size: inherit;
  padding: 0;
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
