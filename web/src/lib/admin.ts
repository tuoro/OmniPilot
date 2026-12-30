/**
 * 后台管理分区的纯函数与标签：不包含请求逻辑。
 */

import type { DownloaderKind, MediaServerKind } from '../api/types'

export function downloaderKindLabel(kind: DownloaderKind): string {
  switch (kind) {
    case 'qbittorrent':
      return 'qBittorrent'
    case 'transmission':
      return 'Transmission'
    default:
      return kind
  }
}

export function mediaServerKindLabel(kind: MediaServerKind): string {
  switch (kind) {
    case 'plex':
      return 'Plex'
    case 'emby':
      return 'Emby'
    case 'jellyfin':
      return 'Jellyfin'
    default:
      return kind
  }
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

/** 后端脱敏后可能出现 REDACTED；这类值绝不能回填或回传。 */
export function isRedactedText(value: string): boolean {
  return value.toUpperCase().includes('REDACTED')
}

/** 从脱敏配置对象里读取可回填的字符串；脱敏值或非字符串返回空串。 */
export function configString(config: unknown, key: string): string {
  if (!isRecord(config)) return ''
  const value = config[key]
  if (typeof value !== 'string') return ''
  return isRedactedText(value) ? '' : value
}

/** 判断脱敏配置里是否已经存在某个键（不管值是否被脱敏）。 */
export function configHasKey(config: unknown, key: string): boolean {
  return isRecord(config) && key in config
}

export function optionalTrimmed(value: string): string | undefined {
  const trimmed = value.trim()
  return trimmed.length > 0 ? trimmed : undefined
}
