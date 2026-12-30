<script setup lang="ts">
import { computed } from 'vue'

const props = withDefaults(
  defineProps<{
    value: number
    max?: number
    label?: string
  }>(),
  {
    max: 100,
    label: '进度',
  },
)

const RADIUS = 13
const CIRCUMFERENCE = 2 * Math.PI * RADIUS

const safeMax = computed(() => (props.max > 0 ? props.max : 100))
const clamped = computed(() => Math.min(safeMax.value, Math.max(0, props.value)))
const ratio = computed(() => clamped.value / safeMax.value)
const dashOffset = computed(() => CIRCUMFERENCE * (1 - ratio.value))
const ariaLabel = computed(() => `${props.label} ${Math.round(ratio.value * 100)}%`)
</script>

<template>
  <svg class="progress-ring" viewBox="0 0 32 32" role="img" :aria-label="ariaLabel">
    <circle cx="16" cy="16" :r="RADIUS" />
    <circle
      class="v"
      cx="16"
      cy="16"
      :r="RADIUS"
      :stroke-dasharray="CIRCUMFERENCE"
      :stroke-dashoffset="dashOffset"
    />
  </svg>
</template>
