<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import { downloadsApi, errorMessage, subscriptionsApi } from '../api/client'
import type {
  LiveDownload,
  MediaInfo,
  SeasonInfo,
  SubscriptionRecord,
  TransferRecord,
} from '../api/types'
import AsyncState from '../components/AsyncState.vue'
import AppButton from '../components/AppButton.vue'
import Icon from '../components/Icon.vue'
import PosterCard from '../components/PosterCard.vue'
import WideCard from '../components/WideCard.vue'
import HeroStage from '../components/home/HeroStage.vue'
import type { HeroButtonState, HeroSlide } from '../components/home/types'
import {
  buildDoubanEpisodeViews,
  buildEpisodeViews,
  getSeasonDetail,
  nextPendingEpisode,
  type EpisodeView,
} from '../lib/episodes'
import {
  formatBytes,
  formatClock,
  formatDate,
  formatInterval,
  formatMoment,
  formatPercent,
  formatRuntime,
} from '../lib/format'
import { ambientImageUrl, backdropUrl, heroImageUrl, imageUrl, posterUrl } from '../lib/images'
import { getMediaInfo } from '../lib/mediaCache'
import { prefersReducedMotion } from '../lib/motion'
import { PALETTE_KEY } from '../lib/platform'
import { bestSource, buildDownloadRequest, releaseBadges, searchMediaSources } from '../lib/sources'
import { formatRequirement } from '../lib/status'
import { useAuth } from '../stores/auth'
import { detailOpen, openDetail, type DetailTarget } from '../stores/detail'
import { setPageAmbient } from '../stores/ambient'
import {
  downloads,
  downloadsError,
  downloadsLoaded,
  downloadsLoading,
  profiles,
  refreshDownloads,
  releaseNameOf,
  refreshSubscriptions,
  refreshTransfers,
  subscriptions,
  subscriptionsError,
  subscriptionsLoaded,
  subscriptionsLoading,
  transfers,
  transfersError,
  transfersLoaded,
  transfersLoading,
  users,
} from '../stores/live'

type MediaKind = 'movie' | 'tv'
type HeroKind = 'tracking' | 'paused' | 'downloading' | 'library' | 'other'
type AsyncMode = 'loading' | 'error' | 'ready'

interface HeroModel {
  key: string
  source: string
  id: string
  mediaType: MediaKind
  title: string
  info: MediaInfo | null
  subscription: SubscriptionRecord | null
  download: LiveDownload | null
  transfer: TransferRecord | null
  season: number | null
  kind: HeroKind
  views: EpisodeView[]
  detail: DetailTarget
}

interface TrackingCard {
  key: string
  title: string
  subtitle: string
  backdrop: string | null
  episodes: { state: 'have' | 'downloading' | 'pending'; progress?: number }[]
  paused: boolean
  detail: DetailTarget
}

interface LibraryCard {
  key: string
  title: string
  subtitle: string
  poster: string | null
  detail: DetailTarget
}

interface WaitCard {
  key: string
  subId: number
  title: string
  text: string
  backdrop: string | null
  detail: DetailTarget
}

const router = useRouter()
const { isSuperuser } = useAuth()

const mediaMap = reactive(new Map<string, MediaInfo | null>())
const seasonMap = reactive(new Map<string, SeasonInfo | null>())
const heroIndex = ref(0)
const heroProgress = ref(0)
const emptyQuery = ref('')
const homeRef = ref<HTMLElement | null>(null)

const heroCheck = ref<Record<number, HeroButtonState>>({})
const heroResume = ref<Record<number, HeroButtonState>>({})
const heroPush = ref<
  Record<string, { state: HeroButtonState; loadingText: string; errorText: string }>
>({})
const heroErrors = ref<Record<string, string>>({})
const waitCheck = ref<Record<number, HeroButtonState>>({})
const waitErrors = ref<Record<number, string>>({})
const timers = new Set<number>()

let heroRaf = 0
let heroAnchor = 0
let scrollEl: HTMLElement | null = null

function later(callback: () => void, delay: number): void {
  const id = window.setTimeout(() => {
    timers.delete(id)
    callback()
  }, delay)
  timers.add(id)
}

function mediaKey(source: string, mediaType: MediaKind, id: string): string {
  return `${source}:${mediaType}:${id}`
}

function seasonKey(tmdbId: number | string, season: number): string {
  return `${tmdbId}:${season}`
}

async function ensureMedia(
  source: string,
  mediaType: MediaKind,
  id: string,
): Promise<MediaInfo | null> {
  const key = mediaKey(source, mediaType, id)
  if (mediaMap.has(key)) return mediaMap.get(key) ?? null
  const info = await getMediaInfo(source, mediaType, id)
  if (info) mediaMap.set(key, info)
  return info
}

async function ensureSeason(tmdbId: number | string, season: number): Promise<SeasonInfo | null> {
  const key = seasonKey(tmdbId, season)
  if (seasonMap.has(key)) return seasonMap.get(key) ?? null
  const detail = await getSeasonDetail(tmdbId, season)
  if (detail) seasonMap.set(key, detail)
  return detail
}

function infoFor(source: string, mediaType: MediaKind, id: string): MediaInfo | null {
  return mediaMap.get(mediaKey(source, mediaType, id)) ?? null
}

function seasonInfoFor(
  source: string,
  info: MediaInfo | null,
  season: number | null,
): SeasonInfo | null {
  if (source !== 'tmdb' || !info?.tmdb_id) return null
  return seasonMap.get(seasonKey(info.tmdb_id, season ?? 1)) ?? null
}

function resolveAll(): void {
  void (async () => {
    const jobs: Promise<unknown>[] = []
    for (const subscription of subscriptions.value) {
      if (!subscription.media_source || !subscription.media_id) continue
      const type: MediaKind = subscription.media_type === 'tv' ? 'tv' : 'movie'
      jobs.push(ensureMedia(subscription.media_source, type, subscription.media_id))
    }
    for (const transfer of transfers.value) {
      if (!transfer.media_source || !transfer.media_id) continue
      const type = transferType(transfer)
      jobs.push(ensureMedia(transfer.media_source, type, transfer.media_id))
    }
    for (const download of downloads.value) {
      if (!download.media_source || !download.media_id) continue
      const type: MediaKind = download.media_type === 'tv' ? 'tv' : 'movie'
      jobs.push(ensureMedia(download.media_source, type, download.media_id))
    }
    await Promise.all(jobs)
    const seasonJobs: Promise<unknown>[] = []
    for (const subscription of subscriptions.value) {
      if (subscription.media_type !== 'tv') continue
      const info = infoFor(subscription.media_source, 'tv', subscription.media_id)
      if (info?.tmdb_id) {
        seasonJobs.push(ensureSeason(info.tmdb_id, subscription.season ?? 1))
      }
    }
    await Promise.all(seasonJobs)
  })()
}

watch(
  [downloads, transfers, subscriptions],
  () => {
    resolveAll()
  },
  { immediate: true },
)

function transferType(transfer: TransferRecord): MediaKind {
  if (transfer.media_type === 'tv') return 'tv'
  if (transfer.media_type === 'movie') return 'movie'
  return transfer.episode !== null ? 'tv' : 'movie'
}

function activeDownloadFor(
  source: string,
  id: string,
  mediaType: MediaKind,
  season: number | null,
): LiveDownload | null {
  return (
    downloads.value.find((download) => {
      if (download.media_source !== source || download.media_id !== id) return false
      if (download.status === 'completed' || download.status === 'failed' || download.status === 'deleted') {
        return false
      }
      if (mediaType === 'movie') return true
      return download.season === null || download.season === season
    }) ?? null
  )
}

function completedTransferFor(
  source: string,
  id: string,
  mediaType: MediaKind,
  season: number | null,
): TransferRecord | null {
  return (
    transfers.value.find((transfer) => {
      if (transfer.status !== 'completed') return false
      if (transfer.media_source !== source || transfer.media_id !== id) return false
      if (mediaType === 'movie') return true
      return transfer.season === null || transfer.season === season
    }) ?? null
  )
}

function subscriptionFor(
  source: string,
  id: string,
  mediaType: MediaKind,
  season: number | null,
): SubscriptionRecord | null {
  return (
    subscriptions.value.find((subscription) => {
      if (subscription.media_source !== source || subscription.media_id !== id) return false
      if (subscription.media_type !== mediaType) return false
      if (mediaType === 'movie') return true
      return (subscription.season ?? 1) === (season ?? 1)
    }) ?? null
  )
}

function buildViews(
  subscription: SubscriptionRecord | null,
  info: MediaInfo | null,
  source: string,
  id: string,
  mediaType: MediaKind,
  season: number | null,
): EpisodeView[] {
  if (!subscription || mediaType !== 'tv') return []
  const context = {
    mediaSource: source,
    mediaId: id,
    season,
    transfers: transfers.value,
    downloads: downloads.value,
    subscription,
  }
  if (source === 'douban') return buildDoubanEpisodeViews(context, subscription)
  const seasonInfo = seasonInfoFor(source, info, season)
  if (seasonInfo && seasonInfo.episodes.length > 0) {
    return buildEpisodeViews(seasonInfo.episodes, context)
  }
  return []
}

function viewsFromSubscription(
  subscription: SubscriptionRecord,
  source: string,
  id: string,
  season: number | null,
): EpisodeView[] {
  const context = {
    mediaSource: source,
    mediaId: id,
    season,
    transfers: transfers.value,
    downloads: downloads.value,
    subscription,
  }
  return buildDoubanEpisodeViews(context, subscription)
}

// ---- 首页大图候选 ----------------------------------------------------------

interface HeroCandidate {
  source: string
  id: string
  mediaType: MediaKind
  season: number | null
  subscription: SubscriptionRecord | null
  download: LiveDownload | null
  transfer: TransferRecord | null
  kind: HeroKind
}

const heroModels = computed<HeroModel[]>(() => {
  const candidates: HeroCandidate[] = []
  const now = Date.now()

  // 1. 正在下载的
  for (const download of downloads.value) {
    if (download.status === 'completed' || download.status === 'failed' || download.status === 'deleted') {
      continue
    }
    if (!download.media_source || !download.media_id) continue
    const type: MediaKind = download.media_type === 'tv' ? 'tv' : 'movie'
    const season = download.season ?? (type === 'tv' ? 1 : null)
    const subscription = subscriptionFor(download.media_source, download.media_id, type, season)
    const transfer = completedTransferFor(download.media_source, download.media_id, type, season)
    let kind: HeroKind = 'downloading'
    if (download.status === 'seeding' && transfer) kind = 'library'
    else if (type === 'tv' && subscription && subscription.status !== 'completed') {
      kind = subscription.status === 'paused' ? 'paused' : 'tracking'
    }
    candidates.push({
      source: download.media_source,
      id: download.media_id,
      mediaType: type,
      season,
      subscription,
      download,
      transfer,
      kind,
    })
  }

  // 2. 24 小时内入库的
  const recent = [...transfers.value]
    .filter((transfer) => transfer.status === 'completed')
    .sort((a, b) => b.updated_at - a.updated_at)
  for (const transfer of recent) {
    if (now - transfer.updated_at * 1000 > 24 * 60 * 60 * 1000) continue
    if (!transfer.media_source || !transfer.media_id) continue
    const type = transferType(transfer)
    const season = transfer.season ?? (type === 'tv' ? 1 : null)
    const subscription = subscriptionFor(transfer.media_source, transfer.media_id, type, season)
    const kind: HeroKind =
      type === 'tv' && subscription && subscription.status !== 'completed'
        ? subscription.status === 'paused'
          ? 'paused'
          : 'tracking'
        : 'library'
    candidates.push({
      source: transfer.media_source,
      id: transfer.media_id,
      mediaType: type,
      season,
      subscription,
      download: activeDownloadFor(transfer.media_source, transfer.media_id, type, season),
      transfer,
      kind,
    })
  }

  // 3. 正在追更的
  for (const subscription of subscriptions.value) {
    if (subscription.media_type !== 'tv' || subscription.status === 'completed') continue
    if (!subscription.media_source || !subscription.media_id) continue
    const season = subscription.season ?? 1
    candidates.push({
      source: subscription.media_source,
      id: subscription.media_id,
      mediaType: 'tv',
      season,
      subscription,
      download: activeDownloadFor(subscription.media_source, subscription.media_id, 'tv', season),
      transfer: completedTransferFor(subscription.media_source, subscription.media_id, 'tv', season),
      kind: subscription.status === 'paused' ? 'paused' : 'tracking',
    })
  }

  // 4. 等待片源
  for (const subscription of subscriptions.value) {
    if (subscription.media_type !== 'movie' || subscription.status !== 'active') continue
    if (!subscription.media_source || !subscription.media_id) continue
    const download = activeDownloadFor(subscription.media_source, subscription.media_id, 'movie', null)
    const transfer = completedTransferFor(subscription.media_source, subscription.media_id, 'movie', null)
    if (download || transfer) continue
    candidates.push({
      source: subscription.media_source,
      id: subscription.media_id,
      mediaType: 'movie',
      season: null,
      subscription,
      download: null,
      transfer: null,
      kind: 'other',
    })
  }

  // 5. 最近入库
  for (const transfer of recent) {
    if (!transfer.media_source || !transfer.media_id) continue
    const type = transferType(transfer)
    const season = transfer.season ?? (type === 'tv' ? 1 : null)
    candidates.push({
      source: transfer.media_source,
      id: transfer.media_id,
      mediaType: type,
      season,
      subscription: subscriptionFor(transfer.media_source, transfer.media_id, type, season),
      download: null,
      transfer,
      kind: 'library',
    })
  }

  const seen = new Set<string>()
  const models: HeroModel[] = []
  for (const candidate of candidates) {
    const key = mediaKey(candidate.source, candidate.mediaType, candidate.id)
    if (seen.has(key)) continue
    const info = infoFor(candidate.source, candidate.mediaType, candidate.id)
    if (!info?.backdrop_path) continue
    seen.add(key)
    const title = info.title || candidate.subscription?.title || candidate.transfer?.title || ''
    const views = buildViews(
      candidate.subscription,
      info,
      candidate.source,
      candidate.id,
      candidate.mediaType,
      candidate.season,
    )
    models.push({
      ...candidate,
      key,
      title,
      info,
      views,
      detail: {
        source: candidate.source,
        id: candidate.id,
        mediaType: candidate.mediaType,
        title,
        season: candidate.mediaType === 'tv' ? (candidate.season ?? 1) : null,
      },
    })
    if (models.length >= 5) break
  }
  return models
})

function heroNote(model: HeroModel): string {
  if (model.kind === 'paused') return '已暂停'
  if (model.kind === 'downloading' && model.download) {
    if (model.download.status === 'seeding') return '下载完成，等待入库'
    if (model.download.status === 'paused') return `已暂停 · ${formatPercent(model.download.progress, 0)}`
    return `下载中 ${formatPercent(model.download.progress, 0)}`
  }
  if (model.kind === 'library' && model.transfer) {
    return `${formatMoment(model.transfer.updated_at)} 入库 · ${formatBytes(model.transfer.file_size)}`
  }
  if (model.kind === 'tracking') {
    const next = nextPendingEpisode(model.views)
    if (next) {
      if (next.status === 'downloading') {
        if (next.download?.status === 'paused') {
          return `第 ${next.number} 集已暂停 ${Math.round(next.progress)}%`
        }
        return `第 ${next.number} 集下载中 ${Math.round(next.progress)}%`
      }
      if (next.status === 'waiting') return `第 ${next.number} 集已下载，等待入库`
      if (next.airDate) return `第 ${next.number} 集 ${formatDate(next.airDate)}播出`
      return `第 ${next.number} 集还没有下载`
    }
    if (model.views.length > 0) {
      const have = model.views.filter((view) => view.status === 'library').length
      return have === model.views.length
        ? `全 ${model.views.length} 集已入库`
        : `已下载 ${have} / ${model.views.length} 集`
    }
    const subscription = model.subscription
    if (subscription) {
      const have = subscription.downloaded_episodes.length
      const total = subscription.total_episodes
      return total ? `已下载 ${have} / ${total} 集` : `已下载 ${have} 集`
    }
    return ''
  }
  if (model.kind === 'other' && model.subscription) {
    return `已在追更，${formatInterval(model.subscription.check_interval_secs)}巡检一次，下次 ${formatClock(model.subscription.next_check_at)}`
  }
  return ''
}

function heroMeta(model: HeroModel): string[] {
  const typeLabel =
    model.mediaType === 'tv'
      ? `剧集 · 第 ${model.season ?? 1} 季`
      : '电影'
  const meta = [typeLabel]
  if (model.info?.genres?.length) meta.push(model.info.genres.slice(0, 2).join(' · '))
  if (model.info?.year) meta.push(model.info.year)
  if (model.mediaType === 'tv') {
    if (model.views.length > 0) meta.push(`${model.views.length} 集`)
  } else {
    const runtime = formatRuntime(model.info?.runtime)
    if (runtime) meta.push(runtime)
  }
  return meta
}

const heroSlides = computed<HeroSlide[]>(() =>
  heroModels.value.map((model) => {
    const base: HeroSlide = {
      key: model.key,
      title: model.title,
      poster: imageUrl(model.info?.poster_path, 'w780'),
      backdrop: heroImageUrl(model.info?.backdrop_path),
      meta: heroMeta(model),
      line: model.info?.tagline || model.info?.overview || '',
      badges: releaseBadges(releaseNameOf(model.source, model.mediaType, model.id)).slice(0, 4),
      primaryLabel: '详情',
      secondaryLabel: '详情',
      note: heroNote(model),
      errorText: heroErrors.value[model.key] || undefined,
    }
    if (model.kind === 'tracking') {
      const subscription = model.subscription
      const state = subscription ? (heroCheck.value[subscription.id] ?? 'idle') : 'idle'
      return {
        ...base,
        primaryLabel: '立即巡检',
        primaryIcon: 'scan',
        primaryState: state,
        primaryLoadingText: '巡检中',
        primarySuccessText: '已巡检',
        primaryErrorText: '巡检失败',
        secondaryLabel: '全部剧集',
      }
    }
    if (model.kind === 'paused') {
      const subscription = model.subscription
      const state = subscription ? (heroResume.value[subscription.id] ?? 'idle') : 'idle'
      return {
        ...base,
        primaryLabel: '恢复追更',
        primaryIcon: 'play',
        primaryState: state,
        primaryLoadingText: '恢复中',
        primarySuccessText: '已恢复',
        primaryErrorText: '恢复失败',
        secondaryLabel: '全部剧集',
      }
    }
    if (model.kind === 'downloading') {
      return {
        ...base,
        primaryLabel: '查看下载',
        primaryIcon: 'down',
        secondaryLabel: '详情',
      }
    }
    if (model.kind === 'library') {
      return {
        ...base,
        primaryLabel: '查看影片',
        primaryIcon: 'play',
        secondaryLabel: '找其他版本',
      }
    }
    const push = heroPush.value[model.key]
    return {
      ...base,
      primaryLabel: '推送最佳片源',
      primaryIcon: 'get',
      primaryState: push?.state ?? 'idle',
      primaryLoadingText: push?.loadingText ?? '比较片源中',
      primarySuccessText: '已推送',
      primaryErrorText: push?.errorText ?? '推送失败',
      primaryDisabled: push?.state === 'success',
      secondaryLabel: '详情',
    }
  }),
)

const currentHero = computed<HeroModel | null>(
  () => heroModels.value[heroIndex.value] ?? null,
)

watch(
  heroModels,
  (models) => {
    if (heroIndex.value >= models.length) heroIndex.value = 0
  },
  { immediate: true },
)

watch(
  [heroIndex, () => currentHero.value?.info?.poster_path],
  () => {
    const model = currentHero.value
    setPageAmbient('home', ambientImageUrl(model?.info?.poster_path))
  },
  { immediate: true },
)

// ---- 各区块状态 ------------------------------------------------------------

const allLoaded = computed(
  () => downloadsLoaded.value && transfersLoaded.value && subscriptionsLoaded.value,
)

const allFailed = computed(
  () =>
    !downloadsLoaded.value &&
    !transfersLoaded.value &&
    !subscriptionsLoaded.value &&
    !downloadsLoading.value &&
    !transfersLoading.value &&
    !subscriptionsLoading.value &&
    Boolean(downloadsError.value || transfersError.value || subscriptionsError.value),
)

const anyLoaded = computed(
  () => downloadsLoaded.value || transfersLoaded.value || subscriptionsLoaded.value,
)

const isEmptyHome = computed(
  () =>
    allLoaded.value &&
    downloads.value.length === 0 &&
    transfers.value.length === 0 &&
    subscriptions.value.length === 0,
)

const heroState = computed<AsyncMode>(() => {
  if (allFailed.value) return 'error'
  if (!anyLoaded.value) return 'loading'
  return 'ready'
})

const trackingState = computed<AsyncMode>(() => {
  if (subscriptionsLoaded.value) return 'ready'
  if (subscriptionsError.value) return 'error'
  return 'loading'
})

const useDownloadFallback = computed(
  () => !isSuperuser.value && transfersLoaded.value && transfers.value.length === 0,
)

const libraryTitle = computed(() =>
  useDownloadFallback.value ? '最近下载完成' : '最近入库',
)

const libraryState = computed<AsyncMode>(() => {
  if (useDownloadFallback.value) {
    if (downloadsLoaded.value) return 'ready'
    if (downloadsError.value) return 'error'
    return 'loading'
  }
  if (transfersLoaded.value) return 'ready'
  if (transfersError.value) return 'error'
  return 'loading'
})

const libraryErrorMessage = computed(() =>
  useDownloadFallback.value
    ? (downloadsError.value ?? '下载列表没有加载出来')
    : (transfersError.value ?? '入库记录没有加载出来'),
)

const waitState = computed<AsyncMode>(() => {
  if (subscriptionsLoaded.value) return 'ready'
  if (subscriptionsError.value) return 'error'
  return 'loading'
})

// ---- 正在追更 --------------------------------------------------------------

const trackingCards = computed<TrackingCard[]>(() => {
  const list = subscriptions.value
    .filter((subscription) => subscription.media_type === 'tv' && subscription.status !== 'completed')
    .sort((a, b) => {
      if (a.status !== b.status) return a.status === 'active' ? -1 : 1
      return a.next_check_at - b.next_check_at
    })
  const cards: TrackingCard[] = []
  for (const subscription of list) {
    const source = subscription.media_source
    const id = subscription.media_id
    const season = subscription.season ?? 1
    const info = infoFor(source, 'tv', id)
    const title = info?.title ?? subscription.title
    const views = buildViews(subscription, info, source, id, 'tv', season)
    let episodes: TrackingCard['episodes'] = views.map((view) => ({
      state:
        view.status === 'library'
          ? 'have'
          : view.status === 'downloading' || view.status === 'waiting'
            ? 'downloading'
            : 'pending',
      progress: view.progress,
    }))
    if (episodes.length === 0) {
      const fallback = viewsFromSubscription(subscription, source, id, season)
      if (fallback.length > 0) {
        episodes = fallback.map((view) => ({
          state:
            view.status === 'library'
              ? 'have'
              : view.status === 'downloading' || view.status === 'waiting'
                ? 'downloading'
                : 'pending',
          progress: view.progress,
        }))
      } else if (subscription.total_episodes && subscription.total_episodes > 0) {
        const total = Math.min(subscription.total_episodes, 60)
        episodes = Array.from({ length: total }, (_, index) => ({
          state: subscription.downloaded_episodes.includes(index + 1) ? 'have' : 'pending',
        }))
      }
    }
    let status = ''
    if (subscription.status === 'paused') status = '已暂停'
    else if (views.length > 0) {
      const next = nextPendingEpisode(views)
      if (!next) {
        const have = views.filter((view) => view.status === 'library').length
        status = have === views.length ? `全 ${views.length} 集已入库` : `已下载 ${have} / ${views.length} 集`
      } else if (next.status === 'downloading') {
        status =
          next.download?.status === 'paused'
            ? `第 ${next.number} 集已暂停 ${Math.round(next.progress)}%`
            : `第 ${next.number} 集下载中 ${Math.round(next.progress)}%`
      } else if (next.status === 'waiting') {
        status = `第 ${next.number} 集等待入库`
      } else if (next.airDate) {
        status = `第 ${next.number} 集 ${formatDate(next.airDate)}播出`
      } else {
        status = `第 ${next.number} 集还没有下载`
      }
    } else {
      const have = subscription.downloaded_episodes.length
      const total = subscription.total_episodes
      status = total ? `已下载 ${have} / ${total} 集` : `已下载 ${have} 集`
    }
    cards.push({
      key: `sub-${subscription.id}`,
      title,
      subtitle: status,
      backdrop: backdropUrl(info?.backdrop_path),
      episodes,
      paused: subscription.status === 'paused',
      detail: { source, id, mediaType: 'tv', title, season },
    })
  }
  return cards
})

// ---- 最近入库 / 最近下载完成 ----------------------------------------------

const libraryCards = computed<LibraryCard[]>(() => {
  const cards: LibraryCard[] = []
  const seen = new Set<string>()
  if (useDownloadFallback.value) {
    const completed = downloads.value
      .filter(
        (download) =>
          (download.status === 'completed' || download.status === 'seeding') &&
          download.media_source &&
          download.media_id,
      )
      .sort(
        (a, b) =>
          (b.completion_on ?? b.added_on ?? 0) - (a.completion_on ?? a.added_on ?? 0),
      )
    for (const download of completed) {
      const source = download.media_source
      const id = download.media_id
      if (!source || !id) continue
      const type: MediaKind = download.media_type === 'tv' ? 'tv' : 'movie'
      const key = mediaKey(source, type, id)
      if (seen.has(key)) continue
      seen.add(key)
      const info = infoFor(source, type, id)
      const title = info?.title ?? download.title
      const date = download.completion_on ?? download.added_on
      const episode = download.media_type === 'tv' ? '剧集' : '电影'
      cards.push({
        key,
        title,
        subtitle: `${episode} · ${date ? formatDate(date) : '—'}`,
        poster: posterUrl(info?.poster_path),
        detail: {
          source,
          id,
          mediaType: type,
          title,
          season: type === 'tv' ? (download.season ?? 1) : null,
        },
      })
      if (cards.length >= 6) break
    }
    return cards
  }

  const list = [...transfers.value]
    .filter((transfer) => transfer.status === 'completed')
    .sort((a, b) => b.updated_at - a.updated_at)
  for (const transfer of list) {
    const source = transfer.media_source
    const id = transfer.media_id
    if (!source || !id) continue
    const type = transferType(transfer)
    const key = mediaKey(source, type, id)
    if (seen.has(key)) continue
    seen.add(key)
    const info = infoFor(source, type, id)
    const title = info?.title ?? transfer.title ?? '未知影片'
    const episode = transfer.episode !== null ? `第 ${transfer.episode} 集` : '电影'
    cards.push({
      key,
      title,
      subtitle: `${episode} · ${formatMoment(transfer.updated_at)}`,
      poster: posterUrl(info?.poster_path),
      detail: {
        source,
        id,
        mediaType: type,
        title,
        season: type === 'tv' ? (transfer.season ?? 1) : null,
      },
    })
    if (cards.length >= 6) break
  }
  return cards
})

// ---- 等待片源 --------------------------------------------------------------

const waitCards = computed<WaitCard[]>(() => {
  const cards: WaitCard[] = []
  for (const subscription of subscriptions.value) {
    if (subscription.media_type !== 'movie' || subscription.status !== 'active') continue
    const source = subscription.media_source
    const id = subscription.media_id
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
    const info = infoFor(source, 'movie', id)
    const title = info?.title ?? subscription.title
    const owner = users.value.find((entry) => entry.id === subscription.user_id)?.name
    const who = isSuperuser.value ? `${owner ?? '有人'}想看，` : ''
    const text = `${who}要求 ${formatRequirement(subscription.resolution_filter, subscription.quality_filter)}，下次巡检 ${formatClock(subscription.next_check_at)}`
    cards.push({
      key: `wait-${subscription.id}`,
      subId: subscription.id,
      title,
      text,
      backdrop: backdropUrl(info?.backdrop_path) ?? posterUrl(info?.poster_path),
      detail: { source, id, mediaType: 'movie', title, season: null },
    })
  }
  return cards
})

// ---- 交互 ------------------------------------------------------------------

function selectHero(index: number): void {
  heroIndex.value = index
  heroAnchor = 0
  heroProgress.value = 0
}

function jumpToSearch(model: HeroModel, episode?: number): void {
  const query: Record<string, string> = {}
  if (model.title) query.q = model.title
  query.source = model.source
  query.id = model.id
  query.type = model.mediaType
  if (model.mediaType === 'tv') {
    query.season = String(model.season ?? 1)
    if (episode !== undefined) query.episode = String(episode)
  }
  void router.push({ name: 'search', query })
}

async function inspectHero(model: HeroModel): Promise<void> {
  const subscription = model.subscription
  if (!subscription) return
  heroErrors.value[model.key] = ''
  heroCheck.value[subscription.id] = 'loading'
  try {
    await subscriptionsApi.check(subscription.id)
    heroCheck.value[subscription.id] = 'success'
    await Promise.all([refreshSubscriptions(), refreshTransfers(), refreshDownloads()])
    later(() => {
      if (heroCheck.value[subscription.id] === 'success') {
        heroCheck.value[subscription.id] = 'idle'
      }
    }, 1500)
  } catch (error) {
    heroCheck.value[subscription.id] = 'error'
    heroErrors.value[model.key] = errorMessage(error, '巡检失败')
    later(() => {
      if (heroCheck.value[subscription.id] === 'error') {
        heroCheck.value[subscription.id] = 'idle'
        heroErrors.value[model.key] = ''
      }
    }, 2000)
  }
}

async function resumeHero(model: HeroModel): Promise<void> {
  const subscription = model.subscription
  if (!subscription) return
  heroErrors.value[model.key] = ''
  heroResume.value[subscription.id] = 'loading'
  try {
    await subscriptionsApi.resume(subscription.id)
    heroResume.value[subscription.id] = 'success'
    await refreshSubscriptions()
    later(() => {
      if (heroResume.value[subscription.id] === 'success') {
        heroResume.value[subscription.id] = 'idle'
      }
    }, 1500)
  } catch (error) {
    heroResume.value[subscription.id] = 'error'
    heroErrors.value[model.key] = errorMessage(error, '恢复失败')
    later(() => {
      if (heroResume.value[subscription.id] === 'error') {
        heroResume.value[subscription.id] = 'idle'
        heroErrors.value[model.key] = ''
      }
    }, 2000)
  }
}

async function pushBestForHero(model: HeroModel): Promise<void> {
  if (heroPush.value[model.key]?.state === 'loading' || heroPush.value[model.key]?.state === 'success') {
    return
  }
  heroErrors.value[model.key] = ''
  const subscription = model.subscription
  const profileId = subscription?.priority_profile_id ?? null
  const profileName =
    (profileId !== null
      ? profiles.value.find((profile) => profile.id === profileId)?.name
      : profiles.value.find((profile) => profile.is_default)?.name) ?? '默认方案'
  const episode =
    model.mediaType === 'tv'
      ? (nextPendingEpisode(model.views)?.number ?? (subscription?.downloaded_episodes.length ?? 0) + 1)
      : null
  heroPush.value[model.key] = {
    state: 'loading',
    loadingText: '比较片源中',
    errorText: '推送失败',
  }
  try {
    const result = await searchMediaSources(model.source, model.id, {
      mediaType: model.mediaType,
      season: model.mediaType === 'tv' ? (model.season ?? 1) : null,
      profileId,
    })
    const best = bestSource(result)
    if (!best || !best.torrent_info) {
      heroPush.value[model.key] = {
        state: 'error',
        loadingText: '比较片源中',
        errorText: '没有符合方案的片源',
      }
      heroErrors.value[model.key] = `没有找到符合方案「${profileName}」的片源`
      later(() => {
        if (heroPush.value[model.key]?.state === 'error') {
          heroPush.value[model.key] = {
            state: 'idle',
            loadingText: '比较片源中',
            errorText: '推送失败',
          }
          heroErrors.value[model.key] = ''
        }
      }, 2000)
      return
    }
    heroPush.value[model.key] = {
      state: 'loading',
      loadingText: '推送中',
      errorText: '推送失败',
    }
    const payload = buildDownloadRequest(best, {
      mediaType: model.mediaType,
      mediaSource: model.source,
      mediaId: model.id,
      season: model.mediaType === 'tv' ? (model.season ?? 1) : null,
      episode,
      downloaderId: subscription?.downloader_id ?? null,
      savePath: subscription?.save_path ?? null,
    })
    if (!payload) throw new Error('这个片源没有下载地址')
    await downloadsApi.create(payload)
    heroPush.value[model.key] = {
      state: 'success',
      loadingText: '推送中',
      errorText: '推送失败',
    }
    void refreshDownloads()
  } catch (error) {
    heroPush.value[model.key] = {
      state: 'error',
      loadingText: '比较片源中',
      errorText: '推送失败',
    }
    heroErrors.value[model.key] = errorMessage(error, '推送失败')
    later(() => {
      if (heroPush.value[model.key]?.state === 'error') {
        heroPush.value[model.key] = {
          state: 'idle',
          loadingText: '比较片源中',
          errorText: '推送失败',
        }
        heroErrors.value[model.key] = ''
      }
    }, 2000)
  }
}

function onHeroPrimary(): void {
  const model = currentHero.value
  if (!model) return
  if (model.kind === 'tracking') void inspectHero(model)
  else if (model.kind === 'paused') void resumeHero(model)
  else if (model.kind === 'downloading') void router.push({ name: 'transfer' })
  else if (model.kind === 'library') openDetail(model.detail)
  else void pushBestForHero(model)
}

function onHeroSecondary(): void {
  const model = currentHero.value
  if (!model) return
  if (model.kind === 'library') jumpToSearch(model)
  else openDetail(model.detail)
}

function openTracking(card: TrackingCard): void {
  openDetail(card.detail)
}

function openLibrary(card: LibraryCard): void {
  openDetail(card.detail)
}

function openWait(card: WaitCard): void {
  openDetail(card.detail)
}

async function inspectWait(card: WaitCard): Promise<void> {
  waitErrors.value[card.subId] = ''
  waitCheck.value[card.subId] = 'loading'
  try {
    await subscriptionsApi.check(card.subId)
    waitCheck.value[card.subId] = 'success'
    await Promise.all([refreshSubscriptions(), refreshTransfers(), refreshDownloads()])
    later(() => {
      if (waitCheck.value[card.subId] === 'success') {
        waitCheck.value[card.subId] = 'idle'
      }
    }, 1500)
  } catch (error) {
    waitCheck.value[card.subId] = 'error'
    waitErrors.value[card.subId] = errorMessage(error, '巡检失败')
    later(() => {
      if (waitCheck.value[card.subId] === 'error') {
        waitCheck.value[card.subId] = 'idle'
        waitErrors.value[card.subId] = ''
      }
    }, 2000)
  }
}

function retryHero(): void {
  void Promise.all([refreshDownloads(), refreshTransfers(), refreshSubscriptions()])
}

function retryLibrary(): void {
  if (useDownloadFallback.value) void refreshDownloads()
  else void refreshTransfers()
}

function retryTracking(): void {
  void refreshSubscriptions()
}

function retryWait(): void {
  void refreshSubscriptions()
}

function submitEmptySearch(): void {
  const query = emptyQuery.value.trim()
  if (!query) return
  void router.push({ name: 'search', query: { q: query } })
}

function goControl(): void {
  void router.push({ name: 'control' })
}

// ---- 大图轮播 --------------------------------------------------------------

function heroTick(now: number): void {
  heroRaf = requestAnimationFrame(heroTick)
  const count = heroModels.value.length
  const paused =
    count < 2 ||
    detailOpen.value ||
    document.hidden ||
    (scrollEl?.scrollTop ?? 0) > 300 ||
    prefersReducedMotion()
  if (paused) {
    heroAnchor = 0
    return
  }
  if (!heroAnchor) heroAnchor = now
  const progress = (now - heroAnchor) / 11000
  if (progress >= 1) {
    heroAnchor = now
    selectHero((heroIndex.value + 1) % count)
  } else {
    heroProgress.value = progress
  }
}

onMounted(() => {
  scrollEl = homeRef.value?.closest('.scroll') as HTMLElement | null
  heroRaf = requestAnimationFrame(heroTick)
})

onBeforeUnmount(() => {
  cancelAnimationFrame(heroRaf)
  for (const id of timers) window.clearTimeout(id)
  timers.clear()
})
</script>

<template>
  <div ref="homeRef" class="home-page">
    <template v-if="isEmptyHome">
      <section class="home-empty">
        <span class="home-empty-icon" aria-hidden="true">
          <Icon name="film" />
        </span>
        <h1>{{ isSuperuser ? '还没有影片' : '开始找片' }}</h1>
        <p v-if="isSuperuser">
          先到控制中心添加站点和下载器，再搜索片名或加入追更。
        </p>
        <p v-else>搜索片名，找到片源后推送到下载器。</p>
        <form class="home-search" role="search" @submit.prevent="submitEmptySearch">
          <Icon name="search" />
          <input
            v-model="emptyQuery"
            type="search"
            placeholder="搜索片名，或直接粘贴种子名"
            aria-label="搜索片源"
            autocomplete="off"
            autocapitalize="off"
            spellcheck="false"
          />
          <AppButton label="搜索片源" variant="pri" type="submit" :disabled="!emptyQuery.trim()" />
        </form>
        <div class="home-empty-actions">
          <AppButton
            v-if="isSuperuser"
            label="前往控制中心"
            variant="sec"
            icon="ctrl"
            @click="goControl"
          />
          <span class="t3 phone:hidden">也可以按 {{ PALETTE_KEY }} 打开命令面板</span>
        </div>
      </section>
    </template>

    <template v-else>
      <AsyncState
        :state="heroState"
        skeleton="detail"
        loading-title="正在加载首页"
        error-title="首页内容没有加载出来"
        error-message="下载、入库与追更列表都没有加载出来。检查引擎连接后再试。"
        @retry="retryHero"
      >
        <HeroStage
          v-if="heroSlides.length > 0"
          :slides="heroSlides"
          :active-index="heroIndex"
          :progress="heroProgress"
          @select="selectHero"
          @primary="onHeroPrimary"
          @secondary="onHeroSecondary"
        />
      </AsyncState>

      <section class="dkh" :class="{ over: heroSlides.length > 0 }">
        <div class="hx sh">
          <h2>正在追更</h2>
        </div>
        <AsyncState
          :state="trackingState"
          skeleton="cards"
          :rows="3"
          loading-title="正在加载追更"
          error-title="追更列表没有加载出来"
          :error-message="subscriptionsError ?? undefined"
          @retry="retryTracking"
        >
          <div v-if="trackingCards.length > 0" class="rowx">
            <WideCard
              v-for="card in trackingCards"
              :key="card.key"
              :title="card.title"
              :subtitle="card.subtitle"
              :src="card.backdrop"
              :alt="card.title"
              :episodes="card.episodes"
              :paused="card.paused"
              @click="openTracking(card)"
            />
          </div>
          <p v-else class="home-inline-empty">还没有正在追更的剧集</p>
        </AsyncState>
      </section>

      <section class="sct wrap">
        <div class="sh">
          <h2>{{ libraryTitle }}</h2>
        </div>
        <AsyncState
          :state="libraryState"
          skeleton="cards"
          :rows="6"
          loading-title="正在加载入库记录"
          :error-title="libraryTitle + '没有加载出来'"
          :error-message="libraryErrorMessage"
          @retry="retryLibrary"
        >
          <div v-if="libraryCards.length > 0" class="wall">
            <PosterCard
              v-for="card in libraryCards"
              :key="card.key"
              :title="card.title"
              :subtitle="card.subtitle"
              :src="card.poster"
              :alt="card.title"
              @click="openLibrary(card)"
            />
          </div>
          <p v-else class="home-inline-empty">
            {{ useDownloadFallback ? '还没有下载完成的影片' : '还没有入库的影片' }}
          </p>
        </AsyncState>
      </section>

      <section v-if="waitCards.length > 0" class="sct wrap">
        <div class="sh">
          <h2>等待片源</h2>
        </div>
        <AsyncState
          :state="waitState"
          skeleton="cards"
          :rows="2"
          loading-title="正在加载等待片源"
          error-title="等待片源没有加载出来"
          :error-message="subscriptionsError ?? undefined"
          @retry="retryWait"
        >
          <div class="wait">
            <article
              v-for="card in waitCards"
              :key="card.key"
              class="wc"
              tabindex="0"
              role="button"
              :aria-label="`${card.title}，查看详情`"
              @click="openWait(card)"
              @keydown.enter.prevent="openWait(card)"
              @keydown.space.prevent="openWait(card)"
            >
              <img
                v-if="card.backdrop"
                :src="card.backdrop"
                alt=""
                crossorigin="anonymous"
                loading="lazy"
                decoding="async"
              />
              <div class="sc" aria-hidden="true"></div>
              <div class="in">
                <b class="wc-title">{{ card.title }}</b>
                <span>{{ card.text }}</span>
                <span v-if="waitErrors[card.subId]" class="wc-error" role="alert">
                  {{ waitErrors[card.subId] }}
                </span>
                <AppButton
                  label="立即巡检"
                  variant="sec"
                  size="sm"
                  icon="scan"
                  :state="waitCheck[card.subId] ?? 'idle'"
                  loading-text="巡检中"
                  success-text="已巡检"
                  error-text="巡检失败"
                  @click.stop="inspectWait(card)"
                  @keydown.stop
                />
              </div>
            </article>
          </div>
        </AsyncState>
      </section>
    </template>
  </div>
</template>
