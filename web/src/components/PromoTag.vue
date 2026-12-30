<script setup lang="ts">
import { computed } from 'vue'
import { promoFromFactors } from '../lib/format'

const props = withDefaults(
  defineProps<{
    downloadFactor?: number | null
    uploadFactor?: number | null
  }>(),
  {
    downloadFactor: null,
    uploadFactor: null,
  },
)

const label = computed(() => promoFromFactors(props.downloadFactor, props.uploadFactor))
const tone = computed(() => {
  if (label.value === '2×FREE') return 'x2'
  if (label.value === '50%' || label.value === '30%') return 'h'
  return ''
})
</script>

<template>
  <span v-if="label" class="pr" :class="tone">{{ label }}</span>
  <span v-else class="promo-none t3" aria-label="无促销">—</span>
</template>
