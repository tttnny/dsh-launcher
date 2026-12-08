<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { useRouter } from 'vue-router'
import { hostBadge, useLauncherStore } from '@/stores/launcher'
import { I, B, H, E, N } from '@/components/ui'
import MachineFormDialog from '@/components/MachineFormDialog.vue'

const [router, store] = [useRouter(), useLauncherStore()]
const [loading, err, open] = [ref(!store.loaded), ref(''), ref(false)]
const goHost = (id: string) =>
  void router.push({ name: 'machine-detail', params: { id } })
async function loadHosts() {
  if (!store.loaded) loading.value = true
  await store
    .refreshHosts()
    .then(
      () => (err.value = ''),
      (e) => (err.value = String(e)),
    )
    .finally(() => (loading.value = false))
}
onMounted(loadHosts)
</script>

<template>
  <div class="page">
    <H title="机器"
      ><template #actions
        ><B v="p" ic="plus" @click="open = true">添加主机</B></template
      ></H
    >
    <N
      v-if="err"
      k="danger"
      class="ai-c mb-14"
      t="读不到机器列表"
      :m="err"
      b="重新读取"
      @act="loadHosts"
    />
    <div v-if="loading && !store.hosts.length" class="surface pad reading">
      <span class="spinner" />正在读取机器…
    </div>
    <div v-else-if="!loading && !err && !store.hosts.length" class="surface">
      <E
        ic="machine"
        t="还没有机器"
        d="添加一台远程主机，或直接使用本机。"
        b="添加主机"
        @act="open = true"
      />
    </div>
    <div v-else class="surface">
      <div
        v-for="h in store.hosts"
        :key="h.id"
        class="list-row machine-row"
        @click="goHost(h.id)"
      >
        <div class="row-main">
          <div class="row-title">
            <span class="host-dot" :class="'is-' + hostBadge(h)[0]" />
            <span>{{ h.display_name }}</span>
            <span class="tag">{{ h.builtin ? '本地' : '远程' }}</span>
            <span v-if="h.auto_connect === false" class="tag">已停用</span>
            <span
              v-else-if="!h.builtin && h.status?.state === 'unreachable'"
              class="tag tw"
              >不可达</span
            >
          </div>
          <div class="row-meta">
            <span v-if="h.ssh_target" class="mono" :title="h.ssh_target">{{
              h.ssh_target
            }}</span>
            <span v-else>这台 Mac</span>
          </div>
        </div>
        <I name="chevron-right" :size="14" class="dim" />
      </div>
    </div>
    <MachineFormDialog v-model:visible="open" @saved="loadHosts" />
  </div>
</template>
