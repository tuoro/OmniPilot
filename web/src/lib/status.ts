/**
 * 后端代码到界面文字的对照（接口对照 §5）。
 */

import type { SubscriptionCheckResult, TransferMode } from '../api/types'

const RESOLUTION_LABELS: Record<string, string> = {
  '2160p': '4K',
  '2160': '4K',
  '4k': '4K',
  '1080p': '1080p',
  '1080': '1080p',
  '720p': '720p',
  '720': '720p',
  sd: '标清',
}

export function resolutionTokens(raw: string | null | undefined): string[] {
  if (!raw) return []
  const tokens: string[] = []
  for (const part of raw.split(/[\s,，/|]+/)) {
    const value = part.trim().toLowerCase()
    if (!value) continue
    if (/^2160p?$|^4k$/.test(value)) tokens.push('2160p')
    else if (/^1080p?$/.test(value)) tokens.push('1080p')
    else if (/^720p?$/.test(value)) tokens.push('720p')
    else if (/^sd$|^480p$|^576p$/.test(value)) tokens.push('sd')
  }
  return [...new Set(tokens)]
}

export function formatResolutionFilter(raw: string | null | undefined): string {
  if (!raw || !raw.trim()) return ''
  const parts = raw
    .split(/[\s,，/|]+/)
    .map((part) => part.trim())
    .filter(Boolean)
    .map((part) => RESOLUTION_LABELS[part.toLowerCase()] ?? part)
  return [...new Set(parts)].join(' / ')
}

export function formatRequirement(
  resolutionFilter: string | null | undefined,
  qualityFilter: string | null | undefined,
): string {
  const parts: string[] = []
  const resolution = formatResolutionFilter(resolutionFilter)
  if (resolution) parts.push(resolution)
  const quality = qualityFilter?.trim()
  if (quality) parts.push(quality)
  return parts.length > 0 ? parts.join('，') : '不限画质'
}

function normalizedResolutionSet(values: readonly string[]): Set<string> {
  const set = new Set<string>()
  for (const value of values) {
    for (const token of resolutionTokens(value)) set.add(token)
  }
  return set
}

/** 画质要求与方案白名单/排除条件冲突：要求里的每个分辨率都被排除。 */
export function resolutionConflict(
  resolutionFilter: string | null | undefined,
  whitelist: readonly string[],
  excluded: readonly string[] = [],
): { conflict: boolean; wanted: string[] } {
  const wanted = resolutionTokens(resolutionFilter)
  if (wanted.length === 0) return { conflict: false, wanted }
  const allowed = normalizedResolutionSet(whitelist)
  const denied = normalizedResolutionSet(excluded)
  return {
    conflict: wanted.every(
      (token) => denied.has(token) || (allowed.size > 0 && !allowed.has(token)),
    ),
    wanted,
  }
}

export function resolutionTokenLabel(token: string): string {
  return RESOLUTION_LABELS[token] ?? token
}

export interface SubscriptionCheckContext {
  profileName?: string | null
}

function resolutionFromTitle(title: string | null): string {
  if (!title) return ''
  const match = /(?:^|[\s._\-[(])(2160p|4k|1080p|720p|480p|576p)(?=$|[\s._\-\])])/i.exec(title)
  if (!match) return ''
  const token = match[1].toLowerCase()
  if (token === '2160p' || token === '4k') return '4K'
  if (token === '480p' || token === '576p') return '标清'
  return token
}

function sourceFromTitle(title: string | null): string {
  if (!title) return ''
  const upper = title.toUpperCase()
  if (/(^|[^A-Z])REMUX([^A-Z]|$)/.test(upper)) return 'REMUX'
  if (/BLU-?RAY/.test(upper)) return 'BluRay'
  if (/WEB[ ._-]?DL/.test(upper)) return 'WEB-DL'
  if (/WEB[ ._-]?RIP/.test(upper)) return 'WEBRip'
  if (/(^|[^A-Z])HDTV([^A-Z]|$)/.test(upper)) return 'HDTV'
  return ''
}

export function subscriptionCheckMessage(
  result: SubscriptionCheckResult,
  context: SubscriptionCheckContext = {},
): string {
  if (result.message.startsWith('search_failed')) return '搜索失败'
  if (result.message.startsWith('submit_failed')) return '推送失败'
  switch (result.message) {
    case 'submitted': {
      const detail = [resolutionFromTitle(result.torrent_title), sourceFromTitle(result.torrent_title)]
        .filter(Boolean)
        .join(' ')
      return detail ? `找到新片源，已推送 ${detail}` : '找到新片源，已推送'
    }
    case 'no_candidates': {
      const profileName = context.profileName?.trim()
      return profileName ? `没有符合「${profileName}」的片源` : '没有符合条件的片源'
    }
    case 'library_present':
      return '媒体库里已经有了'
    case 'already_completed':
      return '已完结'
    case 'owner_inactive':
      return '这个成员已停用'
    case 'priority_profile_unavailable':
      return '优先级方案读取失败，这次没有推送'
    case 'episode_limit':
      return '集数超过上限'
    default:
      return result.message ? '巡检完成' : '已巡检'
  }
}

export function lastErrorText(code: string | null | undefined): string {
  if (!code) return ''
  if (code.startsWith('search_failed:')) return '搜索失败'
  if (code.startsWith('submit_failed:')) return '推送失败'
  switch (code) {
    case 'submitted':
      return '找到新片源，已推送'
    case 'no_candidates':
      return '没有符合条件的片源'
    case 'library_present':
      return '媒体库里已经有了'
    case 'already_completed':
      return '已完结'
    case 'owner_inactive':
      return '这个成员已停用'
    case 'priority_profile_unavailable':
      return '优先级方案读取失败，这次没有推送'
    case 'episode_limit':
      return '集数超过上限'
    default:
      return code
  }
}

export function transferModeLabel(mode: TransferMode): string {
  switch (mode) {
    case 'hardlink':
      return '硬链接'
    case 'symlink':
      return '软链接'
    case 'copy':
      return '复制'
    case 'move':
      return '移动'
    default:
      return mode
  }
}
