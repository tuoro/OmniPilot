/**
 * 全局影片详情抽屉状态。任意页面都可以通过 `openDetail()` 呼出。
 */

import { ref } from 'vue'
import type { MediaInfo, MediaType } from '../api/types'
import { ambientImageUrl } from '../lib/images'

export interface DetailTarget {
  source: string
  id: string
  mediaType: MediaType
  title?: string | null
  season?: number | null
  episode?: number | null
}

export const detailOpen = ref(false)
export const detailTarget = ref<DetailTarget | null>(null)
/** 每次打开/切换目标递增，供抽屉重新加载。 */
export const detailRevision = ref(0)

export function openDetail(target: DetailTarget): void {
  detailTarget.value = { ...target }
  detailOpen.value = true
  detailRevision.value += 1
}

export function closeDetail(): void {
  detailOpen.value = false
}

/** 登出 / 401 / 外壳卸载时彻底清空详情抽屉状态。 */
export function resetDetailState(): void {
  detailOpen.value = false
  detailTarget.value = null
  detailRevision.value += 1
}

export function isSameDetailTarget(
  a: DetailTarget | null,
  b: DetailTarget | null,
): boolean {
  if (!a || !b) return false
  return (
    a.source === b.source &&
    a.id === b.id &&
    a.mediaType === b.mediaType &&
    (a.season ?? null) === (b.season ?? null)
  )
}

/** 从影片资料推导详情目标；没有 TMDB/豆瓣编号时返回 null。 */
export function detailTargetFromMedia(
  info: MediaInfo,
  extra: { season?: number | null; title?: string | null } = {},
): DetailTarget | null {
  if (info.tmdb_id !== null) {
    return {
      source: 'tmdb',
      id: String(info.tmdb_id),
      mediaType: info.type,
      title: extra.title ?? info.title,
      season: extra.season ?? null,
    }
  }
  if (info.douban_id) {
    return {
      source: 'douban',
      id: info.douban_id,
      mediaType: info.type,
      title: extra.title ?? info.title,
      season: extra.season ?? null,
    }
  }
  return null
}

/** 背景光用海报小图（w92）。 */
export function ambientForMedia(info: MediaInfo | null): string | null {
  return info ? ambientImageUrl(info.poster_path) : null
}
