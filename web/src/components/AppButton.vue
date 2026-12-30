<script setup lang="ts">
import { computed } from 'vue'
import { type IconName } from './Icon.vue'
import SwapText from './SwapText.vue'

type ButtonVariant = 'pri' | 'sec' | 'glass' | 'dng' | 'done'
type ButtonSize = 'default' | 'hero' | 'header' | 'sm' | 'xs'
type ButtonState = 'idle' | 'loading' | 'success' | 'error'

const props = withDefaults(
  defineProps<{
    label: string
    variant?: ButtonVariant
    size?: ButtonSize
    state?: ButtonState
    disabled?: boolean
    icon?: IconName
    type?: 'button' | 'submit' | 'reset'
    loadingText?: string
    successText?: string
    errorText?: string
  }>(),
  {
    variant: 'sec',
    size: 'default',
    state: 'idle',
    disabled: false,
    type: 'button',
    loadingText: '处理中',
    successText: '已完成',
    errorText: '操作失败',
  },
)

const emit = defineEmits<{
  click: [event: MouseEvent]
}>()

const isDisabled = computed(
  () =>
    props.disabled ||
    props.state === 'loading' ||
    props.state === 'success' ||
    props.variant === 'done',
)

const displayText = computed(() => {
  switch (props.state) {
    case 'loading':
      return props.loadingText
    case 'success':
      return props.successText
    case 'error':
      return props.errorText
    default:
      return props.label
  }
})

const displayIcon = computed<IconName | undefined>(() => {
  if (props.state === 'success') return 'check'
  if (props.state === 'error') return 'x'
  if (props.state === 'loading') return undefined
  if (props.variant === 'done' && !props.icon) return 'check'
  return props.icon
})

const spinner = computed(() => props.state === 'loading')

function onClick(event: MouseEvent): void {
  if (isDisabled.value) return
  emit('click', event)
}
</script>

<template>
  <button
    class="btn"
    :class="[
      variant,
      size === 'default' ? '' : size,
      { glass: variant === 'glass', 'state-error': state === 'error', 'state-success': state === 'success' },
    ]"
    :type="type"
    :disabled="isDisabled"
    :aria-busy="state === 'loading' ? 'true' : undefined"
    @click="onClick"
  >
    <SwapText
      :text="displayText"
      :icon="displayIcon"
      :spinner="spinner"
      :smooth-width="true"
    />
  </button>
</template>
