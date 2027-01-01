<script setup lang="ts">
import AppButton from '../AppButton.vue'
import Fold from '../Fold.vue'

defineProps<{
  label: string
  value: string
  /** 需要留意的值，例如该填却没填。 */
  warn?: boolean
  /** 收起时按钮上的字。 */
  action: string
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
    <div class="setting-line">
      <span class="setting-label">{{ label }}</span>
      <span class="setting-value el" :class="{ warn }">{{ value }}</span>
      <AppButton
        :label="open ? '取消' : action"
        variant="sec"
        size="xs"
        :disabled="busy !== null"
        @click="emit('toggle')"
      />
    </div>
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
