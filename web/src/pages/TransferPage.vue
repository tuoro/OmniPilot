<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { downloadsApi, errorMessage, transfersApi, watchersApi } from '../api/client'
import type {
  DownloadStatus,
  LiveDownload,
  MediaInfo,
  MediaType,
  TransferMode,
  TransferRecord,
  WatchDirectoryRecord,
} from '../api/types'
import AppButton from '../components/AppButton.vue'
import AsyncState from '../components/AsyncState.vue'
import Fold from '../components/Fold.vue'
import Icon from '../components/Icon.vue'
import Popover from '../components/Popover.vue'
import ProgressBar from '../components/ProgressBar.vue'
import SegmentedControl from '../components/SegmentedControl.vue'
import { episodeText, parseEpisodeList } from '../lib/episodes'
import {
  formatBytes,
  formatMoment,
  formatEta,
  formatPercent,
  formatSpeed,
} from '../lib/format'
import { ambientImageUrl, backdropUrl, posterThumbUrl, posterUrl } from '../lib/images'
import { getMediaInfo, mediaCacheKey, peekMediaInfo } from '../lib/mediaCache'
import { transferModeLabel } from '../lib/status'
import { setPageAmbient } from '../stores/ambient'
import { useAuth } from '../stores/auth'
import { openDetail, type DetailTarget } from '../stores/detail'
import {
  downloaders,
  downloads,
  downloadsError,
  downloadsLoaded,
  downloadsLoading,
  downloadsWarnings,
  refreshDownloads,
  transfers as liveTransfers,
  toggleAllDownloads,
} from '../stores/live'

type BulkPhase = 'idle' | 'loading' | 'success' | 'error'
type PageState = 'loading' | 'error' | 'empty' | 'ready'
type WatcherPhase = 'loading' | 'success' | 'error'

interface SpeedPoint {
  at: number
  speed: number
}

interface ChartPoint extends SpeedPoint {
  x: number
  y: number
}

interface WatcherFeedback {
  state: WatcherPhase
  label: string
}

const SPEED_WINDOW_MS = 60_000
const CHART_WIDTH = 600
const CHART_HEIGHT = 78
const TRANSFER_PAGE_SIZE = 20
const LIMIT_OPTIONS = [
  { value: 0, label: '不限速' },
  { value: 30 * 1024 * 1024, label: '30 MB/s' },
  { value: 10 * 1024 * 1024, label: '10 MB/s' },
  { value: 5 * 1024 * 1024, label: '5 MB/s' },
] as const

const { isSuperuser, engineOnline } = useAuth()

const root = ref<HTMLElement | null>(null)
const selectedDownloader = ref('all')
const bulkState = ref<BulkPhase>('idle')
const bulkMode = ref<'pause' | 'resume'>('pause')
const bulkDone = ref(0)
const bulkTotal = ref(0)
const bulkError = ref<string | null>(null)
const rowPending = reactive(new Set<string>())
const limitPending = reactive(new Set<string>())
const rowErrors = reactive(new Map<string, string>())
const openLimitKey = ref<string | null>(null)
const limitAnchor = ref<HTMLElement | null>(null)
const failedImages = reactive(new Set<string>())
const mediaInfoMap = reactive(new Map<string, MediaInfo | null>())
const mediaPending = new Set<string>()

const speedHistory = ref<SpeedPoint[]>([])
const nowMs = ref(Date.now())
const activePointIndex = ref<number | null>(null)
const chartEl = ref<HTMLElement | null>(null)

const transferItems = ref<TransferRecord[]>([])
const transferTotal = ref(0)
const transferPage = ref(0)
const transferLoaded = ref(false)
const transferLoading = ref(false)
const transferError = ref<string | null>(null)
const transferLoadingMore = ref(false)
const transferLoadMoreError = ref<string | null>(null)
const rollbackOpenId = ref<number | null>(null)
const rollbackLoadingId = ref<number | null>(null)
const rollbackErrors = reactive<Record<number, string>>({})

const watchers = ref<WatchDirectoryRecord[]>([])
const watchersLoaded = ref(false)
const watchersLoading = ref(false)
const watchersError = ref<string | null>(null)
const watcherState = reactive<Record<number, WatcherFeedback>>({})
const watcherErrors = reactive<Record<number, string>>({})
const watcherTimers = new Map<number, number>()

let clockTimer: number | undefined
let bulkTimer: number | undefined
let scroller: HTMLElement | null = null
let disposed = false

const downloaderOptions = computed(() => {
  const map = new Map<number, string>()
  for (const downloader of downloaders.value) {
    if (downloader.is_active !== false) map.set(downloader.id, downloader.name)
  }
  for (const task of downloads.value) {
    if (!map.has(task.downloader_id)) map.set(task.downloader_id, task.downloader_name)
  }
  for (const warning of downloadsWarnings.value) {
    if (!map.has(warning.downloader_id)) map.set(warning.downloader_id, warning.downloader_name)
  }
  return [
    { value: 'all', label: '全部' },
    ...Array.from(map, ([id, name]) => ({ value: String(id), label: name })),
  ]
})

watch(downloaderOptions, (options) => {
  if (!options.some((option) => option.value === selectedDownloader.value)) {
    selectedDownloader.value = 'all'
  }
})

const visibleDownloads = computed(() =>
  selectedDownloader.value === 'all'
    ? downloads.value
    : downloads.value.filter((task) => String(task.downloader_id) === selectedDownloader.value),
)

const totalDownloadSpeed = computed(() =>
  visibleDownloads.value.reduce(
    (sum, task) => sum + (Number.isFinite(task.download_speed) ? task.download_speed : 0),
    0,
  ),
)

const totalUploadSpeed = computed(() =>
  visibleDownloads.value.reduce(
    (sum, task) => sum + (Number.isFinite(task.upload_speed) ? task.upload_speed : 0),
    0,
  ),
)

const isStale = computed(() => downloadsError.value !== null || engineOnline.value === false)

function mbpsValue(bytesPerSecond: number): string {
  const safe = Number.isFinite(bytesPerSecond) ? Math.max(0, bytesPerSecond) : 0
  return (safe / (1024 * 1024)).toFixed(1)
}

function taskKey(task: LiveDownload): string {
  return `${task.downloader_id}:${task.info_hash}`
}

function isRunningStatus(status: DownloadStatus): boolean {
  return status === 'queued' || status === 'downloading' || status === 'seeding'
}

function canPauseOrResume(task: LiveDownload): boolean {
  return (
    task.status === 'paused' ||
    task.status === 'queued' ||
    task.status === 'downloading' ||
    task.status === 'seeding'
  )
}

function canLimitTask(task: LiveDownload): boolean {
  return task.status !== 'failed' && task.status !== 'deleted' && task.status !== 'completed'
}

const bulkAction = computed<'pause' | 'resume' | null>(() => {
  if (visibleDownloads.value.some((task) => isRunningStatus(task.status))) return 'pause'
  if (visibleDownloads.value.some((task) => task.status === 'paused')) return 'resume'
  return null
})

const bulkLabel = computed(() => (bulkAction.value === 'resume' ? '全部恢复' : '全部暂停'))

const bulkIcon = computed<'pause' | 'play'>(() =>
  bulkAction.value === 'resume' ? 'play' : 'pause',
)

const bulkDisabled = computed(
  () => bulkAction.value === null || bulkState.value === 'loading' || bulkState.value === 'success',
)

const bulkLoadingText = computed(
  () => `${bulkMode.value === 'pause' ? '暂停中' : '恢复中'} ${bulkDone.value}/${bulkTotal.value}`,
)

const bulkSuccessText = computed(() =>
  bulkMode.value === 'pause' ? '已全部暂停' : '已全部恢复',
)

function scheduleBulkReset(delay: number): void {
  if (bulkTimer !== undefined) window.clearTimeout(bulkTimer)
  bulkTimer = window.setTimeout(() => {
    bulkTimer = undefined
    if (!disposed) bulkState.value = 'idle'
  }, delay)
}

async function runBulk(): Promise<void> {
  const action = bulkAction.value
  if (!action || bulkState.value === 'loading') return
  const targets =
    action === 'pause'
      ? visibleDownloads.value.filter((task) => isRunningStatus(task.status))
      : visibleDownloads.value.filter((task) => task.status === 'paused')
  if (targets.length === 0) return
  bulkMode.value = action
  bulkState.value = 'loading'
  bulkDone.value = 0
  bulkTotal.value = targets.length
  bulkError.value = null
  const result = await toggleAllDownloads({
    tasks: targets,
    onProgress: (done, total) => {
      if (disposed) return
      bulkDone.value = done
      bulkTotal.value = total
    },
  })
  if (disposed) return
  if (result.failed > 0) {
    bulkState.value = 'error'
    bulkError.value = `有 ${result.failed} 个任务没有${action === 'pause' ? '暂停' : '恢复'}${
      result.error ? `：${result.error}` : ''
    }`
    scheduleBulkReset(2500)
  } else {
    bulkState.value = 'success'
    scheduleBulkReset(1500)
  }
}

function ensureMedia(source: string, mediaType: MediaType | string, id: string | number): void {
  const key = mediaCacheKey(source, mediaType, id)
  if (!key || mediaInfoMap.has(key) || mediaPending.has(key)) return
  const cached = peekMediaInfo(source, mediaType, id)
  if (cached) {
    mediaInfoMap.set(key, cached)
    return
  }
  mediaPending.add(key)
  void getMediaInfo(source, mediaType, id)
    .then((info) => {
      if (!disposed) mediaInfoMap.set(key, info)
    })
    .finally(() => {
      mediaPending.delete(key)
    })
}

function mediaInfoFor(
  source: string | null | undefined,
  mediaType: MediaType | string | null | undefined,
  id: string | number | null | undefined,
): MediaInfo | null {
  const key = mediaCacheKey(source, mediaType, id)
  if (!key) return null
  if (mediaInfoMap.has(key)) return mediaInfoMap.get(key) ?? null
  return peekMediaInfo(source, mediaType, id)
}

watch(
  visibleDownloads,
  (tasks) => {
    for (const task of tasks) {
      if (task.media_source && task.media_id) {
        ensureMedia(task.media_source, task.media_type, task.media_id)
      }
    }
  },
  { immediate: true },
)

watch(
  transferItems,
  (records) => {
    for (const record of records) {
      if (record.media_source && record.media_id) {
        ensureMedia(record.media_source, record.media_type ?? 'unknown', record.media_id)
      }
    }
  },
  { immediate: true },
)

function onImageError(event: Event): void {
  const target = event.target
  if (target instanceof HTMLImageElement) {
    const src = target.currentSrc || target.src
    if (src) failedImages.add(src)
  }
}

function downloadInfo(task: LiveDownload): MediaInfo | null {
  return mediaInfoFor(task.media_source, task.media_type, task.media_id)
}

function downloadImage(task: LiveDownload): string | null {
  const info = downloadInfo(task)
  const src = backdropUrl(info?.backdrop_path) ?? posterUrl(info?.poster_path)
  return src && !failedImages.has(src) ? src : null
}

function downloadDisplayTitle(task: LiveDownload): string {
  const info = downloadInfo(task)
  const base = info?.title?.trim() || task.title.trim() || '未命名任务'
  const episode = episodeText(task.episodes)
  return info?.title && episode ? `${base} ${episode}` : base
}

function downloadFileName(task: LiveDownload): string {
  const file = task.title.trim()
  return file && file !== downloadDisplayTitle(task) ? file : ''
}

function downloadDetailTarget(task: LiveDownload): DetailTarget | null {
  const info = downloadInfo(task)
  const source = task.media_source?.trim() || info?.source || ''
  const id =
    task.media_id?.trim() ||
    (info?.tmdb_id ? String(info.tmdb_id) : info?.douban_id?.trim() || '')
  let mediaType: MediaType | null = null
  if (task.media_type === 'movie' || task.media_type === 'tv') mediaType = task.media_type
  else if (info?.type === 'movie' || info?.type === 'tv') mediaType = info.type
  if (!source || !id || !mediaType) return null
  const episode = parseEpisodeList(task.episodes)[0] ?? null
  return {
    source,
    id,
    mediaType,
    title: downloadDisplayTitle(task),
    season: task.season ?? null,
    episode,
  }
}

function openDownloadDetail(task: LiveDownload): void {
  const target = downloadDetailTarget(task)
  if (target) openDetail(target)
}

function downloadLimitText(task: LiveDownload): string {
  const limit = task.download_limit
  if (limit === null || limit <= 0) return ''
  const value = limit / (1024 * 1024)
  const text = Number.isInteger(value) ? String(value) : value.toFixed(1)
  return `限 ${text}`
}

async function toggleTask(task: LiveDownload): Promise<void> {
  const key = taskKey(task)
  if (rowPending.has(key)) return
  rowPending.add(key)
  rowErrors.delete(key)
  try {
    if (task.status === 'paused') {
      await downloadsApi.resume(task.downloader_id, task.info_hash)
    } else {
      await downloadsApi.pause(task.downloader_id, task.info_hash)
    }
    await refreshDownloads()
  } catch (error) {
    if (!disposed) {
      rowErrors.set(
        key,
        errorMessage(error, task.status === 'paused' ? '恢复失败' : '暂停失败'),
      )
    }
  } finally {
    rowPending.delete(key)
  }
}

function openLimitMenu(task: LiveDownload, event: MouseEvent): void {
  if (!canLimitTask(task)) return
  const key = taskKey(task)
  if (openLimitKey.value === key) {
    openLimitKey.value = null
    limitAnchor.value = null
    return
  }
  openLimitKey.value = key
  limitAnchor.value = event.currentTarget instanceof HTMLElement ? event.currentTarget : null
}

function onLimitOpen(open: boolean): void {
  if (!open) {
    openLimitKey.value = null
    limitAnchor.value = null
  }
}

const currentLimitTask = computed<LiveDownload | null>(() => {
  const key = openLimitKey.value
  if (!key) return null
  return downloads.value.find((task) => taskKey(task) === key) ?? null
})

function isCurrentLimit(value: number): boolean {
  const task = currentLimitTask.value
  if (!task) return false
  const current = task.download_limit ?? 0
  if (value === 0) return current <= 0
  return Math.abs(current - value) < 1024
}

async function chooseLimit(value: number): Promise<void> {
  const task = currentLimitTask.value
  const key = openLimitKey.value
  openLimitKey.value = null
  limitAnchor.value = null
  if (!task || !key || limitPending.has(key)) return
  limitPending.add(key)
  rowErrors.delete(key)
  try {
    await downloadsApi.update(task.downloader_id, task.info_hash, { download_limit: value })
    await refreshDownloads()
  } catch (error) {
    if (!disposed) rowErrors.set(key, errorMessage(error, '限速失败'))
  } finally {
    limitPending.delete(key)
  }
}

function recordSpeed(speed: number): void {
  const at = Date.now()
  const cutoff = at - SPEED_WINDOW_MS
  const next = speedHistory.value.filter((point) => point.at >= cutoff)
  next.push({ at, speed })
  speedHistory.value = next
  nowMs.value = at
}

watch(
  downloads,
  () => {
    if (disposed || !downloadsLoaded.value || downloadsError.value !== null) return
    recordSpeed(totalDownloadSpeed.value)
  },
  { flush: 'post' },
)

watch(selectedDownloader, () => {
  speedHistory.value = []
  activePointIndex.value = null
  nowMs.value = Date.now()
})

const chartPoints = computed<ChartPoint[]>(() => {
  const points = speedHistory.value
  if (points.length === 0) return []
  const maxSpeed = Math.max(...points.map((point) => point.speed), 40 * 1024 * 1024) * 1.12
  return points
    .map((point) => {
      const age = Math.max(0, nowMs.value - point.at)
      const x = Math.max(
        0,
        Math.min(CHART_WIDTH, CHART_WIDTH - (age / SPEED_WINDOW_MS) * CHART_WIDTH),
      )
      const y = CHART_HEIGHT - Math.min(1, Math.max(0, point.speed / maxSpeed)) * CHART_HEIGHT
      return { ...point, x, y }
    })
    .sort((a, b) => a.x - b.x)
})

const linePath = computed(() => {
  if (chartPoints.value.length === 0) return ''
  return chartPoints.value
    .map((point, index) => `${index === 0 ? 'M' : 'L'}${point.x.toFixed(2)} ${point.y.toFixed(2)}`)
    .join(' ')
})

const areaPath = computed(() => {
  const points = chartPoints.value
  if (points.length < 2) return ''
  const first = points[0]
  const last = points[points.length - 1]
  return `${linePath.value} L${last.x.toFixed(2)} ${CHART_HEIGHT} L${first.x.toFixed(2)} ${CHART_HEIGHT} Z`
})

const activePoint = computed<ChartPoint | null>(() => {
  const index = activePointIndex.value
  if (index === null) return null
  return chartPoints.value[index] ?? null
})

const activeAgeSeconds = computed(() => {
  const point = activePoint.value
  if (!point) return 0
  return Math.max(0, Math.round((nowMs.value - point.at) / 1000))
})

const activeTipLeft = computed(() => {
  const point = activePoint.value
  if (!point) return 50
  return Math.min(92, Math.max(8, (point.x / CHART_WIDTH) * 100))
})

function onChartPointer(event: PointerEvent): void {
  const element = chartEl.value
  const points = chartPoints.value
  if (!element || points.length === 0) return
  const rect = element.getBoundingClientRect()
  if (rect.width <= 0) return
  const targetX = ((event.clientX - rect.left) / rect.width) * CHART_WIDTH
  let best = 0
  let bestDistance = Number.POSITIVE_INFINITY
  for (let index = 0; index < points.length; index += 1) {
    const distance = Math.abs(points[index].x - targetX)
    if (distance < bestDistance) {
      bestDistance = distance
      best = index
    }
  }
  activePointIndex.value = best
}

function onChartLeave(): void {
  activePointIndex.value = null
}

const downloadsState = computed<PageState>(() => {
  if (downloadsError.value && !downloadsLoaded.value) return 'error'
  if (!downloadsLoaded.value) return 'loading'
  if (downloads.value.length === 0) return 'empty'
  return 'ready'
})

function retryDownloads(): void {
  void refreshDownloads()
}

async function loadWatchers(): Promise<void> {
  if (!isSuperuser.value || watchersLoading.value) return
  watchersLoading.value = true
  watchersError.value = null
  try {
    const result = await watchersApi.list({ page: 1, page_size: 200 })
    if (disposed) return
    watchers.value = result.items
    watchersLoaded.value = true
  } catch (error) {
    if (!disposed) watchersError.value = errorMessage(error, '目录监控没有加载出来')
  } finally {
    if (!disposed) watchersLoading.value = false
  }
}

function scheduleWatcherReset(id: number, delay: number): void {
  const previous = watcherTimers.get(id)
  if (previous !== undefined) window.clearTimeout(previous)
  const timer = window.setTimeout(() => {
    watcherTimers.delete(id)
    if (!disposed) delete watcherState[id]
  }, delay)
  watcherTimers.set(id, timer)
}

async function scanWatcher(watcher: WatchDirectoryRecord): Promise<void> {
  if (!isSuperuser.value || watcherState[watcher.id]?.state === 'loading') return
  watcherState[watcher.id] = { state: 'loading', label: '扫描中' }
  delete watcherErrors[watcher.id]
  try {
    const result = await watchersApi.scan(watcher.id)
    if (disposed) return
    let label: string
    let state: WatcherPhase
    if (result.completed > 0 || result.skipped > 0) {
      label = `入库 ${result.completed} 个，跳过 ${result.skipped} 个`
      if (result.failed > 0) label += `，失败 ${result.failed} 个`
      state = result.failed > 0 ? 'error' : 'success'
    } else if (result.failed > 0) {
      label = `入库失败 ${result.failed} 个`
      state = 'error'
    } else {
      label = '没有新文件'
      state = 'success'
    }
    watcherState[watcher.id] = { state, label }
    if (result.truncated) watcherErrors[watcher.id] = '目录内容太多，这次只扫描了一部分'
    scheduleWatcherReset(watcher.id, 3500)
    void refreshDownloads()
    void loadTransfersFirstPage()
  } catch (error) {
    if (disposed) return
    watcherErrors[watcher.id] = errorMessage(error, '扫描失败')
    watcherState[watcher.id] = { state: 'error', label: '扫描失败' }
    scheduleWatcherReset(watcher.id, 2500)
  }
}

const transferState = computed<PageState>(() => {
  if (transferError.value && !transferLoaded.value) return 'error'
  if (!transferLoaded.value) return 'loading'
  if (transferItems.value.length === 0) return 'empty'
  return 'ready'
})

const hasMoreTransfers = computed(
  () => transferLoaded.value && transferItems.value.length < transferTotal.value,
)

async function loadTransfersFirstPage(): Promise<void> {
  if (transferLoading.value) return
  transferLoading.value = true
  transferError.value = null
  try {
    const result = await transfersApi.list({ page: 1, page_size: TRANSFER_PAGE_SIZE })
    if (disposed) return
    transferItems.value = result.items
    transferTotal.value = result.total
    transferPage.value = 1
    transferLoaded.value = true
    transferLoadMoreError.value = null
  } catch (error) {
    if (!disposed) transferError.value = errorMessage(error, '入库记录没有加载出来')
  } finally {
    if (!disposed) transferLoading.value = false
  }
}

async function loadMoreTransfers(): Promise<void> {
  if (
    disposed ||
    transferLoading.value ||
    transferLoadingMore.value ||
    !transferLoaded.value ||
    !hasMoreTransfers.value
  ) {
    return
  }
  const nextPage = transferPage.value + 1
  transferLoadingMore.value = true
  transferLoadMoreError.value = null
  try {
    const result = await transfersApi.list({ page: nextPage, page_size: TRANSFER_PAGE_SIZE })
    if (disposed) return
    const seen = new Set(transferItems.value.map((record) => record.id))
    const additions = result.items.filter((record) => !seen.has(record.id))
    transferItems.value = [...transferItems.value, ...additions]
    transferTotal.value = result.items.length === 0 ? transferItems.value.length : result.total
    transferPage.value = nextPage
  } catch (error) {
    if (!disposed) transferLoadMoreError.value = errorMessage(error, '更多入库记录没有加载出来')
  } finally {
    if (!disposed) transferLoadingMore.value = false
  }
}

function retryTransfers(): void {
  void loadTransfersFirstPage()
}

function onScrollerScroll(): void {
  if (
    !scroller ||
    !hasMoreTransfers.value ||
    transferLoading.value ||
    transferLoadingMore.value
  ) {
    return
  }
  const distance = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight
  if (distance < 280) void loadMoreTransfers()
}

watch(liveTransfers, (list) => {
  if (!transferLoaded.value || transferLoading.value) return
  const first = transferItems.value[0]
  const known = new Set(transferItems.value.map((record) => record.id))
  const additions = list.filter((record) => {
    if (known.has(record.id)) return false
    if (!first) return true
    if (record.created_at !== first.created_at) return record.created_at > first.created_at
    return record.id > first.id
  })
  if (additions.length === 0) return
  additions.sort((a, b) => b.created_at - a.created_at || b.id - a.id)
  transferItems.value = [...additions, ...transferItems.value]
  transferTotal.value += additions.length
})

function replaceTransfer(updated: TransferRecord): void {
  const index = transferItems.value.findIndex((record) => record.id === updated.id)
  if (index < 0) {
    transferItems.value = [updated, ...transferItems.value]
    return
  }
  const next = [...transferItems.value]
  next[index] = updated
  transferItems.value = next
}

function transferInfo(record: TransferRecord): MediaInfo | null {
  return mediaInfoFor(record.media_source, record.media_type ?? 'unknown', record.media_id)
}

function transferPoster(record: TransferRecord): string | null {
  const info = transferInfo(record)
  const src = posterThumbUrl(info?.poster_path)
  return src && !failedImages.has(src) ? src : null
}

function transferDisplayTitle(record: TransferRecord): string {
  const info = transferInfo(record)
  const base = record.title?.trim() || info?.title?.trim() || '未识别影片'
  if (record.episode !== null && !base.includes(`第 ${record.episode} 集`)) {
    return `${base} 第 ${record.episode} 集`
  }
  return base
}

function transferDetailTarget(record: TransferRecord): DetailTarget | null {
  const info = transferInfo(record)
  const source = record.media_source?.trim() || info?.source || ''
  const id =
    record.media_id?.trim() ||
    (info?.tmdb_id ? String(info.tmdb_id) : info?.douban_id?.trim() || '')
  let mediaType: MediaType | null = null
  if (record.media_type === 'movie' || record.media_type === 'tv') mediaType = record.media_type
  else if (info?.type === 'movie' || info?.type === 'tv') mediaType = info.type
  if (!source || !id || !mediaType) return null
  return {
    source,
    id,
    mediaType,
    title: transferDisplayTitle(record),
    season: record.season,
    episode: record.episode,
  }
}

function openTransferDetail(record: TransferRecord): void {
  const target = transferDetailTarget(record)
  if (target) openDetail(target)
}

watch(
  () => {
    const task = visibleDownloads.value[0]
    const record = liveTransfers.value[0]
    const info = (task && downloadInfo(task)) ?? (record && transferInfo(record))
    return ambientImageUrl(info?.poster_path)
  },
  (image) => setPageAmbient('transfer', image),
  { immediate: true },
)

function transferAttachments(record: TransferRecord): string {
  const parts: string[] = []
  if (record.nfo_written) parts.push('NFO')
  if (record.artwork_written) parts.push('海报')
  return parts.length > 0 ? `附带 ${parts.join('、')}` : ''
}

function transferStatusLabel(record: TransferRecord): string {
  switch (record.status) {
    case 'completed':
      return '已入库'
    case 'skipped':
      return '已跳过'
    case 'failed':
      return '入库失败'
    case 'rolled_back':
      return '已回滚'
    case 'pending':
      return '处理中'
    default:
      return record.status
  }
}

function transferStatusClass(record: TransferRecord): string {
  switch (record.status) {
    case 'completed':
      return 'is-completed'
    case 'skipped':
      return 'is-skipped'
    case 'failed':
      return 'is-failed'
    case 'rolled_back':
      return 'is-rolled'
    default:
      return 'is-pending'
  }
}

function rollbackDescription(mode: TransferMode): string {
  switch (mode) {
    case 'hardlink':
      return '会删除媒体库里的这个硬链接。源文件不受影响，做种继续。'
    case 'symlink':
      return '会删除媒体库里的这个软链接。源文件不受影响，做种继续。'
    case 'copy':
      return '会删除媒体库里的这份副本。源文件不受影响，做种继续。'
    case 'move':
      return '会把文件移回原来的下载目录。'
    default:
      return '会删除媒体库里的这份入库文件。'
  }
}

function toggleRollback(record: TransferRecord): void {
  if (!isSuperuser.value || record.status !== 'completed') return
  if (rollbackOpenId.value === record.id) {
    rollbackOpenId.value = null
    return
  }
  rollbackOpenId.value = record.id
  delete rollbackErrors[record.id]
}

function cancelRollback(record: TransferRecord): void {
  rollbackOpenId.value = null
  delete rollbackErrors[record.id]
}

async function confirmRollback(record: TransferRecord): Promise<void> {
  if (!isSuperuser.value || record.status !== 'completed' || rollbackLoadingId.value === record.id) {
    return
  }
  rollbackLoadingId.value = record.id
  delete rollbackErrors[record.id]
  try {
    const updated = await transfersApi.rollback(record.id)
    if (disposed) return
    replaceTransfer(updated)
    rollbackOpenId.value = null
  } catch (error) {
    if (!disposed) rollbackErrors[record.id] = errorMessage(error, '回滚失败')
  } finally {
    if (rollbackLoadingId.value === record.id) rollbackLoadingId.value = null
  }
}

onMounted(() => {
  void loadTransfersFirstPage()
  if (isSuperuser.value) void loadWatchers()
  const scrollParent = root.value?.closest('.scroll')
  if (scrollParent instanceof HTMLElement) {
    scroller = scrollParent
    scroller.addEventListener('scroll', onScrollerScroll, { passive: true })
  }
  clockTimer = window.setInterval(() => {
    if (disposed || isStale.value) return
    const current = Date.now()
    nowMs.value = current
    if (speedHistory.value.length > 0) {
      const cutoff = current - SPEED_WINDOW_MS
      const next = speedHistory.value.filter((point) => point.at >= cutoff)
      if (next.length !== speedHistory.value.length) speedHistory.value = next
    }
  }, 1000)
})

onBeforeUnmount(() => {
  disposed = true
  if (clockTimer !== undefined) window.clearInterval(clockTimer)
  if (bulkTimer !== undefined) window.clearTimeout(bulkTimer)
  for (const timer of watcherTimers.values()) window.clearTimeout(timer)
  watcherTimers.clear()
  scroller?.removeEventListener('scroll', onScrollerScroll)
  scroller = null
})
</script>

<template>
  <div ref="root" class="transfer-page">
    <div class="wrap">
      <header class="ph">
        <h1>传输</h1>
        <div class="head-actions">
          <SegmentedControl
            v-model="selectedDownloader"
            :options="downloaderOptions"
            aria-label="按下载器筛选"
          />
          <AppButton
            class="head-action"
            :label="bulkLabel"
            :icon="bulkIcon"
            variant="sec"
            size="header"
            :state="bulkState"
            :loading-text="bulkLoadingText"
            :success-text="bulkSuccessText"
            error-text="部分失败"
            :disabled="bulkDisabled"
            @click="runBulk"
          />
        </div>
      </header>

      <p v-if="bulkError" class="transfer-inline-error" role="alert">{{ bulkError }}</p>

      <section class="speed-panel" :class="{ 'is-stale': isStale }" aria-label="实时速度">
        <div class="speed-stat">
          <div class="speed-label">
            <Icon name="dn" />
            <span>下载 MB/s</span>
          </div>
          <div class="speed-number" :aria-label="`下载速度 ${mbpsValue(totalDownloadSpeed)} MB/s`">
            {{ mbpsValue(totalDownloadSpeed) }}
          </div>
        </div>
        <div class="speed-stat">
          <div class="speed-label">
            <Icon name="up" />
            <span>上传 MB/s</span>
          </div>
          <div class="speed-number" :aria-label="`上传速度 ${mbpsValue(totalUploadSpeed)} MB/s`">
            {{ mbpsValue(totalUploadSpeed) }}
          </div>
        </div>
        <div
          ref="chartEl"
          class="speed-chart"
          role="img"
          aria-label="最近 60 秒下载速度"
          @pointermove="onChartPointer"
          @pointerdown="onChartPointer"
          @pointerleave="onChartLeave"
          @pointercancel="onChartLeave"
        >
          <svg viewBox="0 0 600 78" preserveAspectRatio="none" aria-hidden="true">
            <defs>
              <linearGradient id="transfer-speed-fill" x1="0" y1="0" x2="0" y2="1">
                <stop offset="0%" stop-color="var(--t1)" stop-opacity="0.22" />
                <stop offset="100%" stop-color="var(--t1)" stop-opacity="0" />
              </linearGradient>
            </defs>
            <path v-if="areaPath" :d="areaPath" fill="url(#transfer-speed-fill)" />
            <path
              v-if="linePath"
              :d="linePath"
              fill="none"
              stroke="var(--t1)"
              stroke-width="2"
              stroke-linecap="round"
              stroke-linejoin="round"
              vector-effect="non-scaling-stroke"
            />
            <circle
              v-if="chartPoints.length === 1"
              :cx="chartPoints[0].x"
              :cy="chartPoints[0].y"
              r="2.5"
              fill="var(--t1)"
            />
          </svg>
          <div
            v-if="activePoint"
            class="speed-tip"
            :style="{ left: `${activeTipLeft}%` }"
          >
            {{ activeAgeSeconds }} 秒前 · {{ formatSpeed(activePoint.speed) }}
          </div>
        </div>
      </section>

      <div v-if="downloadsWarnings.length > 0" class="transfer-warnings" role="status">
        <p v-for="warning in downloadsWarnings" :key="warning.downloader_id">
          {{ warning.downloader_name }} 连不上，它的任务暂时看不到
        </p>
      </div>
      <p v-if="isStale && downloadsLoaded && downloads.length > 0" class="transfer-stale-note">
        和引擎的连接断了，下面是最后一次的数据
      </p>

      <AsyncState
        :state="downloadsState"
        loading-title="正在加载下载任务"
        error-title="下载任务没有加载出来"
        :error-message="downloadsError ?? undefined"
        :retrying="downloadsLoading"
        skeleton="rows"
        :rows="4"
        @retry="retryDownloads"
      >
        <template #empty>
          <span class="async-empty-icon" aria-hidden="true">
            <Icon name="xfer" />
          </span>
          <p class="async-title">还没有下载任务</p>
          <p class="async-desc">推送一部影片后，下载会出现在这里。</p>
        </template>

        <div v-if="visibleDownloads.length === 0" class="transfer-empty-inline">
          这个下载器里没有任务
        </div>

        <div v-else class="download-list">
          <article
            v-for="task in visibleDownloads"
            :key="taskKey(task)"
            class="dl-row"
            :class="{ 'is-paused': task.status === 'paused' }"
          >
            <button
              v-if="downloadDetailTarget(task)"
              type="button"
              class="dl-thumb"
              :aria-label="`查看 ${downloadDisplayTitle(task)}`"
              @click="openDownloadDetail(task)"
            >
              <img
                v-if="downloadImage(task)"
                :src="downloadImage(task) ?? undefined"
                :alt="downloadDisplayTitle(task)"
                crossorigin="anonymous"
                loading="lazy"
                decoding="async"
                @error="onImageError"
              />
              <span v-else class="media-fallback" aria-hidden="true"><Icon name="film" /></span>
            </button>
            <div v-else class="dl-thumb">
              <img
                v-if="downloadImage(task)"
                :src="downloadImage(task) ?? undefined"
                :alt="downloadDisplayTitle(task)"
                crossorigin="anonymous"
                loading="lazy"
                decoding="async"
                @error="onImageError"
              />
              <span v-else class="media-fallback" aria-hidden="true"><Icon name="film" /></span>
            </div>

            <div class="dl-main">
              <div class="dl-title-line">
                <b class="dl-title">{{ downloadDisplayTitle(task) }}</b>
                <span class="dl-meta">{{ formatBytes(task.size_bytes) }} · {{ task.downloader_name }}</span>
              </div>
              <p v-if="downloadFileName(task)" class="dl-file">{{ downloadFileName(task) }}</p>
              <div class="dl-progress">
                <ProgressBar
                  :value="task.progress * 100"
                  :aria-label="`${downloadDisplayTitle(task)} 下载进度`"
                />
                <span class="dl-percent">{{ formatPercent(task.progress) }}</span>
              </div>
              <p v-if="rowErrors.get(taskKey(task))" class="dl-row-error" role="alert">
                {{ rowErrors.get(taskKey(task)) }}
              </p>
            </div>

            <div class="dl-status" :class="{ 'is-failed': task.status === 'failed' }">
              <template v-if="task.status === 'downloading'">
                <b>{{ formatSpeed(task.download_speed) }}</b>
                <span v-if="downloadLimitText(task)" class="dl-limit">{{ downloadLimitText(task) }}</span>
                <br />
                <span>{{ formatEta(task.eta) || '正在下载' }}</span>
              </template>
              <template v-else-if="task.status === 'seeding'">
                <b>↑ {{ formatSpeed(task.upload_speed) }}</b>
                <br />
                <span>分享率 {{ task.ratio.toFixed(2) }}</span>
                <template v-if="downloadLimitText(task)">
                  <br />
                  <span class="dl-limit">{{ downloadLimitText(task) }}</span>
                </template>
              </template>
              <template v-else-if="task.status === 'paused'">
                <span>已暂停</span>
                <span v-if="downloadLimitText(task)" class="dl-limit">{{ downloadLimitText(task) }}</span>
              </template>
              <template v-else-if="task.status === 'queued'">
                <span>排队中</span>
                <span v-if="downloadLimitText(task)" class="dl-limit">{{ downloadLimitText(task) }}</span>
              </template>
              <template v-else-if="task.status === 'failed'">
                <span class="is-failed">下载失败</span>
                <br />
                <span class="dl-reason">{{ task.error || '下载器没有返回原因' }}</span>
              </template>
              <template v-else-if="task.status === 'completed'">
                <span>已完成</span>
                <span v-if="downloadLimitText(task)" class="dl-limit">{{ downloadLimitText(task) }}</span>
              </template>
              <template v-else>
                <span>已删除</span>
              </template>
            </div>

            <div class="dl-actions">
              <button
                class="ib dl-icon-btn"
                :class="{ 'is-on': openLimitKey === taskKey(task) }"
                type="button"
                :aria-label="`限速：${downloadDisplayTitle(task)}`"
                :title="`限速：${downloadDisplayTitle(task)}`"
                :disabled="!canLimitTask(task) || limitPending.has(taskKey(task))"
                @click="openLimitMenu(task, $event)"
              >
                <span v-if="limitPending.has(taskKey(task))" class="spin" aria-hidden="true"></span>
                <Icon v-else name="gauge" />
              </button>
              <button
                v-if="canPauseOrResume(task)"
                class="ib dl-icon-btn"
                type="button"
                :aria-label="task.status === 'paused' ? `恢复 ${downloadDisplayTitle(task)}` : `暂停 ${downloadDisplayTitle(task)}`"
                :title="task.status === 'paused' ? '恢复' : '暂停'"
                :disabled="rowPending.has(taskKey(task))"
                @click="toggleTask(task)"
              >
                <span v-if="rowPending.has(taskKey(task))" class="spin" aria-hidden="true"></span>
                <Icon v-else :name="task.status === 'paused' ? 'play' : 'pause'" />
              </button>
            </div>
          </article>
        </div>
      </AsyncState>

      <section v-if="isSuperuser" class="transfer-section" aria-label="目录监控">
        <div class="section-head">
          <h2>目录监控</h2>
          <span class="section-hint">有新文件就自动入库</span>
        </div>
        <p v-if="watchersLoading && !watchersLoaded" class="transfer-loading-note">
          正在加载目录监控
        </p>
        <div v-else-if="watchersError && !watchersLoaded" class="transfer-inline-error" role="alert">
          <span>{{ watchersError }}</span>
          <AppButton label="重试" variant="sec" size="sm" @click="loadWatchers" />
        </div>
        <p v-else-if="watchers.length === 0" class="transfer-empty-inline">还没有目录监控</p>
        <div v-else class="watcher-grid">
          <div v-for="watcher in watchers" :key="watcher.id" class="watcher-row">
            <Icon class="watcher-icon" name="folder" />
            <div class="watcher-info">
              <div class="watcher-name">{{ watcher.name }}</div>
              <div class="watcher-path">{{ watcher.source_dir }} → {{ watcher.target_dir }}</div>
              <p v-if="watcherErrors[watcher.id]" class="watcher-error" role="alert">
                {{ watcherErrors[watcher.id] }}
              </p>
            </div>
            <AppButton
              class="watcher-action"
              label="立即扫描"
              variant="sec"
              size="sm"
              :state="watcherState[watcher.id]?.state ?? 'idle'"
              loading-text="扫描中"
              :success-text="watcherState[watcher.id]?.label ?? '没有新文件'"
              :error-text="watcherState[watcher.id]?.label ?? '扫描失败'"
              @click="scanWatcher(watcher)"
            />
          </div>
        </div>
      </section>

      <section class="transfer-section" aria-label="入库记录">
        <div class="section-head">
          <h2>入库记录</h2>
          <span class="section-hint">硬链接不占额外空间，回滚不影响正在做种的源文件</span>
        </div>
        <AsyncState
          :state="transferState"
          loading-title="正在加载入库记录"
          error-title="入库记录没有加载出来"
          :error-message="transferError ?? undefined"
          :retrying="transferLoading"
          skeleton="rows"
          :rows="4"
          @retry="retryTransfers"
        >
          <template #empty>
            <span class="async-empty-icon" aria-hidden="true"><Icon name="film" /></span>
            <p class="async-title">还没有入库记录</p>
          </template>

          <div class="transfer-history">
            <div
              v-for="record in transferItems"
              :key="record.id"
              class="tf-item"
              :class="{ 'is-rolled-back': record.status === 'rolled_back' }"
            >
              <div class="tf-row">
                <button
                  v-if="transferDetailTarget(record)"
                  type="button"
                  class="tf-poster"
                  :aria-label="`查看 ${transferDisplayTitle(record)}`"
                  @click="openTransferDetail(record)"
                >
                  <img
                    v-if="transferPoster(record)"
                    :src="transferPoster(record) ?? undefined"
                    :alt="transferDisplayTitle(record)"
                    crossorigin="anonymous"
                    loading="lazy"
                    decoding="async"
                    @error="onImageError"
                  />
                  <span v-else class="media-fallback" aria-hidden="true"><Icon name="film" /></span>
                </button>
                <div v-else class="tf-poster">
                  <img
                    v-if="transferPoster(record)"
                    :src="transferPoster(record) ?? undefined"
                    :alt="transferDisplayTitle(record)"
                    crossorigin="anonymous"
                    loading="lazy"
                    decoding="async"
                    @error="onImageError"
                  />
                  <span v-else class="media-fallback" aria-hidden="true"><Icon name="film" /></span>
                </div>

                <div class="tf-main">
                  <button
                    v-if="transferDetailTarget(record)"
                    type="button"
                    class="tf-title tf-title-btn"
                    @click="openTransferDetail(record)"
                  >
                    {{ transferDisplayTitle(record) }}
                  </button>
                  <div v-else class="tf-title">{{ transferDisplayTitle(record) }}</div>
                  <div class="tf-path">{{ record.target_path }}</div>
                </div>

                <div class="tf-meta">
                  <div class="tf-status-line" :title="transferAttachments(record) || undefined">
                    <span
                      v-if="record.status !== 'completed'"
                      class="tf-status"
                      :class="transferStatusClass(record)"
                    >
                      {{ transferStatusLabel(record) }}
                    </span>
                    <span>{{ transferModeLabel(record.transfer_mode) }} · {{ formatBytes(record.file_size) }}</span>
                  </div>
                  <div class="tf-when">{{ formatMoment(record.updated_at) }}</div>
                  <p v-if="record.status === 'skipped'" class="tf-reason is-skipped">
                    媒体库里已经有这个文件
                  </p>
                  <p v-if="record.status === 'failed'" class="tf-reason is-failed">
                    {{ record.error_message || '入库失败' }}
                  </p>
                </div>

                <div class="tf-action">
                  <AppButton
                    v-if="isSuperuser && record.status === 'completed'"
                    label="回滚"
                    icon="undo"
                    variant="sec"
                    size="sm"
                    @click="toggleRollback(record)"
                  />
                </div>
              </div>

              <Fold :open="rollbackOpenId === record.id">
                <div class="tf-rollback">
                  <div class="tf-rollback-inner">
                    <span class="tf-rollback-text">
                      {{ rollbackDescription(record.transfer_mode) }}
                    </span>
                    <AppButton
                      label="取消"
                      variant="sec"
                      size="sm"
                      :disabled="rollbackLoadingId === record.id"
                      @click="cancelRollback(record)"
                    />
                    <AppButton
                      label="确认回滚"
                      variant="dng"
                      size="sm"
                      :state="rollbackLoadingId === record.id ? 'loading' : 'idle'"
                      loading-text="回滚中"
                      error-text="回滚失败"
                      @click="confirmRollback(record)"
                    />
                  </div>
                  <p v-if="rollbackErrors[record.id]" class="tf-rollback-error" role="alert">
                    {{ rollbackErrors[record.id] }}
                  </p>
                </div>
              </Fold>
            </div>

            <p v-if="transferError && transferLoaded" class="transfer-inline-error" role="alert">
              <span>{{ transferError }}</span>
              <AppButton label="重试" variant="sec" size="sm" @click="retryTransfers" />
            </p>

            <div v-if="transferLoadMoreError" class="transfer-load-more-error" role="alert">
              <span>{{ transferLoadMoreError }}</span>
              <AppButton label="重试" variant="sec" size="sm" @click="loadMoreTransfers" />
            </div>
            <div v-else-if="hasMoreTransfers" class="transfer-load-more">
              <AppButton
                label="加载更多"
                variant="sec"
                size="sm"
                :state="transferLoadingMore ? 'loading' : 'idle'"
                loading-text="加载中"
                @click="loadMoreTransfers"
              />
            </div>
            <p v-else-if="transferItems.length > 0" class="transfer-history-end">已经到底了</p>
          </div>
        </AsyncState>
      </section>

      <Popover
        :open="openLimitKey !== null && limitAnchor !== null"
        :anchor="limitAnchor"
        ariaLabel="下载限速"
        :width="188"
        @update:open="onLimitOpen"
      >
        <button
          v-for="option in LIMIT_OPTIONS"
          :key="option.value"
          type="button"
          class="pop-item"
          role="menuitemradio"
          :aria-checked="isCurrentLimit(option.value) ? 'true' : 'false'"
          @click="chooseLimit(option.value)"
        >
          <span>{{ option.label }}</span>
          <Icon v-if="isCurrentLimit(option.value)" name="check" />
        </button>
      </Popover>
    </div>
  </div>
</template>
