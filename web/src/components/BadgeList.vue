<script setup lang="ts">
import { computed } from 'vue'
import Badge from './Badge.vue'

const props = defineProps<{
  labels: string[]
}>()

const ORDER = [
  '4K',
  '1080P',
  '720P',
  'SD',
  'REMUX',
  'BLU-RAY',
  'BLURAY',
  'WEB-DL',
  'WEBRIP',
  'HDTV',
  'DOLBY VISION',
  'DV',
  'HDR10+',
  'HDR10',
  'HDR',
  'SDR',
  'ATMOS',
  'DTS-HD MA',
  'DTS-HD',
  'TRUEHD',
  'DDP5.1',
  'DDP',
  'AAC',
  'FLAC',
  '中字',
  '国语',
]

const sorted = computed(() => {
  const seen = new Set<string>()
  return props.labels
    .map((label, index) => ({ label, index, key: label.trim().toUpperCase() }))
    .filter((item) => {
      if (seen.has(item.key)) return false
      seen.add(item.key)
      return true
    })
    .sort((a, b) => {
      const rankA = ORDER.indexOf(a.key)
      const rankB = ORDER.indexOf(b.key)
      if (rankA === -1 && rankB === -1) return a.index - b.index
      if (rankA === -1) return 1
      if (rankB === -1) return -1
      return rankA - rankB
    })
    .map((item) => item.label)
})
</script>

<template>
  <span class="bds">
    <Badge v-for="(label, index) in sorted" :key="`${label}-${index}`" :label="label" />
  </span>
</template>
