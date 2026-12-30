<script setup lang="ts">
import { onMounted, ref, watch } from 'vue'
import { animateSwap } from '../lib/motion'
import { getIconMarkup, type IconName } from './Icon.vue'

const props = withDefaults(
  defineProps<{
    text: string
    icon?: IconName
    spinner?: boolean
    smoothWidth?: boolean
  }>(),
  {
    spinner: false,
    smoothWidth: false,
  },
)

const root = ref<HTMLElement | null>(null)
let ready = false

const ESCAPES: Record<string, string> = {
  '&': '&amp;',
  '<': '&lt;',
  '>': '&gt;',
  '"': '&quot;',
}

function escapeHtml(value: string): string {
  return value.replace(/[&<>"]/g, (character) => ESCAPES[character] ?? character)
}

function markup(): string {
  const icon = props.spinner
    ? '<span class="spin" aria-hidden="true"></span>'
    : props.icon
      ? getIconMarkup(props.icon)
      : ''
  return `<span class="swap-inner">${icon}<span>${escapeHtml(props.text)}</span></span>`
}

onMounted(() => {
  if (root.value) root.value.innerHTML = markup()
  ready = true
})

watch(
  [() => props.text, () => props.icon, () => props.spinner],
  () => {
    if (!ready) return
    void animateSwap(root.value, markup(), { smoothWidth: props.smoothWidth })
  },
)
</script>

<template>
  <span ref="root" class="swap" :class="{ smooth: smoothWidth }"></span>
</template>
