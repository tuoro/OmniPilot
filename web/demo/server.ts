/** 演示站的模拟后端：数据都在内存里，改动立即生效，刷新页面就恢复原样。 */
import type {
  DownloaderRecord,
  LiveDownload,
  McpApiKeyRecord,
  MediaServerRecord,
  ModuleView,
  MusicTagRequest,
  NotificationView,
  PriorityProfileRules,
  PriorityProfileView,
  SearchContext,
  SearchDiagnostics,
  SearchStreamEvent,
  SiteRecord,
  SubscriptionRecord,
  TransferRecord,
  User,
  WatchDirectoryRecord,
  WebhookView,
} from '../src/api/types'
import { matchesFilters, sortSearchResults, type SearchSortKey } from '../src/lib/search'
import { DEFAULT_WEIGHTS } from '../src/lib/scoring'
import {
  airedEpisodes,
  DAY,
  filmsByName,
  findFilm,
  mediaInfo,
  MUSIC_FILES,
  MUSIC_ROOT,
  RELEASES,
  searchReleases,
  seasonInfo,
  type Film,
} from './films'
import {
  audioResults,
  filtersFromQuery,
  filtersFromRules,
  meta,
  scored,
  siteResults,
  SITES,
  type DemoSite,
} from './torrents'

const GB = 2 ** 30
const MB = 2 ** 20
const HIDDEN = '[REDACTED]'
const now = (): number => Math.floor(Date.now() / 1000)
const START = now()
const at = (hoursAgo: number): number => START - Math.round(hoursAgo * 3600)
const pad = (value: number): string => String(value).padStart(2, '0')
const stamp = { created_at: at(900), updated_at: at(30) }

export const ME: User = { id: 1, name: '小满', email: null, is_active: true, is_superuser: true, avatar: null, is_otp: false }

/* ---------- 初始数据 ---------- */

const users: User[] = [
  ME,
  { ...ME, id: 2, name: '阿树', is_superuser: false },
  { ...ME, id: 3, name: '老周', is_superuser: false },
]

const sites: SiteRecord[] = SITES.map((site) => ({
  id: site.id,
  name: site.name,
  domain: `site${site.id}.example`,
  url: `https://site${site.id}.example/`,
  priority: site.priority,
  rss: null,
  cookie: HIDDEN,
  ua: null,
  apikey: null,
  token: null,
  filter: null,
  note: null,
  limit_interval: null,
  limit_count: null,
  limit_seconds: null,
  timeout: 15,
  is_active: true,
  updated_at: at(30),
}))

const downloader = (id: number, name: string, kind: DownloaderRecord['kind'], port: number): DownloaderRecord => ({
  id,
  name,
  kind,
  base_url: `http://${kind}:${port}`,
  username: 'admin',
  password: HIDDEN,
  default_save_path: '/downloads',
  default_category: null,
  default_tags: [],
  is_default: id === 1,
  is_active: true,
  timeout_secs: 15,
  ...stamp,
})
const downloaders = [
  downloader(1, 'qBittorrent', 'qbittorrent', 8080),
  downloader(2, 'Transmission', 'transmission', 9091),
]

const watcher = (id: number, name: string, folder: string, type: 'movie' | 'tv'): WatchDirectoryRecord => ({
  id,
  name,
  source_dir: `/downloads/${folder}`,
  target_dir: `/media/${name}`,
  transfer_mode: 'hardlink',
  media_type: type,
  rename_template: null,
  overwrite_mode: 'skip',
  scrape_nfo: true,
  download_artwork: true,
  auto_refresh_media_servers: true,
  is_active: true,
  ...stamp,
})
const watchers = [watcher(1, '电影', 'movies', 'movie'), watcher(2, '剧集', 'tv', 'tv')]

const mediaServers: MediaServerRecord[] = [
  { id: 1, name: '客厅 Jellyfin', kind: 'jellyfin', base_url: 'http://jellyfin:8096', api_key: HIDDEN, is_active: true, timeout_secs: 15, ...stamp },
]

const rules = (
  filter: Partial<PriorityProfileRules['filter']> = {},
  weights: Partial<PriorityProfileRules['weights']> = {},
  custom_rules: PriorityProfileRules['custom_rules'] = [],
): PriorityProfileRules => ({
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
    ...filter,
  },
  weights: { ...DEFAULT_WEIGHTS, ...weights },
  custom_rules,
})
const profile = (id: number, name: string, description: string, value: PriorityProfileRules): PriorityProfileView => ({
  id,
  name,
  description,
  is_default: id === 1,
  rules: value,
  rules_json: '',
  ...stamp,
})
const profiles = [
  profile(1, 'Balanced 4K', '默认权重：画质、片源、HDR、语言、促销与健康度均衡评分', rules()),
  profile(2, 'Freeleech First', '免费/2xFree 优先，排除 H&R 种子', rules({ exclude_hr: true }, { promotion_free: 900, promotion_2x_free: 1000 })),
  profile(3, '1080p Light', '仅 1080p WEB-DL/BluRay，体积不超过 20 GB，排除 H&R', rules({ resolutions: ['1080p'], video_sources: ['web_dl', 'bluray'], max_size_gb: 20, exclude_hr: true })),
  profile(4, '收藏级电影', '想长期留着的电影，只收 REMUX', rules({ video_sources: ['remux'], min_seeders: 3 }, { hdr_dolby_vision: 300 }, [{ label: '常用制作组', pattern: 'gnkg', delta: 300 }])),
]

const upTo = (count: number): number[] => Array.from({ length: count }, (_, index) => index + 1)
const subscription = (
  id: number,
  mediaId: number,
  userId: number,
  status: SubscriptionRecord['status'],
  have: number,
  resolution = '2160p',
): SubscriptionRecord => {
  const film = findFilm(mediaId)!
  return {
    id,
    user_id: userId,
    title: film.cn,
    media_type: film.episodes ? 'tv' : 'movie',
    media_source: 'tmdb',
    media_id: String(mediaId),
    year: film.year,
    season: film.season ?? null,
    total_episodes: film.episodes?.length ?? null,
    downloaded_episodes: upTo(have),
    quality_filter: null,
    resolution_filter: resolution,
    site_ids: [],
    downloader_id: null,
    save_path: null,
    priority_profile_id: null,
    status,
    check_interval_secs: 3600,
    last_checked_at: at(0.4),
    next_check_at: START + 2200,
    last_error: null,
    ...stamp,
  }
}
const subscriptions = [
  subscription(1, 1002, 1, 'active', 7),
  subscription(2, 1004, 1, 'active', 3),
  subscription(3, 1005, 2, 'active', 3),
  subscription(4, 1001, 1, 'active', 0),
  subscription(5, 1007, 3, 'active', 0, '2160p,1080p'),
  subscription(6, 1011, 2, 'paused', 4, '2160p,1080p'),
  subscription(7, 1008, 1, 'completed', 8),
]

const hash = (text: string): string => {
  let value = ''
  for (let round = 0; value.length < 40; round += 1) {
    let part = 2_166_136_261 ^ round
    for (const char of text) part = Math.imul(part ^ char.codePointAt(0)!, 16_777_619)
    value += (part >>> 0).toString(16).padStart(8, '0')
  }
  return value.slice(0, 40)
}

/** `rate` 是这个任务跑起来时的下载速度（字节/秒）。 */
type Task = LiveDownload & { rate: number }

function task(part: {
  title: string
  size: number
  rate: number
  film: Film | null
  episode?: number | null
  downloader: number
  site: string | null
  progress?: number
  status?: LiveDownload['status']
}): Task {
  const site = sites.find((item) => item.name === part.site)
  const progress = part.progress ?? 0
  const seeding = progress >= 1
  return {
    downloader_id: part.downloader,
    downloader_name: downloaders.find((item) => item.id === part.downloader)?.name ?? '',
    info_hash: hash(part.title),
    title: part.title,
    status: part.status ?? 'downloading',
    progress,
    download_speed: 0,
    upload_speed: seeding ? Math.round(7.4 * MB) : 0,
    eta: null,
    size_bytes: Math.round(part.size),
    downloaded_bytes: Math.round(part.size * progress),
    save_path: part.film?.episodes ? '/downloads/tv' : '/downloads/movies',
    category: null,
    tags: [],
    ratio: seeding ? 2.41 : 0.1,
    seeds: 18,
    peers: 3,
    added_on: seeding ? at(50) : now(),
    completion_on: seeding ? at(48) : null,
    error: null,
    download_limit: null,
    upload_limit: null,
    task_id: ++lastId,
    user_id: 1,
    site_id: site?.id ?? null,
    site_name: site?.name ?? null,
    media_type: part.film ? (part.film.episodes ? 'tv' : 'movie') : 'unknown',
    media_source: part.film ? 'tmdb' : null,
    media_id: part.film ? String(part.film.id) : null,
    season: part.film?.season ?? null,
    episodes: part.episode ? String(part.episode) : null,
    rate: part.rate,
  }
}
let lastId = 400
const downloads: Task[] = [
  task({ title: 'Neon.Monsoon.S01E04.2160p.WEB-DL.HDR10+.DDP5.1.Atmos.H.265-OAK', size: 5.8 * GB, rate: 46 * MB, film: findFilm(1004)!, episode: 4, downloader: 1, site: '橡树', progress: 0.62 }),
  task({ title: 'Letters.from.Polar.Night.S02E08.2160p.WEB-DL.DV.DDP5.1.Atmos.H.265-GNKG', size: 9.2 * GB, rate: 38 * MB, film: findFilm(1002)!, episode: 8, downloader: 1, site: '银杏', progress: 0.31 }),
  task({ title: 'Castling.2026.2160p.UHD.BluRay.REMUX.DV.HEVC.TrueHD.7.1.Atmos-NTH', size: 71.6 * GB, rate: 27 * MB, film: findFilm(1006)!, downloader: 2, site: '北辰', progress: 0.228 }),
  task({ title: 'Tenants.of.the.Stars.S01E05.1080p.WEB-DL.DDP5.1.H.264-LUM', size: 3.4 * GB, rate: 21 * MB, film: findFilm(1011)!, episode: 5, downloader: 2, site: '拾光', progress: 0.47, status: 'paused' }),
  task({ title: 'Behind.the.Curtain.2024.2160p.UHD.BluRay.REMUX.HDR10.HEVC.DTS-HD.MA.5.1-GNKG', size: 64.3 * GB, rate: 0, film: findFilm(1010)!, downloader: 1, site: '银杏', progress: 1, status: 'seeding' }),
]

function transfer(film: Film, episode: number | null, size: number, when: number, file?: string): TransferRecord {
  const folder = `${film.cn} (${film.year})`
  const name = episode ? `${film.cn} S${pad(film.season ?? 1)}E${pad(episode)}` : folder
  return {
    id: ++lastId,
    user_id: null,
    watch_directory_id: episode ? 2 : 1,
    source_path: `/downloads/${episode ? 'tv' : 'movies'}/${file ?? name}.mkv`,
    target_path: episode
      ? `/media/剧集/${folder}/Season ${pad(film.season ?? 1)}/${name}.mkv`
      : `/media/电影/${folder}/${name}.mkv`,
    transfer_mode: 'hardlink',
    status: 'completed',
    media_type: film.episodes ? 'tv' : 'movie',
    media_source: 'tmdb',
    media_id: String(film.id),
    title: film.cn,
    year: film.year,
    season: episode ? (film.season ?? 1) : null,
    episode,
    file_size: Math.round(size),
    nfo_written: true,
    artwork_written: true,
    error_message: null,
    created_at: when,
    updated_at: when,
  }
}
/** 已经有的每一集都有入库记录，播出当晚入库。 */
function history(mediaId: number, size: number, file: string): TransferRecord[] {
  const film = findFilm(mediaId)!
  const have = subscriptions.find((item) => item.media_id === String(mediaId))?.downloaded_episodes ?? []
  const aired = (episode: number): number => at(((film.started ?? 0) - (episode - 1) * 7) * 24 - 2)
  return have.map((episode) => transfer(film, episode, size * GB, aired(episode), file.replace('{episode}', pad(episode))))
}
/** 新的在前。 */
const transfers: TransferRecord[] = [
  transfer(findFilm(1003)!, null, 68.2 * GB, at(3), 'Echoes.of.Sand.2025.2160p.UHD.BluRay.REMUX.DV.HEVC.TrueHD.7.1.Atmos-NTH'),
  transfer(findFilm(1009)!, null, 24.6 * GB, at(26), 'The.Last.Train.of.Summer.2025.2160p.UHD.BluRay.HDR10.x265-NTH'),
  transfer(findFilm(1010)!, null, 64.3 * GB, at(49), 'Behind.the.Curtain.2024.2160p.UHD.BluRay.REMUX.HDR10.HEVC.DTS-HD.MA.5.1-GNKG'),
  ...history(1002, 8.9, 'Letters.from.Polar.Night.S02E{episode}.2160p.WEB-DL.DV.DDP5.1.Atmos.H.265-GNKG'),
  ...history(1004, 5.6, 'Neon.Monsoon.S01E{episode}.2160p.WEB-DL.HDR10+.H.265-OAK'),
  ...history(1005, 11.4, 'Beneath.the.Blue.S01E{episode}.2160p.WEB-DL.DV-AVIS'),
  ...history(1011, 3.2, 'Tenants.of.the.Stars.S01E{episode}.1080p.WEB-DL.DDP5.1.H.264-LUM'),
  ...history(1008, 9.8, 'Floor.Nine.S01E{episode}.2160p.WEB-DL.DV-LUM'),
].sort((left, right) => right.created_at - left.created_at)

const appModule = (id: string, interval: number, summary?: string): ModuleView => ({
  id,
  enabled: summary !== undefined,
  config: null,
  config_keys: [],
  has_config: false,
  has_secret: false,
  interval_secs: interval,
  last_run_at: summary === undefined ? null : at(2),
  last_status: summary === undefined ? null : 'ok',
  last_summary: summary ?? null,
  updated_at: at(2),
})
const modules = [
  appModule('site_checkin', 86_400),
  appModule('site_stats_sync', 3600),
  appModule('notifications', 300),
  appModule('media_refresh', 300),
  appModule('subtitle_fetch', 3600),
]
const notifications: NotificationView[] = []
const webhooks: WebhookView[] = [
  { id: 1, name: '家庭助理', url: `https://home.example/hook/${HIDDEN}`, has_secret: true, events: ['transfer_completed', 'transfer_failed'], enabled: true, timeout_secs: 10, ...stamp },
]
const mcpKeys: McpApiKeyRecord[] = [
  { id: 1, user_id: 1, name: 'Claude Desktop', key_prefix: 'omcp_Demo123', scopes: ['media:read', 'search:read', 'downloads:read', 'downloads:write'], is_active: true, expires_at: START + 90 * DAY, last_used_at: at(1), ...stamp },
]
const settings = new Map<string, unknown>([
  ['tmdb.api_key', HIDDEN],
  ['tmdb.base_url', 'https://api.themoviedb.org/3'],
])

/* ---------- 下载进度 ---------- */

let tickedAt = Date.now()

/** 按经过的时间推进下载；完成后入库，并记到对应的追更里。 */
function tick(): void {
  const seconds = (Date.now() - tickedAt) / 1000
  tickedAt = Date.now()
  for (const item of downloads) {
    if (item.status !== 'downloading') {
      item.download_speed = 0
      item.eta = null
      continue
    }
    const speed = Math.min(item.download_limit || Infinity, item.rate) * (0.92 + Math.random() * 0.16)
    const bytes = Math.min(item.size_bytes, item.downloaded_bytes + speed * seconds)
    item.download_speed = Math.round(speed)
    item.upload_speed = Math.round(speed * 0.04)
    item.downloaded_bytes = Math.round(bytes)
    item.progress = bytes / item.size_bytes
    item.eta = Math.round((item.size_bytes - bytes) / speed)
    if (item.progress < 1) continue
    Object.assign(item, { status: 'seeding', download_speed: 0, upload_speed: 3 * MB, eta: null, completion_on: now() })
    const film = item.media_id ? findFilm(item.media_id) : undefined
    if (!film) continue
    // 整季包按已经播出的集数逐集入库。
    const episodes = film.episodes ? (item.episodes?.split(',').map(Number) ?? upTo(airedEpisodes(film))) : [null]
    for (const episode of episodes) {
      transfers.unshift(transfer(film, episode, item.size_bytes / episodes.length, now(), item.title))
      if (episode) markDownloaded(film, episode)
    }
  }
}

function markDownloaded(film: Film, episode: number): void {
  const entry = subscriptions.find((item) => item.media_id === String(film.id))
  if (!entry || entry.downloaded_episodes.includes(episode)) return
  entry.downloaded_episodes = [...entry.downloaded_episodes, episode].sort((left, right) => left - right)
  if (entry.downloaded_episodes.length === entry.total_episodes) entry.status = 'completed'
}

/* ---------- 搜索 ---------- */

/** 见过的片源；推送下载时用下载地址找回名称、大小和影片。 */
const seen = new Map<string, SearchContext>()
let last: { id: string; results: SearchContext[]; diagnostics: SearchDiagnostics } | null = null

const profileFor = (id: string | number | null): PriorityProfileView =>
  profiles.find((item) => item.id === Number(id)) ?? profiles.find((item) => item.is_default) ?? profiles[0]!

const allowed = (items: SearchContext[], value: PriorityProfileView): SearchContext[] => {
  const filters = filtersFromRules(value.rules.filter)
  return items.map((item) => scored(item, value.rules)).filter((item) => matchesFilters(item, filters))
}

interface SearchPlan {
  sites: (DemoSite & { results: SearchContext[] })[]
  profile: PriorityProfileView
}

function planSearch(path: string, query: URLSearchParams): SearchPlan {
  const [, , kind, , mediaId] = path.split('/')
  const keyword = query.get('keyword') ?? ''
  const films = kind === 'media' ? [findFilm(mediaId ?? '')].flatMap((film) => film ?? []) : filmsByName(keyword)
  const only = (query.get('sites') ?? '').split(',').filter(Boolean).map(Number)
  const season = Number(query.get('season')) || undefined
  const active = sites.filter((site) => site.is_active && (only.length === 0 || only.includes(site.id)))
  return {
    profile: profileFor(query.get('profile_id')),
    sites: active.map((site) => {
      const known = SITES.find((item) => item.id === site.id)
      const demo: DemoSite = known
        ? // 单独重试时这个站点就有回应了。
          { ...known, name: site.name, priority: site.priority, silent: known.silent && only.length === 0 }
        : { id: site.id, name: site.name, priority: site.priority, delay: 800 }
      const results = known && !demo.silent ? [...films.flatMap((film) => siteResults(film, demo, season)), ...audioResults(keyword, demo)] : []
      for (const item of results) seen.set(item.torrent_info!.enclosure!, item)
      return { ...demo, results }
    }),
  }
}

function diagnose(id: string, done: SearchPlan['sites'], kept: number): SearchDiagnostics {
  const raw = done.reduce((sum, site) => sum + site.results.length, 0)
  const outcome = (site: DemoSite): string => (site.silent ? 'error' : 'success')
  return {
    version: 1,
    search_id: id,
    scope: 'search',
    searched_sites: done.map((site) => ({ site_id: site.id, site_name: site.name, attempted: true, outcome: outcome(site), raw_count: site.results.length })),
    stage_counts: { candidates: raw, retained: kept },
    rejection_reasons: raw > kept ? [{ code: 'priority_filter', count: raw - kept }] : [],
    warnings: done.filter((site) => site.silent).map((site) => ({ code: 'provider_error', message: 'timeout', site_id: site.id, site_name: site.name })),
    site_timings: done.map((site) => ({ site_id: site.id, site_name: site.name, elapsed_ms: site.delay, outcome: outcome(site) })),
  }
}

/** 流式搜索：各站点按自己的速度陆续返回。返回取消函数。 */
export function streamSearch(path: string, query: URLSearchParams, send: (event: SearchStreamEvent) => void): () => void {
  const plan = planSearch(path, query)
  const id = `demo-${Date.now()}`
  const done: SearchPlan['sites'] = []
  const timers: number[] = []
  const later = (delay: number, run: () => void): void => void timers.push(window.setTimeout(run, delay))
  later(0, () => send({ type: 'start', search_id: id, scope: 'search', total_sites: plan.sites.length }))
  for (const site of plan.sites) {
    later(site.delay, () => {
      done.push(site)
      const page = { source: `site-${site.id}`, site_name: site.name, site_page: 0, can_continue: false, error: site.silent ? 'timeout' : null }
      const results = allowed(site.results, plan.profile)
      const total = done.flatMap((item) => item.results)
      const kept = sortSearchResults(allowed(total, plan.profile), 'score', false)
      const diagnostics = diagnose(id, done, kept.length)
      send({ type: 'site', page, elapsed_ms: site.delay, raw_count: site.results.length })
      send({ type: 'result', site: page, results, diagnostics })
      if (done.length < plan.sites.length) return
      if (!query.get('sites')) last = { id, results: total, diagnostics }
      send({ type: 'done', search_id: id, results: kept, diagnostics })
    })
  }
  return () => timers.forEach((timer) => window.clearTimeout(timer))
}

/** 从输入里认出片名、年份、季集和画质。 */
function recognize(raw: string): unknown {
  const text = raw.replace(/[._]+/g, ' ').replace(/\.(mkv|mp4|ts|torrent)$/i, '')
  const chinese = (value: string | undefined): number | null => (value ? '零一二三四五六七八九十'.indexOf(value) : -1) >= 0 ? '零一二三四五六七八九十'.indexOf(value!) : Number(value) || null
  const tag = /\bS(\d{1,2})(?:\s?E(\d{1,3}))?\b/i.exec(text)
  const season = tag ? Number(tag[1]) : chinese(/第\s*([一二三四五六七八九十\d]+)\s*季/.exec(text)?.[1])
  const episode = tag?.[2] ? Number(tag[2]) : Number(/第\s*(\d{1,3})\s*[集话]/.exec(text)?.[1]) || null
  const spec = /\b(2160p|1080p|720p|4K|REMUX|UHD|Blu-?Ray|WEB-?DL|WEBRip|HDTV|S\d{1,2}(?:\s?E\d+)?|(?:19|20)\d{2})\b|第\s*[一二三四五六七八九十\d]+\s*[季集话]|[【[(]/i.exec(text)
  const name = (spec && spec.index > 0 ? text.slice(0, spec.index) : text).replace(/[\s\-–]+$/, '').trim()
  const year = /\b((?:19|20)\d{2})\b(?!p)/.exec(text)?.[1] ?? ''
  const films = filmsByName(name || text)
  const film = films.find((item) => year && String(item.year) === year) ?? films[0]
  const isTv = Boolean(film?.episodes ?? season ?? episode)
  return {
    meta_info: meta({
      title: raw,
      type: isTv ? 'tv' : 'movie',
      cn_name: /[\u4e00-\u9fff]/.test(name) ? name : '',
      en_name: /[\u4e00-\u9fff]/.test(name) ? '' : name,
      name,
      original_name: name,
      year,
      begin_season: season,
      season_list: season ? [season] : [],
      begin_episode: episode,
      episode_list: episode ? [episode] : [],
      season: season ? `S${pad(season)}` : '',
      episode: episode ? `E${pad(episode)}` : '',
      season_episode: [season && `S${pad(season)}`, episode && `E${pad(episode)}`].filter(Boolean).join(' '),
      resource_pix: /\b(2160p|1080p|720p)\b/i.exec(text)?.[1]?.toLowerCase() ?? (/\b4K\b/i.test(text) ? '2160p' : ''),
      resource_type: /\b(REMUX|Blu-?Ray|WEB-?DL|WEBRip|HDTV)\b/i.exec(text)?.[1] ?? '',
      resource_team: /-([A-Za-z0-9]+)(?:\.\w+)?$/.exec(raw)?.[1] ?? '',
    }),
    media_info: film ? mediaInfo(film) : null,
  }
}

/* ---------- 推送与巡检 ---------- */

/** 推送到下载器；同名任务已经存在时返回 null。 */
function push(item: SearchContext | undefined, body: Record<string, unknown>): Task | null {
  const title = item?.torrent_info?.title ?? String(body.title ?? '示例任务')
  if (downloads.some((entry) => entry.title === title)) return null
  const film = findFilm(String(body.media_id ?? item?.media_info?.tmdb_id ?? ''))
  const size = item?.torrent_info?.size || 4 * GB
  const entry = task({
    title,
    size,
    // 让小一点的片源在一分半钟内下完，能看到入库。
    rate: Math.min(118 * MB, Math.max(12 * MB, size / 90)),
    film: film ?? null,
    episode: Number(body.episodes) || (item?.meta_info?.begin_episode ?? null),
    downloader: Number(body.downloader_id) || (downloaders.find((value) => value.is_default)?.id ?? 1),
    site: item?.torrent_info?.site_name ?? null,
    status: body.paused ? 'paused' : 'downloading',
  })
  downloads.unshift(entry)
  return entry
}

const taskRecord = (entry: Task): unknown => ({ ...entry, id: entry.task_id, created_at: entry.added_on, updated_at: now() })

function checkSubscription(entry: SubscriptionRecord): unknown {
  const film = findFilm(entry.media_id)
  const missing = film?.episodes
    ? upTo(airedEpisodes(film)).filter((episode) => !entry.downloaded_episodes.includes(episode) && !downloads.some((item) => item.media_id === entry.media_id && item.episodes === String(episode)))
    : []
  const wanted = (entry.resolution_filter ?? '').split(',')
  const pool = film ? SITES.filter((site) => !site.silent).flatMap((site) => siteResults(film, site)) : []
  // 电影一直没有合适的片源，留在「等待片源」里；剧集补上已经播出的那一集。
  const best = missing.length > 0
    ? sortSearchResults(allowed(pool, profileFor(entry.priority_profile_id)), 'score', false).find(
        (item) => item.meta_info?.begin_episode === missing[0] && wanted.includes(item.meta_info?.resource_pix ?? ''),
      )
    : undefined
  const pushed = best ? push(best, {}) : null
  Object.assign(entry, { last_checked_at: now(), next_check_at: now() + entry.check_interval_secs })
  return {
    subscription: entry,
    checked: true,
    library_hit: false,
    submitted: pushed !== null,
    torrent_title: pushed?.title ?? null,
    info_hash: pushed?.info_hash ?? null,
    new_episodes: pushed ? missing.slice(0, 1) : [],
    completed: entry.status === 'completed',
    message: pushed ? 'submitted' : entry.status === 'completed' ? 'already_completed' : 'no_candidates',
  }
}

/* ---------- 路由 ---------- */

export class DemoError extends Error {
  readonly status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

interface Row {
  id: number | string
}

/** 新建时没有填的字段。 */
const CREATED: Record<string, () => object> = {
  users: () => ({ email: null, is_active: true, is_superuser: false, avatar: null, is_otp: false }),
  sites: () => ({ priority: 0, rss: null, cookie: null, ua: null, apikey: null, token: null, filter: null, note: null, limit_interval: null, limit_count: null, limit_seconds: null, timeout: 15, is_active: true }),
  downloaders: () => ({ username: null, password: null, default_save_path: null, default_category: null, default_tags: [], is_default: false, is_active: true, timeout_secs: 15 }),
  watchers: () => ({ transfer_mode: 'hardlink', media_type: null, rename_template: null, overwrite_mode: 'skip', scrape_nfo: true, download_artwork: true, auto_refresh_media_servers: true, is_active: true }),
  'media-servers': () => ({ api_key: null, is_active: true, timeout_secs: 15 }),
  'priority-profiles': () => ({ description: null, is_default: false, rules: rules(), rules_json: '' }),
  notifications: () => ({ config: {}, config_keys: [], has_secret: true, events: [], enabled: true }),
  webhooks: () => ({ has_secret: false, events: [], enabled: true, timeout_secs: 10 }),
  'mcp/keys': () => ({ user_id: 1, key_prefix: 'omcp_Demo456', scopes: [], is_active: true, expires_at: null, last_used_at: null, raw_key: 'omcp_Demo456_this_is_a_sample_key' }),
  subscriptions: () => ({ user_id: 1, year: null, season: null, total_episodes: null, downloaded_episodes: [], quality_filter: null, resolution_filter: null, site_ids: [], downloader_id: null, save_path: null, priority_profile_id: null, status: 'active', check_interval_secs: 3600, last_checked_at: null, next_check_at: now() + 60, last_error: null }),
}
const tables: Record<string, Row[]> = {
  users,
  sites,
  downloaders,
  watchers,
  'media-servers': mediaServers,
  'priority-profiles': profiles,
  notifications,
  webhooks,
  'mcp/keys': mcpKeys,
  subscriptions,
  modules,
  transfers,
}

/** 存进去的密码、密钥读出来都是打码的，和真实后端一致。 */
function masked(body: Record<string, unknown>): object {
  const { secret, expires_in_days: days, config, ...rest } = body
  const result: Record<string, unknown> = Object.fromEntries(
    Object.entries(rest).filter(([, value]) => value !== undefined),
  )
  for (const key of ['password', 'cookie', 'apikey', 'api_key', 'token', 'rss']) if (result[key]) result[key] = HIDDEN
  if (secret) result.has_secret = true
  if (typeof days === 'number') result.expires_at = now() + days * DAY
  if (config && typeof config === 'object') {
    result.config_keys = Object.keys(config)
    result.has_config = true
    result.config = Object.fromEntries(
      Object.entries(config).map(([key, value]) => [key, /token|key|secret|webhook_url|^url$/.test(key) ? HIDDEN : value]),
    )
  }
  return result
}

function page(items: unknown[], query: URLSearchParams): object {
  const size = Number(query.get('page_size')) || 20
  const number = Number(query.get('page')) || 1
  return { items: items.slice((number - 1) * size, number * size), total: items.length, page: number, page_size: size }
}

const nameOf = (table: string): string => (table === 'sites' ? '站点' : '服务')

/** 处理一次接口请求；没有返回内容时为 undefined。 */
export function handle(method: string, path: string, query: URLSearchParams, body: unknown): unknown {
  tick()
  const data = (body ?? {}) as Record<string, unknown>
  const route = `${method} ${path}`
  const parts = path.slice(1).split('/')

  switch (route) {
    case 'GET /health/ready':
    case 'GET /health/live':
      return { status: 'ok' }
    case 'GET /auth/initialization':
      return { initialized: true }
    case 'POST /auth/login':
      return { access_token: 'demo', token_type: 'Bearer', expires_in: 7 * DAY, user: ME }
    case 'POST /auth/logout':
      return undefined
    case 'GET /users/me':
      return ME
    case 'GET /system/info':
      return { name: 'OmniPilot', version: '0.1.0', initialized: true }
    case 'GET /system/metrics':
      return { rss_bytes: 46 * MB, uptime_secs: 6 * DAY + now() - START, version: '0.1.0' }
    case 'GET /system/settings':
      return { items: [...settings].map(([key, value]) => ({ key, value, sensitive: value === HIDDEN, configured: true })) }
    case 'GET /media/recognize':
      return recognize(query.get('title') ?? '')
    case 'GET /media/recognize-path':
      return recognize((query.get('path') ?? '').split('/').at(-1) ?? '')
    case 'GET /media/search': {
      const type = query.get('media_type')
      return page(filmsByName(query.get('title') ?? '').map(mediaInfo).filter((item) => !type || item.type === type), query)
    }
    case 'GET /search/last/context':
      return { params: {}, results: last?.results ?? [], diagnostics: last?.diagnostics ?? null }
    case 'GET /search/last': {
      const filters = filtersFromQuery(query)
      const items = allowed(last?.results ?? [], profileFor(query.get('profile_id'))).filter((item) => matchesFilters(item, filters))
      return page(sortSearchResults(items, (query.get('sort_by') ?? 'score') as SearchSortKey, query.get('sort_order') === 'asc'), query)
    }
    case 'GET /downloads':
      return { ...page(downloads, query), warnings: [] }
    case 'POST /downloads': {
      const item = seen.get(String(data.enclosure ?? ''))
      const entry = push(item, data)
      const existing = entry ?? downloads.find((value) => value.title === (item?.torrent_info?.title ?? data.title))!
      return { ...(taskRecord(existing) as object), duplicate: entry === null }
    }
    case 'PUT /sites/priorities':
      for (const update of body as { id: number; priority: number }[]) {
        Object.assign(sites.find((site) => site.id === update.id) ?? {}, { priority: update.priority })
      }
      return undefined
    case 'POST /sites/cookiecloud/sync':
      throw new DemoError(422, '演示版没有接 CookieCloud')
    case 'GET /mcp/keys':
      return mcpKeys
    case 'GET /mcp/audit':
      return page(
        ['search_torrents', 'recognize_media', 'submit_download'].map((tool, index) => ({
          id: 3 - index, key_id: 1, user_id: 1, method: 'tools/call', tool_name: tool, status: 'ok', error_code: null, duration_ms: [1284, 12, 446][index], authenticated: true, created_at: at(1 + index * 0.02),
        })),
        query,
      )
    case 'POST /music/scan':
      return { root: MUSIC_ROOT, files: MUSIC_FILES, total_files: MUSIC_FILES.length, truncated: false, skipped: 0, tag_text_bytes: 4096 }
    case 'GET /music/search': {
      const items = searchReleases(query.get('q') ?? '', query.get('kind') ?? 'release')
      return { source: 'musicbrainz', kind: query.get('kind') ?? 'release', query: query.get('q'), total: items.length, items }
    }
    case 'POST /music/tag': {
      const request = body as MusicTagRequest
      const file = MUSIC_FILES.find((item) => item.path === request.path)
      if (!file) throw new DemoError(404, '找不到这个文件')
      const { path: _path, tags, ...direct } = request
      // 空字符串或 0 表示清除；没传或 null 保持原值。
      const changes = Object.entries({ ...direct, ...tags }).filter(([, value]) => value !== null && value !== undefined)
      file.tags = { ...file.tags, ...Object.fromEntries(changes.map(([key, value]) => [key, value || null])) }
      return file.tags
    }
  }

  const [root, first, second, third, fourth] = parts
  if (root === 'system' && first === 'settings' && second) {
    const key = decodeURIComponent(second)
    if (method === 'DELETE') settings.delete(key)
    if (method === 'PUT') settings.set(key, /key|token|secret|password/.test(key) ? HIDDEN : body)
    return method === 'GET' ? { key, value: settings.get(key) ?? null, sensitive: false, configured: settings.has(key) } : undefined
  }
  if (root === 'search') {
    const plan = planSearch(path, query)
    return page(sortSearchResults(allowed(plan.sites.flatMap((site) => site.results), plan.profile), 'score', false), query)
  }
  if (root === 'media' && method === 'GET') {
    const film = findFilm(second ?? '')
    if (!film) throw new DemoError(404, '没有找到这部影片')
    if (third !== 'seasons') return mediaInfo(film)
    if (fourth) return seasonInfo(film, Number(fourth))
    return page(upTo(film.season ?? 0).map((season) => seasonInfo(film, season)), query)
  }
  if (root === 'music' && first === 'releases') {
    const release = RELEASES.find((item) => item.mbid === decodeURIComponent(second ?? ''))
    if (release) return release
  }
  if (root === 'downloads' && second) {
    const index = downloads.findIndex((item) => item.downloader_id === Number(first) && item.info_hash === second)
    const entry = downloads[index]
    if (!entry) throw new DemoError(404, '这个任务已经不在下载器里了')
    if (method === 'DELETE') downloads.splice(index, 1)
    if (method === 'PATCH') Object.assign(entry, data)
    if (third === 'pause') Object.assign(entry, { status: 'paused', download_speed: 0, upload_speed: 0, eta: null })
    if (third === 'resume') entry.status = entry.progress >= 1 ? 'seeding' : 'downloading'
    return method === 'PATCH' ? taskRecord(entry) : undefined
  }

  const name = root === 'mcp' ? 'mcp/keys' : (root ?? '')
  const [id, action] = root === 'mcp' ? [second, third] : [first, second]
  const table = tables[name]
  if (!table) throw new DemoError(501, '演示版里没有这个功能')
  if (!id) {
    if (method === 'GET') {
      const status = query.get('status')
      return page(status ? table.filter((row) => (row as { status?: string }).status === status) : table, query)
    }
    const created = { ...CREATED[name]?.(), ...masked(data), id: ++lastId, created_at: now(), updated_at: now() }
    makeDefault(table, created)
    table.push(created)
    return created
  }

  const index = table.findIndex((row) => String(row.id) === decodeURIComponent(id))
  const row = table[index]
  if (!row) throw new DemoError(404, '内容不存在，可能已经删除')
  switch (action) {
    case 'pause':
    case 'resume':
      return void Object.assign(row, { status: action === 'pause' ? 'paused' : 'active' })
    case 'check':
      return checkSubscription(row as SubscriptionRecord)
    case 'rollback':
      return Object.assign(row, { status: 'rolled_back', updated_at: now() })
    case 'cookie':
      return void Object.assign(row, { cookie: HIDDEN, updated_at: now() })
    case 'scan':
      return { watch_directory_id: row.id, scanned: 0, completed: 0, skipped: 0, failed: 0, truncated: false }
    case 'run':
      Object.assign(row, { last_run_at: now(), last_status: 'ok', last_summary: '演示版没有真的执行' })
      return { id: row.id, status: 'ok', summary: '演示版没有真的执行', module: row }
    case 'test': {
      const silent = name === 'sites' && SITES.find((site) => site.id === row.id)?.silent
      const { kind } = row as { kind?: string }
      const version = { qbittorrent: 'v5.3.2', transmission: '4.1.5', jellyfin: '10.11.5' }[kind ?? ''] ?? null
      return silent
        ? { ok: false, status_code: null, elapsed_ms: 15_000, message: '连接超时' }
        : { ok: true, status: 200, status_code: 200, attempts: 1, kind, version, server_name: nameOf(name), elapsed_ms: 86, message: '连接正常（演示）' }
    }
  }
  if (method === 'DELETE') return void table.splice(index, 1)
  if (method === 'PATCH') {
    Object.assign(row, masked(data), { updated_at: now() })
    makeDefault(table, row)
  }
  return row
}

/** 默认下载器、默认方案只能有一个。 */
function makeDefault(table: Row[], chosen: Partial<Row> & { is_default?: boolean }): void {
  if (!chosen.is_default) return
  for (const row of table) if (row !== chosen) Object.assign(row, { is_default: false })
}
