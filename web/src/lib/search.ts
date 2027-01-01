/**
 * 搜源页纯函数（接口对照 §1.3 / §3.3 / §5）。
 *
 * - 筛选状态与 `/search/last` 查询参数：只传有效值，`hdr10+` 交给 URLSearchParams 编码为 `hdr10%2B`；
 * - SSE 事件安全解析与站点失败文案映射；
 * - 排序 / 本地筛选（单站重试后缓存只剩一个站点时使用，与后端 classify/filter 规则保持一致）；
 * - 识别结果 → 精准影片搜索目标 / 关键词搜索目标。
 */

import type { LocationQuery } from 'vue-router'
import { getApiPrefix } from '../api/client'
import type {
  MediaInfo,
  MediaType,
  MetaInfo,
  PriorityProfileView,
  RecognizeContext,
  SearchContext,
  SearchDiagnostics,
  SearchLastParams,
  SearchStreamEvent,
  TorrentInfo,
} from '../api/types'
import { formatBytes, promoFromFactors } from './format'
import { BUILTIN_PROFILE_NAME, parseScoreBreakdown, topScoreForRules, type ParsedScore } from './scoring'
import { torrentBadges } from './sources'

/* ---------- 筛选状态 ---------- */

export type TriState = 'off' | 'include' | 'exclude'

export interface SearchFilters {
  resolution: Record<string, TriState>
  source: Record<string, TriState>
  hdr: Record<string, TriState>
  minSize: string
  maxSize: string
  minSeeders: string
  include: string
  exclude: string
  freeOnly: boolean
  excludeHr: boolean
  sites: number[]
}

export type FilterGroupKey = 'resolution' | 'source' | 'hdr'

export interface FilterGroupDef {
  key: FilterGroupKey
  label: string
  options: readonly { value: string; label: string }[]
}

export const FILTER_GROUPS: readonly FilterGroupDef[] = [
  {
    key: 'resolution',
    label: '分辨率',
    options: [
      { value: '2160p', label: '4K' },
      { value: '1080p', label: '1080p' },
      { value: '720p', label: '720p' },
      { value: 'sd', label: '标清' },
    ],
  },
  {
    key: 'source',
    label: '片源',
    options: [
      { value: 'remux', label: 'REMUX' },
      { value: 'bluray', label: 'BluRay' },
      { value: 'web_dl', label: 'WEB-DL' },
      { value: 'webrip', label: 'WEBRip' },
      { value: 'hdtv', label: 'HDTV' },
    ],
  },
  {
    key: 'hdr',
    label: 'HDR',
    options: [
      { value: 'dv', label: '杜比视界' },
      { value: 'hdr10+', label: 'HDR10+' },
      { value: 'hdr', label: 'HDR' },
      { value: 'sdr', label: 'SDR' },
    ],
  },
]

export function emptyFilters(): SearchFilters {
  return {
    resolution: { '2160p': 'off', '1080p': 'off', '720p': 'off', sd: 'off' },
    source: { remux: 'off', bluray: 'off', web_dl: 'off', webrip: 'off', hdtv: 'off' },
    hdr: { dv: 'off', 'hdr10+': 'off', hdr: 'off', sdr: 'off' },
    minSize: '',
    maxSize: '',
    minSeeders: '',
    include: '',
    exclude: '',
    freeOnly: false,
    excludeHr: false,
    sites: [],
  }
}

export function cloneFilters(filters: SearchFilters): SearchFilters {
  return {
    resolution: { ...filters.resolution },
    source: { ...filters.source },
    hdr: { ...filters.hdr },
    minSize: filters.minSize,
    maxSize: filters.maxSize,
    minSeeders: filters.minSeeders,
    include: filters.include,
    exclude: filters.exclude,
    freeOnly: filters.freeOnly,
    excludeHr: filters.excludeHr,
    sites: [...filters.sites],
  }
}

/** 关键词输入：逗号、中文逗号、换行分隔，去空去重。 */
export function splitWords(raw: string): string[] {
  const seen = new Set<string>()
  const words: string[] = []
  for (const part of raw.split(/[,，\n]+/)) {
    const word = part.trim()
    if (!word) continue
    const key = word.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    words.push(word)
  }
  return words
}

function parseDecimal(raw: string): number | null {
  const trimmed = raw.trim()
  if (!trimmed) return null
  if (!/^\d+(?:\.\d+)?$/.test(trimmed)) return null
  const value = Number(trimmed)
  return Number.isFinite(value) ? value : null
}

export interface SizeRange {
  min: number | null
  max: number | null
  error: string
}

/** 体积范围：最小 > 最大时就地提示并忽略两个边界；超过 10000 GB 同样忽略。 */
export function sizeRange(filters: Pick<SearchFilters, 'minSize' | 'maxSize'>): SizeRange {
  const minRaw = filters.minSize.trim()
  const maxRaw = filters.maxSize.trim()
  const min = parseDecimal(minRaw)
  const max = parseDecimal(maxRaw)
  if (minRaw !== '' && (min === null || min > 10000)) {
    return { min: null, max: null, error: '体积范围要在 0 到 10000 GB 之间' }
  }
  if (maxRaw !== '' && (max === null || max > 10000)) {
    return { min: null, max: null, error: '体积范围要在 0 到 10000 GB 之间' }
  }
  if (min !== null && max !== null && min > max) {
    return { min: null, max: null, error: '最小体积不能大于最大体积' }
  }
  return { min, max, error: '' }
}

function minSeedersValue(raw: string): number | null {
  const trimmed = raw.trim()
  if (!trimmed || !/^\d+$/.test(trimmed)) return null
  const value = Number(trimmed)
  if (!Number.isFinite(value) || value > 4_294_967_295) return null
  return Math.floor(value)
}

/** 与设计稿 `nf()` 一致：有任意取值的维度计 1。 */
export function activeFilterCount(filters: SearchFilters): number {
  let count = 0
  for (const group of FILTER_GROUPS) {
    if (Object.values(filters[group.key]).some((state) => state !== 'off')) count += 1
  }
  if (filters.freeOnly) count += 1
  if (filters.excludeHr) count += 1
  if (filters.minSeeders.trim() !== '') count += 1
  if (filters.minSize.trim() !== '' || filters.maxSize.trim() !== '') count += 1
  if (splitWords(filters.include).length > 0) count += 1
  if (splitWords(filters.exclude).length > 0) count += 1
  if (filters.sites.length > 0) count += 1
  return count
}

function keysWhere(group: Record<string, TriState>, state: TriState): string[] {
  return Object.entries(group)
    .filter(([, value]) => value === state)
    .map(([key]) => key)
}

export type SearchSortKey = 'score' | 'size' | 'seeders' | 'pubdate'

export interface SortOption {
  key: SearchSortKey
  label: string
  short: string
}

export const SORT_OPTIONS: readonly SortOption[] = [
  { key: 'score', label: '评分', short: '评分' },
  { key: 'size', label: '体积', short: '体积' },
  { key: 'seeders', label: '做种', short: '做种' },
  { key: 'pubdate', label: '发布时间', short: '时间' },
]

export function sortLabel(key: SearchSortKey, asc: boolean, compact = false): string {
  const option = SORT_OPTIONS.find((entry) => entry.key === key) ?? SORT_OPTIONS[0]
  const label = compact ? option.short : option.label
  return `${label} ${asc ? '↑' : '↓'}`
}

/**
 * `GET /search/last` 查询参数：不传空参数，只传有效值。
 * 关键词以逗号拼接；`hdr10+` 原样放入，最终由 URLSearchParams 编码成 `hdr10%2B`。
 */
export function buildLastQuery(
  filters: SearchFilters,
  profileId: number | null,
  sortBy: SearchSortKey,
  sortAsc: boolean,
): SearchLastParams {
  const params: SearchLastParams = {
    sort_by: sortBy,
    sort_order: sortAsc ? 'asc' : 'desc',
  }
  if (profileId !== null && Number.isInteger(profileId) && profileId > 0) {
    params.profile_id = profileId
  }
  for (const group of FILTER_GROUPS) {
    const include = keysWhere(filters[group.key], 'include')
    const exclude = keysWhere(filters[group.key], 'exclude')
    if (group.key === 'resolution') {
      if (include.length > 0) params.resolution = include.join(',')
      if (exclude.length > 0) params.exclude_resolution = exclude.join(',')
    } else if (group.key === 'source') {
      if (include.length > 0) params.source = include.join(',')
      if (exclude.length > 0) params.exclude_source = exclude.join(',')
    } else {
      if (include.length > 0) params.hdr = include.join(',')
      if (exclude.length > 0) params.exclude_hdr = exclude.join(',')
    }
  }
  if (filters.freeOnly) params.free_only = true
  if (filters.excludeHr) params.exclude_hr = true
  const seeders = minSeedersValue(filters.minSeeders)
  if (seeders !== null) params.min_seeders = seeders
  const range = sizeRange(filters)
  if (!range.error) {
    if (range.min !== null) params.min_size_gb = range.min
    if (range.max !== null) params.max_size_gb = range.max
  }
  const includeWords = splitWords(filters.include)
  if (includeWords.length > 0) params.include = includeWords.join(',')
  const excludeWords = splitWords(filters.exclude)
  if (excludeWords.length > 0) params.exclude = excludeWords.join(',')
  if (filters.sites.length > 0) params.sites = filters.sites.join(',')
  return params
}

/* ---------- 流式搜索地址 ---------- */

export interface StreamTargetOptions {
  mediaType?: MediaType | null
  season?: number | null
  sites?: readonly number[]
  profileId?: number | null
}

function appendStreamOptions(params: URLSearchParams, options: StreamTargetOptions): void {
  if (options.mediaType === 'movie' || options.mediaType === 'tv') {
    params.set('media_type', options.mediaType)
  }
  if (options.mediaType === 'tv' && options.season !== null && options.season !== undefined) {
    params.set('season', String(options.season))
  }
  if (
    options.profileId !== null &&
    options.profileId !== undefined &&
    Number.isInteger(options.profileId) &&
    options.profileId > 0
  ) {
    params.set('profile_id', String(options.profileId))
  }
  if (options.sites && options.sites.length > 0) {
    params.set('sites', options.sites.join(','))
  }
}

export function titleStreamUrl(keyword: string, options: StreamTargetOptions = {}): string {
  const params = new URLSearchParams()
  params.set('keyword', keyword)
  appendStreamOptions(params, options)
  return `${getApiPrefix()}/search/title/stream?${params.toString()}`
}

export function mediaStreamUrl(
  source: string,
  id: string,
  options: StreamTargetOptions = {},
): string {
  const params = new URLSearchParams()
  appendStreamOptions(params, options)
  const query = params.toString()
  const base = `${getApiPrefix()}/search/media/${encodeURIComponent(source)}/${encodeURIComponent(id)}/stream`
  return query ? `${base}?${query}` : base
}

/* ---------- SSE 事件 ---------- */

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function stringOrNull(value: unknown): string | null {
  return typeof value === 'string' ? value : null
}

function numberOr(value: unknown, fallback: number): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : fallback
}

/** 解析 `data:` JSON；字段不合法时返回 null，不抛错。 */
export function parseSearchStreamEvent(data: string): SearchStreamEvent | null {
  let raw: unknown
  try {
    raw = JSON.parse(data)
  } catch {
    return null
  }
  if (!isRecord(raw) || typeof raw.type !== 'string') return null
  if (raw.type === 'start') {
    if (typeof raw.search_id !== 'string') return null
    return {
      type: 'start',
      search_id: raw.search_id,
      scope: typeof raw.scope === 'string' ? raw.scope : '',
      total_sites: Math.max(0, numberOr(raw.total_sites, 0)),
    }
  }
  if (raw.type === 'site') {
    if (!isRecord(raw.page)) return null
    const page = raw.page
    return {
      type: 'site',
      page: {
        source: typeof page.source === 'string' ? page.source : '',
        site_name: stringOrNull(page.site_name),
        site_page: numberOr(page.site_page, 0),
        can_continue: page.can_continue === true,
        error: stringOrNull(page.error),
      },
      elapsed_ms: Math.max(0, numberOr(raw.elapsed_ms, 0)),
      raw_count: Math.max(0, numberOr(raw.raw_count, 0)),
    }
  }
  if (raw.type === 'result') {
    // 后端 SiteResults 的字段名是 `site`（见 omni-engine SearchStreamEvent）；兼容旧字段 `page`。
    const page = raw.site ?? raw.page
    if (!isRecord(page) || !Array.isArray(raw.results)) return null
    return {
      type: 'result',
      site: {
        source: typeof page.source === 'string' ? page.source : '',
        site_name: stringOrNull(page.site_name),
        site_page: numberOr(page.site_page, 0),
        can_continue: page.can_continue === true,
        error: stringOrNull(page.error),
      },
      results: raw.results as SearchContext[],
      diagnostics: isRecord(raw.diagnostics)
        ? (raw.diagnostics as unknown as SearchDiagnostics)
        : emptyDiagnostics(),
    }
  }
  if (raw.type === 'done') {
    if (typeof raw.search_id !== 'string' || !Array.isArray(raw.results)) return null
    return {
      type: 'done',
      search_id: raw.search_id,
      results: raw.results as SearchContext[],
      diagnostics: isRecord(raw.diagnostics)
        ? (raw.diagnostics as unknown as SearchDiagnostics)
        : emptyDiagnostics(),
    }
  }
  if (raw.type === 'error') {
    return {
      type: 'error',
      code: typeof raw.code === 'string' ? raw.code : 'unknown_error',
      message: typeof raw.message === 'string' ? raw.message : '',
    }
  }
  return null
}

function emptyDiagnostics(): SearchDiagnostics {
  return {
    version: 1,
    search_id: '',
    scope: 'search',
    searched_sites: [],
    stage_counts: { candidates: 0, retained: 0 },
    rejection_reasons: [],
    warnings: [],
    site_timings: [],
  }
}

/** SSE `error` 事件的安全中文文案。 */
export function searchErrorLabel(code: string, message: string): string {
  const labels: Record<string, string> = {
    search_timeout: '搜索超时了，可以缩小范围后重试',
    storage_error: '搜索服务暂时不可用，请稍后再试',
    client_error: '影片资料暂时取不到，请稍后再试',
    not_found: '没有找到这部影片',
    invalid_query: '搜索条件不合法，请检查后重试',
    stream_failed: '搜索中断了，请重试',
    unauthorized: '登录已过期，请重新登录',
    rate_limited: '同时进行的搜索太多了（最多 4 个），请稍后再试',
    busy: '同时进行的搜索太多了（最多 4 个），请稍后再试',
  }
  const mapped = labels[code]
  if (mapped) return mapped
  if (/[\u4e00-\u9fff]/.test(message)) return message
  return '搜索出错了，请稍后再试'
}

/** 站点失败文案（接口对照 §5）。 */
export function siteErrorLabel(code: string | null | undefined): string {
  if (!code) return '搜索失败'
  if (code === 'timeout') return '超时'
  if (code === 'rate_limited') return '站点限流'
  if (code === 'parse_error' || code === 'response_too_large') return '页面无法识别'
  if (code === 'cooldown' || code === 'circuit_open') return '暂停访问'
  if (code === 'http_error' || code.startsWith('http_') || code === 'network_error') return '连接失败'
  if (code === 'unauthorized') return '登录已过期'
  if (code === 'network') return '连接中断'
  if (code === 'incomplete') return '没有返回结果'
  return '搜索失败'
}

/** 熔断冷却 / 暂停访问不提供重试。 */
export function isRetryableSiteError(code: string | null | undefined): boolean {
  return code !== 'cooldown' && code !== 'circuit_open'
}

/* ---------- 结果辅助 ---------- */

export function rejectionCount(diagnostics: SearchDiagnostics | null, code: string): number {
  if (!diagnostics) return 0
  const entry = diagnostics.rejection_reasons.find((reason) => reason.code === code)
  return entry ? Math.max(0, entry.count) : 0
}

export function resultKey(item: SearchContext): string {
  const torrent = item.torrent_info
  if (torrent) {
    const enclosure = torrent.enclosure?.trim()
    if (enclosure) return `e:${enclosure}`
    const pageUrl = torrent.page_url?.trim()
    if (pageUrl) return `p:${pageUrl}`
    return `t:${torrent.site_name ?? ''}|${torrent.title ?? ''}|${torrent.size}|${torrent.pubdate ?? ''}`
  }
  const meta = item.meta_info
  return `m:${meta?.name ?? ''}|${meta?.year ?? ''}|${meta?.season_episode ?? ''}`
}

export function dedupeResults(items: readonly SearchContext[]): SearchContext[] {
  const seen = new Set<string>()
  const result: SearchContext[] = []
  for (const item of items) {
    const key = resultKey(item)
    if (seen.has(key)) continue
    seen.add(key)
    result.push(item)
  }
  return result
}

/** 指定集数时：命中 episode_list 的保留；空 episode_list 视为整季，保留并标记。 */
export function matchesEpisode(item: SearchContext, episode: number | null): boolean {
  if (episode === null) return true
  const list = item.meta_info?.episode_list ?? []
  if (list.length === 0) return true
  return list.includes(episode)
}

export function filterByEpisode(items: readonly SearchContext[], episode: number | null): SearchContext[] {
  if (episode === null) return [...items]
  return items.filter((item) => matchesEpisode(item, episode))
}

export function isWholeSeason(item: SearchContext, episode: number | null): boolean {
  return episode !== null && (item.meta_info?.episode_list.length ?? 0) === 0
}

/* ---------- 本地筛选 / 排序（与后端 classify/filter 对齐） ---------- */

function rawText(item: SearchContext): string {
  const meta = item.meta_info
  const torrent = item.torrent_info
  let raw = ''
  if (meta) {
    raw += [
      meta.title,
      meta.subtitle,
      meta.name,
      meta.cn_name,
      meta.en_name,
      meta.original_name,
      meta.resource_type,
      meta.resource_effect,
      meta.resource_pix,
      meta.video_encode,
      meta.audio_encode,
      meta.resource_team,
      meta.web_source,
      meta.year,
      meta.season_episode,
    ]
      .join(' ')
      .toLowerCase()
    raw += ' '
  }
  if (torrent) {
    raw += `${(torrent.title ?? '').toLowerCase()} ${(torrent.description ?? '').toLowerCase()} `
    for (const label of torrent.labels) raw += `${label.toLowerCase()} `
  }
  return raw
}

function matchText(item: SearchContext): string {
  const meta = item.meta_info
  const torrent = item.torrent_info
  let text = ''
  if (meta) {
    text += [
      meta.title,
      meta.subtitle,
      meta.name,
      meta.cn_name,
      meta.en_name,
      meta.original_name,
      meta.resource_type,
      meta.resource_effect,
      meta.resource_pix,
      meta.video_encode,
      meta.audio_encode,
      meta.resource_team,
      meta.web_source,
      meta.year,
      meta.season_episode,
    ]
      .join(' ')
      .toLowerCase()
    text += ' '
  }
  if (torrent) {
    text += `${(torrent.title ?? '').toLowerCase()} ${(torrent.description ?? '').toLowerCase()} `
    for (const label of torrent.labels) text += `${label.toLowerCase()} `
  }
  return text
}

function containsToken(haystack: string, needle: string): boolean {
  if (!needle) return false
  let start = 0
  while (start <= haystack.length) {
    const index = haystack.indexOf(needle, start)
    if (index < 0) return false
    const before = index > 0 ? haystack.charAt(index - 1) : ''
    const after = haystack.charAt(index + needle.length)
    const beforeOk = index === 0 || !/[a-z0-9]/.test(before)
    const afterOk = index + needle.length >= haystack.length || !/[a-z0-9]/.test(after)
    if (beforeOk && afterOk) return true
    start = index + 1
  }
  return false
}

function containsAnyToken(haystack: string, needles: readonly string[]): boolean {
  return needles.some((needle) => containsToken(haystack, needle))
}

function detectResolution(meta: MetaInfo | null, raw: string): string {
  const pix = (meta?.resource_pix ?? '').toLowerCase()
  if (pix) {
    if (pix.includes('2160') || pix.includes('4k')) return '2160p'
    if (pix.includes('1080')) return '1080p'
    if (pix.includes('720')) return '720p'
    if (pix.includes('480') || pix.includes('576') || pix.includes('sd')) return 'sd'
  }
  if (containsAnyToken(raw, ['2160p', '2160', '4k'])) return '2160p'
  if (containsAnyToken(raw, ['1080p', '1080i', '1080'])) return '1080p'
  if (containsAnyToken(raw, ['720p', '720'])) return '720p'
  if (containsAnyToken(raw, ['480p', '576p', 'sd'])) return 'sd'
  return 'sd'
}

function detectSource(meta: MetaInfo | null, raw: string): string | null {
  if (containsToken(raw, 'remux')) return 'remux'
  const declared = (meta?.resource_type ?? '').toLowerCase()
  const declaredMap: readonly [string, string][] = [
    ['remux', 'remux'],
    ['bluray', 'bluray'],
    ['blu-ray', 'bluray'],
    ['bdrip', 'bluray'],
    ['brrip', 'bluray'],
    ['web-dl', 'web_dl'],
    ['webdl', 'web_dl'],
    ['web dl', 'web_dl'],
    ['webrip', 'webrip'],
    ['web-rip', 'webrip'],
    ['hdtv', 'hdtv'],
  ]
  for (const [needle, value] of declaredMap) {
    if (declared.includes(needle)) return value
  }
  if (containsToken(raw, 'remux')) return 'remux'
  if (containsAnyToken(raw, ['bluray', 'blu ray', 'blu.ray', 'blu_ray', 'blu-ray', 'bdrip', 'brrip'])) {
    return 'bluray'
  }
  if (containsAnyToken(raw, ['webdl', 'web dl', 'web.dl', 'web_dl', 'web-dl'])) return 'web_dl'
  if (containsAnyToken(raw, ['webrip', 'web rip', 'web.rip', 'web_rip', 'web-rip'])) return 'webrip'
  if (containsToken(raw, 'hdtv')) return 'hdtv'
  if ((meta?.web_source ?? '').trim() !== '') return 'web_dl'
  return null
}

function containsHdr10Plus(text: string): boolean {
  return containsAnyToken(text, ['hdr10+', 'hdr10 plus', 'hdr10plus'])
}

function hasDolbyVision(text: string): boolean {
  return containsAnyToken(text, [
    'dolby vision',
    'dolbyvision',
    'dolby.vision',
    'dolby_vision',
    'dolby-vision',
    'dovi',
    'dv',
  ])
}

function hasHdr(text: string): boolean {
  return containsAnyToken(text, ['hdr', 'hdr10', 'hdr vivid', 'hdr.vivid', 'hdr_vivid', 'hdr-vivid', 'hdrvivid'])
}

function detectHdr(meta: MetaInfo | null, raw: string): string {
  const effect = (meta?.resource_effect ?? '').toLowerCase()
  const declared = `${meta?.resource_effect ?? ''} ${meta?.resource_type ?? ''}`.toLowerCase()
  if (
    effect.includes('dolby vision') ||
    effect.includes('dolbyvision') ||
    effect.includes('dovi') ||
    hasDolbyVision(effect) ||
    hasDolbyVision(raw)
  ) {
    return 'dv'
  }
  if (containsHdr10Plus(declared) || containsHdr10Plus(raw)) return 'hdr10+'
  if (hasHdr(declared) || hasHdr(raw)) return 'hdr'
  return 'sdr'
}

function keywordHit(haystackLower: string, needle: string): boolean {
  return haystackLower.includes(needle.toLowerCase())
}

/** 本地筛选（仅用于流式追加、单站重试后缓存失效或缓存不可用时；与后端规则一致）。 */
export function matchesFilters(item: SearchContext, filters: SearchFilters): boolean {
  if (activeFilterCount(filters) === 0) return true
  const torrent = item.torrent_info
  if (!torrent) return false
  const meta = item.meta_info
  const raw = rawText(item)

  const resolution = detectResolution(meta, raw)
  const resInclude = keysWhere(filters.resolution, 'include')
  const resExclude = keysWhere(filters.resolution, 'exclude')
  if (resInclude.length > 0 && !resInclude.includes(resolution)) return false
  if (resExclude.includes(resolution)) return false

  const source = detectSource(meta, raw)
  const sourceInclude = keysWhere(filters.source, 'include')
  const sourceExclude = keysWhere(filters.source, 'exclude')
  if (sourceInclude.length > 0 && (source === null || !sourceInclude.includes(source))) return false
  if (source !== null && sourceExclude.includes(source)) return false

  const hdr = detectHdr(meta, raw)
  const hdrInclude = keysWhere(filters.hdr, 'include')
  const hdrExclude = keysWhere(filters.hdr, 'exclude')
  if (hdrInclude.length > 0 && !hdrInclude.includes(hdr)) return false
  if (hdrExclude.includes(hdr)) return false

  if (filters.freeOnly && torrent.download_factor !== 0) return false
  if (filters.excludeHr && torrent.hit_and_run) return false

  const minSeeders = minSeedersValue(filters.minSeeders)
  if (minSeeders !== null && torrent.seeders < minSeeders) return false

  const range = sizeRange(filters)
  if (!range.error) {
    // 与后端一致：配置了任一体积硬过滤时，缺失/未知体积（size == 0）一律拒绝。
    if ((range.min !== null || range.max !== null) && torrent.size === 0) return false
    const gib = 1024 * 1024 * 1024
    if (range.min !== null && torrent.size < range.min * gib) return false
    if (range.max !== null && torrent.size > range.max * gib) return false
  }

  const includeWords = splitWords(filters.include)
  const excludeWords = splitWords(filters.exclude)
  if (includeWords.length > 0 || excludeWords.length > 0) {
    const text = matchText(item)
    if (includeWords.length > 0 && !includeWords.some((word) => keywordHit(text, word))) return false
    if (excludeWords.some((word) => keywordHit(text, word))) return false
  }

  if (filters.sites.length > 0) {
    if (torrent.site === null || !filters.sites.includes(torrent.site)) return false
  }
  return true
}

export function localFilterResults(items: readonly SearchContext[], filters: SearchFilters): SearchContext[] {
  return items.filter((item) => matchesFilters(item, filters))
}

function contextScore(item: SearchContext): number {
  return item.score_breakdown?.total ?? 0
}

function contextSeeders(item: SearchContext): number {
  return item.torrent_info?.seeders ?? 0
}

function contextSize(item: SearchContext): number {
  return item.torrent_info?.size ?? 0
}

function contextTitle(item: SearchContext): string {
  return item.torrent_info?.title ?? ''
}

function contextSiteId(item: SearchContext): number {
  return item.torrent_info?.site ?? 0
}

function parsePubdateKey(raw: string | null | undefined): number | null {
  const trimmed = (raw ?? '').trim()
  if (!trimmed || !/^[\x20-\x7e]+$/.test(trimmed)) return null
  if (/^[+-]?\d+$/.test(trimmed)) {
    const value = Number(trimmed)
    if (!Number.isFinite(value)) return null
    return Math.abs(value) >= 1_000_000_000_000 ? Math.trunc(value / 1000) : value
  }
  const parsed = Date.parse(trimmed)
  if (!Number.isFinite(parsed)) return null
  return Math.trunc(parsed / 1000)
}

function comparePubdate(left: SearchContext, right: SearchContext, asc: boolean): number {
  const leftKey = parsePubdateKey(left.torrent_info?.pubdate)
  const rightKey = parsePubdateKey(right.torrent_info?.pubdate)
  if (leftKey !== null && rightKey !== null) {
    const primary = rightKey - leftKey
    return asc ? -primary : primary
  }
  if (leftKey !== null) return -1
  if (rightKey !== null) return 1
  return 0
}

function compareContexts(left: SearchContext, right: SearchContext, sortBy: SearchSortKey, asc: boolean): number {
  let primary = 0
  if (sortBy === 'score') primary = contextScore(right) - contextScore(left)
  else if (sortBy === 'seeders') primary = contextSeeders(right) - contextSeeders(left)
  else if (sortBy === 'size') primary = contextSize(right) - contextSize(left)
  else primary = comparePubdate(left, right, asc)
  if (sortBy !== 'pubdate' && asc) primary = -primary
  if (primary !== 0) return primary
  const scoreTie = contextScore(right) - contextScore(left)
  if (scoreTie !== 0) return scoreTie
  const seedersTie = contextSeeders(right) - contextSeeders(left)
  if (seedersTie !== 0) return seedersTie
  const titleTie = compareText(contextTitle(left), contextTitle(right))
  if (titleTie !== 0) return titleTie
  const siteTie = contextSiteId(left) - contextSiteId(right)
  if (siteTie !== 0) return siteTie
  const enclosureTie = compareText(left.torrent_info?.enclosure ?? '', right.torrent_info?.enclosure ?? '')
  if (enclosureTie !== 0) return enclosureTie
  return compareText(left.torrent_info?.page_url ?? '', right.torrent_info?.page_url ?? '')
}

function compareText(left: string, right: string): number {
  if (left < right) return -1
  if (left > right) return 1
  return 0
}

export function sortSearchResults(
  items: readonly SearchContext[],
  sortBy: SearchSortKey,
  asc: boolean,
): SearchContext[] {
  return [...items].sort((left, right) => compareContexts(left, right, sortBy, asc))
}

/* ---------- 结果行模型 ---------- */

export interface SearchRow {
  key: string
  item: SearchContext
  title: string
  siteName: string
  siteId: number | null
  sizeBytes: number
  sizeText: string
  seeders: number
  total: number
  max: number
  score: ParsedScore
  badges: string[]
  promoLabel: string
  wholeSeason: boolean
  downloadFactor: number | null
  uploadFactor: number | null
  best: boolean
}

/** 结果行「推送」按钮的内联状态（成功态由活跃下载列表派生为 done）。 */
export interface RowPushState {
  phase: 'idle' | 'loading' | 'error' | 'duplicate'
  error: string
}

export function buildSearchRow(
  item: SearchContext,
  profile: PriorityProfileView | null,
  best: boolean,
  wholeSeason: boolean,
): SearchRow {
  const torrent: TorrentInfo | null = item.torrent_info
  const rules = profile?.rules ?? null
  const breakdown = item.score_breakdown
  const score: ParsedScore = breakdown
    ? parseScoreBreakdown(breakdown, rules, profile?.name ?? null)
    : {
        parts: [],
        total: 0,
        max: topScoreForRules(rules),
        by: profile?.name?.trim() || BUILTIN_PROFILE_NAME,
      }
  const badges = torrentBadges(item)
  if (wholeSeason) badges.push('整季')
  const promo = promoFromFactors(torrent?.download_factor ?? null, torrent?.upload_factor ?? null)
  return {
    key: resultKey(item),
    item,
    title: torrent?.title?.trim() || '未命名资源',
    siteName: torrent?.site_name?.trim() || '未知站点',
    siteId: torrent?.site ?? null,
    sizeBytes: torrent?.size ?? 0,
    sizeText: formatBytes(torrent?.size ?? 0),
    seeders: torrent?.seeders ?? 0,
    total: score.total,
    max: score.max,
    score,
    badges,
    promoLabel: promo ?? '',
    wholeSeason,
    downloadFactor: torrent?.download_factor ?? null,
    uploadFactor: torrent?.upload_factor ?? null,
    best,
  }
}

/* ---------- 识别结果 → 搜索目标 ---------- */

export interface SearchTarget {
  mode: 'title' | 'media'
  keyword: string
  mediaType: MediaType | null
  mediaSource: string | null
  mediaId: string | null
  season: number | null
  episode: number | null
  title: string
  year: string | null
  /** 用户说明这不是影片，只按名称找。 */
  byName?: boolean
}

function validMediaId(value: string | null | undefined): string | null {
  const trimmed = (value ?? '').trim()
  if (!/^\d+$/.test(trimmed)) return null
  const numeric = Number(trimmed)
  if (!Number.isFinite(numeric) || numeric <= 0) return null
  return trimmed
}

export function titleTarget(keyword: string, options: Partial<SearchTarget> = {}): SearchTarget {
  return {
    mode: 'title',
    keyword,
    mediaType: options.mediaType ?? null,
    mediaSource: null,
    mediaId: null,
    season: null,
    episode: options.episode ?? null,
    title: options.title ?? keyword,
    year: options.year ?? null,
    byName: options.byName,
  }
}

/** 影片在资料库里的唯一编号；没有有效编号时为 null。 */
export function mediaRef(info: MediaInfo): { source: 'tmdb' | 'douban'; id: string; key: string } | null {
  const tmdb = info.tmdb_id === null ? null : validMediaId(String(info.tmdb_id))
  const douban = validMediaId(info.douban_id)
  const source = tmdb !== null && (info.source !== 'douban' || douban === null) ? 'tmdb' : 'douban'
  const id = source === 'tmdb' ? tmdb : douban
  return id === null ? null : { source, id, key: `${source}:${info.type}:${id}` }
}

/** 识别结果 → 精准影片目标（tmdb/douban 且有有效 ID）或识别片名关键词目标。 */
export function targetFromRecognition(context: RecognizeContext, raw: string): SearchTarget {
  const meta = context.meta_info
  const info = context.media_info
  const ref = info ? mediaRef(info) : null
  let source: string | null = ref?.source ?? null
  let id: string | null = ref?.id ?? null
  if ((source === null || id === null) && (meta.media_source === 'tmdb' || meta.media_source === 'douban')) {
    source = meta.media_source
    id = validMediaId(meta.media_id)
  }
  const keyword =
    meta.name.trim() || meta.cn_name.trim() || meta.en_name.trim() || info?.title?.trim() || raw.trim()
  const mediaType: MediaType | null =
    info?.type === 'tv' || info?.type === 'movie'
      ? info.type
      : meta.type === 'tv' || meta.type === 'movie'
        ? meta.type
        : meta.episode_list.length > 0 || meta.season_list.length > 0
          ? 'tv'
          : null
  const isTv = mediaType === 'tv'
  let episode: number | null = null
  if (isTv) {
    if (meta.episode_list.length === 1) episode = meta.episode_list[0] ?? null
    else if (meta.begin_episode !== null && meta.begin_episode === meta.end_episode) episode = meta.begin_episode
  }
  if (source !== null && id !== null) {
    return {
      mode: 'media',
      keyword,
      mediaType,
      mediaSource: source,
      mediaId: id,
      season: isTv ? (meta.begin_season ?? meta.season_list[0] ?? 1) : null,
      episode,
      title: info?.title?.trim() || keyword || raw.trim(),
      year: info?.year ?? (meta.year || null),
    }
  }
  return titleTarget(keyword || raw.trim(), {
    mediaType,
    episode,
    title: info?.title?.trim() || keyword || raw.trim(),
    year: info?.year ?? (meta.year || null),
  })
}

export interface RecognitionLine {
  title: string
  tokens: string[]
}

export function recognitionLine(context: RecognizeContext): RecognitionLine | null {
  const info = context.media_info
  const meta = context.meta_info
  const title = (info?.title || meta.cn_name || meta.name || meta.en_name || meta.title || '').trim()
  if (!title) return null
  const tokens: string[] = []
  const year = (info?.year || meta.year || '').trim()
  if (year) tokens.push(year)
  const seasonEpisode = meta.season_episode.trim()
  if (seasonEpisode) tokens.push(seasonEpisode)
  const pix = meta.resource_pix.toLowerCase()
  if (pix) {
    if (pix.includes('2160') || pix.includes('4k')) tokens.push('4K')
    else if (pix.includes('1080')) tokens.push('1080P')
    else if (pix.includes('720')) tokens.push('720P')
    else tokens.push(meta.resource_pix.toUpperCase())
  }
  const typeText = meta.resource_type.trim()
  if (typeText) {
    const upper = typeText.toUpperCase()
    if (!tokens.some((token) => token.toUpperCase() === upper)) tokens.push(typeText)
  }
  const effect = meta.resource_effect.trim()
  if (effect && !typeText.toUpperCase().includes(effect.toUpperCase())) {
    const upper = effect.toUpperCase()
    if (!tokens.some((token) => token.toUpperCase() === upper)) tokens.push(effect)
  }
  return { title, tokens }
}

/* ---------- 路由参数 ---------- */

export interface RouteSearchRequest {
  q: string
  target: SearchTarget | null
}

function queryFirst(value: LocationQuery[string]): string {
  if (typeof value === 'string') return value
  if (Array.isArray(value)) {
    const found = value.find((entry): entry is string => typeof entry === 'string')
    return found ?? ''
  }
  return ''
}

function parsePositiveInt(raw: string): number | null {
  const trimmed = raw.trim()
  if (!/^\d+$/.test(trimmed)) return null
  const value = Number(trimmed)
  if (!Number.isFinite(value) || value <= 0) return null
  return Math.floor(value)
}

/**
 * 解析 `/search` 查询参数，兼容两种既有跳入格式：
 * `?q=...` 与 `?source=tmdb&id=...&media_type=tv&season=1&episode=5&title=...`（也接受 `type` 别名）。
 */
export function parseRouteSearch(query: LocationQuery): RouteSearchRequest | null {
  const q = queryFirst(query.q).trim()
  const title = queryFirst(query.title).trim()
  const source = queryFirst(query.source).trim()
  const id = queryFirst(query.id).trim()
  const typeRaw = (queryFirst(query.media_type) || queryFirst(query.type)).trim()
  const mediaType: MediaType | null = typeRaw === 'tv' ? 'tv' : typeRaw === 'movie' ? 'movie' : null
  const season = parsePositiveInt(queryFirst(query.season))
  const episode = parsePositiveInt(queryFirst(query.episode))
  const display = q || title
  if (!display && !source && !id) return null
  if (
    (source === 'tmdb' || source === 'douban') &&
    /^\d+$/.test(id) &&
    Number(id) > 0
  ) {
    const isTv = mediaType === 'tv' || (mediaType === null && (season !== null || episode !== null))
    return {
      q: display,
      target: {
        mode: 'media',
        keyword: display || title,
        mediaType: mediaType ?? (isTv ? 'tv' : null),
        mediaSource: source,
        mediaId: id,
        season: isTv ? (season ?? 1) : null,
        episode: isTv ? episode : null,
        title: title || display,
        year: null,
      },
    }
  }
  if (!display) return null
  return { q: display, target: null }
}
