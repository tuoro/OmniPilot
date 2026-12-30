<script setup lang="ts">
import { computed, useId } from 'vue'

const props = withDefaults(
  defineProps<{
    modelValue: string
    size?: 'default' | 'compact' | 'number'
    label?: string
    prefix?: string
    suffix?: string
    error?: string
    placeholder?: string
    type?: 'text' | 'password' | 'email' | 'search' | 'url'
    inputMode?: 'text' | 'decimal' | 'numeric' | 'search' | 'email' | 'tel' | 'url' | 'none'
    disabled?: boolean
    autocomplete?: string
    name?: string
    maxlength?: number
  }>(),
  {
    size: 'default',
    type: 'text',
    disabled: false,
    autocomplete: 'off',
  },
)

const emit = defineEmits<{
  'update:modelValue': [value: string]
}>()

const uid = useId()
const inputId = `${uid}-input`
const errorId = `${uid}-error`

const describedBy = computed(() => (props.error ? errorId : undefined))

function onInput(event: Event): void {
  if (event.target instanceof HTMLInputElement) emit('update:modelValue', event.target.value)
}
</script>

<template>
  <div class="field" :class="`field-${size}`">
    <label v-if="label" class="field-label" :for="inputId">{{ label }}</label>
    <div class="fld">
      <span v-if="prefix" class="field-affix">{{ prefix }}</span>
      <input
        :id="inputId"
        :name="name"
        :type="type"
        :value="modelValue"
        :placeholder="placeholder"
        :inputmode="inputMode"
        :autocomplete="autocomplete"
        :maxlength="maxlength"
        :disabled="disabled"
        :aria-invalid="error ? 'true' : undefined"
        :aria-describedby="describedBy"
        @input="onInput"
      />
      <span v-if="suffix" class="field-affix">{{ suffix }}</span>
    </div>
    <p v-if="error" :id="errorId" class="field-error" role="alert">{{ error }}</p>
  </div>
</template>
