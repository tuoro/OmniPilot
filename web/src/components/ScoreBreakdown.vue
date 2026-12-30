<script setup lang="ts">
import { computed, ref } from 'vue'
import { formatScore, formatSignedScore } from '../lib/format'

interface ScorePart {
  label: string
  detail: string
  value: number
}

interface BarSegment extends ScorePart {
  negative: boolean
  width: number
  last: boolean
}

const props = defineProps<{
  parts: ScorePart[]
  total: number
  max: number
  by: string
}>()

const hovered = ref<string | null>(null)

const span = computed(() => {
  const sumAbs = props.parts.reduce((sum, part) => sum + Math.abs(part.value), 0)
  return Math.max(props.max, sumAbs) || 1
})

const segments = computed<BarSegment[]>(() => {
  const positive = props.parts.filter((part) => part.value > 0)
  const negative = props.parts.filter((part) => part.value < 0)
  const ordered = [
    ...positive.map((part) => ({ part, negative: false })),
    ...negative.map((part) => ({ part, negative: true })),
  ]
  return ordered.map(({ part, negative }, index) => ({
    ...part,
    negative,
    width: (Math.abs(part.value) / span.value) * 100,
    last: index === ordered.length - 1,
  }))
})

function setHover(label: string | null): void {
  hovered.value = label
}
</script>

<template>
  <div class="bk" :class="{ hv: hovered !== null }" @pointerleave="setHover(null)">
    <div
      class="bkb"
      role="img"
      :aria-label="`总分 ${formatScore(total)}，满分 ${formatScore(max)}`"
    >
      <i
        v-for="segment in segments"
        :key="`${segment.negative ? 'neg' : 'pos'}-${segment.label}`"
        :class="{ neg: segment.negative, l: segment.last, hh: hovered === segment.label }"
        :style="{ width: `${segment.width}%` }"
        @pointerenter="setHover(segment.label)"
      ></i>
      <i class="z"></i>
    </div>
    <div class="bkl">
      <div
        v-for="(part, index) in parts"
        :key="`${part.label}-${index}`"
        class="bkl-item"
        tabindex="0"
        @pointerenter="setHover(part.label)"
        @focus="setHover(part.label)"
        @blur="setHover(null)"
      >
        <em>{{ part.label }}</em>
        <b class="num" :class="{ bad: part.value < 0, t3: part.value === 0 }">
          {{ formatSignedScore(part.value) }}
        </b>
        <span>{{ part.detail }}</span>
      </div>
    </div>
    <p class="fn">
      总分 {{ formatScore(total) }}，满分 {{ formatScore(max) }}。按方案「{{ by }}」计算，同一资源每次得分都一样。
    </p>
  </div>
</template>
