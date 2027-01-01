<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import {
  errorMessage,
  sitesApi,
  type CookieCloudSyncResult,
  type SitePriorityUpdate,
} from '../../api/client'
import type { SiteRecord } from '../../api/types'
import { useConnectionTest } from '../../lib/connectionTest'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import AdminRow, { type RowAction } from './AdminRow.vue'
import SiteCookieSheet from './SiteCookieSheet.vue'
import SiteEditSheet from './SiteEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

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

const { notes: testNotes, run: testSite } = useConnectionTest((id) => sitesApi.test(id))

const testingAll = ref(false)

async function testAll(): Promise<void> {
  testingAll.value = true
  await Promise.all(
    sortedSites.value.filter((site) => site.is_active).map((site) => testSite(site.id)),
  )
  testingAll.value = false
}

function siteActions(site: SiteRecord, index: number): RowAction[] {
  return [
    { label: '更新 Cookie', icon: 'key', run: () => openCookie(site) },
    { label: '测试连接', icon: 'link', run: () => void testSite(site.id) },
    {
      label: '上移',
      icon: 'up',
      disabled: priorityBusy.value || index === 0,
      run: () => void moveSite(index, -1),
    },
    {
      label: '下移',
      icon: 'dn',
      disabled: priorityBusy.value || index === sortedSites.value.length - 1,
      run: () => void moveSite(index, 1),
    },
  ]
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

</script>

<template>
  <section class="sct control-sites" aria-label="站点">
    <div class="section-head">
      <div class="sh">
        <h2>站点</h2>
        <span class="s">从上到下依次优先</span>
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
          v-if="sites.length > 0"
          label="测试全部"
          variant="sec"
          size="sm"
          :state="testingAll ? 'loading' : 'idle'"
          loading-text="测试中…"
          @click="testAll"
        />
        <AppButton
          label="同步 Cookie"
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
        <AdminRow
          v-for="(site, index) in sortedSites"
          :key="site.id"
          :name="site.name"
          :dim="!site.is_active"
          :actions="siteActions(site, index)"
          :note="testNotes[site.id]"
          :error="deleteErrors[site.id]"
          :delete-note="`删除站点「${site.name}」后无法恢复，相关下载记录的来源站点会置空。`"
          :deleting="deletingId === site.id"
          @edit="openEdit(site)"
          @delete="removeSite(site)"
        >
          <template #badges><span class="admin-row-order">{{ index + 1 }}</span></template>
          <span>{{ site.domain }}</span>
          <span v-if="!site.is_active">已停用</span>
        </AdminRow>
      </div>
    </AsyncState>

    <SiteEditSheet v-model:open="editOpen" :site="editing" @saved="onSaved" />
    <SiteCookieSheet v-model:open="cookieOpen" :site="cookieSite" />
  </section>
</template>
