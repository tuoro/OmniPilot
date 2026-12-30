/**
 * 影片资料缓存（接口对照 §3.1）。
 *
 * - 键：`${source}:${mediaType}:${id}`；
 * - 内存 + localStorage 双层缓存，7 天 TTL，过期后重新拉取并覆盖；
 * - 同键并发去重；全局最多 4 个在途请求，其余排队；
 * - 识别失败 / 没有编号 / 不支持的媒体类型直接返回 null，交给占位图；
 * - 404/422 等确定性失败只做 5 分钟内存负缓存，不写 localStorage，不缓存网络抖动。
 */

import { isNotFound, isValidationError, mediaApi } from '../api/client'
import type { MediaInfo, MediaType } from '../api/types'

export const MEDIA_CACHE_TTL_MS = 7 * 24 * 60 * 60 * 1000
export const MEDIA_CACHE_MAX_CONCURRENCY = 4
const NEGATIVE_TTL_MS = 5 * 60 * 1000
const STORAGE_PREFIX = 'omnipilot.media.'

type CacheableMediaType = 'movie' | 'tv' | 'unknown'

interface NormalizedMediaKey {
  key: string
  source: string
  mediaType: CacheableMediaType
  id: string
}

interface MemoryEntry {
  data: MediaInfo | null
  expiresAt: number
}

interface StoredEntry {
  savedAt: number
  data: MediaInfo
}

const memory = new Map<string, MemoryEntry>()
const inFlight = new Map<string, Promise<MediaInfo | null>>()
const waiters: (() => void)[] = []
let activeRequests = 0
let cacheEpoch = 0

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isMediaInfo(value: unknown): value is MediaInfo {
  if (!isRecord(value)) return false
  return (
    typeof value.type === 'string' &&
    typeof value.title === 'string' &&
    typeof value.source === 'string'
  )
}

function normalizeMediaType(value: string | null | undefined): CacheableMediaType | null {
  const raw = typeof value === 'string' ? value.trim().toLowerCase() : ''
  if (raw === 'tv') return 'tv'
  if (raw === 'movie') return 'movie'
  if (raw === '' || raw === 'unknown') return 'unknown'
  return null
}

function normalizeMediaKey(
  source: string | null | undefined,
  mediaType: MediaType | string | null | undefined,
  id: string | number | null | undefined,
): NormalizedMediaKey | null {
  const sourceText = typeof source === 'string' ? source.trim().toLowerCase() : ''
  let idText = ''
  if (typeof id === 'number') {
    if (Number.isFinite(id) && id > 0) idText = String(id)
  } else if (typeof id === 'string') {
    idText = id.trim()
  }
  if (!sourceText || !idText) return null
  const type = normalizeMediaType(mediaType)
  if (!type) return null
  return { key: `${sourceText}:${type}:${idText}`, source: sourceText, mediaType: type, id: idText }
}

/** 生成缓存键；缺少来源/编号或类型不可缓存时返回 null。 */
export function mediaCacheKey(
  source: string | null | undefined,
  mediaType: MediaType | string | null | undefined,
  id: string | number | null | undefined,
): string | null {
  return normalizeMediaKey(source, mediaType, id)?.key ?? null
}

function readStoredEntry(key: string): StoredEntry | null {
  if (typeof localStorage === 'undefined') return null
  const storageKey = `${STORAGE_PREFIX}${key}`
  try {
    const raw = localStorage.getItem(storageKey)
    if (!raw) return null
    const parsed: unknown = JSON.parse(raw)
    if (
      !isRecord(parsed) ||
      typeof parsed.savedAt !== 'number' ||
      !Number.isFinite(parsed.savedAt) ||
      !isMediaInfo(parsed.data)
    ) {
      localStorage.removeItem(storageKey)
      return null
    }
    if (Date.now() - parsed.savedAt >= MEDIA_CACHE_TTL_MS) {
      localStorage.removeItem(storageKey)
      return null
    }
    return { savedAt: parsed.savedAt, data: parsed.data }
  } catch {
    return null
  }
}

function writeStoredEntry(key: string, savedAt: number, data: MediaInfo): void {
  if (typeof localStorage === 'undefined') return
  try {
    localStorage.setItem(`${STORAGE_PREFIX}${key}`, JSON.stringify({ savedAt, data }))
  } catch {
    // 隐私模式或配额不足时仅保留内存缓存。
  }
}

/** 读取内存或 localStorage 中的缓存条目（含负缓存）；过期自动清除。 */
function readEntry(key: string): MemoryEntry | null {
  const now = Date.now()
  const cached = memory.get(key)
  if (cached) {
    if (cached.expiresAt > now) return cached
    memory.delete(key)
  }
  const stored = readStoredEntry(key)
  if (!stored) return null
  const entry: MemoryEntry = {
    data: stored.data,
    expiresAt: stored.savedAt + MEDIA_CACHE_TTL_MS,
  }
  if (entry.expiresAt <= now) {
    memory.delete(key)
    return null
  }
  memory.set(key, entry)
  return entry
}

/** 同步读取已有缓存（供首屏直接渲染），不触发网络请求；没有则返回 null。 */
export function peekMediaInfo(
  source: string | null | undefined,
  mediaType: MediaType | string | null | undefined,
  id: string | number | null | undefined,
): MediaInfo | null {
  const key = mediaCacheKey(source, mediaType, id)
  if (!key) return null
  return readEntry(key)?.data ?? null
}

function acquireSlot(): Promise<void> {
  if (activeRequests < MEDIA_CACHE_MAX_CONCURRENCY) {
    activeRequests += 1
    return Promise.resolve()
  }
  return new Promise<void>((resolve) => {
    waiters.push(() => {
      activeRequests += 1
      resolve()
    })
  })
}

function releaseSlot(): void {
  activeRequests = Math.max(0, activeRequests - 1)
  const next = waiters.shift()
  next?.()
}

/**
 * 获取影片资料：先查缓存；未命中时同键去重、全局最多 4 并发地请求
 * `GET /media/{source}/{id}?media_type=...`。失败或无效输入返回 null。
 */
export async function getMediaInfo(
  source: string | null | undefined,
  mediaType: MediaType | string | null | undefined,
  id: string | number | null | undefined,
  options: { signal?: AbortSignal } = {},
): Promise<MediaInfo | null> {
  if (options.signal?.aborted) return null
  const normalized = normalizeMediaKey(source, mediaType, id)
  if (!normalized) return null
  const { key, source: sourceText, mediaType: type, id: idText } = normalized

  const cached = readEntry(key)
  if (cached) return cached.data

  const existing = options.signal ? undefined : inFlight.get(key)
  if (existing) return existing

  const epoch = cacheEpoch
  const task = (async (): Promise<MediaInfo | null> => {
    await acquireSlot()
    try {
      if (epoch !== cacheEpoch || options.signal?.aborted) return null
      // 排队期间同键请求可能已经写入缓存。
      const queuedHit = readEntry(key)
      if (queuedHit) return queuedHit.data
      const data = await mediaApi.detail(sourceText, idText, type === 'unknown' ? null : type, {
        signal: options.signal,
      })
      if (epoch !== cacheEpoch || options.signal?.aborted) return null
      if (!isMediaInfo(data)) return null
      const savedAt = Date.now()
      memory.set(key, { data, expiresAt: savedAt + MEDIA_CACHE_TTL_MS })
      writeStoredEntry(key, savedAt, data)
      return data
    } catch (error) {
      if (epoch !== cacheEpoch || options.signal?.aborted) return null
      if (isNotFound(error) || isValidationError(error)) {
        memory.set(key, { data: null, expiresAt: Date.now() + NEGATIVE_TTL_MS })
      }
      return null
    } finally {
      releaseSlot()
    }
  })()

  if (options.signal) return task
  inFlight.set(key, task)
  try {
    return await task
  } finally {
    if (inFlight.get(key) === task) inFlight.delete(key)
  }
}

/** 清空内存与 localStorage 中的影片资料缓存。 */
export function clearMediaCache(): void {
  cacheEpoch += 1
  memory.clear()
  inFlight.clear()
  if (typeof localStorage === 'undefined') return
  try {
    const keys: string[] = []
    for (let index = 0; index < localStorage.length; index += 1) {
      const key = localStorage.key(index)
      if (key && key.startsWith(STORAGE_PREFIX)) keys.push(key)
    }
    for (const key of keys) localStorage.removeItem(key)
  } catch {
    // 存储不可用时忽略。
  }
}
