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

/** 画质要求与方案白名单冲突：方案限制了分辨率，但要求里没有一个在名单内。 */
export function resolutionConflict(
  resolutionFilter: string | null | undefined,
  whitelist: readonly string[],
): { conflict: boolean; wanted: string[] } {
  const wanted = resolutionTokens(resolutionFilter)
  if (wanted.length === 0 || whitelist.length === 0) return { conflict: false, wanted }
  return {
    conflict: !wanted.some((token) => whitelist.includes(token)),
    wanted,
  }
}

export function resolutionTokenLabel(token: string): string {
  return RESOLUTION_LABELS[token] ?? token
}

export function subscriptionCheckMessage(result: SubscriptionCheckResult): string {
  switch (result.message) {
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
