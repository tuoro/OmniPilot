<script setup lang="ts">
import { computed } from 'vue'

const props = withDefaults(
  defineProps<{
    value: number
    max?: number
    ariaLabel?: string
  }>(),
  {
    max: 100,
    ariaLabel: '进度',
  },
)

const safeMax = computed(() => (props.max > 0 ? props.max : 100))
const clamped = computed(() => Math.min(safeMax.value, Math.max(0, props.value)))
const ratio = computed(() => clamped.value / safeMax.value)
</script>

<template>
  <div
    class="bar"
    role="progressbar"
    aria-valuemin="0"
    :aria-valuemax="safeMax"
    :aria-valuenow="clamped"
    :aria-valuetext="`${Math.round(ratio * 100)}%`"
    :aria-label="ariaLabel"
  >
    <i :style="{ transform: `scaleX(${ratio})` }"></i>
  </div>
</template>
