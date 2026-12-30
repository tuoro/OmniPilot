<script setup lang="ts">
import { computed } from 'vue'
import Icon from './Icon.vue'

type FilterState = 'off' | 'include' | 'exclude'

const props = withDefaults(
  defineProps<{
    modelValue: FilterState
    label: string
    triState?: boolean
    disabled?: boolean
  }>(),
  {
    triState: false,
    disabled: false,
  },
)

const emit = defineEmits<{
  'update:modelValue': [value: FilterState]
}>()

const state = computed<FilterState>(() => {
  if (props.triState) return props.modelValue
  return props.modelValue === 'off' ? 'off' : 'include'
})

const stateLabel = computed(() => {
  if (state.value === 'include') return '只要'
  if (state.value === 'exclude') return '不要'
  return '未筛选'
})

const ariaLabel = computed(() => `${props.label}，${stateLabel.value}`)

function cycle(): void {
  if (props.disabled) return
  let next: FilterState
  if (props.triState) {
    next = state.value === 'off' ? 'include' : state.value === 'include' ? 'exclude' : 'off'
  } else {
    next = state.value === 'off' ? 'include' : 'off'
  }
  emit('update:modelValue', next)
}
</script>

<template>
  <button
    class="chip"
    :class="{ on: state === 'include', no: state === 'exclude' }"
    type="button"
    :aria-label="ariaLabel"
    :aria-pressed="state !== 'off' ? 'true' : 'false'"
    :disabled="disabled"
    @click="cycle"
  >
    <Icon v-if="state === 'include'" name="check" />
    <Icon v-else-if="state === 'exclude'" name="x" />
    <span>{{ label }}</span>
  </button>
</template>
