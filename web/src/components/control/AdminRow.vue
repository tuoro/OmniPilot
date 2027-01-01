<script setup lang="ts">
import { ref } from 'vue'
import type { RowNote } from '../../lib/connectionTest'
import AppButton from '../AppButton.vue'
import Fold from '../Fold.vue'
import Icon, { type IconName } from '../Icon.vue'
import IconButton from '../IconButton.vue'
import Popover from '../Popover.vue'

export interface RowAction {
  label: string
  icon: IconName
  disabled?: boolean
  run: () => void
}

defineProps<{
  name: string
  /** 停用的条目整行变淡。 */
  dim?: boolean
  actions?: readonly RowAction[]
  note?: RowNote
  error?: string
  /** 删除前的说明；不给就没有删除。 */
  deleteNote?: string
  deleting?: boolean
}>()

const emit = defineEmits<{ edit: []; delete: [] }>()

const menuAnchor = ref<HTMLElement | null>(null)
const menuOpen = ref(false)
const confirming = ref(false)

function openMenu(event: MouseEvent): void {
  menuAnchor.value = event.currentTarget as HTMLElement
  menuOpen.value = true
}

function choose(run: () => void): void {
  menuOpen.value = false
  run()
}
</script>

<template>
  <article class="admin-row" :class="{ dim }">
    <button type="button" class="admin-row-main" @click="emit('edit')">
      <span class="admin-row-title">
        <span class="admin-row-name">{{ name }}</span>
        <slot name="badges" />
      </span>
      <span class="admin-row-meta"><slot /></span>
    </button>

    <div class="admin-row-actions">
      <slot name="control" />
      <IconButton icon="more" :ariaLabel="`${name}的更多操作`" @click="openMenu" />
    </div>

    <Fold class="admin-row-detail" :open="note !== undefined || Boolean(error)">
      <p v-if="error" class="admin-hint warn" role="alert">{{ error }}</p>
      <p v-else-if="note" class="admin-hint" :class="note.tone" role="status">{{ note.text }}</p>
    </Fold>
    <Fold v-if="deleteNote" class="admin-row-detail" :open="confirming">
      <div class="admin-confirm">
        <p>{{ deleteNote }}</p>
        <div>
          <AppButton label="取消" variant="sec" size="xs" :disabled="deleting" @click="confirming = false" />
          <AppButton
            label="删除"
            variant="dng"
            size="xs"
            :state="deleting ? 'loading' : 'idle'"
            loading-text="删除中…"
            @click="emit('delete')"
          />
        </div>
      </div>
    </Fold>

    <Popover v-model:open="menuOpen" :anchor="menuAnchor" :ariaLabel="`${name}的操作`" :width="200">
      <button type="button" class="pop-item" @click="choose(() => emit('edit'))">
        <span>编辑</span><Icon name="edit" />
      </button>
      <button
        v-for="action in actions"
        :key="action.label"
        type="button"
        class="pop-item"
        :disabled="action.disabled"
        @click="choose(action.run)"
      >
        <span>{{ action.label }}</span><Icon :name="action.icon" />
      </button>
      <template v-if="deleteNote">
        <hr />
        <button type="button" class="pop-item" @click="choose(() => (confirming = true))">
          <span class="bad">删除</span><Icon name="x" />
        </button>
      </template>
    </Popover>
  </article>
</template>
