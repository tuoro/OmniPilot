<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { downloadersApi, errorMessage } from '../../api/client'
import type { DownloaderRecord } from '../../api/types'
import { downloaderKindLabel } from '../../lib/admin'
import { useConnectionTest } from '../../lib/connectionTest'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import AdminRow from './AdminRow.vue'
import DownloaderEditSheet from './DownloaderEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

const downloaders = ref<DownloaderRecord[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return downloaders.value.length === 0 ? 'empty' : 'ready'
})

const editOpen = ref(false)
const editing = ref<DownloaderRecord | null>(null)

const toggling = reactive(new Set<number>())
const rowErrors = reactive<Record<number, string>>({})
const deletingId = ref<number | null>(null)
const deleteErrors = reactive<Record<number, string>>({})

async function loadDownloaders(): Promise<void> {
  if (loading.value) return
  loading.value = true
  loadError.value = null
  try {
    const page = await downloadersApi.listAdmin({ page: 1, page_size: 200 })
    downloaders.value = page.items
    loaded.value = true
  } catch (error) {
    loadError.value = errorMessage(error, '下载器列表没有加载出来')
  } finally {
    loading.value = false
  }
}

function openCreate(): void {
  editing.value = null
  editOpen.value = true
}

function openEdit(item: DownloaderRecord): void {
  editing.value = item
  editOpen.value = true
}

function onSaved(saved: DownloaderRecord): void {
  const index = downloaders.value.findIndex((item) => item.id === saved.id)
  if (index >= 0) downloaders.value.splice(index, 1, saved)
  else downloaders.value.push(saved)
}

function replaceItem(updated: DownloaderRecord): void {
  const index = downloaders.value.findIndex((item) => item.id === updated.id)
  if (index >= 0) downloaders.value.splice(index, 1, updated)
}

async function toggleActive(item: DownloaderRecord, next: boolean): Promise<void> {
  if (toggling.has(item.id)) return
  const previous = item.is_active
  item.is_active = next
  toggling.add(item.id)
  delete rowErrors[item.id]
  try {
    replaceItem(await downloadersApi.update(item.id, { is_active: next }))
  } catch (error) {
    item.is_active = previous
    rowErrors[item.id] = errorMessage(error, '开关没有保存')
  } finally {
    toggling.delete(item.id)
  }
}

const { notes: testNotes, run: runTest } = useConnectionTest((id) => downloadersApi.test(id))

async function removeItem(item: DownloaderRecord): Promise<void> {
  if (deletingId.value !== null) return
  deletingId.value = item.id
  delete deleteErrors[item.id]
  try {
    await downloadersApi.remove(item.id)
    downloaders.value = downloaders.value.filter((entry) => entry.id !== item.id)
  } catch (error) {
    deleteErrors[item.id] = errorMessage(error, '下载器没有删除成功')
  } finally {
    deletingId.value = null
  }
}

onMounted(() => {
  void loadDownloaders()
})

</script>

<template>
  <section class="sct control-downloaders" aria-label="下载器">
    <div class="section-head">
      <div class="sh">
        <h2>下载器</h2>
        <span class="s">推送种子时使用的 qBittorrent / Transmission</span>
      </div>
      <div class="admin-head-actions">
        <AppButton label="添加下载器" icon="plus" variant="pri" size="sm" @click="openCreate" />
      </div>
    </div>

    <AsyncState
      :state="state"
      loading-title="正在加载下载器"
      error-title="下载器列表没有加载出来"
      :error-message="loadError ?? undefined"
      :retrying="loading"
      empty-title="还没有下载器"
      empty-message="添加下载器后，搜源结果才能推送到下载任务。"
      skeleton="rows"
      :rows="2"
      @retry="loadDownloaders"
    >
      <div class="admin-list">
        <AdminRow
          v-for="item in downloaders"
          :key="item.id"
          :name="item.name"
          :dim="!item.is_active"
          :actions="[{ label: '测试连接', icon: 'link', run: () => void runTest(item.id) }]"
          :note="testNotes[item.id]"
          :error="rowErrors[item.id] || deleteErrors[item.id]"
          :delete-note="`删除下载器「${item.name}」后无法恢复，历史下载记录仍会保留。`"
          :deleting="deletingId === item.id"
          @edit="openEdit(item)"
          @delete="removeItem(item)"
        >
          <template #badges>
            <Badge
              v-if="downloaderKindLabel(item.kind) !== item.name"
              :label="downloaderKindLabel(item.kind)"
            />
            <Badge v-if="item.is_default" label="默认" />
          </template>
          <span>{{ item.base_url }}</span>
          <template #control>
            <ToggleSwitch
              :model-value="item.is_active"
              :ariaLabel="`${item.name} 启用开关`"
              :disabled="toggling.has(item.id)"
              @update:model-value="(next: boolean) => toggleActive(item, next)"
            />
          </template>
        </AdminRow>
      </div>
    </AsyncState>

    <DownloaderEditSheet v-model:open="editOpen" :downloader="editing" @saved="onSaved" />
  </section>
</template>
