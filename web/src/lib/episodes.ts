/**
 * 分集状态判定（接口对照 §3.2）。
 *
 * 按顺序判断，满足即停：
 * 1. 入库记录里有同一部、同一季、同一集且状态是 completed → 已入库；
 * 2. 下载列表里有同一部、同一季，episodes 包含这一集且没有完成 → 下载中；
 * 3. downloaded_episodes 包含这一集 → 已下载，等待入库（进度 100%）；
 * 4. 播出日期已过 → 已播出但没有入库；
 * 5. 其他 → 未播出。
 *
 * 豆瓣来源的剧没有分集接口，只显示 downloaded_episodes 和 total_episodes，不显示日期。
 */

import { mediaApi } from '../api/client'
import type {
  DownloadStatus,
  EpisodeInfo,
  LiveDownload,
  SeasonInfo,
  SubscriptionRecord,
  TransferRecord,
} from '../api/types'

export type EpisodeStatus = 'library' | 'downloading' | 'waiting' | 'aired' | 'upcoming'

export interface EpisodeView {
  number: number
  title: string
  /** TMDB 播出日期（YYYY-MM-DD）；豆瓣剧为 null。 */
  airDate: string | null
  status: EpisodeStatus
  /** 0..100 */
  progress: number
  download: LiveDownload | null
  /** 给读屏和列表用的状态文字。 */
  label: string
}

export interface EpisodeResolveContext {
  mediaSource: string
  mediaId: string
  season: number | null
  transfers: readonly TransferRecord[]
  downloads: readonly LiveDownload[]
  subscription: SubscriptionRecord | null
  now?: number
}

const ACTIVE_DOWNLOAD_STATUSES: readonly DownloadStatus[] = ['queued', 'downloading', 'paused']

export function isActiveDownload(status: DownloadStatus): boolean {
  return ACTIVE_DOWNLOAD_STATUSES.includes(status)
}

/** 解析下载任务的 episodes 文本（后端写入逗号分隔的集号，兼容区间与 E01 写法）。 */
export function parseEpisodeList(text: string | null | undefined): number[] {
  if (!text) return []
  const numbers = new Set<number>()
  const normalized = text.replace(/[Ee](\d{1,4})/g, ' $1 ')
  for (const token of normalized.split(/[\s,，;；、]+/)) {
    if (!token) continue
    const range = /^(\d{1,4})\s*[-~–—]\s*(\d{1,4})$/.exec(token)
    if (range) {
      const start = Number(range[1])
      const end = Number(range[2])
      if (Number.isFinite(start) && Number.isFinite(end)) {
        const from = Math.min(start, end)
        const to = Math.max(start, end)
        for (let n = from; n <= to && n - from < 500; n += 1) numbers.add(n)
      }
      continue
    }
    if (/^\d{1,4}$/.test(token)) numbers.add(Number(token))
  }
  return [...numbers].sort((a, b) => a - b)
}

/** 下载任务标题里的集号摘要：`1,2` → `第 1、2 集`。 */
export function episodeText(text: string | null | undefined): string {
  const list = parseEpisodeList(text)
  if (list.length === 0) return ''
  if (list.length === 1) return `第 ${list[0]} 集`
  return `第 ${list.join('、')} 集`
}

function sameMedia(
  record: { media_source: string | null; media_id: string | null },
  source: string,
  id: string,
): boolean {
  return record.media_source === source && record.media_id === id
}

function seasonMatches(source: string, recordSeason: number | null, season: number | null): boolean {
  if (season === null) return recordSeason === null || recordSeason === undefined
  if (recordSeason === season) return true
  // 豆瓣没有季的概念；记录里季号为空时按同一部剧处理。
  return source === 'douban' && (recordSeason === null || recordSeason === undefined)
}

export function completedTransferFor(
  ctx: Pick<EpisodeResolveContext, 'mediaSource' | 'mediaId' | 'season' | 'transfers'>,
  episode: number,
): TransferRecord | null {
  for (const transfer of ctx.transfers) {
    if (transfer.status !== 'completed') continue
    if (!sameMedia(transfer, ctx.mediaSource, ctx.mediaId)) continue
    if (transfer.media_type !== null && transfer.media_type !== 'tv') continue
    if (!seasonMatches(ctx.mediaSource, transfer.season, ctx.season)) continue
    if (transfer.episode !== episode) continue
    return transfer
  }
  return null
}

export function activeDownloadFor(
  ctx: Pick<EpisodeResolveContext, 'mediaSource' | 'mediaId' | 'season' | 'downloads'>,
  episode: number,
): LiveDownload | null {
  for (const download of ctx.downloads) {
    if (!isActiveDownload(download.status)) continue
    if (!sameMedia(download, ctx.mediaSource, ctx.mediaId)) continue
    if (!seasonMatches(ctx.mediaSource, download.season, ctx.season)) continue
    if (!parseEpisodeList(download.episodes).includes(episode)) continue
    return download
  }
  return null
}

function parseAirTime(airDate: string | null | undefined): number | null {
  if (!airDate) return null
  const match = /^(\d{4})-(\d{2})-(\d{2})/.exec(airDate)
  if (match) {
    const time = new Date(Number(match[1]), Number(match[2]) - 1, Number(match[3])).getTime()
    return Number.isNaN(time) ? null : time
  }
  const time = Date.parse(airDate)
  return Number.isNaN(time) ? null : time
}

export function isAired(airDate: string | null | undefined, now = Date.now()): boolean {
  const time = parseAirTime(airDate)
  return time !== null && time <= now
}

function progressOf(download: LiveDownload | null): number {
  if (!download) return 0
  const value = download.progress <= 1 ? download.progress * 100 : download.progress
  return Math.min(100, Math.max(0, value))
}

export function episodeLabel(status: EpisodeStatus, progress: number, paused = false): string {
  if (status === 'library') return '已入库'
  if (status === 'downloading') {
    return paused ? '已暂停' : `下载中 ${Math.round(progress)}%`
  }
  if (status === 'waiting') return '已下载，等待入库'
  if (status === 'aired') return '已播出，还没有入库'
  return '未播出'
}

/** 按 §3.2 的 5 步顺序判定一集的状态。 */
export function resolveEpisodeStatus(
  ctx: EpisodeResolveContext,
  episode: number,
  airDate: string | null,
): EpisodeView {
  const title = ''
  const base = { number: episode, title, airDate }

  if (completedTransferFor(ctx, episode)) {
    return {
      ...base,
      status: 'library',
      progress: 100,
      download: null,
      label: '已入库',
    }
  }

  const download = activeDownloadFor(ctx, episode)
  if (download) {
    const progress = progressOf(download)
    return {
      ...base,
      status: 'downloading',
      progress,
      download,
      label: episodeLabel('downloading', progress, download.status === 'paused'),
    }
  }

  // 做种中说明下载已经完成，只是入库记录还没写进 downloaded_episodes。
  const seeding = ctx.downloads.find(
    (download) =>
      download.status === 'seeding' &&
      sameMedia(download, ctx.mediaSource, ctx.mediaId) &&
      seasonMatches(ctx.mediaSource, download.season, ctx.season) &&
      parseEpisodeList(download.episodes).includes(episode),
  )
  if (seeding || ctx.subscription?.downloaded_episodes.includes(episode)) {
    return {
      ...base,
      status: 'waiting',
      progress: 100,
      download: seeding ?? null,
      label: '已下载，等待入库',
    }
  }

  const now = ctx.now ?? Date.now()
  if (isAired(airDate, now)) {
    return {
      ...base,
      status: 'aired',
      progress: 0,
      download: null,
      label: '已播出，还没有入库',
    }
  }

  return {
    ...base,
    status: 'upcoming',
    progress: 0,
    download: null,
    label: '未播出',
  }
}

/** 用 TMDB 分集列表 + 入库记录 + 下载列表得到整季状态。 */
export function buildEpisodeViews(
  episodes: readonly EpisodeInfo[],
  ctx: EpisodeResolveContext,
): EpisodeView[] {
  return episodes.map((episode, index) => {
    const number = episode.episode_number ?? index + 1
    const view = resolveEpisodeStatus(ctx, number, episode.air_date ?? null)
    return {
      ...view,
      title: episode.name || `第 ${number} 集`,
    }
  })
}

/** 豆瓣来源没有分集接口：只用 downloaded_episodes / total_episodes 拼出集号。 */
export function buildDoubanEpisodeViews(
  ctx: EpisodeResolveContext,
  subscription: SubscriptionRecord | null,
): EpisodeView[] {
  const total =
    subscription?.total_episodes ??
    (subscription && subscription.downloaded_episodes.length > 0
      ? Math.max(...subscription.downloaded_episodes)
      : 0)
  if (!subscription || total <= 0) return []
  const count = Math.min(total, 500)
  const views: EpisodeView[] = []
  for (let number = 1; number <= count; number += 1) {
    const view = resolveEpisodeStatus(ctx, number, null)
    const label = view.status === 'upcoming' ? '还没有下载' : view.label
    views.push({
      ...view,
      title: `第 ${number} 集`,
      airDate: null,
      label,
    })
  }
  return views
}

/** 第一部还没入库/没在下载/没等待入库的集，用于首页大图的小字和详情抽屉。 */
export function nextPendingEpisode(views: readonly EpisodeView[]): EpisodeView | null {
  return views.find((view) => view.status !== 'library') ?? null
}

export function seasonProgress(views: readonly EpisodeView[]): {
  have: number
  total: number
} {
  return {
    have: views.filter((view) => view.status === 'library').length,
    total: views.length,
  }
}

/** 豆瓣剧：已下载 / 总集数（不显示日期）。 */
export function doubanProgress(subscription: SubscriptionRecord | null): string {
  if (!subscription) return ''
  const have = subscription.downloaded_episodes.length
  const total = subscription.total_episodes ?? 0
  return total > 0 ? `已下载 ${have} / ${total} 集` : `已下载 ${have} 集`
}

// ---- TMDB 季详情内存缓存（5 分钟） -----------------------------------------

interface SeasonCacheEntry {
  data: SeasonInfo | null
  at: number
}

const SEASON_TTL_MS = 5 * 60 * 1000
const NEGATIVE_TTL_MS = 60 * 1000
const seasonCache = new Map<string, SeasonCacheEntry>()
const seasonInFlight = new Map<string, Promise<SeasonInfo | null>>()
let seasonCacheEpoch = 0

export async function getSeasonDetail(
  tmdbId: string | number | null | undefined,
  season: number,
  options: { force?: boolean; signal?: AbortSignal } = {},
): Promise<SeasonInfo | null> {
  if (options.signal?.aborted) return null
  if (tmdbId === null || tmdbId === undefined || String(tmdbId).trim() === '') return null
  const key = `${tmdbId}:${season}`
  const cached = seasonCache.get(key)
  if (cached && !options.force) {
    const ttl = cached.data ? SEASON_TTL_MS : NEGATIVE_TTL_MS
    if (Date.now() - cached.at < ttl) return cached.data
  }
  const existing = options.signal ? undefined : seasonInFlight.get(key)
  if (existing) return existing
  const epoch = seasonCacheEpoch
  const task = (async (): Promise<SeasonInfo | null> => {
    try {
      const data = await mediaApi.tmdbSeasonDetail(tmdbId, season, { signal: options.signal })
      if (epoch !== seasonCacheEpoch || options.signal?.aborted) return null
      seasonCache.set(key, { data, at: Date.now() })
      return data
    } catch {
      if (epoch !== seasonCacheEpoch || options.signal?.aborted) return null
      seasonCache.set(key, { data: null, at: Date.now() })
      return null
    }
  })()
  if (options.signal) return task
  seasonInFlight.set(key, task)
  void task
    .finally(() => {
      if (seasonInFlight.get(key) === task) seasonInFlight.delete(key)
    })
    .catch(() => undefined)
  return task
}

export function clearSeasonCache(): void {
  seasonCacheEpoch += 1
  seasonCache.clear()
  seasonInFlight.clear()
}
