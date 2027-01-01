<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { errorMessage, mediaServersApi } from '../../api/client'
import type { MediaServerRecord } from '../../api/types'
import { mediaServerKindLabel } from '../../lib/admin'
import { useConnectionTest } from '../../lib/connectionTest'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import AdminRow from './AdminRow.vue'
import MediaServerEditSheet from './MediaServerEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

const servers = ref<MediaServerRecord[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return servers.value.length === 0 ? 'empty' : 'ready'
})

const editOpen = ref(false)
const editing = ref<MediaServerRecord | null>(null)

const toggling = reactive(new Set<number>())
const rowErrors = reactive<Record<number, string>>({})
const deletingId = ref<number | null>(null)
const deleteErrors = reactive<Record<number, string>>({})

async function loadServers(): Promise<void> {
  if (loading.value) return
  loading.value = true
  loadError.value = null
  try {
    const page = await mediaServersApi.list({ page: 1, page_size: 200 })
    servers.value = page.items
    loaded.value = true
  } catch (error) {
    loadError.value = errorMessage(error, '媒体服务器列表没有加载出来')
  } finally {
    loading.value = false
  }
}

function openCreate(): void {
  editing.value = null
  editOpen.value = true
}

function openEdit(item: MediaServerRecord): void {
  editing.value = item
  editOpen.value = true
}

function onSaved(saved: MediaServerRecord): void {
  const index = servers.value.findIndex((item) => item.id === saved.id)
  if (index >= 0) servers.value.splice(index, 1, saved)
  else servers.value.push(saved)
}

function replaceItem(updated: MediaServerRecord): void {
  const index = servers.value.findIndex((item) => item.id === updated.id)
  if (index >= 0) servers.value.splice(index, 1, updated)
}

async function toggleActive(item: MediaServerRecord, next: boolean): Promise<void> {
  if (toggling.has(item.id)) return
  const previous = item.is_active
  item.is_active = next
  toggling.add(item.id)
  delete rowErrors[item.id]
  try {
    replaceItem(await mediaServersApi.update(item.id, { is_active: next }))
  } catch (error) {
    item.is_active = previous
    rowErrors[item.id] = errorMessage(error, '开关没有保存')
  } finally {
    toggling.delete(item.id)
  }
}

const { notes: testNotes, run: runTest } = useConnectionTest((id) => mediaServersApi.test(id))

async function removeItem(item: MediaServerRecord): Promise<void> {
  if (deletingId.value !== null) return
  deletingId.value = item.id
  delete deleteErrors[item.id]
  try {
    await mediaServersApi.remove(item.id)
    servers.value = servers.value.filter((entry) => entry.id !== item.id)
  } catch (error) {
    deleteErrors[item.id] = errorMessage(error, '媒体服务器没有删除成功')
  } finally {
    deletingId.value = null
  }
}

onMounted(() => {
  void loadServers()
})

</script>

<template>
  <section class="sct control-media-servers" aria-label="媒体服务器">
    <div class="section-head">
      <div class="sh">
        <h2>媒体服务器</h2>
        <span class="s">入库完成后自动刷新 Plex / Emby / Jellyfin</span>
      </div>
      <div class="admin-head-actions">
        <AppButton
          label="添加媒体服务器"
          icon="plus"
          variant="sec"
          size="sm"
          @click="openCreate"
        />
      </div>
    </div>

    <AsyncState
      :state="state"
      loading-title="正在加载媒体服务器"
      error-title="媒体服务器列表没有加载出来"
      :error-message="loadError ?? undefined"
      :retrying="loading"
      empty-title="还没有媒体服务器"
      empty-message="添加媒体服务器后，入库完成会自动通知它刷新。"
      skeleton="rows"
      :rows="2"
      @retry="loadServers"
    >
      <div class="admin-list">
        <AdminRow
          v-for="item in servers"
          :key="item.id"
          :name="item.name"
          :dim="!item.is_active"
          :actions="[{ label: '测试连接', icon: 'link', run: () => void runTest(item.id) }]"
          :note="testNotes[item.id]"
          :error="rowErrors[item.id] || deleteErrors[item.id]"
          :delete-note="`删除媒体服务器「${item.name}」后无法恢复，入库将不再刷新它。`"
          :deleting="deletingId === item.id"
          @edit="openEdit(item)"
          @delete="removeItem(item)"
        >
          <template #badges>
            <Badge :label="mediaServerKindLabel(item.kind)" />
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

    <MediaServerEditSheet v-model:open="editOpen" :server="editing" @saved="onSaved" />
  </section>
</template>
