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

import { computed, getCurrentInstance, reactive, ref, watch } from 'vue'
import {
  downloadersApi,
  downloadsApi,
  errorMessage,
  isAbortError,
  priorityProfilesApi,
  sitesApi,
  subscriptionsApi,
  transfersApi,
  usersApi,
} from '../api/client'
import type {
  DownloadStatus,
  DownloaderChoice,
  DownloaderWarning,
  LiveDownload,
  MediaInfo,
  MediaType,
  PriorityProfileView,
  SiteOption,
  SubscriptionRecord,
  TransferRecord,
  User,
} from '../api/types'
import { parseEpisodeList } from '../lib/episodes'
import { posterUrl } from '../lib/images'
import { getMediaInfo, peekMediaInfo } from '../lib/mediaCache'
import { createPoller, type Poller } from '../lib/poller'
import type { ShellPageId } from '../lib/shellPages'
import { formatRequirement } from '../lib/status'
import { useAuth } from './auth'

function isCurrentUserSuperuser(): boolean {
  return useAuth().isSuperuser.value
}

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
export const downloadsWarnings = ref<DownloaderWarning[]>([])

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

/** 这部影片已知的发布名，用来提取画质徽章：先看下载任务，再看最近入库的源文件。 */
export function releaseNameOf(source: string, mediaType: string, id: string): string {
  const same = (item: { media_source?: string | null; media_id?: string | null; media_type?: string | null }) =>
    item.media_source === source && item.media_id === id && (item.media_type === 'tv') === (mediaType === 'tv')
  const download = downloads.value.find((item) => same(item) && item.status !== 'deleted')
  if (download) return download.title
  const transfer = transfers.value.find((item) => same(item) && item.status === 'completed')
  return transfer?.source_path.split('/').pop() ?? ''
}

/* ---------- 等待片源的影片（搜源页海报墙复用） ---------- */

export interface WaitingMovie {
  key: string
  subscriptionId: number
  title: string
  source: string
  mediaId: string
  owner: string | null
  requirement: string
  nextCheckAt: number
  poster: string | null
  year: string | null
}

const waitingMediaInfo = reactive(new Map<string, MediaInfo | null>())
const waitingMediaPending = new Set<string>()

function waitingKey(source: string, id: string): string {
  return `${source}:${id}`
}

/** 与首页「等待片源」同一口径：启用中的电影订阅，且没有活跃下载或已入库记录。 */
export const waitingMovies = computed<WaitingMovie[]>(() => {
  const cards: WaitingMovie[] = []
  const seen = new Set<string>()
  for (const subscription of subscriptions.value) {
    if (subscription.media_type !== 'movie' || subscription.status !== 'active') continue
    const source = subscription.media_source
    const id = subscription.media_id
    if (!source || !id) continue
    const hasDownload = downloads.value.some(
      (download) =>
        download.media_source === source &&
        download.media_id === id &&
        download.status !== 'failed' &&
        download.status !== 'deleted',
    )
    const hasTransfer = transfers.value.some(
      (transfer) =>
        transfer.status === 'completed' &&
        transfer.media_source === source &&
        transfer.media_id === id,
    )
    if (hasDownload || hasTransfer) continue
    const key = waitingKey(source, id)
    // 超管可见所有用户的订阅；同一部电影只保留一张卡片，避免重复 key。
    if (seen.has(key)) continue
    seen.add(key)
    const info = waitingMediaInfo.get(key) ?? peekMediaInfo(source, 'movie', id) ?? null
    const owner = users.value.find((entry) => entry.id === subscription.user_id)?.name ?? null
    cards.push({
      key,
      subscriptionId: subscription.id,
      title: info?.title ?? subscription.title,
      source,
      mediaId: id,
      owner,
      requirement: formatRequirement(subscription.resolution_filter, subscription.quality_filter),
      nextCheckAt: subscription.next_check_at,
      poster: posterUrl(info?.poster_path ?? null),
      year: info?.year ?? (subscription.year ? String(subscription.year) : null),
    })
  }
  return cards
})

/** 为等待片源补齐海报（失败时保留占位图，不影响点击搜源）。 */
export async function loadWaitingMedia(): Promise<void> {
  const gen = generation
  const tasks: Promise<void>[] = []
  for (const subscription of subscriptions.value) {
    if (subscription.media_type !== 'movie' || subscription.status !== 'active') continue
    const source = subscription.media_source
    const id = subscription.media_id
    if (!source || !id) continue
    const key = waitingKey(source, id)
    if (waitingMediaInfo.has(key) || waitingMediaPending.has(key)) continue
    const cached = peekMediaInfo(source, 'movie', id)
    if (cached) {
      waitingMediaInfo.set(key, cached)
      continue
    }
    waitingMediaPending.add(key)
    tasks.push(
      getMediaInfo(source, 'movie', id)
        .then((info) => {
          if (gen === generation) waitingMediaInfo.set(key, info)
        })
        .catch(() => {
          if (gen === generation) waitingMediaInfo.set(key, null)
        })
        .finally(() => {
          if (gen === generation) waitingMediaPending.delete(key)
        }),
    )
  }
  await Promise.all(tasks)
}

/**
 * 搜源页使用的实时数据组合式入口：返回 store 状态与 `waitingMovies`。
 * 在组件内调用时自动在订阅列表变化后补齐海报。
 */
export function useLive() {
  if (getCurrentInstance()) {
    watch(
      subscriptions,
      () => {
        void loadWaitingMedia()
      },
      { immediate: true },
    )
  }
  return {
    downloads,
    downloadsLoaded,
    downloadsError,
    downloadsWarnings,
    transfers,
    transfersLoaded,
    subscriptions,
    subscriptionsLoaded,
    subscriptionsError,
    profiles,
    profilesLoaded,
    sites,
    downloaders,
    users,
    referenceLoaded,
    waitingMovies,
    refreshAllLive,
    refreshDownloads,
    refreshTransfers,
    refreshSubscriptions,
    loadWaitingMedia,
  }
}

let completionTimer: number | undefined
let previousDownloads: LiveDownload[] | null = null
let downloadsQueued = false
let downloadsQueuedSignal: AbortSignal | undefined
let transfersQueued = false
let transfersQueuedSignal: AbortSignal | undefined
let subscriptionsQueued = false
let subscriptionsQueuedSignal: AbortSignal | undefined
let profilesPromise: Promise<void> | null = null
let referencePromise: Promise<void> | null = null
let refreshAllPromise: Promise<void> | null = null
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
export async function refreshDownloads(signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return
  if (downloadsLoading.value) {
    downloadsQueued = true
    if (signal) downloadsQueuedSignal = signal
    return
  }
  downloadsLoading.value = true
  const gen = generation
  try {
    const result = await downloadsApi.list({ page: 1, page_size: 200 }, { signal })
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
    downloadsWarnings.value = result.warnings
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
    if (gen === generation && !signal?.aborted && !isAbortError(error)) {
      downloadsError.value = errorMessage(error, '下载列表没有加载出来')
    }
  } finally {
    if (gen === generation) {
      downloadsLoading.value = false
      if (downloadsQueued) {
        downloadsQueued = false
        const queuedSignal = downloadsQueuedSignal
        downloadsQueuedSignal = undefined
        void refreshDownloads(queuedSignal)
      }
    }
  }
}

/** 入库记录拉取（默认只看 completed，最近 50 条）。 */
export async function refreshTransfers(signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return
  if (transfersLoading.value) {
    transfersQueued = true
    if (signal) transfersQueuedSignal = signal
    return
  }
  transfersLoading.value = true
  const gen = generation
  try {
    const result = await transfersApi.list(
      { status: 'completed', page: 1, page_size: 50 },
      { signal },
    )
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
    if (gen === generation && !signal?.aborted && !isAbortError(error)) {
      transfersError.value = errorMessage(error, '入库记录没有加载出来')
    }
  } finally {
    if (gen === generation) {
      transfersLoading.value = false
      if (transfersQueued) {
        transfersQueued = false
        const queuedSignal = transfersQueuedSignal
        transfersQueuedSignal = undefined
        void refreshTransfers(queuedSignal)
      }
    }
  }
}

/** 追更列表拉取（管理员得到所有人的，普通成员只得到自己的）。 */
export async function refreshSubscriptions(signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return
  if (subscriptionsLoading.value) {
    subscriptionsQueued = true
    if (signal) subscriptionsQueuedSignal = signal
    return
  }
  subscriptionsLoading.value = true
  const gen = generation
  try {
    const result = await subscriptionsApi.list({ page: 1, page_size: 200 }, { signal })
    if (gen !== generation) return
    subscriptions.value = result.items
    subscriptionsLoaded.value = true
    subscriptionsError.value = null
  } catch (error) {
    if (gen === generation && !signal?.aborted && !isAbortError(error)) {
      subscriptionsError.value = errorMessage(error, '追更列表没有加载出来')
    }
  } finally {
    if (gen === generation) {
      subscriptionsLoading.value = false
      if (subscriptionsQueued) {
        subscriptionsQueued = false
        const queuedSignal = subscriptionsQueuedSignal
        subscriptionsQueuedSignal = undefined
        void refreshSubscriptions(queuedSignal)
      }
    }
  }
}

export function refreshProfiles(signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return Promise.resolve()
  if (profilesPromise) return profilesPromise
  const gen = generation
  const promise = (async (): Promise<void> => {
    try {
      const result = await priorityProfilesApi.list({ page: 1, page_size: 200 }, { signal })
      if (gen !== generation) return
      profiles.value = result.items
      profilesLoaded.value = true
      profilesError.value = null
    } catch (error) {
      if (gen === generation && !signal?.aborted && !isAbortError(error)) {
        profilesError.value = errorMessage(error, '优先级方案没有加载出来')
      }
    }
  })()
  profilesPromise = promise
  void promise.finally(() => {
    if (profilesPromise === promise) profilesPromise = null
  })
  return promise
}

function refreshReferenceData(signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return Promise.resolve()
  if (referencePromise) return referencePromise
  const gen = generation
  const promise = (async (): Promise<void> => {
    const tasks: Promise<void>[] = [
      refreshProfiles(signal),
      sitesApi
        .list({ page: 1, page_size: 200 }, { signal })
        .then((result) => {
          if (gen !== generation) return
          sites.value = result.items
        })
        .catch(() => undefined),
      downloadersApi
        .list({ page: 1, page_size: 200 }, { signal })
        .then((result) => {
          if (gen !== generation) return
          downloaders.value = result.items
        })
        .catch(() => undefined),
    ]
    if (isCurrentUserSuperuser()) {
      tasks.push(
        usersApi
          .list({ page: 1, page_size: 200 }, { signal })
          .then((result) => {
            if (gen !== generation) return
            users.value = result.items
          })
          .catch(() => undefined),
      )
    }
    await Promise.all(tasks)
    if (gen !== generation || signal?.aborted) return
    referenceLoaded.value = true
  })().catch(() => undefined)
  referencePromise = promise
  void promise.finally(() => {
    if (referencePromise === promise) referencePromise = null
  })
  return promise
}

export function refreshAllLive(signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return Promise.resolve()
  if (refreshAllPromise) return refreshAllPromise
  const promise = Promise.all([
    refreshDownloads(signal),
    refreshTransfers(signal),
    refreshSubscriptions(signal),
    refreshReferenceData(signal),
  ]).then(() => undefined)
  refreshAllPromise = promise
  const clear = (): void => {
    if (refreshAllPromise === promise) refreshAllPromise = null
  }
  promise.then(clear, clear)
  return promise
}

// ---- 动作 ------------------------------------------------------------------

export interface ToggleAllResult {
  action: 'paused' | 'resumed' | 'none'
  count: number
  failed: number
  error: string | null
}

export function toggleTargetDownloads(tasks: readonly LiveDownload[] = downloads.value): {
  action: 'pause' | 'resume'
  tasks: LiveDownload[]
} {
  const running = tasks.filter(
    (task) => task.status === 'queued' || task.status === 'downloading' || task.status === 'seeding',
  )
  if (running.length > 0) return { action: 'pause', tasks: running }
  const paused = tasks.filter((task) => task.status === 'paused')
  return { action: 'resume', tasks: paused }
}

export interface ToggleAllOptions {
  tasks?: readonly LiveDownload[]
  onProgress?: (done: number, total: number) => void
}

export async function toggleAllDownloads(options: ToggleAllOptions = {}): Promise<ToggleAllResult> {
  const { action, tasks } = toggleTargetDownloads(options.tasks ?? downloads.value)
  if (tasks.length === 0) return { action: 'none', count: 0, failed: 0, error: null }
  let failed = 0
  let firstError: string | null = null
  let cursor = 0
  let done = 0
  const total = tasks.length
  const worker = async (): Promise<void> => {
    while (true) {
      const index = cursor
      cursor += 1
      if (index >= tasks.length) return
      const task = tasks[index]
      try {
        if (action === 'pause') {
          await downloadsApi.pause(task.downloader_id, task.info_hash)
        } else {
          await downloadsApi.resume(task.downloader_id, task.info_hash)
        }
      } catch (error) {
        failed += 1
        if (!firstError) firstError = errorMessage(error, action === 'pause' ? '暂停失败' : '恢复失败')
      } finally {
        done += 1
        options.onProgress?.(done, total)
      }
    }
  }
  const workers = Array.from({ length: Math.min(4, tasks.length) }, () => worker())
  await Promise.all(workers)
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
  downloadsQueuedSignal = undefined
  transfersQueued = false
  transfersQueuedSignal = undefined
  subscriptionsQueued = false
  subscriptionsQueuedSignal = undefined
  profilesPromise = null
  referencePromise = null
  refreshAllPromise = null
  downloadsLoading.value = false
  transfersLoading.value = false
  subscriptionsLoading.value = false
  downloads.value = []
  downloadsWarnings.value = []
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
  waitingMediaInfo.clear()
  waitingMediaPending.clear()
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
    task: (signal) => refreshDownloads(signal),
    interval: () => {
      if (page() === 'transfer') return 2000
      return hasAnyDownload.value ? 5000 : 30000
    },
    immediate: false,
    onError: () => undefined,
  })
  const transferPoller = createPoller({
    task: (signal) => refreshTransfers(signal),
    interval: () => {
      if (awaitingIngest.value) return 5000
      if (page() === 'home' || page() === 'transfer') return 15000
      return 30000
    },
    immediate: false,
    onError: () => undefined,
  })
  const subscriptionPoller = createPoller({
    task: (signal) => refreshSubscriptions(signal),
    interval: 60000,
    immediate: false,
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
