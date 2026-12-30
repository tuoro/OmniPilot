<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import { downloadersApi, errorMessage } from '../../api/client'
import type { DownloaderRecord, DownloaderTestResult } from '../../api/types'
import { downloaderKindLabel } from '../../lib/admin'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import AdminDeleteConfirm from './AdminDeleteConfirm.vue'
import DownloaderEditSheet from './DownloaderEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'
type TestPhase = 'idle' | 'loading' | 'success' | 'error'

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
const testPhases = reactive<Record<number, TestPhase>>({})
const testResults = reactive<Record<number, DownloaderTestResult>>({})
const testErrors = reactive<Record<number, string>>({})
const testTimers = new Map<number, number>()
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
    const head = result.ok
      ? `连接成功${result.version ? ` · ${result.version}` : ''} · ${result.elapsed_ms} ms`
      : `连接失败 · ${result.elapsed_ms} ms`
    return result.message.trim() ? `${head} · ${result.message.trim()}` : head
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

async function testDownloader(item: DownloaderRecord): Promise<void> {
  if (testPhases[item.id] === 'loading') return
  delete testErrors[item.id]
  delete testResults[item.id]
  testPhases[item.id] = 'loading'
  try {
    const result = await downloadersApi.test(item.id)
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

onBeforeUnmount(() => {
  for (const timer of testTimers.values()) window.clearTimeout(timer)
  testTimers.clear()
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
        <article v-for="item in downloaders" :key="item.id" class="admin-row">
          <div class="admin-row-main">
            <div class="admin-row-title">
              <span class="admin-row-name">{{ item.name }}</span>
              <Badge :label="downloaderKindLabel(item.kind)" />
              <Badge v-if="item.is_default" label="默认" />
            </div>
            <div class="admin-row-meta">
              <span class="mono">{{ item.base_url }}</span>
              <span v-if="item.username">用户 {{ item.username }}</span>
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
              @click="testDownloader(item)"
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
              :note="`删除下载器「${item.name}」后无法恢复，历史下载记录仍会保留。`"
              @confirm="removeItem(item)"
            />
          </div>

          <div v-if="rowErrors[item.id]" class="admin-row-detail">
            <p class="control-inline-error" role="alert">{{ rowErrors[item.id] }}</p>
          </div>
        </article>
      </div>
    </AsyncState>

    <DownloaderEditSheet v-model:open="editOpen" :downloader="editing" @saved="onSaved" />
  </section>
</template>
