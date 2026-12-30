<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { formatNumber } from '../lib/format'
import Icon from './Icon.vue'

const props = withDefaults(
  defineProps<{
    modelValue: number
    ariaLabel: string
    step?: number
    min?: number
    max?: number
    defaultValue?: number
    disabled?: boolean
  }>(),
  {
    step: 1,
    disabled: false,
  },
)

const emit = defineEmits<{
  'update:modelValue': [value: number]
}>()

const focused = ref(false)
const draft = ref(String(props.modelValue))

const changed = computed(
  () => props.defaultValue !== undefined && props.modelValue !== props.defaultValue,
)

const defaultHint = computed(() =>
  props.defaultValue === undefined ? '' : formatNumber(props.defaultValue),
)

const atMin = computed(() => props.min !== undefined && props.modelValue <= props.min)
const atMax = computed(() => props.max !== undefined && props.modelValue >= props.max)

watch(
  () => props.modelValue,
  (value) => {
    if (!focused.value) draft.value = String(value)
  },
)

function clamp(value: number): number {
  let next = value
  if (props.min !== undefined) next = Math.max(props.min, next)
  if (props.max !== undefined) next = Math.min(props.max, next)
  return next
}

function commit(): void {
  const raw = draft.value.trim().replace('−', '-')
  if (raw === '' || raw === '-' || raw === '+') {
    draft.value = String(props.modelValue)
    return
  }
  const parsed = Number(raw)
  if (!Number.isFinite(parsed)) {
    draft.value = String(props.modelValue)
    return
  }
  const next = clamp(Math.round(parsed))
  draft.value = String(next)
  if (next !== props.modelValue) emit('update:modelValue', next)
}

function onInput(event: Event): void {
  if (event.target instanceof HTMLInputElement) draft.value = event.target.value
}

function onBlur(): void {
  focused.value = false
  commit()
}

function stepBy(direction: 1 | -1): void {
  const raw = props.modelValue + props.step * direction
  const next = clamp(Number(raw.toFixed(6)))
  draft.value = String(next)
  if (next !== props.modelValue) emit('update:modelValue', next)
}
</script>

<template>
  <span class="stp-wrap">
    <small v-if="changed" class="stp-default num" aria-live="polite">默认 {{ defaultHint }}</small>
    <span class="stp" :class="{ changed }">
      <button
        type="button"
        :aria-label="`${ariaLabel}减少 ${formatNumber(step)}`"
        :disabled="disabled || atMin"
        @click="stepBy(-1)"
      >
        <Icon name="minus" />
      </button>
      <input
        class="num"
        type="text"
        inputmode="decimal"
        maxlength="8"
        autocomplete="off"
        :value="draft"
        :aria-label="ariaLabel"
        :disabled="disabled"
        @focus="focused = true"
        @blur="onBlur"
        @input="onInput"
        @keydown.enter.prevent="commit"
        @keydown.up.prevent="stepBy(1)"
        @keydown.down.prevent="stepBy(-1)"
      />
      <button
        type="button"
        :aria-label="`${ariaLabel}增加 ${formatNumber(step)}`"
        :disabled="disabled || atMax"
        @click="stepBy(1)"
      >
        <Icon name="plus" />
      </button>
    </span>
  </span>
</template>
