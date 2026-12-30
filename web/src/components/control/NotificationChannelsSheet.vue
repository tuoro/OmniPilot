<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue'
import { errorMessage, notificationsApi } from '../../api/client'
import type { NotificationView } from '../../api/types'
import { notificationKindLabel } from '../../lib/control'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Sheet from '../Sheet.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import type { IconName } from '../Icon.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

interface TestState {
  phase: 'idle' | 'loading' | 'done'
  ok: boolean
  message: string
}

const props = defineProps<{ open: boolean }>()

const emit = defineEmits<{
  'update:open': [value: boolean]
}>()

const channels = ref<NotificationView[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)
const testStates = reactive<Record<number, TestState>>({})
const rowErrors = reactive<Record<number, string>>({})
const toggling = reactive(new Set<number>())

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return channels.value.length === 0 ? 'empty' : 'ready'
})

async function load(): Promise<void> {
  if (loading.value) return
  loading.value = true
  if (!loaded.value) loadError.value = null
  try {
    const page = await notificationsApi.list({ page: 1, page_size: 50 })
    channels.value = page.items
    loaded.value = true
    loadError.value = null
  } catch (error) {
    loadError.value = errorMessage(error, '通知渠道没有加载出来')
  } finally {
    loading.value = false
  }
}

watch(
  () => props.open,
  (open) => {
    if (!open) return
    channels.value = []
    loaded.value = false
    loadError.value = null
    for (const key of Object.keys(testStates)) delete testStates[Number(key)]
    for (const key of Object.keys(rowErrors)) delete rowErrors[Number(key)]
    toggling.clear()
    void load()
  },
  { immediate: true },
)

function testLabel(id: number): string {
  const stateForRow = testStates[id]
  if (!stateForRow || stateForRow.phase === 'idle') return '发送测试'
  if (stateForRow.phase === 'loading') return '发送中…'
  return stateForRow.ok ? '已送达' : '发送失败'
}

function testIcon(id: number): IconName | undefined {
  const stateForRow = testStates[id]
  if (!stateForRow || stateForRow.phase !== 'done') return undefined
  return stateForRow.ok ? 'check' : 'x'
}

function testMessage(id: number): string {
  const stateForRow = testStates[id]
  return stateForRow && stateForRow.phase === 'done' ? stateForRow.message : ''
}

async function sendTest(channel: NotificationView): Promise<void> {
  if (testStates[channel.id]?.phase === 'loading') return
  delete rowErrors[channel.id]
  testStates[channel.id] = { phase: 'loading', ok: false, message: '' }
  try {
    const result = await notificationsApi.test(channel.id)
    testStates[channel.id] = { phase: 'done', ok: result.ok, message: result.message }
  } catch (error) {
    testStates[channel.id] = {
      phase: 'done',
      ok: false,
      message: errorMessage(error, '发送测试失败'),
    }
  }
}

async function toggleChannel(channel: NotificationView, next: boolean): Promise<void> {
  if (toggling.has(channel.id)) return
  const previous = channel.enabled
  channel.enabled = next
  toggling.add(channel.id)
  delete rowErrors[channel.id]
  try {
    const updated = await notificationsApi.update(channel.id, { enabled: next })
    channels.value = channels.value.map((entry) => (entry.id === updated.id ? updated : entry))
  } catch (error) {
    channel.enabled = previous
    rowErrors[channel.id] = errorMessage(error, '开关没有保存')
  } finally {
    toggling.delete(channel.id)
  }
}

function onSheetOpen(value: boolean): void {
  emit('update:open', value)
}
</script>

<template>
  <Sheet
    :open="open"
    ariaLabel="通知渠道"
    panel-class="notification-sheet"
    @update:open="onSheetOpen"
  >
    <h3>通知渠道</h3>
    <p class="d0">入库、失败和追更结果会发到打开的渠道。添加和编辑渠道在后续步骤里。</p>

    <AsyncState
      :state="state"
      loading-title="正在加载通知渠道"
      error-title="通知渠道没有加载出来"
      :error-message="loadError ?? undefined"
      :retrying="loading"
      empty-title="还没有通知渠道"
      skeleton="rows"
      :rows="3"
      @retry="load"
    >
      <div class="notif-list">
        <div v-for="channel in channels" :key="channel.id" class="notif-row">
          <div class="notif-main">
            <span class="notif-kind">{{ notificationKindLabel(channel.kind) }}</span>
            <b class="notif-name el">{{ channel.name }}</b>
          </div>
          <div class="notif-actions">
            <AppButton
              :label="testLabel(channel.id)"
              :icon="testIcon(channel.id)"
              variant="sec"
              size="xs"
              :state="testStates[channel.id]?.phase === 'loading' ? 'loading' : 'idle'"
              loading-text="发送中…"
              @click="sendTest(channel)"
            />
            <ToggleSwitch
              :model-value="channel.enabled"
              :ariaLabel="`${channel.name}开关`"
              :disabled="toggling.has(channel.id)"
              @update:model-value="(next: boolean) => toggleChannel(channel, next)"
            />
          </div>
          <p v-if="testMessage(channel.id)" class="notif-test t3">{{ testMessage(channel.id) }}</p>
          <p v-if="rowErrors[channel.id]" class="control-inline-error" role="alert">
            {{ rowErrors[channel.id] }}
          </p>
        </div>
      </div>
    </AsyncState>
  </Sheet>
</template>
