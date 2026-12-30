<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import { errorMessage, mediaServersApi } from '../../api/client'
import type { MediaServerRecord, MediaServerTestResult } from '../../api/types'
import { mediaServerKindLabel } from '../../lib/admin'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import AdminDeleteConfirm from './AdminDeleteConfirm.vue'
import MediaServerEditSheet from './MediaServerEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'
type TestPhase = 'idle' | 'loading' | 'success' | 'error'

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
const testPhases = reactive<Record<number, TestPhase>>({})
const testResults = reactive<Record<number, MediaServerTestResult>>({})
const testErrors = reactive<Record<number, string>>({})
const testTimers = new Map<number, number>()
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

function testLabel(id: number): string {
  const phase = testPhases[id] ?? 'idle'
  if (phase === 'loading') return '测试中…'
  if (phase === 'error') return '连接失败'
  if (phase === 'success') return '已连接'
  return '测试连接'
}

function testIcon(id: number): 'check' | 'x' | undefined {
  const phase = testPhases[id] ?? 'idle'
  if (phase === 'success') return 'check'
  if (phase === 'error') return 'x'
  return undefined
}

function testNote(id: number): string {
  const result = testResults[id]
  if (result) {
    if (result.ok) {
      const name = result.server_name ? ` · ${result.server_name}` : ''
      const version = result.version ? ` · ${result.version}` : ''
      return `连接成功${name}${version} · ${result.elapsed_ms} ms`
    }
    return `连接失败 · ${result.elapsed_ms} ms${result.message.trim() ? ` · ${result.message.trim()}` : ''}`
  }
  return testErrors[id] ?? ''
}

function testOk(id: number): boolean {
  return testResults[id]?.ok === true
}

function scheduleRevert(id: number): void {
  const existing = testTimers.get(id)
  if (existing !== undefined) window.clearTimeout(existing)
  const timer = window.setTimeout(() => {
    testTimers.delete(id)
    if (testPhases[id] === 'error') testPhases[id] = 'idle'
  }, 2000)
  testTimers.set(id, timer)
}

async function testServer(item: MediaServerRecord): Promise<void> {
  if (testPhases[item.id] === 'loading') return
  delete testErrors[item.id]
  delete testResults[item.id]
  testPhases[item.id] = 'loading'
  try {
    const result = await mediaServersApi.test(item.id)
    testResults[item.id] = result
    if (result.ok) {
      testPhases[item.id] = 'success'
    } else {
      testPhases[item.id] = 'error'
      scheduleRevert(item.id)
    }
  } catch (error) {
    testErrors[item.id] = errorMessage(error, '测试连接失败')
    testPhases[item.id] = 'error'
    scheduleRevert(item.id)
  }
}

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

onBeforeUnmount(() => {
  for (const timer of testTimers.values()) window.clearTimeout(timer)
  testTimers.clear()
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
          variant="pri"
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
        <article v-for="item in servers" :key="item.id" class="admin-row">
          <div class="admin-row-main">
            <div class="admin-row-title">
              <span class="admin-row-name">{{ item.name }}</span>
              <Badge :label="mediaServerKindLabel(item.kind)" />
            </div>
            <div class="admin-row-meta">
              <span class="mono">{{ item.base_url }}</span>
              <span v-if="!item.is_active">已停用</span>
            </div>
          </div>

          <div class="admin-row-actions">
            <ToggleSwitch
              :model-value="item.is_active"
              :ariaLabel="`${item.name} 启用开关`"
              :disabled="toggling.has(item.id)"
              @update:model-value="(next: boolean) => toggleActive(item, next)"
            />
            <AppButton
              :label="testLabel(item.id)"
              :icon="testIcon(item.id)"
              variant="sec"
              size="xs"
              :state="testPhases[item.id] === 'loading' ? 'loading' : testPhases[item.id] === 'error' ? 'error' : 'idle'"
              loading-text="测试中…"
              error-text="连接失败"
              @click="testServer(item)"
            />
            <span
              v-if="testNote(item.id)"
              class="admin-test-result"
              :class="testOk(item.id) ? 'good' : 'warn'"
            >
              {{ testNote(item.id) }}
            </span>
            <AppButton label="编辑" variant="sec" size="xs" @click="openEdit(item)" />
            <AdminDeleteConfirm
              :busy="deletingId === item.id"
              :error="deleteErrors[item.id] ?? ''"
              :note="`删除媒体服务器「${item.name}」后无法恢复，入库将不再刷新它。`"
              @confirm="removeItem(item)"
            />
          </div>

          <div v-if="rowErrors[item.id]" class="admin-row-detail">
            <p class="control-inline-error" role="alert">{{ rowErrors[item.id] }}</p>
          </div>
        </article>
      </div>
    </AsyncState>

    <MediaServerEditSheet v-model:open="editOpen" :server="editing" @saved="onSaved" />
  </section>
</template>
