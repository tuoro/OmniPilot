<script setup lang="ts">
import { computed } from 'vue'
import { formatScore } from '../lib/format'

const props = withDefaults(
  defineProps<{
    score: number
    max?: number
    best?: boolean
    label?: string
  }>(),
  {
    max: 100,
    best: false,
    label: '评分',
  },
)

const safeMax = computed(() => (props.max > 0 ? props.max : 100))
const ratio = computed(() => Math.min(1, Math.max(0, props.score / safeMax.value)))
</script>

<template>
  <div class="sc0" role="img" :aria-label="`${label} ${formatScore(score)}`">
    <b class="num">
      {{ formatScore(score) }}
      <span v-if="best" class="score-best">最佳</span>
    </b>
    <i aria-hidden="true">
      <u :style="{ width: `${ratio * 100}%` }"></u>
    </i>
  </div>
</template>
