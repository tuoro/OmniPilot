<script setup lang="ts">
import AppButton from '../AppButton.vue'
import Fold from '../Fold.vue'
import Icon from '../Icon.vue'

defineProps<{
  label: string
  value: string
  open: boolean
  busy: 'save' | 'clear' | null
  hint?: string
  /** 不给就没有清除按钮。 */
  clearLabel?: string
}>()

const emit = defineEmits<{ toggle: []; save: []; clear: [] }>()
</script>

<template>
  <div class="setting-row">
    <button
      type="button"
      class="setting-line"
      :aria-expanded="open"
      :disabled="busy !== null"
      @click="emit('toggle')"
    >
      <span class="setting-label">{{ label }}</span>
      <span class="setting-value el">{{ value }}</span>
      <Icon name="right" class="setting-go" />
    </button>
    <Fold :open="open">
      <form class="setting-edit" @submit.prevent="emit('save')">
        <slot />
        <AppButton
          label="保存"
          type="submit"
          variant="pri"
          size="sm"
          :state="busy === 'save' ? 'loading' : 'idle'"
          loading-text="保存中…"
        />
        <AppButton
          v-if="clearLabel"
          :label="clearLabel"
          variant="sec"
          size="sm"
          :state="busy === 'clear' ? 'loading' : 'idle'"
          loading-text="保存中…"
          @click="emit('clear')"
        />
        <p v-if="hint" class="admin-hint">{{ hint }}</p>
      </form>
    </Fold>
  </div>
</template>
