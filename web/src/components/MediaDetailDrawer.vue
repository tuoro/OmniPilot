<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import { downloadsApi, errorMessage, subscriptionsApi } from '../api/client'
import type {
  LiveDownload,
  MediaInfo,
  SeasonInfo,
  SubscriptionRecord,
  TransferRecord,
} from '../api/types'
import AppButton from './AppButton.vue'
import AsyncState from './AsyncState.vue'
import BadgeList from './BadgeList.vue'
import Drawer from './Drawer.vue'
import EpisodeGrid from './EpisodeGrid.vue'
import Icon from './Icon.vue'
import ProgressBar from './ProgressBar.vue'
import PromoTag from './PromoTag.vue'
import ScoreBreakdown from './ScoreBreakdown.vue'
import type { HeroButtonState } from './home/types'
import {
  buildDoubanEpisodeViews,
  buildEpisodeViews,
  getSeasonDetail,
  nextPendingEpisode,
  parseEpisodeList,
  type EpisodeView,
} from '../lib/episodes'
import {
  formatBytes,
  formatDate,
  formatDateTimeSeconds,
  formatEta,
  formatPercent,
  formatRuntime,
  formatScore,
} from '../lib/format'
import { Glass } from '../lib/glass'
import { ambientImageUrl, backdropUrl, posterUrl } from '../lib/images'
import { getMediaInfo } from '../lib/mediaCache'
import { BUILTIN_PROFILE_NAME, parseScoreBreakdown } from '../lib/scoring'
import {
  formatRequirement,
  lastErrorText,
  resolutionConflict,
  resolutionTokenLabel,
  subscriptionCheckMessage,
  transferModeLabel,
} from '../lib/status'
import {
  releaseBadges,
  bestSource,
  buildDownloadRequest,
  downloaderLabel,
  peekSourceSearch,
  searchMediaSources,
  torrentBadges,
  type SourceSearchResult,
} from '../lib/sources'
import { applyDetailAmbient } from '../stores/ambient'
import { closeDetail, detailOpen, detailRevision, detailTarget, type DetailTarget } from '../stores/detail'
import {
  releaseNameOf,
  downloads,
  downloaders,
  profiles,
  refreshDownloads,
  refreshSubscriptions,
  refreshTransfers,
  subscriptions,
  transfers,
} from '../stores/live'

const router = useRouter()

const loading = ref(false)
const loadError = ref<string | null>(null)
const info = ref<MediaInfo | null>(null)
const seasonInfo = ref<SeasonInfo | null>(null)
const seasonLoading = ref(false)
const seasonError = ref<string | null>(null)
const selectedSeason = ref(1)

const searchState = ref<'idle' | 'loading' | 'ready' | 'error'>('idle')
const searchResult = ref<SourceSearchResult | null>(null)
const searchError = ref<string | null>(null)
const showWhy = ref(false)
const pushState = ref<HeroButtonState>('idle')
const pushError = ref<string | null>(null)

const joinState = ref<HeroButtonState>('idle')
const holdState = ref<HeroButtonState>('idle')
const checkState = ref<HeroButtonState>('idle')
const deleteState = ref<HeroButtonState>('idle')
const profileState = ref<HeroButtonState>('idle')
const confirmDelete = ref(false)
const actionError = ref<string | null>(null)
const actionMessage = ref<string | null>(null)

const timers = new Set<number>()
let loadToken = 0
let unmounted = false
let loadController: AbortController | null = null
let seasonController: AbortController | null = null
let searchController: AbortController | null = null

function later(callback: () => void, delay: number): void {
  const id = window.setTimeout(() => {
    timers.delete(id)
    callback()
  }, delay)
  timers.add(id)
}

const target = computed(() => detailTarget.value)
const ariaLabel = computed(() => info.value?.title || target.value?.title || '影片详情')

const detailState = computed<'loading' | 'error' | 'empty' | 'ready'>(() => {
  if (loading.value) return 'loading'
  if (loadError.value) return 'error'
  if (!info.value) return 'empty'
  return 'ready'
})

const poster = computed(() => posterUrl(info.value?.poster_path))
const backdrop = computed(
  () => backdropUrl(info.value?.backdrop_path) ?? posterUrl(info.value?.poster_path),
)

const badges = computed(() => {
  const current = target.value
  return current ? releaseBadges(releaseNameOf(current.source, current.mediaType, current.id)) : []
})

const metaLine = computed(() => {
  const media = info.value
  if (!media) return ''
  const parts: string[] = []
  if (target.value?.mediaType === 'tv') parts.push(`剧集 · 第 ${selectedSeason.value} 季`)
  else parts.push('电影')
  if (media.genres.length > 0) parts.push(media.genres.slice(0, 2).join(' / '))
  if (media.year) parts.push(media.year)
  const runtime = formatRuntime(media.runtime)
  if (runtime) parts.push(runtime)
  return parts.join(' · ')
})

const sourceLabel = computed(() => {
  const source = info.value?.source ?? target.value?.source ?? ''
  if (source === 'tmdb') return 'TMDB'
  if (source === 'douban') return '豆瓣'
  return source || '—'
})

// ---- 订阅 / 下载 / 入库 ----------------------------------------------------

const subscription = computed<SubscriptionRecord | null>(() => {
  const current = target.value
  if (!current) return null
  return (
    subscriptions.value.find((entry) => {
      if (entry.media_source !== current.source || entry.media_id !== current.id) return false
      if (entry.media_type !== current.mediaType) return false
      if (current.mediaType !== 'tv') return true
      return (entry.season ?? 1) === selectedSeason.value
    }) ?? null
  )
})

const activeDownload = computed<LiveDownload | null>(() => {
  const current = target.value
  if (!current) return null
  return (
    downloads.value.find((download) => {
      if (download.media_source !== current.source || download.media_id !== current.id) return false
      if (download.status === 'completed' || download.status === 'failed' || download.status === 'deleted') {
        return false
      }
      if (current.mediaType !== 'tv') return true
      return download.season === null || download.season === selectedSeason.value
    }) ?? null
  )
})

const targetTransfers = computed<TransferRecord[]>(() => {
  const current = target.value
  if (!current) return []
  return transfers.value
    .filter((transfer) => {
      if (transfer.status !== 'completed') return false
      if (transfer.media_source !== current.source || transfer.media_id !== current.id) return false
      if (current.mediaType !== 'tv') return true
      return transfer.season === null || transfer.season === selectedSeason.value
    })
    .sort((a, b) => b.updated_at - a.updated_at)
})

const latestTransfer = computed<TransferRecord | null>(() => targetTransfers.value[0] ?? null)

const episodeViews = computed<EpisodeView[]>(() => {
  const current = target.value
  const media = info.value
  if (!current || !media || current.mediaType !== 'tv') return []
  const context = {
    mediaSource: current.source,
    mediaId: current.id,
    season: selectedSeason.value,
    transfers: transfers.value,
    downloads: downloads.value,
    subscription: subscription.value,
  }
  if (current.source === 'douban') {
    return buildDoubanEpisodeViews(context, subscription.value)
  }
  const season = seasonInfo.value
  if (!season || season.episodes.length === 0) return []
  return buildEpisodeViews(season.episodes, context)
})

const nextEpisode = computed<EpisodeView | null>(() => nextPendingEpisode(episodeViews.value))

const gridItems = computed(() =>
  episodeViews.value.map((view) => ({
    number: view.number,
    title: view.title,
    airDate: view.airDate,
    state: view.status,
    progress: view.progress,
    label: view.label,
  })),
)

const libraryComplete = computed(() => {
  const current = target.value
  if (!current) return false
  if (current.mediaType !== 'tv') return latestTransfer.value !== null
  if (episodeViews.value.length === 0) return subscription.value?.status === 'completed'
  return episodeViews.value.every((view) => view.status === 'library')
})

type StatusMode = 'downloading' | 'waiting' | 'library' | 'search'

const statusMode = computed<StatusMode>(() => {
  if (activeDownload.value) return 'downloading'
  if (libraryComplete.value) return 'library'
  if (nextEpisode.value?.status === 'waiting') return 'waiting'
  return 'search'
})

const downloadEpisode = computed(() => {
  const download = activeDownload.value
  if (!download) return null
  const list = parseEpisodeList(download.episodes)
  return list[0] ?? nextEpisode.value?.number ?? null
})

const downloadTitle = computed(() => {
  const status = activeDownload.value?.status
  const prefix =
    target.value?.mediaType === 'tv' && downloadEpisode.value !== null
      ? `第 ${downloadEpisode.value} 集`
      : ''
  if (status === 'seeding') return `${prefix}下载完成，等待入库`
  if (status === 'paused') return `${prefix}已暂停`
  return target.value?.mediaType === 'tv' && prefix ? `${prefix}下载中` : '下载中'
})

const downloadStatusLine = computed(() => {
  const download = activeDownload.value
  if (!download) return ''
  if (download.status === 'paused') return `${download.downloader_name} · 已暂停`
  if (download.status === 'seeding') return `${download.downloader_name} · 等待入库`
  const eta = formatEta(download.eta)
  return eta ? `${download.downloader_name} · ${eta}` : `${download.downloader_name} · 正在计算剩余时间`
})

const seasonOptions = computed<number[]>(() => {
  const numbers = new Set<number>()
  for (const season of info.value?.seasons ?? []) {
    if (season.season_number > 0) numbers.add(season.season_number)
  }
  const current = target.value
  if (current?.mediaType === 'tv') {
    for (const entry of subscriptions.value) {
      if (
        entry.media_type === 'tv' &&
        entry.media_source === current.source &&
        entry.media_id === current.id
      ) {
        numbers.add(entry.season ?? 1)
      }
    }
    if (numbers.size === 0) numbers.add(selectedSeason.value)
  }
  return [...numbers].sort((a, b) => a - b)
})

// ---- 优先级方案 / 评分 -----------------------------------------------------

const searchProfileId = computed(() => subscription.value?.priority_profile_id ?? null)

const searchProfile = computed(() => {
  const id = searchProfileId.value
  if (id !== null) return profiles.value.find((profile) => profile.id === id) ?? null
  return profiles.value.find((profile) => profile.is_default) ?? null
})

const searchRules = computed(() => searchProfile.value?.rules ?? null)
const searchProfileName = computed(() => searchProfile.value?.name ?? BUILTIN_PROFILE_NAME)
const defaultProfileName = computed(
  () => profiles.value.find((profile) => profile.is_default)?.name ?? BUILTIN_PROFILE_NAME,
)

const selectedProfileDescription = computed(() => {
  const id = searchProfileId.value
  if (id === null) return '全局默认改了，这里也跟着变'
  return searchProfile.value?.description || '使用这个方案评分和过滤'
})

const requirementText = computed(() => {
  const entry = subscription.value
  if (!entry) return ''
  return formatRequirement(entry.resolution_filter, entry.quality_filter)
})

const conflictText = computed(() => {
  const entry = subscription.value
  const rules = searchRules.value
  if (!entry || !rules) return ''
  const whitelist = rules.filter.resolutions
  if (whitelist.length === 0) return ''
  const { conflict, wanted } = resolutionConflict(entry.resolution_filter, whitelist)
  if (!conflict) return ''
  const label = wanted.map(resolutionTokenLabel).join(' / ')
  return `「${searchProfileName.value}」不收 ${label}，和这部追更的画质要求冲突，会一直找不到片源`
})

const best = computed(() => bestSource(searchResult.value))
const bestTorrent = computed(() => best.value?.torrent_info ?? null)
const bestBadges = computed(() => (best.value ? torrentBadges(best.value) : []))
const bestScore = computed(() => {
  const breakdown = best.value?.score_breakdown
  if (!breakdown) return null
  return parseScoreBreakdown(breakdown, searchRules.value, searchProfileName.value)
})
const bestSite = computed(
  () => bestTorrent.value?.site_name || `站点 ${bestTorrent.value?.site ?? '—'}`,
)
const episodeForSearch = computed(() => {
  if (target.value?.mediaType !== 'tv') return null
  return nextEpisode.value?.number ?? 1
})
const pushLabel = computed(() => {
  const name = downloaderLabel(downloaders.value, subscription.value?.downloader_id ?? null)
  return name ? `推送到 ${name}` : '推送片源'
})

// ---- 数据加载 --------------------------------------------------------------

function resetSearchState(): void {
  searchState.value = 'idle'
  searchResult.value = null
  searchError.value = null
  showWhy.value = false
  pushState.value = 'idle'
  pushError.value = null
}

function resetActionState(): void {
  joinState.value = 'idle'
  holdState.value = 'idle'
  checkState.value = 'idle'
  deleteState.value = 'idle'
  profileState.value = 'idle'
  confirmDelete.value = false
  actionError.value = null
  actionMessage.value = null
}

function checkCachedSearch(): void {
  const current = target.value
  if (!current || !detailOpen.value) return
  if (searchState.value === 'loading') return
  const cached = peekSourceSearch(current.source, current.id, {
    mediaType: current.mediaType,
    season: current.mediaType === 'tv' ? selectedSeason.value : null,
    profileId: searchProfileId.value,
  })
  if (cached) {
    searchResult.value = cached
    searchState.value = 'ready'
    pushState.value = 'idle'
    pushError.value = null
  } else {
    searchResult.value = null
    searchState.value = 'idle'
    pushState.value = 'idle'
    pushError.value = null
  }
}

async function loadSeason(token = loadToken): Promise<void> {
  seasonController?.abort()
  seasonController = null
  seasonLoading.value = false
  const current = target.value
  const media = info.value
  if (!current || current.mediaType !== 'tv') {
    seasonInfo.value = null
    seasonError.value = null
    return
  }
  const rawId = current.source === 'tmdb' ? (media?.tmdb_id ?? Number(current.id)) : null
  if (rawId === null || !Number.isFinite(rawId)) {
    seasonInfo.value = null
    seasonError.value = null
    return
  }
  const controller = new AbortController()
  seasonController = controller
  seasonLoading.value = true
  seasonError.value = null
  try {
    const detail = await getSeasonDetail(rawId, selectedSeason.value, {
      signal: controller.signal,
    })
    if (token !== loadToken || controller.signal.aborted || unmounted) return
    seasonInfo.value = detail
    if (!detail) seasonError.value = '分集信息没有加载出来'
  } finally {
    if (token === loadToken && seasonController === controller) seasonLoading.value = false
  }
}

async function loadTarget(current: DetailTarget): Promise<void> {
  loadController?.abort()
  const controller = new AbortController()
  loadController = controller
  const token = ++loadToken
  loading.value = true
  loadError.value = null
  info.value = null
  seasonInfo.value = null
  seasonError.value = null
  seasonLoading.value = false
  resetSearchState()
  resetActionState()
  try {
    const result = await getMediaInfo(current.source, current.mediaType, current.id, {
      signal: controller.signal,
    })
    if (token !== loadToken || controller.signal.aborted || unmounted) return
    if (!result) {
      loadError.value = '这部影片的资料没有加载出来，可以稍后重试'
      loading.value = false
      return
    }
    info.value = result
    const ambient = ambientImageUrl(result.poster_path) ?? ambientImageUrl(result.backdrop_path)
    applyDetailAmbient(ambient)
    if (current.mediaType === 'tv') {
      const existing = subscriptions.value.find(
        (entry) =>
          entry.media_source === current.source &&
          entry.media_id === current.id &&
          entry.media_type === 'tv',
      )
      const firstSeason =
        result.seasons.find((season) => season.season_number > 0)?.season_number ?? 1
      selectedSeason.value = current.season ?? existing?.season ?? firstSeason
    } else {
      selectedSeason.value = 1
    }
    loading.value = false
    if (current.mediaType === 'tv') {
      await loadSeason(token)
    }
    if (token !== loadToken || controller.signal.aborted || unmounted) return
    checkCachedSearch()
  } catch (error) {
    if (token !== loadToken || controller.signal.aborted || unmounted) return
    loadError.value = errorMessage(error, '影片资料没有加载出来')
    loading.value = false
  }
}

function reload(): void {
  const current = target.value
  if (current) void loadTarget(current)
}

// ---- 查找片源 / 推送 -------------------------------------------------------

async function runSearch(force = false): Promise<void> {
  const current = target.value
  if (!current || searchState.value === 'loading') return
  const token = loadToken
  searchController?.abort()
  const controller = new AbortController()
  searchController = controller
  searchState.value = 'loading'
  searchError.value = null
  showWhy.value = false
  pushError.value = null
  pushState.value = 'idle'
  try {
    const result = await searchMediaSources(current.source, current.id, {
      mediaType: current.mediaType,
      season: current.mediaType === 'tv' ? selectedSeason.value : null,
      profileId: searchProfileId.value,
      force,
      signal: controller.signal,
    })
    if (
      token !== loadToken ||
      controller.signal.aborted ||
      unmounted ||
      target.value !== current
    ) {
      return
    }
    searchResult.value = result
    searchState.value = 'ready'
  } catch (error) {
    if (
      token !== loadToken ||
      controller.signal.aborted ||
      unmounted ||
      target.value !== current
    ) {
      return
    }
    searchState.value = 'error'
    searchError.value = errorMessage(error, '查找片源失败')
    later(() => {
      if (searchState.value === 'error') searchState.value = 'idle'
    }, 2000)
  }
}

async function pushBest(): Promise<void> {
  const current = target.value
  const source = best.value
  if (!current || !source || pushState.value === 'loading' || pushState.value === 'success') return
  pushError.value = null
  const payload = buildDownloadRequest(source, {
    mediaType: current.mediaType,
    mediaSource: current.source,
    mediaId: current.id,
    season: current.mediaType === 'tv' ? selectedSeason.value : null,
    episode: current.mediaType === 'tv' ? (episodeForSearch.value ?? 1) : null,
    downloaderId: subscription.value?.downloader_id ?? null,
    savePath: subscription.value?.save_path ?? null,
  })
  if (!payload) {
    pushState.value = 'error'
    pushError.value = '这个片源没有下载地址'
    later(() => {
      if (pushState.value === 'error') pushState.value = 'idle'
    }, 2000)
    return
  }
  pushState.value = 'loading'
  try {
    await downloadsApi.create(payload)
    if (unmounted) return
    pushState.value = 'success'
    void refreshDownloads()
  } catch (error) {
    if (unmounted) return
    pushState.value = 'error'
    pushError.value = errorMessage(error, '推送失败')
    later(() => {
      if (pushState.value === 'error') pushState.value = 'idle'
    }, 2000)
  }
}

// ---- 订阅操作 --------------------------------------------------------------

async function joinSubscription(): Promise<void> {
  const current = target.value
  const media = info.value
  if (!current || !media || joinState.value === 'loading') return
  actionError.value = null
  actionMessage.value = null
  joinState.value = 'loading'
  try {
    const payload: Parameters<typeof subscriptionsApi.create>[0] = {
      title: media.title || current.title || '未知影片',
      media_type: current.mediaType === 'tv' ? 'tv' : 'movie',
      media_source: current.source,
      media_id: current.id,
    }
    const year = media.year ? Number(media.year) : Number.NaN
    if (Number.isFinite(year)) payload.year = year
    if (current.mediaType === 'tv') {
      payload.season = selectedSeason.value
      const seasonEntry = media.seasons.find(
        (entry) => entry.season_number === selectedSeason.value,
      )
      const total =
        seasonInfo.value?.episode_count ??
        seasonEntry?.episode_count ??
        seasonInfo.value?.episodes.length
      if (total && total > 0) payload.total_episodes = total
    }
    await subscriptionsApi.create(payload)
    if (unmounted) return
    joinState.value = 'success'
    await refreshSubscriptions()
    if (unmounted) return
    later(() => {
      if (joinState.value === 'success') joinState.value = 'idle'
    }, 1500)
  } catch (error) {
    if (unmounted) return
    joinState.value = 'error'
    actionError.value = errorMessage(error, '加入追更失败')
    later(() => {
      if (joinState.value === 'error') joinState.value = 'idle'
    }, 2000)
  }
}

async function pauseSub(): Promise<void> {
  const entry = subscription.value
  if (!entry || holdState.value === 'loading') return
  actionError.value = null
  actionMessage.value = null
  holdState.value = 'loading'
  try {
    await subscriptionsApi.pause(entry.id)
    if (unmounted) return
    holdState.value = 'success'
    await refreshSubscriptions()
    if (unmounted) return
    later(() => {
      if (holdState.value === 'success') holdState.value = 'idle'
    }, 1500)
  } catch (error) {
    if (unmounted) return
    holdState.value = 'error'
    actionError.value = errorMessage(error, '暂停追更失败')
    later(() => {
      if (holdState.value === 'error') holdState.value = 'idle'
    }, 2000)
  }
}

async function resumeSub(): Promise<void> {
  const entry = subscription.value
  if (!entry || holdState.value === 'loading') return
  actionError.value = null
  actionMessage.value = null
  holdState.value = 'loading'
  try {
    await subscriptionsApi.resume(entry.id)
    if (unmounted) return
    holdState.value = 'success'
    await refreshSubscriptions()
    if (unmounted) return
    later(() => {
      if (holdState.value === 'success') holdState.value = 'idle'
    }, 1500)
  } catch (error) {
    if (unmounted) return
    holdState.value = 'error'
    actionError.value = errorMessage(error, '恢复追更失败')
    later(() => {
      if (holdState.value === 'error') holdState.value = 'idle'
    }, 2000)
  }
}

async function checkSub(): Promise<void> {
  const entry = subscription.value
  if (!entry || checkState.value === 'loading') return
  actionError.value = null
  actionMessage.value = null
  checkState.value = 'loading'
  try {
    const result = await subscriptionsApi.check(entry.id)
    if (unmounted) return
    checkState.value = 'success'
    actionMessage.value = subscriptionCheckMessage(result)
    await Promise.all([refreshSubscriptions(), refreshTransfers(), refreshDownloads()])
    if (unmounted) return
    later(() => {
      if (checkState.value === 'success') checkState.value = 'idle'
    }, 1500)
  } catch (error) {
    if (unmounted) return
    checkState.value = 'error'
    actionError.value = errorMessage(error, '巡检失败')
    later(() => {
      if (checkState.value === 'error') checkState.value = 'idle'
    }, 2000)
  }
}

async function removeSub(): Promise<void> {
  const entry = subscription.value
  if (!entry || deleteState.value === 'loading') return
  actionError.value = null
  actionMessage.value = null
  deleteState.value = 'loading'
  try {
    await subscriptionsApi.remove(entry.id)
    if (unmounted) return
    deleteState.value = 'success'
    confirmDelete.value = false
    await refreshSubscriptions()
    if (unmounted) return
    later(() => {
      if (deleteState.value === 'success') deleteState.value = 'idle'
    }, 1500)
  } catch (error) {
    if (unmounted) return
    deleteState.value = 'error'
    actionError.value = errorMessage(error, '删除订阅失败')
    later(() => {
      if (deleteState.value === 'error') deleteState.value = 'idle'
    }, 2000)
  }
}

async function onProfileChange(event: Event): Promise<void> {
  const entry = subscription.value
  const select = event.target
  if (!entry || !(select instanceof HTMLSelectElement)) return
  const value = select.value === '' ? null : Number(select.value)
  if (value === (entry.priority_profile_id ?? null)) return
  actionError.value = null
  actionMessage.value = null
  profileState.value = 'loading'
  try {
    await subscriptionsApi.update(entry.id, { priority_profile_id: value })
    if (unmounted) return
    profileState.value = 'success'
    await refreshSubscriptions()
    if (unmounted) return
    checkCachedSearch()
    later(() => {
      if (profileState.value === 'success') profileState.value = 'idle'
    }, 1500)
  } catch (error) {
    if (unmounted) return
    profileState.value = 'error'
    select.value = entry.priority_profile_id === null ? '' : String(entry.priority_profile_id)
    actionError.value = errorMessage(error, '切换优先级方案失败')
    later(() => {
      if (profileState.value === 'error') profileState.value = 'idle'
    }, 2000)
  }
}

// ---- 跳转 / 工具 -----------------------------------------------------------

function jumpToSearch(episode?: number): void {
  const current = target.value
  if (!current) return
  const query: Record<string, string> = {
    source: current.source,
    id: current.id,
    type: current.mediaType,
  }
  const title = info.value?.title || current.title
  if (title) query.q = title
  if (current.mediaType === 'tv') {
    query.season = String(selectedSeason.value)
    const ep = episode ?? episodeForSearch.value ?? undefined
    if (ep !== undefined) query.episode = String(ep)
  }
  closeDetail()
  void router.push({ name: 'search', query })
}

function onEpisodeSelect(episode: { number: number }): void {
  jumpToSearch(episode.number)
}

function onDrawerToggle(value: boolean): void {
  if (!value) closeDetail()
}

function transferModeText(transfer: TransferRecord): string {
  const mode = transferModeLabel(transfer.transfer_mode)
  const extra = transfer.transfer_mode === 'hardlink' ? ' · 不占额外空间' : ''
  return `${mode} · ${formatBytes(transfer.file_size)}${extra}`
}

function transferExtraText(transfer: TransferRecord): string {
  const parts: string[] = []
  if (transfer.nfo_written) parts.push('NFO')
  if (transfer.artwork_written) parts.push('封面')
  return parts.length > 0 ? parts.join(' 和 ') : '无'
}

// ---- 监听 ------------------------------------------------------------------

watch(
  [detailOpen, detailTarget, detailRevision],
  ([open, current]) => {
    if (open && current) {
      void loadTarget(current)
      return
    }
    if (!open) {
      loadToken += 1
      loadController?.abort()
      loadController = null
      seasonController?.abort()
      seasonController = null
      searchController?.abort()
      searchController = null
      loading.value = false
      seasonLoading.value = false
    }
  },
  { immediate: true },
)

watch(selectedSeason, () => {
  if (!detailOpen.value || loading.value || target.value?.mediaType !== 'tv') return
  searchController?.abort()
  searchController = null
  resetSearchState()
  seasonInfo.value = null
  seasonError.value = null
  void loadSeason()
  checkCachedSearch()
})

watch(searchProfileId, () => {
  if (!detailOpen.value || loading.value) return
  searchController?.abort()
  searchController = null
  resetSearchState()
  checkCachedSearch()
})

watch(detailOpen, async (open) => {
  if (!open) return
  await nextTick()
  const button = document.querySelector<HTMLElement>('.md-close')
  if (button) Glass.add(button, 11, 20, true)
  Glass.poke(700)
})

onBeforeUnmount(() => {
  unmounted = true
  loadToken += 1
  loadController?.abort()
  loadController = null
  seasonController?.abort()
  seasonController = null
  searchController?.abort()
  searchController = null
  for (const id of timers) window.clearTimeout(id)
  timers.clear()
})
</script>

<template>
  <Drawer :open="detailOpen" :ariaLabel="ariaLabel" @update:open="onDrawerToggle">
    <button class="ib glass md-close dk" type="button" aria-label="关闭" @click="closeDetail">
      <Icon name="x" />
    </button>
    <AsyncState
      :state="detailState"
      skeleton="detail"
      :rows="4"
      loading-title="正在加载影片详情"
      error-title="影片资料没有加载出来"
      :error-message="loadError ?? undefined"
      @retry="reload"
    >
      <template v-if="info">
        <div class="md-head">
          <img
            v-if="backdrop"
            class="md-backdrop"
            :src="backdrop"
            :alt="info.title"
            crossorigin="anonymous"
            loading="lazy"
            decoding="async"
          />
          <div class="md-poster">
            <img
              v-if="poster"
              :src="poster"
              :alt="info.title"
              crossorigin="anonymous"
              loading="lazy"
              decoding="async"
            />
            <span v-else class="md-poster-fallback" aria-hidden="true">
              <Icon name="film" />
            </span>
          </div>
          <div class="md-nx">
            <b>{{ info.title }}</b>
            <span>{{ metaLine }}</span>
          </div>
        </div>

        <div class="md-body">
          <div v-if="badges.length > 0" class="md-badges">
            <BadgeList :labels="badges" />
          </div>
          <p v-if="info.overview" class="md-overview">{{ info.overview }}</p>

          <div v-if="statusMode === 'downloading' && activeDownload" class="best">
            <div class="hd0">
              <div style="min-width: 0">
                <b style="font-weight: var(--w3)">{{ downloadTitle }}</b>
                <div class="md-source-line">{{ downloadStatusLine }}</div>
              </div>
              <div class="big num">{{ formatPercent(activeDownload.progress, 1) }}</div>
            </div>
            <ProgressBar
              :value="activeDownload.progress * 100"
              :aria-label="`${downloadTitle}进度`"
            />
          </div>

          <div v-else-if="statusMode === 'waiting' && nextEpisode" class="best">
            <b style="font-weight: var(--w3)">
              第 {{ nextEpisode.number }} 集已下载，等待入库
            </b>
            <div class="md-source-line">入库记录里出现这一集后，状态会自动更新。</div>
            <div style="margin-top: 10px">
              <ProgressBar :value="100" :aria-label="`第 ${nextEpisode.number} 集入库进度`" />
            </div>
          </div>

          <div v-else-if="statusMode === 'library' && latestTransfer" class="best">
            <b style="font-weight: var(--w3)">已入库</b>
            <div class="md-source-line">
              {{ latestTransfer.target_path }} · {{ formatDateTimeSeconds(latestTransfer.updated_at) }}
            </div>
          </div>

          <div v-else class="best">
            <template v-if="searchState === 'idle' || searchState === 'loading' || searchState === 'error'">
              <b style="font-weight: var(--w3)">需要片源</b>
              <div class="md-source-line">
                {{
                  searchState === 'loading'
                    ? '正在所有启用的站点里查找片源，结果会显示在这里。'
                    : '点击后才会去站点搜索，15 分钟内刚搜过会直接用上次结果。'
                }}
              </div>
              <AppButton
                label="查找片源"
                icon="search"
                variant="pri"
                :state="searchState === 'loading' ? 'loading' : searchState === 'error' ? 'error' : 'idle'"
                loading-text="查找中"
                error-text="查找失败"
                :disabled="searchState === 'loading'"
                @click="runSearch(false)"
              />
              <p v-if="searchError" class="md-error-line" role="alert">{{ searchError }}</p>
            </template>

            <template v-else-if="searchState === 'ready' && best && bestScore && bestTorrent">
              <div class="hd0">
                <div style="min-width: 0">
                  <div class="md-best-label">
                    {{
                      target?.mediaType === 'tv'
                        ? `第 ${episodeForSearch ?? 1} 集的最佳片源`
                        : '最佳片源'
                    }}
                  </div>
                  <BadgeList :labels="bestBadges" />
                  <div class="md-source-line num">
                    {{ bestSite }} · {{ formatBytes(bestTorrent.size) }} ·
                    {{ bestTorrent.seeders }} 人做种
                    <PromoTag
                      :download-factor="bestTorrent.download_factor"
                      :upload-factor="bestTorrent.upload_factor"
                    />
                  </div>
                </div>
                <div style="text-align: right">
                  <div class="big num">{{ formatScore(bestScore.total) }}</div>
                  <button
                    class="why-btn"
                    type="button"
                    :aria-expanded="showWhy"
                    @click="showWhy = !showWhy"
                  >
                    {{ showWhy ? '收起' : '评分依据' }}
                  </button>
                </div>
              </div>
              <div class="fold" :class="{ on: showWhy }">
                <div>
                  <ScoreBreakdown
                    :parts="bestScore.parts"
                    :total="bestScore.total"
                    :max="bestScore.max"
                    :by="bestScore.by"
                  />
                </div>
              </div>
              <AppButton
                :label="pushLabel"
                variant="pri"
                icon="get"
                :state="pushState"
                loading-text="推送中"
                success-text="已推送"
                error-text="推送失败"
                @click="pushBest"
              />
              <p v-if="pushError" class="md-error-line" role="alert">{{ pushError }}</p>
            </template>

            <template v-else>
              <b style="font-weight: var(--w3)">没有符合条件的片源</b>
              <div class="md-source-line">
                这次搜索返回 {{ searchResult?.total ?? 0 }} 条，没有一条同时符合「{{ searchProfileName }}」和画质要求。
              </div>
              <AppButton
                label="重新查找片源"
                icon="search"
                variant="sec"
                @click="runSearch(true)"
              />
            </template>
          </div>

          <div class="md-actions">
            <template v-if="!subscription">
              <AppButton
                label="加入追更"
                icon="plus"
                variant="sec"
                :state="joinState"
                loading-text="加入中"
                success-text="已加入"
                error-text="加入失败"
                @click="joinSubscription"
              />
            </template>
            <template v-else>
              <AppButton
                v-if="subscription.status !== 'completed'"
                :label="subscription.status === 'paused' ? '恢复追更' : '暂停追更'"
                :icon="subscription.status === 'paused' ? 'play' : 'pause'"
                variant="sec"
                :state="holdState"
                :loading-text="subscription.status === 'paused' ? '恢复中' : '暂停中'"
                :success-text="subscription.status === 'paused' ? '已恢复' : '已暂停'"
                error-text="操作失败"
                @click="subscription.status === 'paused' ? resumeSub() : pauseSub()"
              />
              <AppButton
                v-if="subscription.status !== 'completed'"
                label="立即巡检"
                icon="scan"
                variant="sec"
                :state="checkState"
                loading-text="巡检中"
                success-text="已巡检"
                error-text="巡检失败"
                @click="checkSub"
              />
              <AppButton
                v-if="!confirmDelete"
                label="删除订阅"
                variant="sec"
                :state="deleteState"
                loading-text="删除中"
                error-text="删除失败"
                @click="confirmDelete = true"
              />
            </template>
            <AppButton
              label="查看全部片源"
              icon="search"
              variant="sec"
              @click="jumpToSearch()"
            />
          </div>

          <div v-if="confirmDelete && subscription" class="md-actions">
            <div class="md-confirm" role="alert">
              <span>删除后不再自动巡检这部影片，已下载的文件不受影响。</span>
              <AppButton label="取消" variant="sec" size="sm" @click="confirmDelete = false" />
              <AppButton
                label="确认删除"
                variant="dng"
                size="sm"
                :state="deleteState"
                loading-text="删除中"
                error-text="删除失败"
                @click="removeSub"
              />
            </div>
          </div>
          <p v-if="subscription && subscription.status === 'completed'" class="md-msg t2">
            这部追更已完结，已下载的剧集不会重复巡检。
          </p>
          <p v-if="actionError" class="md-msg bad" role="alert">{{ actionError }}</p>
          <p v-if="actionMessage" class="md-msg good" role="status">{{ actionMessage }}</p>

          <template v-if="subscription && subscription.status !== 'completed'">
            <h3>选片</h3>
            <div class="pfr">
              <span>
                优先级方案
                <small>{{ selectedProfileDescription }}</small>
              </span>
              <select
                class="md-select"
                :value="subscription.priority_profile_id ?? ''"
                aria-label="优先级方案"
                :disabled="profileState === 'loading'"
                @change="onProfileChange"
              >
                <option value="">默认（{{ defaultProfileName }}）</option>
                <option v-for="profile in profiles" :key="profile.id" :value="profile.id">
                  {{ profile.name }}
                </option>
              </select>
            </div>
            <div class="pfr">
              <span>画质要求</span>
              <span class="t2">{{ requirementText }}</span>
            </div>
            <p v-if="conflictText" class="cl0" role="alert">{{ conflictText }}</p>
            <p v-if="subscription.last_error" class="cl0" role="status">
              上次巡检：{{ lastErrorText(subscription.last_error) }}
            </p>
          </template>

          <template v-if="target?.mediaType === 'tv'">
            <div class="md-episodes-head">
              <h3>剧集</h3>
              <div v-if="seasonOptions.length > 1" class="md-season-seg" role="tablist" aria-label="季">
                <button
                  v-for="season in seasonOptions"
                  :key="season"
                  type="button"
                  role="tab"
                  :aria-selected="season === selectedSeason"
                  :class="{ on: season === selectedSeason }"
                  @click="selectedSeason = season"
                >
                  第 {{ season }} 季
                </button>
              </div>
            </div>

            <template v-if="target.source === 'douban'">
              <p v-if="!subscription" class="md-msg t2">
                豆瓣来源的剧没有分集接口，加入追更后会显示已下载 / 总集数。
              </p>
              <template v-else>
                <p class="md-msg t2">
                  豆瓣来源的剧没有分集接口，只显示已下载 / 总集数。
                </p>
                <EpisodeGrid
                  v-if="gridItems.length > 0"
                  class="md-episode-grid"
                  :episodes="gridItems"
                  interactive
                  @select="onEpisodeSelect"
                />
                <button
                  v-for="view in episodeViews"
                  :key="view.number"
                  class="epr"
                  type="button"
                  @click="jumpToSearch(view.number)"
                >
                  <span class="n num">{{ view.number }}</span>
                  <span>
                    <span class="ep-title">{{ view.title }}</span>
                  </span>
                  <span class="z" :class="{ warn: view.status === 'aired' }">{{ view.label }}</span>
                </button>
              </template>
            </template>

            <template v-else>
              <p v-if="seasonLoading" class="md-msg t2" role="status">正在加载分集信息…</p>
              <p v-else-if="seasonError" class="md-msg bad" role="alert">
                {{ seasonError }}
                <button class="why-btn" type="button" @click="loadSeason()">重试</button>
              </p>
              <template v-else-if="episodeViews.length > 0">
                <EpisodeGrid
                  class="md-episode-grid"
                  :episodes="gridItems"
                  interactive
                  @select="onEpisodeSelect"
                />
                <button
                  v-for="view in episodeViews"
                  :key="view.number"
                  class="epr"
                  type="button"
                  @click="jumpToSearch(view.number)"
                >
                  <span class="n num">{{ view.number }}</span>
                  <span>
                    <span class="ep-title">{{ view.title }}</span>
                    <span class="ep-date">{{ view.airDate ? formatDate(view.airDate) : '播出日期未知' }}</span>
                  </span>
                  <span class="z" :class="{ warn: view.status === 'aired' }">{{ view.label }}</span>
                </button>
              </template>
              <p v-else class="md-msg t2">这一季还没有分集信息</p>
            </template>
          </template>

          <template v-if="latestTransfer">
            <h3>入库文件</h3>
            <dl class="kv">
              <dt>位置</dt>
              <dd class="mono">{{ latestTransfer.target_path }}</dd>
              <dt>方式</dt>
              <dd>{{ transferModeText(latestTransfer) }}</dd>
              <dt>附带</dt>
              <dd>{{ transferExtraText(latestTransfer) }}</dd>
              <dt>时间</dt>
              <dd>{{ formatDateTimeSeconds(latestTransfer.updated_at) }}</dd>
            </dl>
          </template>

          <h3>资料</h3>
          <dl class="kv">
            <dt>原名</dt>
            <dd>{{ info.original_title || '—' }}</dd>
            <dt>来源</dt>
            <dd>{{ sourceLabel }}</dd>
            <dt>类型</dt>
            <dd>{{ info.genres.length > 0 ? info.genres.join(' / ') : '—' }}</dd>
            <dt>评分</dt>
            <dd>{{ info.vote_average !== null ? info.vote_average.toFixed(1) : '—' }}</dd>
            <template v-if="info.type === 'tv'">
              <dt>季数</dt>
              <dd>{{ info.number_of_seasons ?? '—' }}</dd>
              <dt>集数</dt>
              <dd>{{ info.number_of_episodes ?? '—' }}</dd>
            </template>
            <template v-if="info.imdb_id">
              <dt>IMDb</dt>
              <dd>{{ info.imdb_id }}</dd>
            </template>
          </dl>
        </div>
      </template>
    </AsyncState>
  </Drawer>
</template>
