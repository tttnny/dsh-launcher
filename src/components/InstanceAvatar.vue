<script setup lang="ts">
import launcherDefaultIcon from '@/assets/launcher-icon.png'

withDefaults(defineProps<{ size?: number }>(), { size: 34 })
</script>

<template>
  <span class="dl-avatar" :style="{ width: `${size}px`, height: `${size}px` }">
    <img :src="launcherDefaultIcon" alt="" />
  </span>
</template>

<style lang="scss" scoped>
.dl-avatar {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  overflow: hidden;
  border-radius: 8px;
  border: 1px solid var(--dl-line);
  background: var(--dl-surface-2);

  img {
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
}
</style>
