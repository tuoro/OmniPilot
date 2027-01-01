/**
 * 控制中心的常量与纯函数：MCP 接入、优先级方案、自动化模块与 Webhook。
 * 这里不放请求逻辑，组件负责调用 API 和展示内联状态。
 */

import type { IconName } from '../components/Icon.vue'
import { getApiPrefix } from '../api/client'
import type {
  PriorityProfileRules,
  PriorityProfileView,
  ResourceFilter,
  ScoringWeights,
  SubscriptionRecord,
  WebhookDeliveryResult,
} from '../api/types'
import { formatDate, formatNumber, formatSignedScore } from './format'
import { DEFAULT_RULES, DEFAULT_WEIGHTS } from './scoring'
import {
  FILTER_GROUPS,
  emptyFilters,
  sizeRange,
  splitWords,
  type FilterGroupDef,
  type FilterGroupKey,
  type SearchFilters,
  type TriState,
} from './search'

/* ---------- 剪贴板 ---------- */

export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text)
    return true
  } catch {
    return copyBySelection(text)
  }
}

/** 用局域网地址（http）打开时浏览器不给剪贴板接口，退回选中再复制。 */
function copyBySelection(text: string): boolean {
  const focused = document.activeElement as HTMLElement | null
  const box = document.createElement('textarea')
  box.value = text
  box.style.cssText = 'position:fixed;opacity:0'
  document.body.append(box)
  box.select()
  const copied = document.execCommand('copy')
  box.remove()
  focused?.focus({ preventScroll: true })
  return copied
}

/* ---------- MCP 接入 ---------- */

export const MCP_KEY_PLACEHOLDER = '<粘贴你的密钥>'

export interface McpIdeOption {
  value: string
  label: string
}

export const MCP_IDES: McpIdeOption[] = [
  { value: 'claude', label: 'Claude Desktop' },
  { value: 'cursor', label: 'Cursor' },
  { value: 'anti', label: 'Antigravity' },
]

/**
 * 三种助手各自的 MCP 配置。`origin` 必须是当前页面的地址，不能写死主机。
 * 没有内存中的明文密钥时使用占位符。
 */
export function buildMcpConfig(ide: string, rawKey: string | null, origin: string): string {
  const key = rawKey && rawKey.length > 0 ? rawKey : MCP_KEY_PLACEHOLDER
  const url = `${origin}${getApiPrefix()}/mcp`
  const authorization = `Bearer ${key}`
  const server =
    ide === 'claude'
      ? {
          command: 'npx',
          args: ['-y', 'mcp-remote', url, '--allow-http', '--header', 'Authorization:${OMNI_AUTH}'],
          env: { OMNI_AUTH: authorization },
        }
      : ide === 'cursor'
        ? { url, headers: { Authorization: authorization } }
        : { serverUrl: url, headers: { Authorization: authorization } }
  return JSON.stringify({ mcpServers: { omnipilot: server } }, null, 2)
}

export type ConfigTokenKind = 'plain' | 'key' | 'string' | 'secret'

export interface ConfigToken {
  kind: ConfigTokenKind
  text: string
}

const STRING_LITERAL = /"(?:[^"\\]|\\.)*"/g
const SECRET_LITERAL = /omcp_[A-Za-z0-9_-]+|<粘贴你的密钥>/g

function valueTokens(value: string): ConfigToken[] {
  const tokens: ConfigToken[] = []
  let last = 0
  for (const match of value.matchAll(STRING_LITERAL)) {
    const start = match.index ?? 0
    if (start > last) tokens.push({ kind: 'plain', text: value.slice(last, start) })
    const literal = match[0]
    let innerLast = 0
    for (const secret of literal.matchAll(SECRET_LITERAL)) {
      const secretStart = secret.index ?? 0
      if (secretStart > innerLast) {
        tokens.push({ kind: 'string', text: literal.slice(innerLast, secretStart) })
      }
      tokens.push({ kind: 'secret', text: secret[0] })
      innerLast = secretStart + secret[0].length
    }
    if (innerLast < literal.length) {
      tokens.push({ kind: 'string', text: literal.slice(innerLast) })
    }
    last = start + literal.length
  }
  if (last < value.length) tokens.push({ kind: 'plain', text: value.slice(last) })
  return tokens
}

/**
 * 把 JSON 配置切成 token，模板里逐段输出纯文本，不拼接 HTML。
 * 行首的带引号键名用 key 样式，字符串里的明文密钥或占位符用 secret 样式。
 */
export function highlightConfig(text: string): ConfigToken[][] {
  return text.split('\n').map((line) => {
    const match = /^(\s*)("(?:[^"\\]|\\.)*")(:)(.*)$/.exec(line)
    if (!match) return valueTokens(line)
    const space = match[1] ?? ''
    const key = match[2] ?? ''
    const colon = match[3] ?? ''
    const rest = match[4] ?? ''
    return [
      { kind: 'plain', text: space },
      { kind: 'key', text: key },
      { kind: 'plain', text: colon },
      ...valueTokens(rest),
    ]
  })
}

export interface McpScopeDef {
  value: string
  label: string
  write: boolean
  /** 只有管理员能授予的权限。 */
  adminOnly?: boolean
}

export const MCP_SCOPES: readonly McpScopeDef[] = [
  { value: 'media:read', label: '识别与影视信息', write: false },
  { value: 'search:read', label: '搜索片源', write: false },
  { value: 'downloads:read', label: '查看下载', write: false },
  { value: 'downloads:write', label: '提交下载', write: true },
  { value: 'subscriptions:read', label: '查看追更', write: false },
  { value: 'subscriptions:write', label: '创建追更', write: true },
  { value: 'transfers:read', label: '查看入库记录', write: false, adminOnly: true },
  { value: 'music:read', label: '搜索音乐', write: false },
  { value: 'music:write', label: '修改音乐标签', write: true },
]

export function visibleMcpScopes(isSuperuser: boolean): McpScopeDef[] {
  return MCP_SCOPES.filter((scope) => isSuperuser || !scope.adminOnly)
}

/** 默认勾选所有只读权限；普通成员没有「查看入库记录」。 */
export function defaultMcpScopes(isSuperuser: boolean): string[] {
  return MCP_SCOPES.filter((scope) => !scope.write && (isSuperuser || !scope.adminOnly)).map(
    (scope) => scope.value,
  )
}

export function keyScopeSummary(scopes: readonly string[]): string {
  const writable = scopes.some((scope) => scope.endsWith(':write'))
  return `${scopes.length} 项权限，${writable ? '可写入' : '只读'}`
}

export function keyLastUsedText(value: number | null): string {
  return value === null || value <= 0 ? '还没有使用过' : formatDate(value)
}

export interface KeyExpiryText {
  text: string
  expired: boolean
}

export function keyExpiryText(value: number | null, now = Date.now()): KeyExpiryText {
  if (value === null) return { text: '永久有效', expired: false }
  const expired = value * 1000 <= now
  return {
    text: expired ? `${formatDate(value)}到期（已过期）` : `${formatDate(value)}到期`,
    expired,
  }
}

export const MCP_TOOL_LABELS: Record<string, string> = {
  recognize_media: '识别名称',
  search_media: '查询影视信息',
  search_torrents: '搜索片源',
  search_music: '搜索音乐',
  list_downloads: '查看下载',
  submit_download: '提交下载',
  list_subscriptions: '查看追更',
  create_subscription: '加入追更',
  list_transfers: '查看入库记录',
}

export interface McpToolAction {
  label: string
  tool: string
}

export function mcpToolAction(toolName: string | null): McpToolAction {
  const tool = (toolName ?? '').trim()
  if (!tool) return { label: '连接', tool: '' }
  return { label: MCP_TOOL_LABELS[tool] ?? '调用工具', tool }
}

export function auditStatusLabel(status: string): string {
  if (status === 'ok') return '成功'
  if (status === 'denied') return '没有权限'
  if (status === 'error') return '出错'
  return status || '出错'
}

/* ---------- 优先级方案：权重 ---------- */

export interface WeightItem {
  key: keyof ScoringWeights
  label: string
}

export interface WeightGroup {
  label: string
  items: readonly WeightItem[]
}

/** 7 组 25 项，分组、顺序与标签沿用既有评分面板。 */
export const WEIGHT_GROUPS: readonly WeightGroup[] = [
  {
    label: '分辨率',
    items: [
      { key: 'resolution_2160', label: '4K' },
      { key: 'resolution_1080', label: '1080p' },
      { key: 'resolution_720', label: '720p' },
      { key: 'resolution_sd', label: '标清' },
    ],
  },
  {
    label: '片源',
    items: [
      { key: 'source_remux', label: 'REMUX' },
      { key: 'source_bluray', label: 'BluRay' },
      { key: 'source_web_dl', label: 'WEB-DL' },
      { key: 'source_webrip', label: 'WEBRip' },
      { key: 'source_hdtv', label: 'HDTV' },
    ],
  },
  {
    label: '促销',
    items: [
      { key: 'promotion_2x_free', label: '2×FREE' },
      { key: 'promotion_free', label: 'FREE' },
      { key: 'promotion_50', label: '50%' },
      { key: 'promotion_30', label: '30%' },
    ],
  },
  {
    label: 'HDR',
    items: [
      { key: 'hdr_dolby_vision', label: '杜比视界' },
      { key: 'hdr10_plus', label: 'HDR10+' },
      { key: 'hdr_base', label: 'HDR' },
    ],
  },
  {
    label: '语言',
    items: [
      { key: 'language_chinese_subs', label: '中字' },
      { key: 'language_mandarin', label: '国语' },
      { key: 'language_cantonese', label: '粤语' },
    ],
  },
  {
    label: '做种',
    items: [
      { key: 'health_cap', label: '做种人数，最多加' },
      { key: 'health_zero_seeders', label: '没有人做种' },
    ],
  },
  {
    label: '站点和 H&R',
    items: [
      { key: 'site_priority_base', label: '第 1 档站点' },
      { key: 'site_priority_step', label: '每低一档扣' },
      { key: 'site_priority_floor', label: '站点分最低' },
      { key: 'hit_and_run', label: '有 H&R 考核' },
    ],
  },
]

export const WEIGHT_ITEMS: readonly WeightItem[] = WEIGHT_GROUPS.flatMap((group) => group.items)

export function hasCustomWeights(weights: ScoringWeights): boolean {
  return WEIGHT_ITEMS.some((item) => weights[item.key] !== DEFAULT_WEIGHTS[item.key])
}

/* ---------- 优先级方案：过滤条件与规则 ---------- */

const RESOLUTION_LABELS: Record<string, string> = {
  '2160p': '4K',
  '1080p': '1080p',
  '720p': '720p',
  sd: '标清',
}

const SOURCE_LABELS: Record<string, string> = {
  remux: 'REMUX',
  bluray: 'BluRay',
  web_dl: 'WEB-DL',
  'web-dl': 'WEB-DL',
  webrip: 'WEBRip',
  hdtv: 'HDTV',
}

const HDR_LABELS: Record<string, string> = {
  dv: '杜比视界',
  dolby_vision: '杜比视界',
  'hdr10+': 'HDR10+',
  hdr: 'HDR',
  sdr: 'SDR',
}

function filterGroup(key: FilterGroupKey): FilterGroupDef {
  const group = FILTER_GROUPS.find((entry) => entry.key === key)
  return group ?? { key, label: key, options: [] }
}

function normalizeFilterValues(key: FilterGroupKey, values: readonly string[]): string[] {
  return values.map((value) => {
    if (key === 'source' && value === 'web-dl') return 'web_dl'
    if (key === 'hdr' && value === 'dolby_vision') return 'dv'
    return value
  })
}

function statesFromFilter(
  includeRaw: readonly string[],
  excludeRaw: readonly string[],
  key: FilterGroupKey,
): Record<string, TriState> {
  const include = normalizeFilterValues(key, includeRaw)
  const exclude = normalizeFilterValues(key, excludeRaw)
  const states: Record<string, TriState> = {}
  for (const option of filterGroup(key).options) {
    if (include.includes(option.value)) states[option.value] = 'include'
    else if (exclude.includes(option.value)) states[option.value] = 'exclude'
    else states[option.value] = 'off'
  }
  return states
}

export function filterToSearchFilters(filter: ResourceFilter): SearchFilters {
  const base = emptyFilters()
  base.resolution = statesFromFilter(filter.resolutions, filter.exclude_resolutions, 'resolution')
  base.source = statesFromFilter(filter.video_sources, filter.exclude_video_sources, 'source')
  base.hdr = statesFromFilter(filter.hdr_formats, filter.exclude_hdr_formats, 'hdr')
  base.minSize = filter.min_size_gb === null ? '' : String(filter.min_size_gb)
  base.maxSize = filter.max_size_gb === null ? '' : String(filter.max_size_gb)
  base.minSeeders = filter.min_seeders === null ? '' : String(filter.min_seeders)
  base.include = filter.include_keywords.join(', ')
  base.exclude = filter.exclude_keywords.join(', ')
  base.freeOnly = filter.free_only
  base.excludeHr = filter.exclude_hr
  base.sites = filter.site_ids === null ? [] : [...filter.site_ids]
  return base
}

function seedersValue(raw: string): number | null {
  const trimmed = raw.trim()
  if (!trimmed || !/^\d+$/.test(trimmed)) return null
  const value = Number(trimmed)
  if (!Number.isFinite(value) || value > 4_294_967_295) return null
  return Math.floor(value)
}

function includeExclude(
  filters: SearchFilters,
  key: FilterGroupKey,
): { include: string[]; exclude: string[] } {
  const include: string[] = []
  const exclude: string[] = []
  for (const option of filterGroup(key).options) {
    const state = filters[key][option.value] ?? 'off'
    if (state === 'include') include.push(option.value)
    else if (state === 'exclude') exclude.push(option.value)
  }
  return { include, exclude }
}

/**
 * 面板筛选状态回写为方案规则。站点分组被隐藏，`sites` 始终等于原 `site_ids`，
 * 所以这里用原始值兜底，避免把站点的空数组误当成「不限」。
 */
export function searchFiltersToResourceFilter(
  filters: SearchFilters,
  original: ResourceFilter,
): ResourceFilter {
  const resolution = includeExclude(filters, 'resolution')
  const source = includeExclude(filters, 'source')
  const hdr = includeExclude(filters, 'hdr')
  const range = sizeRange(filters)
  const siteIds = filters.sites.length > 0 ? [...filters.sites] : original.site_ids
  return {
    resolutions: resolution.include,
    exclude_resolutions: resolution.exclude,
    video_sources: source.include,
    exclude_video_sources: source.exclude,
    hdr_formats: hdr.include,
    exclude_hdr_formats: hdr.exclude,
    free_only: filters.freeOnly,
    exclude_hr: filters.excludeHr,
    min_seeders: seedersValue(filters.minSeeders),
    min_size_gb: range.min,
    max_size_gb: range.max,
    include_keywords: splitWords(filters.include),
    exclude_keywords: splitWords(filters.exclude),
    site_ids: siteIds === null ? null : [...siteIds],
  }
}

function pushFilterGroup(
  out: string[],
  include: readonly string[],
  exclude: readonly string[],
  labels: Record<string, string>,
): void {
  const includeText = include.map((value) => labels[value] ?? value).join('、')
  const excludeText = exclude.map((value) => labels[value] ?? value).join('、')
  if (includeText) out.push(`只要 ${includeText}`)
  if (excludeText) out.push(`不要 ${excludeText}`)
}

/** 把方案规则概括成短句；没有规则时返回「全部用默认权重」。 */
export function profileGist(rules: PriorityProfileRules): string[] {
  const out: string[] = []
  const filter = rules.filter
  pushFilterGroup(out, filter.resolutions, filter.exclude_resolutions, RESOLUTION_LABELS)
  pushFilterGroup(out, filter.video_sources, filter.exclude_video_sources, SOURCE_LABELS)
  pushFilterGroup(out, filter.hdr_formats, filter.exclude_hdr_formats, HDR_LABELS)
  if (filter.free_only) out.push('只要免费')
  if (filter.exclude_hr) out.push('排除 H&R')
  if (filter.min_seeders !== null) out.push(`至少 ${filter.min_seeders} 人做种`)
  if (filter.min_size_gb !== null && filter.max_size_gb !== null) {
    out.push(`${filter.min_size_gb} 到 ${filter.max_size_gb} GB`)
  } else if (filter.max_size_gb !== null) {
    out.push(`不超过 ${filter.max_size_gb} GB`)
  } else if (filter.min_size_gb !== null) {
    out.push(`至少 ${filter.min_size_gb} GB`)
  }
  if (filter.include_keywords.length > 0) {
    out.push(`包含 ${filter.include_keywords.join('、')}`)
  }
  if (filter.exclude_keywords.length > 0) {
    out.push(`屏蔽 ${filter.exclude_keywords.join('、')}`)
  }
  for (const item of WEIGHT_ITEMS) {
    const value = rules.weights[item.key]
    if (value !== DEFAULT_WEIGHTS[item.key]) out.push(`${item.label} ${formatSignedScore(value)}`)
  }
  for (const rule of rules.custom_rules) {
    out.push(`${rule.label} ${formatSignedScore(rule.delta)}`)
  }
  return out.length > 0 ? out : ['全部用默认权重']
}

export function profileGistPage(rules: PriorityProfileRules, limit = 6): { shown: string[]; more: number } {
  const all = profileGist(rules)
  return { shown: all.slice(0, limit), more: Math.max(0, all.length - limit) }
}

export function cloneRules(rules: PriorityProfileRules | null | undefined): PriorityProfileRules {
  const source = rules ?? DEFAULT_RULES
  const filter = source.filter
  return {
    filter: {
      resolutions: [...filter.resolutions],
      exclude_resolutions: [...filter.exclude_resolutions],
      video_sources: [...filter.video_sources],
      exclude_video_sources: [...filter.exclude_video_sources],
      hdr_formats: [...filter.hdr_formats],
      exclude_hdr_formats: [...filter.exclude_hdr_formats],
      free_only: filter.free_only,
      exclude_hr: filter.exclude_hr,
      min_seeders: filter.min_seeders,
      min_size_gb: filter.min_size_gb,
      max_size_gb: filter.max_size_gb,
      include_keywords: [...filter.include_keywords],
      exclude_keywords: [...filter.exclude_keywords],
      site_ids: filter.site_ids === null ? null : [...filter.site_ids],
    },
    weights: { ...DEFAULT_WEIGHTS, ...source.weights },
    custom_rules: source.custom_rules.map((rule) => ({
      label: rule.label,
      pattern: rule.pattern,
      delta: rule.delta,
    })),
  }
}

/** 「原名 副本」，连同后缀不超过 64 个字符。 */
export function copyProfileName(name: string): string {
  const suffix = ' 副本'
  const base = name.trim()
  return `${base.slice(0, Math.max(0, 64 - suffix.length))}${suffix}`
}

/** 在用的追更数：排除已完结；默认方案还要算上使用全局默认（priority_profile_id 为 null）的追更。 */
export function profileUsageCount(
  profile: PriorityProfileView,
  subscriptions: readonly SubscriptionRecord[],
): number {
  let count = 0
  for (const subscription of subscriptions) {
    if (subscription.status === 'completed') continue
    if (subscription.priority_profile_id === profile.id) count += 1
    else if (profile.is_default && subscription.priority_profile_id === null) count += 1
  }
  return count
}

/** 删除方案时受影响的追更数（不含使用全局默认的 null）。 */
export function profileBoundCount(
  profileId: number,
  subscriptions: readonly SubscriptionRecord[],
): number {
  let count = 0
  for (const subscription of subscriptions) {
    if (subscription.status === 'completed') continue
    if (subscription.priority_profile_id === profileId) count += 1
  }
  return count
}

/* ---------- 自动化模块 ---------- */

export interface ModuleMeta {
  name: string
  icon: IconName
  description: string
}

export const MODULE_ORDER: readonly string[] = [
  'site_checkin',
  'site_stats_sync',
  'notifications',
  'media_refresh',
  'subtitle_fetch',
]

export const MODULE_META: Record<string, ModuleMeta> = {
  site_checkin: {
    name: '站点签到',
    icon: 'check',
    description: '每天自动访问各站点的签到页。',
  },
  site_stats_sync: {
    name: '站点统计',
    icon: 'chart',
    description: '汇总各站点的请求成功率和响应时间。',
  },
  notifications: {
    name: '消息通知',
    icon: 'bell',
    description: '入库、失败、追更结果推送到你常用的渠道。',
  },
  media_refresh: {
    name: '媒体库刷新',
    icon: 'tv',
    description: '连续入库时合并成一次刷新，不会反复扫库。',
  },
  subtitle_fetch: {
    name: '字幕拉取',
    icon: 'cc',
    description: '只写入 srt、ass、ssa、vtt，不覆盖已有字幕。',
  },
}

export function moduleMeta(id: string): ModuleMeta {
  const meta = MODULE_META[id]
  if (meta) return meta
  return { name: id, icon: 'ai', description: '这个模块没有说明。' }
}

function moduleOrder(id: string): number {
  const index = MODULE_ORDER.indexOf(id)
  return index === -1 ? MODULE_ORDER.length : index
}

/** 按固定顺序排列模块，未知模块排在最后并按 id 排序。 */
export function sortModules<T extends { id: string }>(items: readonly T[]): T[] {
  return [...items].sort((a, b) => moduleOrder(a.id) - moduleOrder(b.id) || a.id.localeCompare(b.id))
}

export interface ModuleSummaryText {
  text: string
  warn: boolean
  title: string
}

function countValue(value: unknown): number | null {
  if (typeof value === 'number' && Number.isFinite(value)) return value
  if (Array.isArray(value)) return value.length
  return null
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function translateModuleSummary(moduleId: string, parsed: unknown): string | null {
  if (!isRecord(parsed)) return null
  switch (moduleId) {
    case 'site_checkin': {
      const total = countValue(parsed.total)
      const ok = countValue(parsed.ok)
      const failed = countValue(parsed.failed)
      if (total === null || ok === null || failed === null) return null
      return `${formatNumber(total)} 个站点，${formatNumber(ok)} 个成功，${formatNumber(failed)} 个失败`
    }
    case 'site_stats_sync': {
      const active = countValue(parsed.active_sites)
      const failing = countValue(parsed.failing_domains)
      if (active === null || failing === null) return null
      return `${formatNumber(active)} 个站点，${formatNumber(failing)} 个最近失败`
    }
    case 'media_refresh': {
      const ok = countValue(parsed.ok)
      const total = countValue(parsed.total)
      const failed = countValue(parsed.failed)
      if (total === null || ok === null || failed === null) return null
      return `已刷新 ${formatNumber(ok)} 个媒体服务器`
    }
    case 'subtitle_fetch': {
      const saved = countValue(parsed.saved)
      const total = countValue(parsed.total)
      const failed = countValue(parsed.failed)
      if (total === null || saved === null || failed === null) return null
      return `保存了 ${formatNumber(saved)} 个字幕`
    }
    case 'notifications': {
      const ok = countValue(parsed.ok)
      const failed = countValue(parsed.failed)
      if (ok === null || failed === null) return null
      return `发送成功 ${formatNumber(ok)} 条，失败 ${formatNumber(failed)} 条`
    }
    default:
      return null
  }
}

/**
 * 翻译模块的 `last_summary`：
 * - 去掉可选的 `error: ` 前缀；
 * - 能解析成 JSON 时按模块翻译，字段可以是数字或数组（数组取 length）；
 * - 解析不了时写「上次运行失败」，原始文本放进 title。
 */
export function moduleSummaryText(
  moduleId: string,
  lastSummary: string | null,
  lastStatus: string | null,
): ModuleSummaryText {
  const failed = lastStatus === 'error'
  const raw = (lastSummary ?? '').trim()
  if (!raw) return { text: '还没有运行记录', warn: failed, title: '' }
  const prefix = /^error:\s*/i.exec(raw)
  const body = prefix ? raw.slice(prefix[0].length).trim() : raw
  const warn = failed || prefix !== null
  let parsed: unknown = null
  try {
    parsed = JSON.parse(body)
  } catch {
    parsed = null
  }
  const text = translateModuleSummary(moduleId, parsed)
  if (text !== null) return { text, warn, title: '' }
  return { text: '上次运行失败', warn, title: raw }
}

export const MODULE_INTERVAL_CHOICES: readonly number[] = [
  300, 900, 1800, 3600, 21600, 43200, 86400,
]

/** 固定选项之外，当前间隔不在列表里时也补一项，避免菜单看不到当前值。 */
export function moduleIntervalOptions(current: number): number[] {
  const values = [...MODULE_INTERVAL_CHOICES]
  if (!values.includes(current)) values.push(current)
  return values.sort((a, b) => a - b)
}

/* ---------- 通知渠道 ---------- */

export const NOTIFICATION_KIND_LABELS: Record<string, string> = {
  telegram: 'Telegram',
  wecom: '企业微信',
  bark: 'Bark',
  webhook: 'Webhook',
}

export function notificationKindLabel(kind: string): string {
  return NOTIFICATION_KIND_LABELS[kind] ?? kind
}

/* ---------- Webhook ---------- */

export interface WebhookEventDef {
  value: string
  label: string
}

export const WEBHOOK_EVENTS: readonly WebhookEventDef[] = [
  { value: 'download_added', label: '新增下载' },
  { value: 'download_updated', label: '下载有变化' },
  { value: 'download_deleted', label: '删除下载' },
  { value: 'transfer_completed', label: '入库完成' },
  { value: 'transfer_failed', label: '入库失败' },
  { value: 'transfer_rolled_back', label: '入库已回滚' },
  { value: 'subscription_checked', label: '追更巡检完成' },
  { value: 'search_completed', label: '搜索完成' },
  { value: 'site_updated', label: '站点有变化' },
  { value: 'site_deleted', label: '删除站点' },
  { value: 'settings_updated', label: '设置有变化' },
]

export function webhookEventLabel(event: string): string {
  const match = WEBHOOK_EVENTS.find((entry) => entry.value === event)
  return match ? match.label : event
}

export function webhookDeliveryText(result: WebhookDeliveryResult): string {
  if (result.ok) {
    return result.status !== null ? `已送达，HTTP ${result.status}` : '已送达'
  }
  const tries = `失败，试了 ${formatNumber(result.attempts)} 次`
  return result.status !== null ? `${tries}，HTTP ${result.status}` : tries
}

export const WEBHOOK_SIGNATURE_NOTE =
  '请求头带 X-OmniPilot-Event、X-OmniPilot-Timestamp 与 X-OmniPilot-Signature: sha256=<hex>；签名是对原始请求体字节做 HMAC-SHA256（设置了密钥才有）。'

export function buildWebhookContract(): string {
  const apiPrefix = getApiPrefix()
  return `# OmniPilot 外部插件契约

你要写一个独立运行的 HTTP 服务。它接收 OmniPilot 的 Webhook，需要时再调用 OmniPilot 的 REST API 或 MCP。
OmniPilot 不加载任何第三方代码，插件崩溃不会影响它。

## 1. 接收事件
- 方法：POST，Content-Type: application/json
- 请求头：
  - X-OmniPilot-Event: 事件名
  - X-OmniPilot-Timestamp: Unix 秒
  - X-OmniPilot-Signature: sha256=<hex>（设置了密钥才有）
- 请求体：{"data": {...}, "event": "transfer_completed", "timestamp": 1798591860}

## 2. 校验签名（必须做）
对原始请求体的字节计算 HMAC-SHA256，用常量时间比较。不要先解析 JSON 再序列化。

    import hmac, hashlib
    want = "sha256=" + hmac.new(SECRET.encode(), raw_body, hashlib.sha256).hexdigest()
    ok = hmac.compare_digest(want, headers["X-OmniPilot-Signature"])

时间戳与当前时间相差超过 5 分钟的请求应当拒绝。

## 3. 事件与 data 字段
- download_added: downloader_id, info_hash, user_id, title, duplicate
- download_updated: downloader_id, info_hash, user_id, action
- download_deleted: downloader_id, info_hash, user_id, delete_files
- transfer_completed / transfer_failed / transfer_rolled_back: record_id, watch_directory_id
- subscription_checked: subscription_id, user_id, status, submitted, completed
- search_completed: scope, result_count
- site_updated / site_deleted: site_id, domain
- settings_updated: key

## 4. 响应
- 2xx 表示成功。其他状态码最多重试 2 次，首次尝试和重试共用同一个超时（1–30 秒，默认 10 秒）。
- 先返回 204，再异步处理耗时任务。
- 同一事件可能收到多次，用 record_id 或 info_hash 去重。

## 5. 回调 OmniPilot
- REST：${apiPrefix}/*，请求头 Authorization: Bearer <token>
- MCP：POST ${apiPrefix}/mcp，JSON-RPC 2.0，请求头 Authorization: Bearer omcp_...
- 错误体统一为 {"code", "message", "details"?}；收到 429 时按 Retry-After 等待。
`
}
