<script setup lang="ts">
import { ref, watch } from 'vue'

const props = defineProps<{
  open: boolean
}>()

const inner = ref<HTMLElement | null>(null)

watch(
  [() => props.open, inner],
  ([open, element]) => {
    if (!element) return
    element.inert = !open
    element.setAttribute('aria-hidden', open ? 'false' : 'true')
  },
  { immediate: true },
)
</script>

<template>
  <div class="fold" :class="{ on: open }">
    <div ref="inner">
      <slot />
    </div>
  </div>
</template>
