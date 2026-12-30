<script setup lang="ts">
import { ref } from 'vue'
import AppButton from '../AppButton.vue'
import Fold from '../Fold.vue'

const props = withDefaults(
  defineProps<{
    busy?: boolean
    error?: string
    disabled?: boolean
    disabledReason?: string
    confirmText?: string
    note?: string
  }>(),
  {
    busy: false,
    error: '',
    disabled: false,
    disabledReason: '',
    confirmText: '确认删除',
    note: '删除后无法恢复。',
  },
)

const emit = defineEmits<{
  confirm: []
}>()

const open = ref(false)

function toggle(): void {
  if (props.disabled) return
  open.value = !open.value
}

function cancel(): void {
  if (props.busy) return
  open.value = false
}

function confirm(): void {
  if (props.busy) return
  emit('confirm')
}
</script>

<template>
  <div class="admin-delete">
    <button
      v-if="!disabled"
      type="button"
      class="admin-link"
      :aria-expanded="open ? 'true' : 'false'"
      @click="toggle"
    >
      删除
    </button>
    <span v-else class="admin-delete-disabled">{{ disabledReason }}</span>
    <Fold :open="open && !disabled">
      <div class="admin-delete-panel">
        <p class="admin-delete-text">{{ note }}</p>
        <div class="admin-delete-actions">
          <AppButton label="取消" variant="sec" size="xs" :disabled="busy" @click="cancel" />
          <AppButton
            :label="confirmText"
            variant="dng"
            size="xs"
            :state="busy ? 'loading' : 'idle'"
            loading-text="删除中…"
            @click="confirm"
          />
        </div>
        <p v-if="error" class="control-inline-error" role="alert">{{ error }}</p>
      </div>
    </Fold>
  </div>
</template>
