/**
 * 全局实时数据 store（接口对照 §1.6 / §3.1 / §3.2）。
 *
 * 轮询频率：
 * - 下载列表：传输页 2s；其他页有下载 5s；没有下载 30s；
 * - 入库记录：首页/传输页 15s；刚下完等入库 5s；
 * - 追更列表：60s。
 *
 * 下载完成闭环：下载任务从下载中消失/变成已完成 → 「下载完成，等待入库」；
 * 入库记录里出现对应的 completed 条目 → 「已入库」并停 5 秒。
 */

import { computed, ref } from 'vue'
import {
  downloadersApi,
  downloadsApi,
  errorMessage,
  priorityProfilesApi,
  sitesApi,
  subscriptionsApi,
  transfersApi,
  usersApi,
} from '../api/client'
import type {
  DownloadStatus,
  DownloaderChoice,
  LiveDownload,
  MediaType,
  PriorityProfileView,
  SiteOption,
  SubscriptionRecord,
  TransferRecord,
  User,
} from '../api/types'
import { parseEpisodeList } from '../lib/episodes'
import { createPoller, type Poller } from '../lib/poller'
import type { ShellPageId } from '../lib/demoAssets'

export interface CompletionState {
  phase: 'waiting' | 'ingested'
  title: string
  mediaSource: string | null
  mediaId: string | null
  mediaType: MediaType
  season: number | null
  episodes: number[]
  infoHash: string
  downloaderName: string
  startedAt: number
  ingestedAt: number | null
}

const INGESTED_VISIBLE_MS = 5000
const COMPLETION_MAX_WAIT_MS = 10 * 60 * 1000
const DOWNLOADING_STATUSES: readonly DownloadStatus[] = ['queued', 'downloading', 'paused']
const BACKGROUND_STATUSES: readonly DownloadStatus[] = ['queued', 'downloading', 'paused', 'seeding']

export const downloads = ref<LiveDownload[]>([])
export const downloadsLoaded = ref(false)
export const downloadsLoading = ref(false)
export const downloadsError = ref<string | null>(null)

export const transfers = ref<TransferRecord[]>([])
export const transfersLoaded = ref(false)
export const transfersLoading = ref(false)
export const transfersError = ref<string | null>(null)

export const subscriptions = ref<SubscriptionRecord[]>([])
export const subscriptionsLoaded = ref(false)
export const subscriptionsLoading = ref(false)
export const subscriptionsError = ref<string | null>(null)

export const profiles = ref<PriorityProfileView[]>([])
export const profilesLoaded = ref(false)
export const profilesError = ref<string | null>(null)

export const sites = ref<SiteOption[]>([])
export const downloaders = ref<DownloaderChoice[]>([])
export const users = ref<User[]>([])
export const referenceLoaded = ref(false)

export const completion = ref<CompletionState | null>(null)

let completionTimer: number | undefined
let previousDownloads: LiveDownload[] | null = null
let downloadsQueued = false
let transfersQueued = false
let subscriptionsQueued = false
let generation = 0

function taskKey(task: { downloader_id: number; info_hash: string }): string {
  return `${task.downloader_id}:${task.info_hash}`
}

function clearCompletionTimer(): void {
  if (completionTimer !== undefined) {
    window.clearTimeout(completionTimer)
    completionTimer = undefined
  }
}

function clearCompletion(): void {
  clearCompletionTimer()
  completion.value = null
}

function scheduleIngestedClear(ingestedAt: number): void {
  clearCompletionTimer()
  completionTimer = window.setTimeout(() => {
    completionTimer = undefined
    if (completion.value?.phase === 'ingested' && completion.value.ingestedAt === ingestedAt) {
      completion.value = null
    }
  }, INGESTED_VISIBLE_MS)
}

function transferMatchesTask(transfer: TransferRecord, state: CompletionState): boolean {
  if (transfer.status !== 'completed') return false
  if (transfer.media_source !== state.mediaSource || transfer.media_id !== state.mediaId) return false
  if (state.mediaType === 'movie') {
    return transfer.media_type === 'movie' || transfer.media_type === null || transfer.episode === null
  }
  if (
    state.season !== null &&
    transfer.season !== null &&
    transfer.season !== state.season
  ) {
    return false
  }
  if (state.episodes.length > 0) {
    return transfer.episode !== null && state.episodes.includes(transfer.episode)
  }
  return true
}

function checkIngest(state: CompletionState): boolean {
  const earliest = Math.floor(state.startedAt / 1000) - 300
  return transfers.value.some(
    (transfer) =>
      transfer.updated_at >= earliest &&
      transferMatchesTask(transfer, state),
  )
}

function beginCompletion(task: LiveDownload): void {
  if (!task.media_source || !task.media_id) return
  if (completion.value?.infoHash === task.info_hash) return
  const state: CompletionState = {
    phase: 'waiting',
    title: task.title,
    mediaSource: task.media_source,
    mediaId: task.media_id,
    mediaType: task.media_type,
    season: task.season,
    episodes: parseEpisodeList(task.episodes),
    infoHash: task.info_hash,
    downloaderName: task.downloader_name,
    startedAt: Date.now(),
    ingestedAt: null,
  }
  if (checkIngest(state)) {
    state.phase = 'ingested'
    state.ingestedAt = Date.now()
    completion.value = state
    scheduleIngestedClear(state.ingestedAt)
    return
  }
  completion.value = state
  clearCompletionTimer()
}

/** 下载列表拉取。 */
export async function refreshDownloads(): Promise<void> {
  if (downloadsLoading.value) {
    downloadsQueued = true
    return
  }
  downloadsLoading.value = true
  const gen = generation
  try {
    const result = await downloadsApi.list({ page: 1, page_size: 200 })
    if (gen !== generation) return
    const items = result.items
    const offline = new Set(result.warnings.map((warning) => warning.downloader_id))
    if (previousDownloads !== null) {
      for (const previous of previousDownloads) {
        if (!DOWNLOADING_STATUSES.includes(previous.status)) continue
        if (offline.has(previous.downloader_id)) continue
        const current = items.find((task) => taskKey(task) === taskKey(previous))
        if (current && DOWNLOADING_STATUSES.includes(current.status)) continue
        if (current && (current.status === 'failed' || current.status === 'deleted')) continue
        beginCompletion(previous)
      }
    }
    previousDownloads = items
    downloads.value = items
    downloadsLoaded.value = true
    downloadsError.value = null
    if (completion.value?.phase === 'waiting') {
      if (checkIngest(completion.value)) {
        completion.value = {
          ...completion.value,
          phase: 'ingested',
          ingestedAt: Date.now(),
        }
        if (completion.value.ingestedAt !== null) scheduleIngestedClear(completion.value.ingestedAt)
      } else if (Date.now() - completion.value.startedAt > COMPLETION_MAX_WAIT_MS) {
        clearCompletion()
      }
    }
  } catch (error) {
    if (gen === generation) downloadsError.value = errorMessage(error, '下载列表没有加载出来')
  } finally {
    downloadsLoading.value = false
    if (downloadsQueued) {
      downloadsQueued = false
      void refreshDownloads()
    }
  }
}

/** 入库记录拉取（默认只看 completed，最近 50 条）。 */
export async function refreshTransfers(): Promise<void> {
  if (transfersLoading.value) {
    transfersQueued = true
    return
  }
  transfersLoading.value = true
  const gen = generation
  try {
    const result = await transfersApi.list({ status: 'completed', page: 1, page_size: 50 })
    if (gen !== generation) return
    transfers.value = result.items
    transfersLoaded.value = true
    transfersError.value = null
    if (completion.value?.phase === 'waiting' && checkIngest(completion.value)) {
      const ingestedAt = Date.now()
      completion.value = { ...completion.value, phase: 'ingested', ingestedAt }
      scheduleIngestedClear(ingestedAt)
    }
  } catch (error) {
    if (gen === generation) transfersError.value = errorMessage(error, '入库记录没有加载出来')
  } finally {
    transfersLoading.value = false
    if (transfersQueued) {
      transfersQueued = false
      void refreshTransfers()
    }
  }
}

/** 追更列表拉取（管理员得到所有人的，普通成员只得到自己的）。 */
export async function refreshSubscriptions(): Promise<void> {
  if (subscriptionsLoading.value) {
    subscriptionsQueued = true
    return
  }
  subscriptionsLoading.value = true
  const gen = generation
  try {
    const result = await subscriptionsApi.list({ page: 1, page_size: 200 })
    if (gen !== generation) return
    subscriptions.value = result.items
    subscriptionsLoaded.value = true
    subscriptionsError.value = null
  } catch (error) {
    if (gen === generation) subscriptionsError.value = errorMessage(error, '追更列表没有加载出来')
  } finally {
    subscriptionsLoading.value = false
    if (subscriptionsQueued) {
      subscriptionsQueued = false
      void refreshSubscriptions()
    }
  }
}

export async function refreshProfiles(): Promise<void> {
  const gen = generation
  try {
    const result = await priorityProfilesApi.list({ page: 1, page_size: 200 })
    if (gen !== generation) return
    profiles.value = result.items
    profilesLoaded.value = true
    profilesError.value = null
  } catch (error) {
    if (gen === generation) profilesError.value = errorMessage(error, '优先级方案没有加载出来')
  }
}

async function refreshReferenceData(): Promise<void> {
  const tasks: Promise<void>[] = [
    refreshProfiles(),
    sitesApi
      .list({ page: 1, page_size: 200 })
      .then((result) => {
        sites.value = result.items
      })
      .catch(() => undefined),
    downloadersApi
      .list({ page: 1, page_size: 200 })
      .then((result) => {
        downloaders.value = result.items
      })
      .catch(() => undefined),
  ]
  tasks.push(
    usersApi
      .list({ page: 1, page_size: 200 })
      .then((result) => {
        users.value = result.items
      })
      .catch(() => undefined),
  )
  await Promise.all(tasks)
  referenceLoaded.value = true
}

export async function refreshAllLive(): Promise<void> {
  await Promise.all([
    refreshDownloads(),
    refreshTransfers(),
    refreshSubscriptions(),
    refreshReferenceData(),
  ])
}

// ---- 动作 ------------------------------------------------------------------

export interface ToggleAllResult {
  action: 'paused' | 'resumed' | 'none'
  count: number
  failed: number
  error: string | null
}

export function toggleTargetDownloads(): {
  action: 'pause' | 'resume'
  tasks: LiveDownload[]
} {
  const running = downloads.value.filter(
    (task) => task.status === 'queued' || task.status === 'downloading' || task.status === 'seeding',
  )
  if (running.length > 0) return { action: 'pause', tasks: running }
  const paused = downloads.value.filter((task) => task.status === 'paused')
  return { action: 'resume', tasks: paused }
}

export async function toggleAllDownloads(): Promise<ToggleAllResult> {
  const { action, tasks } = toggleTargetDownloads()
  if (tasks.length === 0) return { action: 'none', count: 0, failed: 0, error: null }
  let failed = 0
  let firstError: string | null = null
  for (const task of tasks) {
    try {
      if (action === 'pause') {
        await downloadsApi.pause(task.downloader_id, task.info_hash)
      } else {
        await downloadsApi.resume(task.downloader_id, task.info_hash)
      }
    } catch (error) {
      failed += 1
      if (!firstError) firstError = errorMessage(error, action === 'pause' ? '暂停失败' : '恢复失败')
    }
  }
  await refreshDownloads()
  return {
    action: action === 'pause' ? 'paused' : 'resumed',
    count: tasks.length - failed,
    failed,
    error: firstError,
  }
}

export interface InspectAllResult {
  checked: number
  submitted: number
  failed: number
  error: string | null
}

export async function inspectAllSubscriptions(): Promise<InspectAllResult> {
  const active = subscriptions.value.filter((subscription) => subscription.status === 'active')
  if (active.length === 0) return { checked: 0, submitted: 0, failed: 0, error: null }
  let checked = 0
  let submitted = 0
  let failed = 0
  let firstError: string | null = null
  let cursor = 0
  const worker = async (): Promise<void> => {
    while (cursor < active.length) {
      const subscription = active[cursor]
      cursor += 1
      if (!subscription) continue
      try {
        const result = await subscriptionsApi.check(subscription.id)
        if (result.checked) checked += 1
        if (result.submitted) submitted += 1
      } catch (error) {
        failed += 1
        if (!firstError) firstError = errorMessage(error, '巡检失败')
      }
    }
  }
  await Promise.all([worker(), worker()])
  await Promise.all([refreshSubscriptions(), refreshTransfers(), refreshDownloads()])
  return { checked, submitted, failed, error: firstError }
}

export function resetLiveState(): void {
  generation += 1
  clearCompletion()
  previousDownloads = null
  downloadsQueued = false
  transfersQueued = false
  subscriptionsQueued = false
  downloads.value = []
  transfers.value = []
  subscriptions.value = []
  profiles.value = []
  sites.value = []
  downloaders.value = []
  users.value = []
  downloadsLoaded.value = false
  transfersLoaded.value = false
  subscriptionsLoaded.value = false
  profilesLoaded.value = false
  referenceLoaded.value = false
  downloadsError.value = null
  transfersError.value = null
  subscriptionsError.value = null
  profilesError.value = null
}

// ---- 派生状态 --------------------------------------------------------------

export const downloadingTasks = computed(() =>
  downloads.value.filter((task) => DOWNLOADING_STATUSES.includes(task.status)),
)

export const backgroundDownloadCount = computed(
  () => downloads.value.filter((task) => BACKGROUND_STATUSES.includes(task.status)).length,
)

export const trackingCount = computed(
  () => subscriptions.value.filter((subscription) => subscription.status === 'active').length,
)

export const awaitingIngest = computed(() => completion.value?.phase === 'waiting')

export const hasAnyDownload = computed(() => backgroundDownloadCount.value > 0)

export const completionLabel = computed(() => {
  if (!completion.value) return ''
  return completion.value.phase === 'ingested' ? '已入库' : '下载完成，等待入库'
})

// ---- 轮询 ------------------------------------------------------------------

export interface LivePollers {
  downloads: Poller
  transfers: Poller
  subscriptions: Poller
  stop(): void
}

export function startLivePolling(page: () => ShellPageId): LivePollers {
  const downloadPoller = createPoller({
    task: () => refreshDownloads(),
    interval: () => {
      if (page() === 'transfer') return 2000
      return hasAnyDownload.value ? 5000 : 30000
    },
    onError: () => undefined,
  })
  const transferPoller = createPoller({
    task: () => refreshTransfers(),
    interval: () => {
      if (awaitingIngest.value) return 5000
      if (page() === 'home' || page() === 'transfer') return 15000
      return 30000
    },
    onError: () => undefined,
  })
  const subscriptionPoller = createPoller({
    task: () => refreshSubscriptions(),
    interval: 60000,
    onError: () => undefined,
  })
  downloadPoller.start()
  transferPoller.start()
  subscriptionPoller.start()
  return {
    downloads: downloadPoller,
    transfers: transferPoller,
    subscriptions: subscriptionPoller,
    stop() {
      downloadPoller.stop()
      transferPoller.stop()
      subscriptionPoller.stop()
      clearCompletionTimer()
    },
  }
}
