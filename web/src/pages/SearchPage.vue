<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, shallowRef, watch } from 'vue'
import { RouterLink, useRoute } from 'vue-router'
import {
  downloadsApi,
  ensureResourceCookie,
  errorMessage,
  isUnauthorized,
  isValidationError,
  mediaApi,
  searchApi,
  usersApi,
} from '../api/client'
import type {
  DownloaderChoice,
  MediaInfo,
  MediaType,
  PriorityProfileView,
  RecognizeContext,
  SearchContext,
  SearchLastContext,
  SearchLastParams,
  SiteOption,
} from '../api/types'
import AppButton from '../components/AppButton.vue'
import Fold from '../components/Fold.vue'
import Icon from '../components/Icon.vue'
import Popover from '../components/Popover.vue'
import Sheet from '../components/Sheet.vue'
import HeroStage from '../components/home/HeroStage.vue'
import type { HeroSlide } from '../components/home/types'
import PosterFan, { type FanPoster } from '../components/search/PosterFan.vue'
import SameTitlePicker from '../components/search/SameTitlePicker.vue'
import SearchFilterPanel from '../components/search/SearchFilterPanel.vue'
import SearchResultRow from '../components/search/SearchResultRow.vue'
import { ambientImageUrl, heroImageUrl, imageUrl, posterUrl } from '../lib/images'
import { getMediaInfo, peekMediaInfo } from '../lib/mediaCache'
import {
  SORT_OPTIONS,
  activeFilterCount,
  buildLastQuery,
  buildSearchRow,
  dedupeResults,
  emptyFilters,
  filterByEpisode,
  isRetryableSiteError,
  isWholeSeason,
  localFilterResults,
  mediaRef,
  mediaStreamUrl,
  parseRouteSearch,
  parseSearchStreamEvent,
  recognitionLine,
  rejectionCount,
  resultKey,
  searchErrorLabel,
  siteErrorLabel,
  sortLabel,
  sortSearchResults,
  targetFromRecognition,
  titleStreamUrl,
  titleTarget,
  type RouteSearchRequest,
  type RowPushState,
  type SearchFilters,
  type SearchRow,
  type SearchSortKey,
  type SearchTarget,
  type StreamTargetOptions,
} from '../lib/search'
import { buildDownloadRequest } from '../lib/sources'
import { setPageAmbient } from '../stores/ambient'
import { useAuth } from '../stores/auth'
import { detailTargetFromMedia, openDetail } from '../stores/detail'
import { useLive } from '../stores/live'

/* ---------- 基础状态 ---------- */

type RunStatus = 'idle' | 'preparing' | 'searching' | 'done' | 'error'
type CacheMode = 'ok' | 'broken' | 'unavailable'
type MenuKey = 'prof' | 'sort' | 'dl'

interface SearchLane {
  key: string
  name: string
  siteId: number | null
  status: 'running' | 'done' | 'failed'
  elapsedMs: number
  count: number
  errorCode: string
  startedAt: number
  retrying: boolean
}

interface StartOptions {
  profileId?: number | null
  keepFilters?: boolean
  keepSort?: boolean
}

const route = useRoute()
const { isSuperuser } = useAuth()
const live = useLive()
const { sites, profiles, downloaders, downloads, subscriptions, waitingMovies, referenceLoaded, refreshDownloads } = live

const enabledSites = computed<SiteOption[]>(() => sites.value.filter((site) => site.is_active !== false))
const enabledDownloaders = computed<DownloaderChoice[]>(() =>
  downloaders.value.filter((downloader) => downloader.is_active !== false),
)

const status = ref<RunStatus>('idle')
const preparing = ref(false)
const inputValue = ref('')
const inputError = ref('')
const recognition = ref<{ query: string; data: RecognizeContext } | null>(null)
const recognitionLoading = ref(false)
const filters = ref<SearchFilters>(emptyFilters())
const foldOpen = ref(false)
const sheetOpen = ref(false)
const phone = ref(false)
const menu = ref<MenuKey | null>(null)
const profBtn = ref<HTMLButtonElement | null>(null)
const sortBtn = ref<HTMLButtonElement | null>(null)
const dlBtn = ref<HTMLButtonElement | null>(null)
const sortKey = ref<SearchSortKey>('score')
const sortAsc = ref(false)
const expandedKey = ref<string | null>(null)
const activeTarget = ref<SearchTarget | null>(null)
const pinnedTarget = ref<SearchTarget | null>(null)
const pinnedTitle = ref('')
const displayQuery = ref('')
const runError = ref('')
const recomputeError = ref('')
const expired = ref(false)
const totalSites = ref(0)
const lanes = ref<SearchLane[]>([])
const activeSearchId = ref('')
const cacheMode = ref<CacheMode>('ok')
const profileResults = ref<SearchContext[]>([])
const shownResults = ref<SearchContext[]>([])
const extraResults = ref<SearchContext[]>([])
const retryRejected = ref(0)
const schemeExcluded = ref(0)
const filterExcluded = ref(0)
const fullTotal = ref(0)
const profileTotal = ref(0)
const pushStates = reactive<Record<string, RowPushState>>({})
const localPushed = ref<Set<string>>(new Set())
const now = ref(performance.now())

const selectedProfileId = ref<number | null>(null)
const selectedDownloaderId = ref<number | null>(null)

const defaultProfile = computed<PriorityProfileView | null>(
  () => profiles.value.find((profile) => profile.is_default) ?? null,
)
const activeProfile = computed<PriorityProfileView | null>(
  () => profiles.value.find((profile) => profile.id === selectedProfileId.value) ?? defaultProfile.value,
)
const activeProfileId = computed<number | null>(() => activeProfile.value?.id ?? null)
const activeProfileName = computed(() => activeProfile.value?.name ?? '内置评分')

const activeDownloader = computed<DownloaderChoice | null>(() => {
  const list = enabledDownloaders.value
  return (
    list.find((downloader) => downloader.id === selectedDownloaderId.value) ??
    list.find((downloader) => downloader.is_default) ??
    list[0] ??
    null
  )
})
const downloaderName = computed(() => activeDownloader.value?.name ?? '下载器')

/* ---------- 识别（250ms 防抖） ---------- */

let recognitionTimer: number | undefined
let recognitionSeq = 0

const trimmedInput = computed(() => inputValue.value.trim())
const recognitionMatches = computed(
  () => recognition.value !== null && recognition.value.query === trimmedInput.value,
)
const recLine = computed(() => {
  if (!recognitionMatches.value || !recognition.value) return null
  return recognitionLine(recognition.value.data)
})

function utf8Bytes(text: string): number {
  return new TextEncoder().encode(text).length
}

async function runRecognition(query: string): Promise<RecognizeContext | null> {
  const seq = ++recognitionSeq
  recognitionLoading.value = true
  try {
    const data = await mediaApi.recognize({ title: query })
    if (seq === recognitionSeq) {
      recognition.value = { query, data }
      recognitionLoading.value = false
    }
    return data
  } catch {
    if (seq === recognitionSeq) {
      recognition.value = null
      recognitionLoading.value = false
    }
    return null
  }
}

function scheduleRecognition(): void {
  if (recognitionTimer !== undefined) {
    window.clearTimeout(recognitionTimer)
    recognitionTimer = undefined
  }
  inputError.value = ''
  const query = trimmedInput.value
  if (!query) {
    recognition.value = null
    recognitionLoading.value = false
    recognitionSeq += 1
    return
  }
  if (utf8Bytes(query) > 4096) {
    recognition.value = null
    recognitionLoading.value = false
    return
  }
  recognitionTimer = window.setTimeout(() => {
    recognitionTimer = undefined
    void runRecognition(query)
  }, 250)
}

watch(inputValue, scheduleRecognition)

/* ---------- 结果派生 ---------- */

const filterCount = computed(() => activeFilterCount(filters.value))
const rows = computed<SearchRow[]>(() => {
  const base = profileResults.value
  let bestKey: string | null = null
  let bestScore = Number.NEGATIVE_INFINITY
  for (const item of base) {
    const total = item.score_breakdown?.total ?? 0
    if (total > bestScore) {
      bestScore = total
      bestKey = resultKey(item)
    }
  }
  const episode = activeTarget.value?.episode ?? null
  return shownResults.value.map((item) => {
    const key = resultKey(item)
    return buildSearchRow(item, activeProfile.value, key === bestKey, isWholeSeason(item, episode))
  })
})

const sitesReturned = computed(
  () => lanes.value.filter((lane) => lane.status === 'done' || lane.status === 'failed').length,
)
const totalSiteCount = computed(() => Math.max(totalSites.value, lanes.value.length))

const showEmptyState = computed(() => {
  if (expired.value) return false
  if (rows.value.length > 0) return false
  if (status.value === 'done') return true
  return (
    status.value === 'searching' &&
    lanes.value.length > 0 &&
    lanes.value.every((lane) => lane.status !== 'running')
  )
})

type EmptyKind = 'none' | 'sites' | 'scheme' | 'filter' | 'noresult'

const emptyStateKind = computed<EmptyKind>(() => {
  if (!showEmptyState.value) return 'none'
  if (referenceLoaded.value && enabledSites.value.length === 0) return 'sites'
  if (profileTotal.value === 0 && fullTotal.value > 0) return 'scheme'
  if (profileTotal.value > 0 && filterCount.value > 0) return 'filter'
  return 'noresult'
})

/* ---------- 站点进度 rAF ---------- */

let rafId = 0

function hasRunningLane(): boolean {
  return lanes.value.some((lane) => lane.status === 'running')
}

function tick(): void {
  rafId = 0
  now.value = performance.now()
  if (hasRunningLane()) rafId = requestAnimationFrame(tick)
}

function ensureTick(): void {
  if (rafId !== 0 || !hasRunningLane()) return
  rafId = requestAnimationFrame(tick)
}

function stopTick(): void {
  if (rafId !== 0) {
    cancelAnimationFrame(rafId)
    rafId = 0
  }
}

function stopTickIfIdle(): void {
  if (!hasRunningLane()) stopTick()
}

function laneElapsed(lane: SearchLane): number {
  if (lane.status === 'running') return Math.max(0, Math.round(now.value - lane.startedAt))
  return lane.elapsedMs
}

function laneProgress(lane: SearchLane): number {
  if (lane.status === 'done' || lane.status === 'failed') return 1
  const elapsed = Math.max(0, now.value - lane.startedAt)
  return Math.min(0.97, 1 - Math.exp(-elapsed / 900))
}

function laneStatusText(lane: SearchLane): string {
  if (lane.status === 'running') {
    return lane.retrying ? `重试中 · ${laneElapsed(lane)} ms` : `${laneElapsed(lane)} ms`
  }
  if (lane.status === 'done') return `${lane.elapsedMs} ms · ${lane.count} 条`
  return siteErrorLabel(lane.errorCode)
}

function canRetryLane(lane: SearchLane): boolean {
  return lane.status === 'failed' && !lane.retrying && isRetryableSiteError(lane.errorCode)
}

function fillPlaceholders(): void {
  if (lanes.value.length === 0) return
  const used = new Set(lanes.value.map((lane) => lane.name).filter((name) => name !== ''))
  for (const lane of lanes.value) {
    if (lane.name !== '') continue
    const site = enabledSites.value.find((entry) => !used.has(entry.name))
    if (!site) break
    lane.name = site.name
    lane.siteId = site.id
    used.add(site.name)
  }
}

watch(enabledSites, fillPlaceholders)

/* ---------- SSE 生命周期 ---------- */

let stream: EventSource | null = null
const retryStreams = new Map<string, EventSource>()
let runSeq = 0
let prepareSeq = 0
// 结果视图代数：单站重试开始/合并时自增，使进行中的 /search/last 重算与 afterDone 失效。
let viewGen = 0

function closeStream(): void {
  if (!stream) return
  stream.onmessage = null
  stream.onerror = null
  stream.close()
  stream = null
}

function closeRetry(key: string): void {
  const es = retryStreams.get(key)
  if (!es) return
  es.onmessage = null
  es.onerror = null
  es.close()
  retryStreams.delete(key)
}

function closeRetries(): void {
  for (const key of [...retryStreams.keys()]) closeRetry(key)
}

function laneForSite(name: string): SearchLane {
  const existing = lanes.value.find((lane) => lane.name === name)
  if (existing) return existing
  const site = enabledSites.value.find((entry) => entry.name === name)
  const placeholder = lanes.value.find((lane) => lane.name === '')
  if (placeholder) {
    placeholder.name = name
    placeholder.siteId = site?.id ?? null
    return placeholder
  }
  const lane: SearchLane = {
    key: `extra-${lanes.value.length}-${name}`,
    name,
    siteId: site?.id ?? null,
    status: 'running',
    elapsedMs: 0,
    count: 0,
    errorCode: '',
    startedAt: performance.now(),
    retrying: false,
  }
  lanes.value.push(lane)
  ensureTick()
  return lane
}

function applyLocalView(): void {
  const filtered = localFilterResults(profileResults.value, filters.value)
  shownResults.value = sortSearchResults(filtered, sortKey.value, sortAsc.value)
  filterExcluded.value = Math.max(0, profileResults.value.length - filtered.length)
  if (expandedKey.value && !shownResults.value.some((item) => resultKey(item) === expandedKey.value)) {
    expandedKey.value = null
  }
}

function handleStart(searchId: string, total: number): void {
  activeSearchId.value = searchId
  totalSites.value = total
  const list: SearchLane[] = []
  for (let index = 0; index < total; index += 1) {
    const site = enabledSites.value[index]
    list.push({
      key: site ? `site-${site.id}` : `lane-${index}`,
      name: site?.name ?? '',
      siteId: site?.id ?? null,
      status: 'running',
      elapsedMs: 0,
      count: 0,
      errorCode: '',
      startedAt: performance.now(),
      retrying: false,
    })
  }
  lanes.value = list
  fillPlaceholders()
  ensureTick()
}

function handleSite(siteName: string | null, elapsedMs: number, rawCount: number, error: string | null): void {
  const name = siteName?.trim() || '未知站点'
  const lane = laneForSite(name)
  if (lane.siteId === null) {
    lane.siteId = enabledSites.value.find((entry) => entry.name === name)?.id ?? null
  }
  lane.elapsedMs = elapsedMs
  lane.count = rawCount
  lane.retrying = false
  if (error) {
    lane.status = 'failed'
    lane.errorCode = error
  } else {
    lane.status = 'done'
    lane.errorCode = ''
  }
  stopTickIfIdle()
}

function handleResult(results: SearchContext[]): void {
  const episode = activeTarget.value?.episode ?? null
  const incoming = filterByEpisode(results, episode)
  const merged = dedupeResults([...profileResults.value, ...incoming])
  profileResults.value = merged
  profileTotal.value = merged.length
  fullTotal.value = merged.length + schemeExcluded.value
  applyLocalView()
}

function handleDone(
  searchId: string,
  results: SearchContext[],
  rejected: number,
  token: number,
): void {
  closeStream()
  status.value = 'done'
  viewGen += 1
  for (const lane of lanes.value) {
    if (lane.status === 'running' && !lane.retrying) {
      lane.status = 'failed'
      lane.errorCode = 'incomplete'
    }
  }
  stopTickIfIdle()
  activeSearchId.value = searchId
  const episode = activeTarget.value?.episode ?? null
  const doneItems = filterByEpisode(results, episode)
  const merged = dedupeResults([...doneItems, ...extraResults.value])
  schemeExcluded.value = rejected + retryRejected.value
  profileResults.value = merged
  profileTotal.value = merged.length
  fullTotal.value = merged.length + schemeExcluded.value
  cacheMode.value = extraResults.value.length > 0 ? 'broken' : 'ok'
  applyLocalView()
  if (expandedKey.value && !shownResults.value.some((item) => resultKey(item) === expandedKey.value)) {
    expandedKey.value = null
  }
  void afterDone(token, searchId)
}

function handleErrorEvent(code: string, message: string): void {
  closeStream()
  status.value = 'error'
  for (const lane of lanes.value) {
    if (lane.status === 'running' && !lane.retrying) {
      lane.status = 'failed'
      lane.errorCode = 'incomplete'
    }
  }
  stopTickIfIdle()
  runError.value = searchErrorLabel(code, message)
}

function handleStreamEvent(event: NonNullable<ReturnType<typeof parseSearchStreamEvent>>, token: number): void {
  if (event.type === 'start') {
    handleStart(event.search_id, event.total_sites)
    return
  }
  if (event.type === 'site') {
    handleSite(event.page.site_name, event.elapsed_ms, event.raw_count, event.page.error)
    return
  }
  if (event.type === 'result') {
    schemeExcluded.value = Math.max(
      schemeExcluded.value,
      rejectionCount(event.diagnostics, 'priority_filter'),
    )
    handleResult(event.results)
    return
  }
  if (event.type === 'done') {
    handleDone(
      event.search_id,
      event.results,
      rejectionCount(event.diagnostics, 'priority_filter'),
      token,
    )
    return
  }
  handleErrorEvent(event.code, event.message)
}

function openStream(url: string, token: number): void {
  status.value = 'searching'
  const es = new EventSource(url)
  stream = es
  es.onmessage = (event: MessageEvent) => {
    if (token !== runSeq || stream !== es) return
    const data = typeof event.data === 'string' ? event.data : ''
    const parsed = parseSearchStreamEvent(data)
    if (!parsed) return
    handleStreamEvent(parsed, token)
  }
  es.onerror = () => {
    if (token !== runSeq || stream !== es) return
    void handleStreamError(token, es)
  }
}

async function handleStreamError(token: number, es: EventSource): Promise<void> {
  if (stream === es) {
    closeStream()
  } else {
    es.onmessage = null
    es.onerror = null
    es.close()
  }
  status.value = 'error'
  for (const lane of lanes.value) {
    if (lane.status === 'running' && !lane.retrying) {
      lane.status = 'failed'
      lane.errorCode = 'network'
    }
  }
  stopTickIfIdle()
  runError.value = '连接中断了，正在确认登录状态…'
  try {
    // EventSource 不暴露 HTTP 状态：用普通 Bearer 请求区分 401 与网络 / 并发上限（最多 4 个）。
    await usersApi.me()
    if (token !== runSeq) return
    runError.value = '连接中断了，可能是网络问题，或同时进行的搜索太多（最多 4 个）。'
  } catch (error) {
    if (token !== runSeq) return
    runError.value = isUnauthorized(error)
      ? '登录已过期，请重新登录'
      : '连接中断了，请检查网络后重试。'
  }
}

/* ---------- /search/last 重算 ---------- */

let recomputeTimer: number | undefined
let recomputeSeq = 0

function clearRecomputeTimer(): void {
  if (recomputeTimer !== undefined) {
    window.clearTimeout(recomputeTimer)
    recomputeTimer = undefined
  }
}

async function fetchAllLast(params: SearchLastParams): Promise<SearchContext[]> {
  const pageSize = 200
  const first = await searchApi.last({ ...params, page: 1, page_size: pageSize })
  const items = [...first.items]
  let page = 1
  while (items.length < first.total && page < 5) {
    page += 1
    const next = await searchApi.last({ ...params, page, page_size: pageSize })
    if (next.items.length === 0) break
    items.push(...next.items)
  }
  return items
}

async function recomputeFromLast(token: number, searchId = activeSearchId.value): Promise<void> {
  if (status.value !== 'done') return
  if (cacheMode.value !== 'ok' || retryStreams.size > 0) {
    applyLocalView()
    return
  }
  const gen = viewGen
  const req = ++recomputeSeq
  recomputeError.value = ''
  try {
    const context: SearchLastContext = await searchApi.lastContext()
    if (req !== recomputeSeq || token !== runSeq) return
    if (status.value !== 'done') return
    if (gen !== viewGen || retryStreams.size > 0) {
      applyLocalView()
      return
    }
    if (context.diagnostics?.search_id !== searchId) {
      expired.value = true
      return
    }
    expired.value = false
    const episode = activeTarget.value?.episode ?? null
    const fullBase = filterByEpisode(context.results, episode)
    fullTotal.value = fullBase.length
    const profileId = activeProfileId.value
    const baseItems = await fetchAllLast(
      buildLastQuery(emptyFilters(), profileId, sortKey.value, sortAsc.value),
    )
    if (req !== recomputeSeq || token !== runSeq) return
    if (gen !== viewGen || cacheMode.value !== 'ok' || retryStreams.size > 0) {
      applyLocalView()
      return
    }
    const base = filterByEpisode(baseItems, episode)
    let shown: SearchContext[]
    if (activeFilterCount(filters.value) > 0) {
      const filteredItems = await fetchAllLast(
        buildLastQuery(filters.value, profileId, sortKey.value, sortAsc.value),
      )
      if (req !== recomputeSeq || token !== runSeq) return
      if (gen !== viewGen || cacheMode.value !== 'ok' || retryStreams.size > 0) {
        applyLocalView()
        return
      }
      shown = filterByEpisode(filteredItems, episode)
    } else {
      shown = base
    }
    profileResults.value = base
    profileTotal.value = base.length
    shownResults.value = sortSearchResults(shown, sortKey.value, sortAsc.value)
    schemeExcluded.value = Math.max(0, fullBase.length - base.length)
    filterExcluded.value = Math.max(0, base.length - shown.length)
    if (expandedKey.value && !shownResults.value.some((item) => resultKey(item) === expandedKey.value)) {
      expandedKey.value = null
    }
  } catch (error) {
    if (req !== recomputeSeq || token !== runSeq) return
    if (isUnauthorized(error)) {
      recomputeError.value = '登录已过期，请重新登录'
    } else if (isValidationError(error)) {
      recomputeError.value = errorMessage(error, '筛选条件不被接受，已保留上次结果')
    } else {
      recomputeError.value = errorMessage(error, '更新结果失败，已保留上次结果')
    }
  }
}

async function afterDone(token: number, searchId: string): Promise<void> {
  if (cacheMode.value === 'broken') return
  const gen = viewGen
  let context: SearchLastContext
  try {
    context = await searchApi.lastContext()
  } catch {
    if (token === runSeq && gen === viewGen) cacheMode.value = 'unavailable'
    return
  }
  if (token !== runSeq || status.value !== 'done' || activeSearchId.value !== searchId) return
  // 期间若有单站重试开始/合并，缓存已不再代表整轮结果，放弃本次重算。
  if (gen !== viewGen || retryStreams.size > 0) return
  if (context.diagnostics?.search_id !== searchId) {
    cacheMode.value = 'unavailable'
    return
  }
  cacheMode.value = 'ok'
  const base = filterByEpisode(context.results, activeTarget.value?.episode ?? null)
  fullTotal.value = base.length
  const needsRecompute =
    activeFilterCount(filters.value) > 0 || sortKey.value !== 'score' || sortAsc.value
  if (needsRecompute) {
    void recomputeFromLast(token, searchId)
  } else {
    schemeExcluded.value = Math.max(0, fullTotal.value - profileTotal.value)
    filterExcluded.value = 0
    shownResults.value = sortSearchResults(profileResults.value, sortKey.value, sortAsc.value)
  }
}

function scheduleRecompute(delay: number): void {
  clearRecomputeTimer()
  if (status.value !== 'done') return
  const token = runSeq
  if (delay <= 0) {
    void recomputeFromLast(token)
    return
  }
  recomputeTimer = window.setTimeout(() => {
    recomputeTimer = undefined
    void recomputeFromLast(token)
  }, delay)
}

/* ---------- 发起搜索 ---------- */

function openStreamForTarget(target: SearchTarget, profileId: number | null): void {
  const options: StreamTargetOptions = {
    mediaType: target.mediaType,
    season: target.season,
    profileId,
  }
  const url =
    target.mode === 'media' && target.mediaSource && target.mediaId
      ? mediaStreamUrl(target.mediaSource, target.mediaId, options)
      : titleStreamUrl(target.keyword, options)
  openStream(url, runSeq)
}

async function startSearch(
  target: SearchTarget,
  display: string,
  options: StartOptions = {},
): Promise<void> {
  prepareSeq += 1
  preparing.value = false
  const token = ++runSeq
  closeStream()
  closeRetries()
  stopTick()
  clearRecomputeTimer()
  recomputeSeq += 1
  viewGen += 1
  status.value = 'preparing'
  runError.value = ''
  recomputeError.value = ''
  expired.value = false
  inputError.value = ''
  activeTarget.value = target
  displayQuery.value = display
  activeSearchId.value = ''
  totalSites.value = 0
  lanes.value = []
  profileResults.value = []
  shownResults.value = []
  extraResults.value = []
  retryRejected.value = 0
  schemeExcluded.value = 0
  filterExcluded.value = 0
  fullTotal.value = 0
  profileTotal.value = 0
  expandedKey.value = null
  cacheMode.value = 'ok'
  menu.value = null
  foldOpen.value = false
  sheetOpen.value = false
  for (const key of Object.keys(pushStates)) delete pushStates[key]
  localPushed.value = new Set()
  selectedProfileId.value = options.profileId ?? null
  if (!options.keepFilters) filters.value = emptyFilters()
  if (!options.keepSort) {
    sortKey.value = target.byName ? 'seeders' : 'score'
    sortAsc.value = false
  }
  try {
    // 关键：EventSource 只认 omnipilot_resource Cookie，先发一次普通 Bearer 请求续期。
    await ensureResourceCookie()
  } catch (error) {
    if (token !== runSeq) return
    status.value = 'error'
    runError.value = isUnauthorized(error)
      ? '登录已过期，请重新登录'
      : errorMessage(error, '登录状态刷新失败，请稍后再试')
    return
  }
  if (token !== runSeq) return
  openStreamForTarget(target, selectedProfileId.value)
}

async function runSearchFromInput(raw: string): Promise<void> {
  const seq = ++prepareSeq
  preparing.value = true
  try {
    let context: RecognizeContext | null = recognitionMatches.value
      ? (recognition.value?.data ?? null)
      : null
    if (!context) context = await runRecognition(raw)
    if (seq !== prepareSeq) return
    const target = context ? targetFromRecognition(context, raw) : titleTarget(raw)
    if (target.mode === 'title' && utf8Bytes(target.keyword || raw) > 512) {
      inputError.value = '关键词太长了，最多 512 字节'
      return
    }
    await startSearch(target, raw)
  } finally {
    if (seq === prepareSeq) preparing.value = false
  }
}

async function onSubmit(): Promise<void> {
  const raw = trimmedInput.value
  inputError.value = ''
  if (!raw) return
  if (pinnedTarget.value && raw === pinnedTitle.value) {
    await startSearch(pinnedTarget.value, raw)
    return
  }
  pinnedTarget.value = null
  pinnedTitle.value = ''
  await runSearchFromInput(raw)
}

function retryCurrentSearch(): void {
  const target = activeTarget.value
  if (!target) return
  void startSearch(target, displayQuery.value, {
    profileId: selectedProfileId.value,
    keepFilters: true,
    keepSort: true,
  })
}

/* ---------- 单站重试 ---------- */

function mergeRetryIntoView(items: SearchContext[]): void {
  if (status.value === 'done' || status.value === 'error') {
    viewGen += 1
    const merged = dedupeResults([...profileResults.value, ...items])
    profileResults.value = merged
    profileTotal.value = merged.length
    fullTotal.value = merged.length + schemeExcluded.value
    cacheMode.value = 'broken'
    applyLocalView()
  }
}

async function retryLane(lane: SearchLane): Promise<void> {
  const target = activeTarget.value
  if (!target || lane.status !== 'failed' || lane.retrying) return
  if (!isRetryableSiteError(lane.errorCode)) return
  let siteId = lane.siteId
  if (siteId === null) siteId = enabledSites.value.find((entry) => entry.name === lane.name)?.id ?? null
  if (siteId === null) {
    recomputeError.value = '找不到这个站点，无法重试'
    return
  }
  lane.siteId = siteId
  closeRetry(lane.key)
  viewGen += 1
  const token = runSeq
  lane.status = 'running'
  lane.retrying = true
  lane.startedAt = performance.now()
  lane.elapsedMs = 0
  lane.count = 0
  lane.errorCode = ''
  ensureTick()
  const options: StreamTargetOptions = {
    mediaType: target.mediaType,
    season: target.season,
    profileId: selectedProfileId.value,
    sites: [siteId],
  }
  const url =
    target.mode === 'media' && target.mediaSource && target.mediaId
      ? mediaStreamUrl(target.mediaSource, target.mediaId, options)
      : titleStreamUrl(target.keyword, options)
  try {
    // 单站重试同样是 EventSource，打开前续期资源 Cookie。
    await ensureResourceCookie()
  } catch (error) {
    if (token !== runSeq) return
    lane.retrying = false
    lane.status = 'failed'
    lane.errorCode = isUnauthorized(error) ? 'unauthorized' : 'network'
    stopTickIfIdle()
    return
  }
  if (token !== runSeq) return
  const es = new EventSource(url)
  retryStreams.set(lane.key, es)
  let siteSeen = false
  let siteError: string | null = null
  es.onmessage = (event: MessageEvent) => {
    if (token !== runSeq || retryStreams.get(lane.key) !== es) return
    const data = typeof event.data === 'string' ? event.data : ''
    const parsed = parseSearchStreamEvent(data)
    if (!parsed) return
    if (parsed.type === 'site') {
      siteSeen = true
      siteError = parsed.page.error
      lane.elapsedMs = parsed.elapsed_ms
      lane.count = parsed.raw_count
      if (parsed.page.error) {
        lane.status = 'failed'
        lane.errorCode = parsed.page.error
        lane.retrying = false
        closeRetry(lane.key)
        stopTickIfIdle()
      } else {
        lane.status = 'done'
        lane.errorCode = ''
      }
      return
    }
    if (parsed.type === 'done') {
      closeRetry(lane.key)
      lane.retrying = false
      if (siteError) {
        lane.status = 'failed'
        lane.errorCode = siteError
      } else {
        lane.status = 'done'
        lane.errorCode = ''
        if (!siteSeen) {
          lane.elapsedMs = 0
          lane.count = parsed.results.length
        }
      }
      const items = filterByEpisode(parsed.results, target.episode)
      const rejected = rejectionCount(parsed.diagnostics, 'priority_filter')
      if (status.value === 'done' || status.value === 'error') {
        schemeExcluded.value += rejected
      } else {
        retryRejected.value += rejected
      }
      extraResults.value = dedupeResults([...extraResults.value, ...items])
      mergeRetryIntoView(items)
      stopTickIfIdle()
      return
    }
    if (parsed.type === 'error') {
      closeRetry(lane.key)
      lane.retrying = false
      lane.status = 'failed'
      lane.errorCode = parsed.code
      stopTickIfIdle()
    }
  }
  es.onerror = () => {
    if (token !== runSeq || retryStreams.get(lane.key) !== es) return
    closeRetry(lane.key)
    lane.retrying = false
    lane.status = 'failed'
    lane.errorCode = 'network'
    stopTickIfIdle()
    void usersApi
      .me()
      .then(() => {
        if (token === runSeq) lane.errorCode = 'network'
      })
      .catch((error: unknown) => {
        if (token === runSeq) lane.errorCode = isUnauthorized(error) ? 'unauthorized' : 'network'
      })
  }
}

/* ---------- 工具栏 / 筛选 / 排序 / 方案 / 下载器 ---------- */

function toggleQuick(kind: '4k' | 'remux' | 'dv' | 'free' | 'hr'): void {
  if (kind === '4k') {
    filters.value.resolution['2160p'] =
      filters.value.resolution['2160p'] === 'include' ? 'off' : 'include'
  } else if (kind === 'remux') {
    filters.value.source.remux = filters.value.source.remux === 'include' ? 'off' : 'include'
  } else if (kind === 'dv') {
    filters.value.hdr.dv = filters.value.hdr.dv === 'include' ? 'off' : 'include'
  } else if (kind === 'free') {
    filters.value.freeOnly = !filters.value.freeOnly
  } else {
    filters.value.excludeHr = !filters.value.excludeHr
  }
}

function quickActive(kind: '4k' | 'remux' | 'dv' | 'free' | 'hr'): boolean {
  if (kind === '4k') return filters.value.resolution['2160p'] === 'include'
  if (kind === 'remux') return filters.value.source.remux === 'include'
  if (kind === 'dv') return filters.value.hdr.dv === 'include'
  if (kind === 'free') return filters.value.freeOnly
  return filters.value.excludeHr
}

function clearFilters(): void {
  filters.value = emptyFilters()
}

function onFilterButton(): void {
  if (phone.value) {
    foldOpen.value = false
    sheetOpen.value = true
  } else {
    sheetOpen.value = false
    foldOpen.value = !foldOpen.value
  }
}

function toggleMenu(key: MenuKey): void {
  menu.value = menu.value === key ? null : key
}

function setMenuOpen(key: MenuKey, open: boolean): void {
  menu.value = open ? key : null
}

function pickSort(key: SearchSortKey): void {
  menu.value = null
  sortKey.value = key
}

function setOrder(asc: boolean): void {
  menu.value = null
  sortAsc.value = asc
}

function pickProfile(id: number): void {
  menu.value = null
  const target = activeTarget.value
  if (status.value === 'error' && target) {
    if (selectedProfileId.value === id) return
    selectedProfileId.value = id
    void startSearch(target, displayQuery.value, {
      profileId: id,
      keepFilters: true,
      keepSort: true,
    })
    return
  }
  if (status.value !== 'done') return
  if (activeProfileId.value === id) return
  selectedProfileId.value = id
  if (cacheMode.value === 'ok' && !expired.value) {
    scheduleRecompute(0)
    return
  }
  // 单站重试后缓存只剩一个站点，或缓存不可用：换方案只能完整重搜。
  if (!target) return
  void startSearch(target, displayQuery.value, {
    profileId: id,
    keepFilters: true,
    keepSort: true,
  })
}

function pickDownloader(id: number): void {
  menu.value = null
  selectedDownloaderId.value = id
}

function openProfileMenuForEmpty(): void {
  menu.value = 'prof'
}

watch(
  filters,
  () => {
    if (status.value === 'done') {
      scheduleRecompute(180)
    } else if (status.value === 'searching' || status.value === 'error') {
      applyLocalView()
    }
  },
  { deep: true },
)

watch([sortKey, sortAsc], () => {
  if (status.value === 'done') {
    scheduleRecompute(0)
  } else if (status.value === 'searching' || status.value === 'error') {
    applyLocalView()
  }
})

/* ---------- 推送 ---------- */

function singleEpisode(item: SearchContext): number | null {
  const meta = item.meta_info
  if (!meta) return null
  if (meta.episode_list.length === 1) return meta.episode_list[0] ?? null
  if (meta.begin_episode !== null && meta.begin_episode === meta.end_episode) return meta.begin_episode
  return null
}

function isPushed(row: SearchRow): boolean {
  if (localPushed.value.has(row.key)) return true
  const title = row.title.trim()
  return downloads.value.some(
    (task) =>
      task.status !== 'deleted' &&
      task.title.trim() === title &&
      (row.siteId === null || task.site_id === null || task.site_id === row.siteId),
  )
}

async function pushRow(row: SearchRow): Promise<void> {
  if (isPushed(row) || pushStates[row.key]?.phase === 'loading') return
  const torrent = row.item.torrent_info
  if (!torrent || !torrent.enclosure?.trim()) {
    pushStates[row.key] = { phase: 'error', error: '这个片源没有下载地址' }
    return
  }
  const downloader = activeDownloader.value
  if (!downloader) {
    pushStates[row.key] = { phase: 'error', error: '还没有启用的下载器' }
    return
  }
  const target = activeTarget.value
  // 按名称搜到的可能是音乐或有声书，不把站点标题里猜出来的影片信息带给下载记录。
  const info = byName.value ? null : row.item.media_info
  const meta = byName.value ? null : row.item.meta_info
  const mediaType: MediaType =
    target?.mediaType === 'tv' || target?.mediaType === 'movie'
      ? target.mediaType
      : info?.type === 'tv' || info?.type === 'movie'
        ? info.type
        : meta?.type === 'tv' || meta?.type === 'movie'
          ? meta.type
          : 'unknown'
  const mediaSource =
    target?.mediaSource ??
    info?.source ??
    (meta?.media_source === 'tmdb' || meta?.media_source === 'douban' ? meta.media_source : null) ??
    torrent.media_source ??
    null
  const mediaId =
    target?.mediaId ??
    (info
      ? info.source === 'tmdb'
        ? info.tmdb_id !== null
          ? String(info.tmdb_id)
          : null
        : info.douban_id
      : null) ??
    (meta?.media_source === 'tmdb' || meta?.media_source === 'douban' ? meta.media_id : null) ??
    torrent.media_id ??
    null
  const isTv = mediaType === 'tv'
  const episode = target?.episode ?? (isTv ? singleEpisode(row.item) : null)
  const season = target?.season ?? meta?.begin_season ?? 1
  const payload = buildDownloadRequest(row.item, {
    mediaType,
    mediaSource,
    mediaId,
    season: isTv ? season : null,
    episode: isTv ? episode : null,
    downloaderId: downloader.id,
    savePath: null,
  })
  if (!payload) {
    pushStates[row.key] = { phase: 'error', error: '这个片源没有下载地址' }
    return
  }
  pushStates[row.key] = { phase: 'loading', error: '' }
  try {
    const submission = await downloadsApi.create(payload)
    localPushed.value = new Set([...localPushed.value, row.key])
    if (submission.duplicate) {
      // 下载器已有同一任务：保持禁用态并显示「已在下载」。
      pushStates[row.key] = { phase: 'duplicate', error: '' }
    } else {
      delete pushStates[row.key]
    }
    // 让下载胶囊立即出现。
    void refreshDownloads()
  } catch (error) {
    pushStates[row.key] = {
      phase: 'error',
      error: isUnauthorized(error) ? '登录已过期，请重新登录' : errorMessage(error, '推送失败'),
    }
  }
}

function toggleRow(key: string): void {
  expandedKey.value = expandedKey.value === key ? null : key
}

/* ---------- 等待片源海报墙 ---------- */

/* ---------- 影片大图与海报 ---------- */

const FAN_SIZE = 7

const mediaInfos = reactive(new Map<string, MediaInfo | null>())

function mediaInfoOf(source: string, type: MediaType, id: string): MediaInfo | null {
  return mediaInfos.get(`${source}:${type}:${id}`) ?? peekMediaInfo(source, type, id)
}

async function loadMediaInfo(source: string, type: MediaType, id: string): Promise<void> {
  const key = `${source}:${type}:${id}`
  if (mediaInfos.has(key)) return
  mediaInfos.set(key, null)
  mediaInfos.set(key, await getMediaInfo(source, type, id))
}

/** 用户自己的影片：等片源的电影在前，正在追更的剧在后。 */
const fanTargets = computed(() => {
  const list: Array<FanPoster & { target: SearchTarget }> = []
  const add = (target: SearchTarget, caption: string, poster: string | null): void => {
    const key = `${target.mediaSource}:${target.mediaId}`
    if (!poster || list.length >= FAN_SIZE || list.some((item) => item.key === key)) return
    list.push({ key, title: target.title, caption, poster, target })
  }
  const base = { mode: 'media' as const, episode: null }
  for (const movie of waitingMovies.value) {
    add(
      { ...base, keyword: movie.title, title: movie.title, mediaType: 'movie', mediaSource: movie.source, mediaId: movie.mediaId, season: null, year: movie.year },
      '等待片源',
      movie.poster,
    )
  }
  for (const show of subscriptions.value) {
    if (show.media_type !== 'tv' || list.length >= FAN_SIZE) continue
    add(
      { ...base, keyword: show.title, title: show.title, mediaType: 'tv', mediaSource: show.media_source, mediaId: show.media_id, season: show.season, year: show.year ? String(show.year) : null },
      show.season ? `正在追更第 ${show.season} 季` : '正在追更',
      posterUrl(mediaInfoOf(show.media_source, 'tv', show.media_id)?.poster_path),
    )
  }
  return list
})

function pickFan(key: string): void {
  const target = fanTargets.value.find((item) => item.key === key)?.target
  if (!target) return
  inputValue.value = target.title
  pinnedTarget.value = target
  pinnedTitle.value = target.title
  void startSearch(target, target.title)
}

/** 搜索前跟着输入框认出的影片走，继续打字时保留上一部直到认出新的；开始搜索后固定为正在搜的那一部。 */
const film = computed<MediaInfo | null>(() => {
  const target = activeTarget.value
  if (status.value === 'idle' || !target) {
    const info = recognition.value?.data.media_info ?? null
    const ref = info && mediaRef(info)
    return ref ? (mediaInfoOf(ref.source, info.type, ref.id) ?? info) : info
  }
  if (!target.mediaSource || !target.mediaId) return null
  const type = target.mediaType ?? 'unknown'
  return (
    mediaInfoOf(target.mediaSource, type, target.mediaId) ??
    sameFilms.value.find((info) => mediaRef(info)?.key === `${target.mediaSource}:${type}:${target.mediaId}`) ??
    null
  )
})
const filmKey = computed(() => (film.value ? (mediaRef(film.value)?.key ?? '') : ''))

/* 同名影片：片名认对了，但可能不是用户想要的那一部。 */

const SAME_LIMIT = 8
const sameFilms = shallowRef<MediaInfo[]>([])

function plainTitle(title: string | null | undefined): string {
  return (title ?? '').toLowerCase().replace(/[^\p{L}\p{N}]+/gu, '')
}

watch(filmKey, async (key) => {
  const info = film.value
  if (sameFilms.value.some((item) => mediaRef(item)?.key === key)) return
  sameFilms.value = []
  if (!info || !key) return
  const page = await mediaApi.search({ title: info.title, page_size: 20 }).catch(() => null)
  if (!page || filmKey.value !== key) return
  const names = [info.title, info.original_title].map(plainTitle).filter(Boolean)
  const others = page.items.filter(
    (item) =>
      mediaRef(item) !== null &&
      mediaRef(item)?.key !== key &&
      [item.title, item.original_title].some((title) => names.includes(plainTitle(title))),
  )
  if (others.length > 0) sameFilms.value = [info, ...others].slice(0, SAME_LIMIT)
})

/** 换成另一部同名影片：没搜过只换画面，搜过就重新找它的片源。 */
function pickFilm(info: MediaInfo): void {
  const ref = mediaRef(info)
  if (!ref || ref.key === filmKey.value) return
  void loadMediaInfo(ref.source, info.type, ref.id)
  const target = activeTarget.value
  if (status.value === 'idle' || !target) {
    if (recognition.value) {
      recognition.value = {
        ...recognition.value,
        data: { ...recognition.value.data, media_info: info },
      }
    }
    return
  }
  const tv = info.type === 'tv'
  searchPinned({
    ...target,
    title: info.title,
    mediaType: info.type,
    mediaSource: ref.source,
    mediaId: ref.id,
    season: tv ? target.season : null,
    episode: tv ? target.episode : null,
    year: info.year,
  })
}

function searchPinned(target: SearchTarget): void {
  const text = status.value === 'idle' ? trimmedInput.value : displayQuery.value
  pinnedTarget.value = target
  pinnedTitle.value = text
  void startSearch(target, text)
}

const byName = computed(() => status.value !== 'idle' && activeTarget.value?.byName === true)

function searchByName(): void {
  const text = status.value === 'idle' ? trimmedInput.value : displayQuery.value
  if (utf8Bytes(text) > 512) {
    inputError.value = '关键词太长了，最多 512 字节'
    return
  }
  searchPinned(titleTarget(text, { byName: true }))
}

function searchAsFilm(): void {
  pinnedTarget.value = null
  pinnedTitle.value = ''
  void runSearchFromInput(displayQuery.value)
}

watch(
  activeTarget,
  (target) => {
    if (target?.mediaSource && target.mediaId) {
      void loadMediaInfo(target.mediaSource, target.mediaType ?? 'unknown', target.mediaId)
    }
  },
  { immediate: true },
)

watch(
  () => subscriptions.value.filter((show) => show.media_type === 'tv').slice(0, FAN_SIZE),
  (shows) => shows.forEach((show) => void loadMediaInfo(show.media_source, 'tv', show.media_id)),
  { immediate: true },
)

/** 大图或标题上正在显示的片名；输入框认出别的影片时才另外提示。 */
const stageTitle = computed(
  () => film.value?.title ?? (status.value === 'idle' ? '' : activeTarget.value?.title || displayQuery.value),
)

const bestRow = computed(() => rows.value.find((row) => row.best) ?? null)

const bestNote = computed(() => {
  const row = bestRow.value
  if (!row) return ''
  const parts = [row.siteName, row.sizeText, `${row.seeders} 做种`, row.promoLabel].filter(Boolean)
  return `${status.value === 'searching' ? '目前最佳' : '最佳片源'}：${parts.join(' · ')}`
})

const filmSlides = computed<HeroSlide[]>(() => {
  const info = film.value
  if (!info || (!info.backdrop_path && !info.poster_path)) return []
  const idle = status.value === 'idle'
  const row = bestRow.value
  const push = row ? pushStates[row.key] : undefined
  const pushed = row !== null && isPushed(row)
  const season = idle ? recognition.value?.data.meta_info.begin_season : activeTarget.value?.season
  const slide: HeroSlide = {
    key: `${info.source}:${info.tmdb_id ?? info.douban_id}`,
    title: info.title,
    poster: imageUrl(info.poster_path, 'w780'),
    backdrop: heroImageUrl(info.backdrop_path),
    meta: [
      [info.type === 'tv' ? '剧集' : '电影', season ? `第 ${season} 季` : ''].filter(Boolean).join(' · '),
      info.genres.slice(0, 2).join(' · '),
      info.year ?? '',
      info.runtime ? `${info.runtime} 分钟` : '',
      info.vote_average ? `${info.source === 'douban' ? '豆瓣' : 'TMDB'} ${info.vote_average.toFixed(1)}` : '',
    ].filter(Boolean),
    badges: row?.badges ?? [],
    line: info.tagline || info.overview || '',
    primaryLabel: pushed ? '已推送' : row ? '推送最佳片源' : idle ? '搜索片源' : '没有片源',
    primaryIcon: pushed ? 'check' : row ? 'get' : idle ? 'search' : undefined,
    primaryLoadingText: row ? '推送中' : '正在找片源',
    primaryState: row
      ? push?.phase === 'loading' ? 'loading' : 'idle'
      : preparing.value || status.value === 'searching' ? 'loading' : 'idle',
    primaryDisabled: pushed || (!row && !idle),
    secondaryLabel: '详情',
    note: idle ? `${enabledSites.value.length} 个站点同时搜索` : bestNote.value,
    errorText: push?.phase === 'error' ? push.error || '推送失败' : undefined,
  }
  return [slide]
})

function onFilmPrimary(): void {
  if (bestRow.value) void pushRow(bestRow.value)
  else void onSubmit()
}

function onFilmDetail(): void {
  if (!film.value) return
  const target = detailTargetFromMedia(film.value, { season: activeTarget.value?.season })
  if (target) openDetail(target)
}

const lanesOpen = ref(false)
const failedLanes = computed(() => lanes.value.filter((lane) => lane.status === 'failed'))
const laneSummary = computed(() => {
  if (sitesReturned.value < totalSiteCount.value) {
    return `已返回 ${sitesReturned.value} / ${totalSiteCount.value} 个站点`
  }
  const failed = failedLanes.value
  if (failed.length === 0) return `${totalSiteCount.value} 个站点全部返回`
  const names = failed.slice(0, 2).map((lane) => lane.name || '站点').join('、')
  return `${names}${failed.length > 2 ? ` 等 ${failed.length} 个站点` : ''}没有返回`
})

/* ---------- 路由查询参数联动 ---------- */

function handleRouteRequest(request: RouteSearchRequest): void {
  const query = request.q
  inputValue.value = query
  recognition.value = null
  inputError.value = ''
  if (request.target) {
    const target = request.target
    pinnedTarget.value = target
    pinnedTitle.value = query
    void startSearch(target, query || target.title)
    if (!query && target.mediaSource && target.mediaId) {
      const mediaType: MediaType =
        target.mediaType === 'tv' ? 'tv' : target.mediaType === 'movie' ? 'movie' : 'unknown'
      void getMediaInfo(target.mediaSource, mediaType, target.mediaId).then((info) => {
        if (!info) return
        if (pinnedTarget.value !== target) return
        if (inputValue.value.trim() !== '') return
        inputValue.value = info.title
        pinnedTitle.value = info.title
        displayQuery.value = info.title
      })
    }
  } else if (query) {
    pinnedTarget.value = null
    pinnedTitle.value = ''
    void runSearchFromInput(query)
  }
}

watch(
  () => route.query,
  (query) => {
    const request = parseRouteSearch(query)
    if (!request) return
    handleRouteRequest(request)
  },
  { immediate: true },
)

/* ---------- 生命周期 ---------- */

let phoneQuery: MediaQueryList | null = null

function onPhoneChange(event: MediaQueryListEvent): void {
  phone.value = event.matches
}

watch(phone, (value) => {
  if (!value) sheetOpen.value = false
})

watch(
  () => ambientImageUrl(film.value?.poster_path) ?? fanTargets.value[0]?.poster,
  (image) => setPageAmbient('search', image),
  { immediate: true },
)

onMounted(() => {
  phoneQuery = window.matchMedia('(max-width: 700px)')
  phone.value = phoneQuery.matches
  phoneQuery.addEventListener('change', onPhoneChange)
})

onBeforeUnmount(() => {
  prepareSeq += 1
  runSeq += 1
  recomputeSeq += 1
  recognitionSeq += 1
  closeStream()
  closeRetries()
  stopTick()
  clearRecomputeTimer()
  if (recognitionTimer !== undefined) {
    window.clearTimeout(recognitionTimer)
    recognitionTimer = undefined
  }
  phoneQuery?.removeEventListener('change', onPhoneChange)
})
</script>

<template>
  <div class="search-page" :class="{ film: filmSlides.length > 0, run: status !== 'idle' }">
    <Transition name="film">
      <HeroStage
        v-if="filmSlides.length > 0"
        :slides="filmSlides"
        :active-index="0"
        @primary="onFilmPrimary"
        @secondary="onFilmDetail"
      >
        <template v-if="phone && sameFilms.length > 0" #line>
          <SameTitlePicker :films="sameFilms" :active="filmKey" @pick="pickFilm" />
        </template>
        <SameTitlePicker v-if="!phone && sameFilms.length > 0" :films="sameFilms" :active="filmKey" @pick="pickFilm" />
      </HeroStage>
    </Transition>

    <div class="wrap">
      <header class="sfh" :class="{ dk: filmSlides.length > 0 }">
        <h1>搜源</h1>
      <form class="sf glass" role="search" @submit.prevent="onSubmit">
        <Icon name="search" />
        <input
          v-model="inputValue"
          type="text"
          name="q"
          placeholder="片名，或直接粘贴种子名"
          autocomplete="off"
          spellcheck="false"
          enterkeyhint="search"
          aria-label="搜索"
        />
        <AppButton
          label="搜索"
          variant="pri"
          type="submit"
          :state="preparing ? 'loading' : 'idle'"
          loading-text="识别中"
        />
      </form>

      <div class="rec" aria-live="polite">
        <template v-if="trimmedInput === ''">
          <template v-if="!referenceLoaded">
            <span class="t3">正在读取站点…</span>
          </template>
          <template v-else-if="enabledSites.length === 0">
            <span>还没有启用的站点，请管理员先到控制中心添加站点。</span>
            <RouterLink v-if="isSuperuser" class="rec-link" :to="{ name: 'control' }">
              去添加站点
            </RouterLink>
          </template>
          <template v-else>
            <span>{{ enabledSites.length }} 个站点同时搜索，先到的结果先显示</span>
          </template>
        </template>
        <template v-else-if="recognitionLoading">
          <span class="t3">正在识别…</span>
        </template>
        <template v-else-if="byName">
          <template v-if="recognition?.data.media_info">
            <span>要找影片《{{ recognition.data.media_info.title }}》？</span>
            <button type="button" class="rec-link" @click="searchAsFilm">按影片搜</button>
          </template>
        </template>
        <button v-else-if="recLine?.title === stageTitle && film" type="button" class="rec-link" @click="searchByName">
          不是影片，按名称搜
        </button>
        <template v-else-if="recLine && recLine.title !== stageTitle">
          <span>识别为</span>
          <b>{{ recLine.title }}</b>
          <span v-for="(token, index) in recLine.tokens" :key="`${token}-${index}`" class="rec-token">
            {{ token }}
          </span>
        </template>
      </div>

      <p v-if="inputError" class="search-input-error bad" role="alert">{{ inputError }}</p>
      </header>

      <div v-if="status !== 'idle'" class="search-run">
        <div v-if="runError" class="search-error" role="alert">
          <span>{{ runError }}</span>
          <AppButton
            v-if="activeTarget"
            label="重试"
            variant="sec"
            size="xs"
            @click="retryCurrentSearch"
          />
        </div>
        <div v-if="expired" class="search-error" role="alert">
          <span>结果已过期，筛选和排序可能不再准确。</span>
          <AppButton
            v-if="activeTarget"
            label="重新搜索"
            variant="sec"
            size="xs"
            @click="retryCurrentSearch"
          />
        </div>
        <div v-if="recomputeError" class="search-error" role="alert">
          <span>{{ recomputeError }}</span>
          <AppButton
            v-if="activeTarget"
            label="重新搜索"
            variant="sec"
            size="xs"
            @click="retryCurrentSearch"
          />
        </div>

        <template v-if="filmSlides.length === 0">
          <h2 class="run-title">{{ stageTitle }}</h2>
          <p class="run-sub">
            {{ byName ? '按名称搜索。音乐和有声书下载后，需要自己放进对应的库' : '没有匹配到影片资料，按片名搜索' }}
          </p>
        </template>

        <template v-if="lanes.length > 0">
          <button type="button" class="sp" :aria-expanded="lanesOpen" @click="lanesOpen = !lanesOpen">
            <span class="sp-bar" aria-hidden="true">
              <i
                v-for="lane in lanes"
                :key="lane.key"
                :class="{ er: lane.status === 'failed' }"
                :style="{ '--p': laneProgress(lane) }"
              ></i>
            </span>
            <span class="sp-text num" :class="{ er: failedLanes.length > 0 && sitesReturned === totalSiteCount }">{{ laneSummary }}</span>
            <Icon name="down" />
          </button>
          <Fold :open="lanesOpen">
            <div class="ln" aria-label="站点搜索进度">
              <div
                v-for="lane in lanes"
                :key="lane.key"
                :class="{ ok: lane.status === 'done', er: lane.status === 'failed' }"
              >
                <b>{{ lane.name || '站点' }}</b>
                <div class="tk" aria-hidden="true">
                  <i :style="{ '--p': laneProgress(lane) }"></i>
                </div>
                <span class="ln-st">
                  {{ laneStatusText(lane) }}
                  <button
                    v-if="canRetryLane(lane)"
                    type="button"
                    class="ln-retry"
                    :disabled="lane.retrying"
                    @click="retryLane(lane)"
                  >
                    重试
                  </button>
                </span>
              </div>
            </div>
          </Fold>
        </template>

        <div class="tb">
          <div class="chs tb-quick">
            <button
              type="button"
              class="chip fl"
              :class="{ on: filterCount > 0 }"
              :aria-expanded="phone ? sheetOpen : foldOpen"
              @click="onFilterButton"
            >
              <Icon name="filter" />
              <span>筛选</span>
              <span v-if="filterCount > 0" class="chip-n">{{ filterCount }}</span>
            </button>
            <button
              v-if="!byName"
              type="button"
              class="chip"
              :class="{ on: quickActive('4k') }"
              :aria-pressed="quickActive('4k')"
              @click="toggleQuick('4k')"
            >
              <Icon v-if="quickActive('4k')" name="check" />4K
            </button>
            <button
              v-if="!byName"
              type="button"
              class="chip"
              :class="{ on: quickActive('remux') }"
              :aria-pressed="quickActive('remux')"
              @click="toggleQuick('remux')"
            >
              <Icon v-if="quickActive('remux')" name="check" />REMUX
            </button>
            <button
              v-if="!byName"
              type="button"
              class="chip"
              :class="{ on: quickActive('dv') }"
              :aria-pressed="quickActive('dv')"
              @click="toggleQuick('dv')"
            >
              <Icon v-if="quickActive('dv')" name="check" />杜比视界
            </button>
            <button
              type="button"
              class="chip"
              :class="{ on: quickActive('free') }"
              :aria-pressed="quickActive('free')"
              @click="toggleQuick('free')"
            >
              <Icon v-if="quickActive('free')" name="check" />免费
            </button>
            <button
              type="button"
              class="chip tb-hr"
              data-grp="hr"
              :class="{ on: quickActive('hr') }"
              :aria-pressed="quickActive('hr')"
              @click="toggleQuick('hr')"
            >
              <Icon v-if="quickActive('hr')" name="check" />排除 H&amp;R
            </button>
          </div>

          <div class="chs tb-menu">
            <button
              ref="profBtn"
              type="button"
              class="btn sm sec"
              data-m="prof"
              aria-label="优先级方案"
              :aria-expanded="menu === 'prof'"
              @click="toggleMenu('prof')"
            >
              <span class="sw">
                <span class="swap-inner"><span class="btn-label">{{ activeProfileName }}</span></span>
              </span>
              <Icon name="down" />
            </button>
            <button
              ref="sortBtn"
              type="button"
              class="btn sm sec"
              data-m="sort"
              aria-label="排序"
              :aria-expanded="menu === 'sort'"
              @click="toggleMenu('sort')"
            >
              <span class="sw">
                <span class="swap-inner">
                  <span class="bl">按 {{ sortLabel(sortKey, sortAsc) }}</span>
                  <span class="bs">{{ sortLabel(sortKey, sortAsc, true) }}</span>
                </span>
              </span>
              <Icon name="down" />
            </button>
            <button
              ref="dlBtn"
              type="button"
              class="btn sm sec"
              data-m="to"
              aria-label="推送到下载器"
              :aria-expanded="menu === 'dl'"
              @click="toggleMenu('dl')"
            >
              <span class="sw">
                <span class="swap-inner">
                  <span class="bl">推送到 {{ downloaderName }}</span>
                  <span class="bs">
                    <Icon name="get" />
                    <span class="btn-label">{{ downloaderName }}</span>
                  </span>
                </span>
              </span>
              <Icon name="down" />
            </button>
          </div>
        </div>

        <div class="cnl num">
          <b v-if="rows.length > 0 || status !== 'searching'">{{ rows.length }} 条</b>
          <span v-else>等第一个站点返回</span>
          <template v-if="schemeExcluded > 0">
            <span class="sep" aria-hidden="true">·</span>
            <span>方案排除 {{ schemeExcluded }} 条</span>
          </template>
          <template v-if="filterExcluded > 0">
            <span class="sep" aria-hidden="true">·</span>
            <span>筛选排除 {{ filterExcluded }} 条</span>
          </template>
          <button v-if="filterCount > 0" type="button" class="cnl-clear" @click="clearFilters">
            清除筛选
          </button>
        </div>

        <Fold :open="foldOpen" class="filter-fold">
          <SearchFilterPanel v-model="filters" :sites="enabledSites" />
        </Fold>

        <div class="rh" :class="{ plain: byName }" aria-hidden="true">
          <span v-if="!byName">评分</span>
          <span>{{ byName ? '名称' : '片源' }}</span>
          <span>站点</span>
          <span class="e">体积</span>
          <span class="e">做种</span>
          <span>促销</span>
          <span></span>
        </div>

        <div class="rl">
          <SearchResultRow
            v-for="row in rows"
            :key="row.key"
            :row="row"
            :expanded="expandedKey === row.key"
            :pushed="isPushed(row)"
            :push-state="pushStates[row.key]"
            :plain="byName"
            @toggle="toggleRow(row.key)"
            @push="pushRow(row)"
          />

          <div v-if="showEmptyState" class="empty">
            <template v-if="emptyStateKind === 'sites'">
              <p>还没有启用的站点。</p>
              <p class="t3">请管理员先到控制中心添加站点，再回来搜索。</p>
              <RouterLink v-if="isSuperuser" class="btn sec sm" :to="{ name: 'control' }">
                去添加站点
              </RouterLink>
            </template>
            <template v-else-if="emptyStateKind === 'scheme'">
              <p>找到 {{ fullTotal }} 条片源，都不符合方案「{{ activeProfileName }}」。</p>
              <AppButton label="换个方案" variant="sec" size="sm" @click="openProfileMenuForEmpty" />
            </template>
            <template v-else-if="emptyStateKind === 'filter'">
              <p>{{ profileTotal }} 条片源都被筛选排除了。</p>
              <AppButton label="清除筛选" variant="sec" size="sm" @click="clearFilters" />
            </template>
            <template v-else>
              <p>没有找到片源。</p>
              <p class="t3">换一个{{ byName ? '名称' : '片名' }}，或者直接粘贴完整的种子名试试。</p>
              <AppButton v-if="film" label="不是影片，按名称搜" variant="sec" size="sm" @click="searchByName" />
            </template>
          </div>
        </div>
      </div>

      <Transition name="film">
        <PosterFan
          v-if="status === 'idle' && filmSlides.length === 0 && fanTargets.length > 2"
          :items="fanTargets"
          @pick="pickFan"
        />
      </Transition>
    </div>

    <Sheet :open="sheetOpen" ariaLabel="筛选" @update:open="sheetOpen = $event">
      <h3>筛选</h3>
      <SearchFilterPanel v-model="filters" :sites="enabledSites" />
      <template #footer>
        <div class="flt-foot">
          <AppButton label="清除" variant="sec" @click="clearFilters" />
          <AppButton :label="`查看 ${rows.length} 条片源`" variant="pri" @click="sheetOpen = false" />
        </div>
      </template>
    </Sheet>

    <Popover
      :open="menu === 'prof'"
      :anchor="profBtn"
      ariaLabel="优先级方案"
      :width="320"
      @update:open="(open: boolean) => setMenuOpen('prof', open)"
    >
      <template v-if="profiles.length > 0">
        <button
          v-for="profile in profiles"
          :key="profile.id"
          type="button"
          class="pop-item two-line"
          :disabled="status === 'searching' || status === 'preparing'"
          @click="pickProfile(profile.id)"
        >
          <span>
            <span class="pop-title">
              {{ profile.name }}
              <span v-if="profile.is_default" class="bd">默认</span>
            </span>
            <small>{{ profile.description || '没有说明' }}</small>
          </span>
          <Icon v-if="activeProfileId === profile.id" name="check" />
        </button>
        <p v-if="status === 'searching' || status === 'preparing'" class="t3">
          等所有站点返回后就能换方案
        </p>
        <hr />
        <RouterLink class="pop-item" :to="{ name: 'control' }" @click="menu = null">
          <span>管理方案</span>
          <Icon name="right" />
        </RouterLink>
      </template>
      <template v-else>
        <p class="t3">还没有优先级方案，现在用的是内置评分。</p>
        <RouterLink class="pop-item" :to="{ name: 'control' }" @click="menu = null">
          <span>去控制中心管理方案</span>
          <Icon name="right" />
        </RouterLink>
      </template>
    </Popover>

    <Popover
      :open="menu === 'sort'"
      :anchor="sortBtn"
      ariaLabel="排序"
      :width="230"
      @update:open="(open: boolean) => setMenuOpen('sort', open)"
    >
      <button
        v-for="option in SORT_OPTIONS.filter((entry) => !byName || entry.key !== 'score')"
        :key="option.key"
        type="button"
        class="pop-item"
        @click="pickSort(option.key)"
      >
        <span>{{ option.label }}</span>
        <Icon v-if="sortKey === option.key" name="check" />
      </button>
      <hr />
      <button type="button" class="pop-item" @click="setOrder(false)">
        <span>{{ sortKey === 'pubdate' ? '从新到旧' : '从高到低' }}</span>
        <Icon v-if="!sortAsc" name="check" />
      </button>
      <button type="button" class="pop-item" @click="setOrder(true)">
        <span>{{ sortKey === 'pubdate' ? '从旧到新' : '从低到高' }}</span>
        <Icon v-if="sortAsc" name="check" />
      </button>
    </Popover>

    <Popover
      :open="menu === 'dl'"
      :anchor="dlBtn"
      ariaLabel="推送到下载器"
      :width="260"
      @update:open="(open: boolean) => setMenuOpen('dl', open)"
    >
      <template v-if="enabledDownloaders.length > 0">
        <button
          v-for="downloader in enabledDownloaders"
          :key="downloader.id"
          type="button"
          class="pop-item two-line"
          @click="pickDownloader(downloader.id)"
        >
          <span>
            <span class="pop-title">
              {{ downloader.name }}
              <span v-if="downloader.is_default" class="bd">默认</span>
            </span>
            <small>{{ downloader.kind === 'qbittorrent' ? 'qBittorrent' : 'Transmission' }}</small>
          </span>
          <Icon v-if="activeDownloader?.id === downloader.id" name="check" />
        </button>
      </template>
      <template v-else>
        <p class="t3">还没有可用的下载器，请管理员先到控制中心添加。</p>
        <RouterLink class="pop-item" :to="{ name: 'control' }" @click="menu = null">
          <span>去控制中心</span>
          <Icon name="right" />
        </RouterLink>
      </template>
    </Popover>
  </div>
</template>
