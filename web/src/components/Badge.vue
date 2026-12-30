<script setup lang="ts">
import { computed } from 'vue'

const props = defineProps<{
  label: string
}>()

const solid = computed(() => props.label.trim().toUpperCase() === '4K')
</script>

<template>
  <span class="bd" :class="{ k: solid }">{{ label }}</span>
</template>
