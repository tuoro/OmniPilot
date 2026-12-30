<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { errorMessage, watchersApi } from '../../api/client'
import type { WatchDirectoryRecord } from '../../api/types'
import { transferModeLabel } from '../../lib/status'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import AdminDeleteConfirm from './AdminDeleteConfirm.vue'
import WatcherEditSheet from './WatcherEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

const watchers = ref<WatchDirectoryRecord[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return watchers.value.length === 0 ? 'empty' : 'ready'
})

const editOpen = ref(false)
const editing = ref<WatchDirectoryRecord | null>(null)

const toggling = reactive(new Set<number>())
const rowErrors = reactive<Record<number, string>>({})
const deletingId = ref<number | null>(null)
const deleteErrors = reactive<Record<number, string>>({})

async function loadWatchers(): Promise<void> {
  if (loading.value) return
  loading.value = true
  loadError.value = null
  try {
    const page = await watchersApi.list({ page: 1, page_size: 200 })
    watchers.value = page.items
    loaded.value = true
  } catch (error) {
    loadError.value = errorMessage(error, '目录监控列表没有加载出来')
  } finally {
    loading.value = false
  }
}

function openCreate(): void {
  editing.value = null
  editOpen.value = true
}

function openEdit(item: WatchDirectoryRecord): void {
  editing.value = item
  editOpen.value = true
}

function onSaved(saved: WatchDirectoryRecord): void {
  const index = watchers.value.findIndex((item) => item.id === saved.id)
  if (index >= 0) watchers.value.splice(index, 1, saved)
  else watchers.value.push(saved)
}

function replaceItem(updated: WatchDirectoryRecord): void {
  const index = watchers.value.findIndex((item) => item.id === updated.id)
  if (index >= 0) watchers.value.splice(index, 1, updated)
}

async function toggleActive(item: WatchDirectoryRecord, next: boolean): Promise<void> {
  if (toggling.has(item.id)) return
  const previous = item.is_active
  item.is_active = next
  toggling.add(item.id)
  delete rowErrors[item.id]
  try {
    replaceItem(await watchersApi.update(item.id, { is_active: next }))
  } catch (error) {
    item.is_active = previous
    rowErrors[item.id] = errorMessage(error, '开关没有保存')
  } finally {
    toggling.delete(item.id)
  }
}

async function removeItem(item: WatchDirectoryRecord): Promise<void> {
  if (deletingId.value !== null) return
  deletingId.value = item.id
  delete deleteErrors[item.id]
  try {
    await watchersApi.remove(item.id)
    watchers.value = watchers.value.filter((entry) => entry.id !== item.id)
  } catch (error) {
    deleteErrors[item.id] = errorMessage(error, '目录监控没有删除成功')
  } finally {
    deletingId.value = null
  }
}

onMounted(() => {
  void loadWatchers()
})
</script>

<template>
  <section class="sct control-watchers" aria-label="目录监控">
    <div class="section-head">
      <div class="sh">
        <h2>目录监控</h2>
        <span class="s">监听下载完成的文件，整理并入库</span>
      </div>
      <div class="admin-head-actions">
        <AppButton label="添加目录监控" icon="plus" variant="pri" size="sm" @click="openCreate" />
      </div>
    </div>

    <AsyncState
      :state="state"
      loading-title="正在加载目录监控"
      error-title="目录监控列表没有加载出来"
      :error-message="loadError ?? undefined"
      :retrying="loading"
      empty-title="还没有目录监控"
      empty-message="添加目录监控后，下载完成的文件会自动整理入库。"
      skeleton="rows"
      :rows="2"
      @retry="loadWatchers"
    >
      <div class="admin-list">
        <article v-for="item in watchers" :key="item.id" class="admin-row">
          <div class="admin-row-main">
            <div class="admin-row-title">
              <span class="admin-row-name">{{ item.name }}</span>
              <Badge :label="transferModeLabel(item.transfer_mode)" />
              <span v-if="!item.is_active" class="t3">已停用</span>
            </div>
            <div class="admin-row-meta">
              <span class="mono">{{ item.source_dir }} → {{ item.target_dir }}</span>
            </div>
          </div>

          <div class="admin-row-actions">
            <ToggleSwitch
              :model-value="item.is_active"
              :ariaLabel="`${item.name} 启用开关`"
              :disabled="toggling.has(item.id)"
              @update:model-value="(next: boolean) => toggleActive(item, next)"
            />
            <AppButton label="编辑" variant="sec" size="xs" @click="openEdit(item)" />
            <AdminDeleteConfirm
              :busy="deletingId === item.id"
              :error="deleteErrors[item.id] ?? ''"
              :note="`删除目录监控「${item.name}」后无法恢复，已经入库的文件不受影响。`"
              @confirm="removeItem(item)"
            />
          </div>

          <div v-if="rowErrors[item.id]" class="admin-row-detail">
            <p class="control-inline-error" role="alert">{{ rowErrors[item.id] }}</p>
          </div>
        </article>
      </div>
    </AsyncState>

    <WatcherEditSheet v-model:open="editOpen" :watcher="editing" @saved="onSaved" />
  </section>
</template>
