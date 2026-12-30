<script setup lang="ts">
import { ref } from 'vue'
import { useModalOverlay, type InertTarget } from '../lib/overlay'

const props = withDefaults(
  defineProps<{
    open: boolean
    ariaLabel: string
    inertTarget?: InertTarget
    /** 追加在 `.sheet` 上的类名，用来定制尺寸（如优先级方案编辑器的 760×720）。 */
    panelClass?: string
  }>(),
  {
    inertTarget: '#app-content',
    panelClass: '',
  },
)

const emit = defineEmits<{
  'update:open': [value: boolean]
  close: []
}>()

const dialogRef = ref<HTMLElement | null>(null)

function close(): void {
  if (!props.open) return
  emit('update:open', false)
  emit('close')
}

const { rendered, active, onBackdrop } = useModalOverlay({
  open: () => props.open,
  onClose: close,
  dialogRef,
  inertTarget: () => props.inertTarget,
})
</script>

<template>
  <Teleport to="#app-overlays">
    <div v-if="rendered" class="ov" :class="{ on: active }">
      <div class="bk0" @click="onBackdrop"></div>
      <section
        ref="dialogRef"
        class="sheet glass pan"
        :class="panelClass"
        role="dialog"
        aria-modal="true"
        :aria-label="ariaLabel"
        tabindex="-1"
      >
        <div class="gr" aria-hidden="true"></div>
        <div class="in0">
          <slot />
        </div>
        <footer v-if="$slots.footer" class="ff">
          <slot name="footer" />
        </footer>
      </section>
    </div>
  </Teleport>
</template>
