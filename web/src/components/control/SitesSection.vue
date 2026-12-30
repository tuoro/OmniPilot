<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import {
  errorMessage,
  sitesApi,
  type CookieCloudSyncResult,
  type SitePriorityUpdate,
} from '../../api/client'
import type { SiteRecord, SiteTestResult } from '../../api/types'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import IconButton from '../IconButton.vue'
import AdminDeleteConfirm from './AdminDeleteConfirm.vue'
import SiteCookieSheet from './SiteCookieSheet.vue'
import SiteEditSheet from './SiteEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'
type TestPhase = 'idle' | 'loading' | 'success' | 'error'

const sites = ref<SiteRecord[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)

const sortedSites = computed(() =>
  [...sites.value].sort((left, right) => left.priority - right.priority || left.id - right.id),
)

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return sites.value.length === 0 ? 'empty' : 'ready'
})

const priorityBusy = ref(false)
const priorityError = ref('')

const editOpen = ref(false)
const editing = ref<SiteRecord | null>(null)
const cookieOpen = ref(false)
const cookieSite = ref<SiteRecord | null>(null)

const testPhases = reactive<Record<number, TestPhase>>({})
const testResults = reactive<Record<number, SiteTestResult>>({})
const testErrors = reactive<Record<number, string>>({})
const testTimers = new Map<number, number>()

const deletingId = ref<number | null>(null)
const deleteErrors = reactive<Record<number, string>>({})

const syncing = ref(false)
const syncResult = ref<CookieCloudSyncResult | null>(null)
const syncError = ref('')

async function loadSites(): Promise<void> {
  if (loading.value) return
  loading.value = true
  loadError.value = null
  try {
    const page = await sitesApi.listAdmin({ page: 1, page_size: 200 })
    sites.value = page.items
    loaded.value = true
  } catch (error) {
    loadError.value = errorMessage(error, '站点列表没有加载出来')
  } finally {
    loading.value = false
  }
}

function openCreate(): void {
  editing.value = null
  editOpen.value = true
}

function openEdit(site: SiteRecord): void {
  editing.value = site
  editOpen.value = true
}

function openCookie(site: SiteRecord): void {
  cookieSite.value = site
  cookieOpen.value = true
}

function onSaved(saved: SiteRecord): void {
  const index = sites.value.findIndex((site) => site.id === saved.id)
  if (index >= 0) sites.value.splice(index, 1, saved)
  else sites.value.push(saved)
}

async function moveSite(index: number, direction: -1 | 1): Promise<void> {
  if (priorityBusy.value) return
  const target = index + direction
  const current = sortedSites.value
  if (target < 0 || target >= current.length) return
  const order = [...current]
  const [moved] = order.splice(index, 1)
  if (!moved) return
  order.splice(target, 0, moved)
  const updates: SitePriorityUpdate[] = []
  order.forEach((site, position) => {
    const next = position + 1
    if (site.priority !== next) updates.push({ id: site.id, priority: next })
  })
  if (updates.length === 0) return
  const previous = sites.value.map((site) => ({ ...site }))
  for (const update of updates) {
    const site = sites.value.find((entry) => entry.id === update.id)
    if (site) site.priority = update.priority
  }
  priorityBusy.value = true
  priorityError.value = ''
  try {
    await sitesApi.updatePriorities(updates)
  } catch (error) {
    sites.value = previous
    priorityError.value = errorMessage(error, '优先级没有保存')
  } finally {
    priorityBusy.value = false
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
      ? `连接成功${result.status_code !== null ? ` · HTTP ${result.status_code}` : ''} · ${result.elapsed_ms} ms`
      : `连接失败${result.status_code !== null ? ` · HTTP ${result.status_code}` : ''} · ${result.elapsed_ms} ms`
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

async function testSite(site: SiteRecord): Promise<void> {
  if (testPhases[site.id] === 'loading') return
  delete testErrors[site.id]
  delete testResults[site.id]
  testPhases[site.id] = 'loading'
  try {
    const result = await sitesApi.test(site.id)
    testResults[site.id] = result
    if (result.ok) {
      testPhases[site.id] = 'success'
    } else {
      testPhases[site.id] = 'error'
      scheduleRevert(site.id)
    }
  } catch (error) {
    testErrors[site.id] = errorMessage(error, '测试连接失败')
    testPhases[site.id] = 'error'
    scheduleRevert(site.id)
  }
}

async function removeSite(site: SiteRecord): Promise<void> {
  if (deletingId.value !== null) return
  deletingId.value = site.id
  delete deleteErrors[site.id]
  try {
    await sitesApi.remove(site.id)
    sites.value = sites.value.filter((entry) => entry.id !== site.id)
  } catch (error) {
    deleteErrors[site.id] = errorMessage(error, '站点没有删除成功')
  } finally {
    deletingId.value = null
  }
}

const syncNote = computed(() => {
  if (syncError.value) return syncError.value
  const result = syncResult.value
  if (!result) return ''
  const skipped =
    result.skipped_expired + result.skipped_blacklisted + result.skipped_cloudflare
  const base = `已更新 ${result.updated_sites} 个站点 · 域名 ${result.domain_count} 个`
  return skipped > 0 ? `${base} · 跳过 ${skipped} 条` : base
})

const syncOk = computed(() => syncError.value === '')

async function syncCookieCloud(): Promise<void> {
  if (syncing.value) return
  syncing.value = true
  syncError.value = ''
  syncResult.value = null
  try {
    syncResult.value = await sitesApi.cookiecloudSync()
  } catch (error) {
    syncError.value = errorMessage(error, 'CookieCloud 同步失败')
  } finally {
    syncing.value = false
  }
}

onMounted(() => {
  void loadSites()
})

onBeforeUnmount(() => {
  for (const timer of testTimers.values()) window.clearTimeout(timer)
  testTimers.clear()
})
</script>

<template>
  <section class="sct control-sites" aria-label="站点管理">
    <div class="section-head">
      <div class="sh">
        <h2>站点管理</h2>
        <span class="s">搜索时按优先级从高到低访问</span>
      </div>
      <div class="admin-head-actions">
        <span
          v-if="syncNote"
          class="admin-head-note"
          :class="syncOk ? 'good' : 'warn'"
          role="status"
        >
          {{ syncNote }}
        </span>
        <AppButton
          label="CookieCloud 同步"
          icon="cc"
          variant="sec"
          size="sm"
          :state="syncing ? 'loading' : 'idle'"
          loading-text="同步中…"
          @click="syncCookieCloud"
        />
        <AppButton label="添加站点" icon="plus" variant="pri" size="sm" @click="openCreate" />
      </div>
    </div>

    <p v-if="priorityError" class="control-inline-error" role="alert">{{ priorityError }}</p>

    <AsyncState
      :state="state"
      loading-title="正在加载站点"
      error-title="站点列表没有加载出来"
      :error-message="loadError ?? undefined"
      :retrying="loading"
      empty-title="还没有站点"
      empty-message="添加站点后，搜索会按优先级访问它们。"
      skeleton="rows"
      :rows="3"
      @retry="loadSites"
    >
      <div class="admin-list">
        <article v-for="(site, index) in sortedSites" :key="site.id" class="admin-row">
          <div class="admin-row-main">
            <div class="admin-row-title">
              <span class="admin-row-name">{{ site.name }}</span>
              <Badge :label="site.is_active ? '启用' : '停用'" />
            </div>
            <div class="admin-row-meta">
              <span class="mono">{{ site.domain }}</span>
              <span class="mono">{{ site.url }}</span>
              <span>优先级 {{ site.priority }}</span>
            </div>
          </div>

          <div class="admin-row-actions">
            <div class="admin-priority" role="group" :aria-label="`${site.name} 的优先级`">
              <IconButton
                icon="up"
                :ariaLabel="`${site.name} 上移`"
                :disabled="priorityBusy || index === 0"
                @click="moveSite(index, -1)"
              />
              <IconButton
                icon="dn"
                :ariaLabel="`${site.name} 下移`"
                :disabled="priorityBusy || index === sortedSites.length - 1"
                @click="moveSite(index, 1)"
              />
            </div>
            <AppButton label="Cookie" variant="sec" size="xs" @click="openCookie(site)" />
            <AppButton
              :label="testLabel(site.id)"
              :icon="testIcon(site.id)"
              variant="sec"
              size="xs"
              :state="testPhases[site.id] === 'loading' ? 'loading' : testPhases[site.id] === 'error' ? 'error' : 'idle'"
              loading-text="测试中…"
              error-text="连接失败"
              @click="testSite(site)"
            />
            <span
              v-if="testNote(site.id)"
              class="admin-test-result"
              :class="testOk(site.id) ? 'good' : 'warn'"
            >
              {{ testNote(site.id) }}
            </span>
            <AppButton label="编辑" variant="sec" size="xs" @click="openEdit(site)" />
            <AdminDeleteConfirm
              :busy="deletingId === site.id"
              :error="deleteErrors[site.id] ?? ''"
              :note="`删除站点「${site.name}」后无法恢复，相关下载记录的来源站点会置空。`"
              @confirm="removeSite(site)"
            />
          </div>
        </article>
      </div>
    </AsyncState>

    <SiteEditSheet v-model:open="editOpen" :site="editing" @saved="onSaved" />
    <SiteCookieSheet v-model:open="cookieOpen" :site="cookieSite" />
  </section>
</template>
