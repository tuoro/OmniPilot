<script setup lang="ts">
import { nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { animateSegmentPill } from '../lib/motion'

interface SegmentOption {
  value: string
  label: string
}

const props = withDefaults(
  defineProps<{
    modelValue: string
    options: SegmentOption[]
    ariaLabel?: string
  }>(),
  {
    ariaLabel: '分段选择',
  },
)

const emit = defineEmits<{
  'update:modelValue': [value: string]
}>()

const root = ref<HTMLElement | null>(null)
const pill = ref<HTMLElement | null>(null)
let observer: ResizeObserver | null = null

function reposition(): void {
  const container = root.value
  const lens = pill.value
  if (!container || !lens) return
  const index = props.options.findIndex((option) => option.value === props.modelValue)
  const buttons = container.querySelectorAll<HTMLButtonElement>('.seg-btn')
  const active = index >= 0 ? buttons[index] ?? null : null
  animateSegmentPill(lens, active, container)
}

function select(value: string): void {
  if (value === props.modelValue) return
  emit('update:modelValue', value)
}

function onKeydown(event: KeyboardEvent, index: number): void {
  const length = props.options.length
  if (length === 0) return
  let next = index
  if (event.key === 'ArrowRight' || event.key === 'ArrowDown') next = (index + 1) % length
  else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') next = (index - 1 + length) % length
  else if (event.key === 'Home') next = 0
  else if (event.key === 'End') next = length - 1
  else return

  event.preventDefault()
  const option = props.options[next]
  if (!option) return
  select(option.value)
  void nextTick(() => {
    root.value?.querySelectorAll<HTMLButtonElement>('.seg-btn')[next]?.focus()
  })
}

onMounted(() => {
  void nextTick(reposition)
  if (root.value) {
    observer = new ResizeObserver(() => reposition())
    observer.observe(root.value)
  }
  if (typeof document !== 'undefined' && document.fonts) {
    void document.fonts.ready.then(() => reposition())
  }
})

watch(
  () => props.modelValue,
  () => {
    void nextTick(reposition)
  },
)

watch(
  () => props.options,
  () => {
    void nextTick(reposition)
  },
  { deep: true },
)

onBeforeUnmount(() => {
  observer?.disconnect()
  observer = null
})
</script>

<template>
  <div ref="root" class="seg" role="tablist" :aria-label="ariaLabel">
    <i ref="pill" aria-hidden="true"></i>
    <button
      v-for="(option, index) in options"
      :key="option.value"
      class="seg-btn"
      :class="{ on: option.value === modelValue }"
      type="button"
      role="tab"
      :aria-selected="option.value === modelValue ? 'true' : 'false'"
      :tabindex="option.value === modelValue ? 0 : -1"
      @click="select(option.value)"
      @keydown="onKeydown($event, index)"
    >
      {{ option.label }}
    </button>
  </div>
</template>
