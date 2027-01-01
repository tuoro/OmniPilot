/**
 * 片源搜索与推送（详情抽屉与首页「推送最佳片源」共用）。
 * - 15 分钟内存缓存同一部影片（同季、同方案）的搜索结果；
 * - 最佳片源 = 后端已按方案过滤并按评分降序的结果第一条；
 * - 推送只传后端认识的字段，绝不夹带多余字段。
 */

import { searchApi } from '../api/client'
import type {
  DownloadCreateRequest,
  MediaType,
  MetaInfo,
  SearchContext,
  SearchMediaParams,
  TorrentInfo,
} from '../api/types'

export interface SourceSearchOptions {
  mediaType: MediaType
  season?: number | null
  profileId?: number | null
  force?: boolean
  signal?: AbortSignal
}

export interface SourceSearchResult {
  items: SearchContext[]
  total: number
  fetchedAt: number
  profileId: number | null
  season: number | null
}

export const SOURCE_SEARCH_TTL_MS = 15 * 60 * 1000
const cache = new Map<string, SourceSearchResult>()
const inFlight = new Map<string, Promise<SourceSearchResult>>()
let cacheEpoch = 0

export function sourceSearchKey(
  source: string,
  id: string,
  options: { mediaType: MediaType; season?: number | null; profileId?: number | null },
): string {
  return [
    source,
    id,
    options.mediaType,
    options.season ?? '',
    options.profileId ?? 'default',
  ].join(':')
}

export function peekSourceSearch(
  source: string,
  id: string,
  options: { mediaType: MediaType; season?: number | null; profileId?: number | null },
): SourceSearchResult | null {
  const key = sourceSearchKey(source, id, options)
  const entry = cache.get(key)
  if (!entry) return null
  if (Date.now() - entry.fetchedAt >= SOURCE_SEARCH_TTL_MS) {
    cache.delete(key)
    return null
  }
  return entry
}

function sortByScore(items: SearchContext[]): SearchContext[] {
  return [...items].sort((a, b) => {
    const scoreA = a.score_breakdown?.total ?? Number.NEGATIVE_INFINITY
    const scoreB = b.score_breakdown?.total ?? Number.NEGATIVE_INFINITY
    return scoreB - scoreA
  })
}

export async function searchMediaSources(
  source: string,
  id: string,
  options: SourceSearchOptions,
): Promise<SourceSearchResult> {
  const key = sourceSearchKey(source, id, options)
  if (options.signal?.aborted) throw new DOMException('请求已取消', 'AbortError')
  if (!options.force) {
    const cached = peekSourceSearch(source, id, options)
    if (cached) return cached
    const pending = options.signal ? undefined : inFlight.get(key)
    if (pending) return pending
  }
  const params: SearchMediaParams = {
    media_type: options.mediaType,
    season: options.mediaType === 'tv' ? (options.season ?? undefined) : undefined,
    profile_id: options.profileId ?? undefined,
    page: 1,
    page_size: 50,
    sort_by: 'score',
    sort_order: 'desc',
  }
  const epoch = cacheEpoch
  const task = (async (): Promise<SourceSearchResult> => {
    const page = await searchApi.media(source, id, params, { signal: options.signal })
    if (epoch !== cacheEpoch || options.signal?.aborted) {
      throw new DOMException('请求已取消', 'AbortError')
    }
    const result: SourceSearchResult = {
      items: sortByScore(page.items),
      total: page.total,
      fetchedAt: Date.now(),
      profileId: options.profileId ?? null,
      season: options.mediaType === 'tv' ? (options.season ?? null) : null,
    }
    cache.set(key, result)
    return result
  })()
  if (options.signal) return task
  inFlight.set(key, task)
  void task
    .finally(() => {
      if (inFlight.get(key) === task) inFlight.delete(key)
    })
    .catch(() => undefined)
  return task
}

export function clearSourceSearchCache(): void {
  cacheEpoch += 1
  cache.clear()
  inFlight.clear()
}

export function bestSource(result: SourceSearchResult | null): SearchContext | null {
  if (!result) return null
  return result.items.find((item) => item.torrent_info && item.score_breakdown) ?? result.items[0] ?? null
}

/** 从识别结果与种子标题提取画质徽章。 */
export function torrentBadges(item: SearchContext): string[] {
  return releaseBadges(
    item.torrent_info?.title ?? '',
    item.torrent_info?.description ?? '',
    item.meta_info,
  )
}

/** 从发布名提取画质徽章；有识别结果和副标题时一起参考。 */
export function releaseBadges(title: string, description = '', meta?: MetaInfo | null): string[] {
  const haystack = `${title} ${description}`.toLowerCase()
  const badges: string[] = []

  const pix = (meta?.resource_pix ?? '').toLowerCase()
  if (pix.includes('2160') || haystack.includes('2160p') || haystack.includes('4k')) {
    badges.push('4K')
  } else if (pix.includes('1080') || haystack.includes('1080p')) {
    badges.push('1080P')
  } else if (pix.includes('720') || haystack.includes('720p')) {
    badges.push('720P')
  }

  const typeText = `${meta?.resource_type ?? ''} ${title}`.toLowerCase()
  if (typeText.includes('remux')) badges.push('REMUX')
  else if (typeText.includes('bluray') || typeText.includes('blu-ray') || typeText.includes('bdrip')) {
    badges.push('BLU-RAY')
  } else if (typeText.includes('web-dl') || typeText.includes('webdl')) badges.push('WEB-DL')
  else if (typeText.includes('webrip') || typeText.includes('web-rip')) badges.push('WEBRIP')
  else if (typeText.includes('hdtv')) badges.push('HDTV')

  const effect = `${meta?.resource_effect ?? ''} ${title}`.toLowerCase()
  if (/\bdv\b|dovi|dolby[\s._-]?vision|杜比视界/.test(effect)) badges.push('DOLBY VISION')
  else if (effect.includes('hdr10+')) badges.push('HDR10+')
  else if (effect.includes('hdr')) badges.push('HDR')

  const audio = `${meta?.audio_encode ?? ''} ${title}`.toLowerCase()
  if (audio.includes('atmos')) badges.push('ATMOS')
  else if (/dts[\s._-]?hd/.test(audio)) badges.push('DTS-HD MA')

  if (/中字|中英|双语|简繁|简中|繁中/.test(haystack)) badges.push('中字')
  else if (haystack.includes('国语')) badges.push('国语')

  return badges
}

export interface PushTarget {
  mediaType: MediaType
  mediaSource?: string | null
  mediaId?: string | null
  season?: number | null
  episode?: number | null
  downloaderId?: number | null
  savePath?: string | null
}

/** 把一条搜索结果转成 `POST /downloads` 请求体；缺少下载地址时返回 null。 */
export function buildDownloadRequest(
  item: SearchContext,
  target: PushTarget,
): DownloadCreateRequest | null {
  const torrent: TorrentInfo | null = item.torrent_info
  const enclosure = torrent?.enclosure?.trim()
  if (!torrent || !enclosure) return null
  const isTv = target.mediaType === 'tv'
  const payload: DownloadCreateRequest = {
    enclosure,
    site_id: torrent.site ?? undefined,
    downloader_id: target.downloaderId ?? undefined,
    media_type: target.mediaType,
    media_source: target.mediaSource?.trim() || undefined,
    media_id: target.mediaId?.trim() || undefined,
    season: isTv ? (target.season ?? undefined) : undefined,
    episodes: isTv && target.episode !== null && target.episode !== undefined
      ? String(target.episode)
      : undefined,
    title: torrent.title ?? undefined,
    save_path: target.savePath ?? undefined,
  }
  return payload
}

/** 给「推送到 <下载器>」按钮找下载器名称。 */
export function downloaderLabel(
  downloaders: readonly { id: number; name: string; is_default: boolean }[],
  preferredId: number | null | undefined,
): string {
  if (preferredId !== null && preferredId !== undefined) {
    const preferred = downloaders.find((entry) => entry.id === preferredId)
    if (preferred) return preferred.name
  }
  const fallback = downloaders.find((entry) => entry.is_default) ?? downloaders[0]
  return fallback?.name ?? ''
}
