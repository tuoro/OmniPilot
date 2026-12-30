<script setup lang="ts">
import Icon, { type IconName } from './Icon.vue'

const props = withDefaults(
  defineProps<{
    icon: IconName
    ariaLabel: string
    glass?: boolean
    disabled?: boolean
    type?: 'button' | 'submit' | 'reset'
  }>(),
  {
    glass: false,
    disabled: false,
    type: 'button',
  },
)

const emit = defineEmits<{
  click: [event: MouseEvent]
}>()

function onClick(event: MouseEvent): void {
  if (props.disabled) return
  emit('click', event)
}
</script>

<template>
  <button
    class="ib"
    :class="{ glass }"
    :type="type"
    :aria-label="ariaLabel"
    :title="ariaLabel"
    :disabled="disabled"
    @click="onClick"
  >
    <Icon :name="icon" />
  </button>
</template>
