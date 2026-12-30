/**
 * 评分明细解析（接口对照 §5）。
 *
 * `score_breakdown.reasons` 的格式是 `类别:取值=+分数`，例如 `resolution:2160p=+400`。
 * 分数从左边对应的字段取更可靠，文字从 reasons 取；`custom` 规则只给名称，
 * 匹配的文字从方案的 `custom_rules` 里按名称找。
 *
 * 「满分」后端不给：按 `topScore`（data.js 原算法）用方案权重计算。
 */

import type {
  CustomScoreRule,
  PriorityProfileRules,
  ScoreBreakdown,
  ScoringWeights,
} from '../api/types'
import { formatScore } from './format'

export interface ScorePart {
  label: string
  detail: string
  value: number
}

export interface ParsedScore {
  parts: ScorePart[]
  total: number
  max: number
  by: string
}

export const BUILTIN_PROFILE_NAME = '内置评分'

/** 与后端 `ScoringWeights::default()` / 设计稿 `DW` 完全一致。 */
export const DEFAULT_WEIGHTS: ScoringWeights = {
  resolution_2160: 400,
  resolution_1080: 300,
  resolution_720: 200,
  resolution_sd: 100,
  source_remux: 500,
  source_bluray: 400,
  source_web_dl: 300,
  source_webrip: 200,
  source_hdtv: 100,
  hdr_dolby_vision: 150,
  hdr10_plus: 120,
  hdr_base: 100,
  language_chinese_subs: 100,
  language_mandarin: 60,
  language_cantonese: 40,
  promotion_2x_free: 500,
  promotion_free: 400,
  promotion_50: 300,
  promotion_30: 200,
  health_zero_seeders: -300,
  health_cap: 400,
  hit_and_run: -200,
  site_priority_base: 100,
  site_priority_step: 20,
  site_priority_floor: -500,
}

export const DEFAULT_RULES: PriorityProfileRules = {
  filter: {
    resolutions: [],
    exclude_resolutions: [],
    video_sources: [],
    exclude_video_sources: [],
    hdr_formats: [],
    exclude_hdr_formats: [],
    free_only: false,
    exclude_hr: false,
    min_seeders: null,
    min_size_gb: null,
    max_size_gb: null,
    include_keywords: [],
    exclude_keywords: [],
    site_ids: null,
  },
  weights: DEFAULT_WEIGHTS,
  custom_rules: [],
}

function positive(value: number): number {
  return Number.isFinite(value) ? Math.max(0, value) : 0
}

/**
 * 满分算法（data.js 的 `topScore`）：
 * 分辨率、片源、促销、HDR 各取组内最大正数；语言组所有正数相加；
 * 再加 health_cap、site_priority_base 与所有正的自定义加分，最小为 1。
 */
export function topScore(
  weights: Partial<ScoringWeights> | null | undefined,
  customRules: readonly CustomScoreRule[] = [],
): number {
  const w: ScoringWeights = { ...DEFAULT_WEIGHTS, ...(weights ?? {}) }
  const groupMax = (values: readonly number[]): number => Math.max(0, ...values)
  const resolution = groupMax([
    w.resolution_2160,
    w.resolution_1080,
    w.resolution_720,
    w.resolution_sd,
  ])
  const source = groupMax([w.source_remux, w.source_bluray, w.source_web_dl, w.source_webrip, w.source_hdtv])
  const promotion = groupMax([w.promotion_2x_free, w.promotion_free, w.promotion_50, w.promotion_30])
  const hdr = groupMax([w.hdr_dolby_vision, w.hdr10_plus, w.hdr_base])
  const language =
    positive(w.language_chinese_subs) +
    positive(w.language_mandarin) +
    positive(w.language_cantonese)
  const custom = customRules.reduce((sum, rule) => sum + positive(rule.delta), 0)
  return Math.max(
    1,
    resolution +
      source +
      promotion +
      hdr +
      language +
      positive(w.health_cap) +
      positive(w.site_priority_base) +
      custom,
  )
}

export function topScoreForRules(rules: PriorityProfileRules | null | undefined): number {
  if (!rules) return topScore(DEFAULT_WEIGHTS, [])
  return topScore(rules.weights, rules.custom_rules)
}

const RESOLUTION_LABELS: Record<string, string> = {
  '2160p': '4K',
  '1080p': '1080p',
  '720p': '720p',
  sd: '标清',
}

const SOURCE_LABELS: Record<string, string> = {
  remux: 'REMUX',
  bluray: 'BluRay',
  'web-dl': 'WEB-DL',
  web_dl: 'WEB-DL',
  webrip: 'WEBRip',
  hdtv: 'HDTV',
}

const HDR_LABELS: Record<string, string> = {
  dolby_vision: '杜比视界',
  dv: '杜比视界',
  'hdr10+': 'HDR10+',
  hdr: 'HDR',
  none: 'SDR',
  sdr: 'SDR',
}

const PROMOTION_LABELS: Record<string, string> = {
  '2xfree': '2×FREE',
  '2×free': '2×FREE',
  free: 'FREE',
  '50%': '50%',
  '30%': '30%',
  none: '无促销',
  normal: '无促销',
}

const CATEGORY_LABELS: Record<string, string> = {
  resolution: '分辨率',
  source: '片源',
  hdr: 'HDR',
  language: '语言',
  promotion: '促销',
  health: '做种',
  site_priority: '站点优先级',
  hit_and_run: 'H&R',
}

function mapValue(category: string, raw: string): string {
  const value = raw.trim()
  if (value === '' || value.toLowerCase() === 'unknown') return '未识别'
  switch (category) {
    case 'resolution':
      return RESOLUTION_LABELS[value.toLowerCase()] ?? '未识别'
    case 'source':
      return SOURCE_LABELS[value.toLowerCase()] ?? '未识别'
    case 'hdr':
      return HDR_LABELS[value.toLowerCase()] ?? '未识别'
    case 'language':
      return value.toLowerCase() === 'none' ? '无中字' : value
    case 'promotion':
      return PROMOTION_LABELS[value.toLowerCase()] ?? '未识别'
    case 'health': {
      const seeders = /seeders=(\d+)/i.exec(value)
      return seeders ? `${seeders[1]} 人` : value
    }
    case 'site_priority': {
      const pri = /pri=(\d+)/i.exec(value)
      return pri ? `第 ${Number(pri[1]) + 1} 档` : value
    }
    case 'hit_and_run':
      if (value.toLowerCase() === 'true') return '有考核'
      if (value.toLowerCase() === 'false') return '无考核'
      return value
    default:
      return value
  }
}

function breakdownScore(breakdown: ScoreBreakdown, category: string): number | null {
  switch (category) {
    case 'resolution':
      return breakdown.resolution
    case 'source':
      return breakdown.source
    case 'hdr':
      return breakdown.hdr
    case 'language':
      return breakdown.language
    case 'promotion':
      return breakdown.promotion
    case 'health':
      return breakdown.health
    case 'site_priority':
      return breakdown.site_priority
    case 'hit_and_run':
      return breakdown.hit_and_run
    default:
      return null
  }
}

interface ParsedReason {
  category: string
  raw: string
  value: number
}

function parseReason(reason: string): ParsedReason | null {
  const colon = reason.indexOf(':')
  const eq = reason.lastIndexOf('=')
  if (colon <= 0 || eq <= colon) return null
  const category = reason.slice(0, colon).trim()
  const raw = reason.slice(colon + 1, eq).trim()
  const value = Number(reason.slice(eq + 1).replace(/−/g, '-'))
  if (!Number.isFinite(value)) return null
  return { category, raw, value }
}

/** 把 `score_breakdown` 转成 `ScoreBreakdown.vue` 需要的 parts / total / max / by。 */
export function parseScoreBreakdown(
  breakdown: ScoreBreakdown,
  rules?: PriorityProfileRules | null,
  profileName?: string | null,
): ParsedScore {
  const parts: ScorePart[] = []
  for (const reason of breakdown.reasons) {
    const parsed = parseReason(reason)
    if (!parsed) continue
    const { category, raw } = parsed
    if (category === 'custom') {
      const rule = rules?.custom_rules.find((entry) => entry.label === raw)
      parts.push({
        label: raw,
        detail: rule ? `含「${rule.pattern}」` : raw,
        value: parsed.value,
      })
      continue
    }
    const label = CATEGORY_LABELS[category]
    if (!label) continue
    const fieldValue = breakdownScore(breakdown, category)
    parts.push({
      label,
      detail: mapValue(category, raw),
      value: fieldValue !== null && Number.isFinite(fieldValue) ? fieldValue : parsed.value,
    })
  }
  const total = Number.isFinite(breakdown.total)
    ? breakdown.total
    : parts.reduce((sum, part) => sum + part.value, 0)
  return {
    parts,
    total,
    max: topScoreForRules(rules),
    by: profileName?.trim() || BUILTIN_PROFILE_NAME,
  }
}

/** 评分数字：统一走 formatScore（负号 U+2212）。 */
export function scoreText(value: number): string {
  return formatScore(value)
}
