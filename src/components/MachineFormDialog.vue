<script setup lang="ts">
import { computed as c, ref, useId, watch } from 'vue'
import { Message } from '@arco-design/web-vue'
import { api } from '@/api'
import type { HostInput, HostWithStatus, SshAlias } from '@/api/types'
import { useAction } from '@/composables'
import { sshTargetError } from '@/sshTarget'

const props = defineProps<{ visible: boolean; host?: HostWithStatus | null }>()
const emit = defineEmits<{ 'update:visible': [v: boolean]; saved: [] }>()
type K = 'display_name' | 'ssh_target' | 'registry' | 'data_dir' | 'extra_env'
type Form = Record<K, string>
const empty = (): Form => ({
  display_name: '',
  ssh_target: '',
  registry: '',
  data_dir: '',
  extra_env: '',
})
let cachedAliases: SshAlias[] = []
const fid = useId()
const form = ref(empty())
const aliases = ref<SshAlias[]>(cachedAliases)
const aliasError = ref('')
const builtin = c(() => !!props.host?.builtin)
const close = () => emit('update:visible', false)
const DEFS = JSON.parse(
  '[["display_name","显示名","例如：阿里云服务器","",0,0],["ssh_target","SSH 目标","zjq_aliyun 或 user@host","mono",1,0],["registry","registry（可选）","留空就用启动器自己的","",0,0],["data_dir","数据目录（可选）","留空就用那台机器上的默认目录","mono",1,0],["extra_env","额外环境变量（可选）","每行一个：KEY=VALUE","mono",0,1]]',
) as [K, string, string, string, number, number][]
const fields = c(() => DEFS.filter((f) => !(builtin.value && f[4])))
watch(
  () => props.visible,
  async (v, _, onCleanup) => {
    if (!v) return
    aliases.value = cachedAliases
    aliasError.value = ''
    const h = props.host
    form.value = h
      ? {
          display_name: h.display_name,
          ssh_target: h.ssh_target,
          registry: h.registry ?? '',
          data_dir: h.data_dir ?? '',
          extra_env: Object.entries(h.extra_env ?? {})
            .map(([k, val]) => `${k}=${val}`)
            .join('\n'),
        }
      : empty()
    if (builtin.value) return
    let live = true
    onCleanup(() => (live = false))
    await api.listSshAliases().then(
      (f) => live && ((cachedAliases = f), (aliases.value = f)),
      (e) => live && (aliasError.value = String(e)),
    )
  },
  { immediate: true },
)
const aliasTip = (a: SshAlias) =>
  `${a.user ? `${a.user}@${a.host_name ?? a.alias}` : (a.host_name ?? '')}${a.port ? `:${a.port}` : ''}`
function parseEnv(text: string): Record<string, string> | null {
  const env: Record<string, string> = {}
  for (const raw of text.split('\n')) {
    const s = raw.trim()
    if (!s) continue
    const at = s.indexOf('=')
    if (at <= 0) return null
    env[s.slice(0, at).trim()] = s.slice(at + 1).trim()
  }
  return env
}
const saveAct = useAction(
  (id: string, inp: HostInput) =>
    id ? api.updateHost(id, inp) : api.createHost(inp),
  { success: () => '主机已保存' },
)
async function save() {
  const v = form.value
  if (!v.display_name.trim()) return Message.error('请填写机器的显示名')
  const err = builtin.value ? null : sshTargetError(v.ssh_target)
  if (err) return Message.error(err)
  const extra_env = parseEnv(v.extra_env)
  if (!extra_env) return Message.error('额外环境变量要写成每行一个 KEY=VALUE')
  const ok = await saveAct.run(props.host?.id ?? '', {
    display_name: v.display_name.trim(),
    ssh_target: builtin.value ? '' : v.ssh_target.trim(),
    registry: v.registry.trim() || null,
    data_dir: builtin.value ? null : v.data_dir.trim() || null,
    extra_env,
  })
  if (ok) (emit('saved'), close())
}
const modalProps = c(() => ({
  visible: props.visible,
  title: !props.host ? '添加远程主机' : builtin.value ? '编辑本机' : '编辑主机',
  okText: '保存',
  cancelText: '取消',
  okLoading: saveAct.on,
  maskClosable: !saveAct.on,
  unmountOnClose: true,
}))
</script>

<template>
  <a-modal v-bind="modalProps" @ok="save" @cancel="close">
    <div v-for="[k, lbl, ph, cls, , multi] in fields" :key="k" class="field">
      <label :for="`${fid}-${k}`" class="field-label">{{ lbl }}</label>
      <textarea
        v-if="multi"
        :id="`${fid}-${k}`"
        v-model="form[k]"
        class="input mono"
        :placeholder="ph"
        rows="3"
      />
      <input
        v-else
        :id="`${fid}-${k}`"
        v-model="form[k]"
        class="input"
        :class="cls"
        :placeholder="ph"
      />
      <template v-if="k === 'ssh_target'">
        <div v-if="aliases.length" class="alias-row">
          <button
            v-for="a in aliases"
            :key="a.alias"
            type="button"
            class="pill-i chip"
            :class="form.ssh_target === a.alias && 'is-active'"
            :title="aliasTip(a)"
            @click="form.ssh_target = a.alias"
          >
            {{ a.alias }}
          </button>
        </div>
        <div v-if="aliasError" role="alert" class="field-hint error-text">
          {{ aliasError }}。可以手动填写 SSH 目标。
        </div>
      </template>
    </div>
  </a-modal>
</template>
