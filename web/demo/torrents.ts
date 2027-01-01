/** 演示用的站点搜索：按影片生成片源，评分和筛选规则与后端一致。 */
import type {
  MetaInfo,
  PriorityProfileRules,
  ResourceFilter,
  ScoreBreakdown,
  ScoringWeights,
  SearchContext,
  TorrentInfo,
} from '../src/api/types'
import { emptyFilters, type SearchFilters } from '../src/lib/search'
import { airedEpisodes, DAY, mediaInfo, type Film } from './films'

export interface DemoSite {
  id: number
  name: string
  priority: number
  delay: number
  /** 一直没有回应的站点，用来演示失败和重试。 */
  silent?: boolean
}

export const SITES: DemoSite[] = [
  { id: 1, name: '银杏', priority: 0, delay: 220 },
  { id: 2, name: '橡树', priority: 0, delay: 390 },
  { id: 3, name: '北辰', priority: 1, delay: 550 },
  { id: 4, name: '拾光', priority: 1, delay: 740 },
  { id: 5, name: '白鲸', priority: 2, delay: 1070 },
  { id: 6, name: '青鸟', priority: 2, delay: 1500 },
  { id: 7, name: '极昼', priority: 3, delay: 2140 },
  { id: 8, name: '远山', priority: 4, delay: 3600, silent: true },
]
const TEAMS = ['GNKG', 'OAK', 'NTH', 'LUM', 'BLGA', 'AVIS', 'POLR']

/** 以文字为种子的随机数：同一部影片每次搜到的结果相同。 */
function seeded(text: string): () => number {
  let state = [...text].reduce((hash, char) => Math.imul(hash ^ char.codePointAt(0)!, 16_777_619), 2_166_136_261)
  return () => {
    state = (state + 0x6d2b79f5) | 0
    let mixed = Math.imul(state ^ (state >>> 15), 1 | state)
    mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed
    return ((mixed ^ (mixed >>> 14)) >>> 0) / 4_294_967_296
  }
}

// 分辨率、片源、HDR、音轨、编码、体积（GB；剧集为单集）
type Version = [string, string, string, string, string, number]
const MOVIE: Version[] = [
  ['2160p', 'UHD.BluRay.REMUX', 'DV.HDR10', 'TrueHD.7.1.Atmos', 'HEVC', 71],
  ['2160p', 'UHD.BluRay', 'DV.HDR10', 'TrueHD.7.1.Atmos', 'x265', 28],
  ['2160p', 'WEB-DL', 'DV.HDR10+', 'DDP5.1.Atmos', 'H.265', 19],
  ['2160p', 'WEB-DL', 'HDR10', 'DDP5.1', 'H.265', 15],
  ['1080p', 'BluRay.REMUX', '', 'DTS-HD.MA.5.1', 'AVC', 33],
  ['1080p', 'BluRay', '', 'DTS', 'x264', 12.4],
  ['1080p', 'WEB-DL', '', 'DDP5.1', 'H.264', 6.2],
  ['720p', 'WEBRip', '', 'AAC2.0', 'x264', 2.1],
]
const EPISODE: Version[] = [
  ['2160p', 'WEB-DL', 'DV.HDR10+', 'DDP5.1.Atmos', 'H.265', 9],
  ['2160p', 'WEB-DL', 'HDR10+', 'DDP5.1.Atmos', 'H.265', 7.6],
  ['2160p', 'WEB-DL', '', 'DDP5.1', 'H.265', 6.1],
  ['1080p', 'WEB-DL', '', 'DDP5.1', 'H.264', 3.4],
  ['1080p', 'WEBRip', '', 'AAC2.0', 'x265', 1.4],
  ['720p', 'HDTV', '', 'AAC2.0', 'x264', 0.9],
]
const PROMOTIONS: [number, number, number][] = [
  // 累计概率、上传倍率、下载倍率
  [0.17, 2, 0],
  [0.4, 1, 0],
  [0.52, 1, 0.5],
  [1, 1, 1],
]

const pad = (value: number): string => String(value).padStart(2, '0')

export function meta(part: Partial<MetaInfo> & Pick<MetaInfo, 'title'>): MetaInfo {
  return {
    type: 'movie',
    is_anime: false,
    cn_name: '',
    en_name: '',
    name: part.title,
    original_name: part.title,
    subtitle: '',
    year: '',
    part: '',
    begin_season: null,
    end_season: null,
    season_list: [],
    begin_episode: null,
    end_episode: null,
    episode_list: [],
    total_episode: null,
    season: '',
    episode: '',
    season_episode: '',
    resource_type: '',
    resource_effect: '',
    resource_pix: '',
    video_encode: '',
    audio_encode: '',
    resource_team: '',
    web_source: '',
    fps: null,
    apply_words: [],
    media_source: null,
    media_id: null,
    confidence: 0.95,
    ...part,
  }
}

function context(torrent: TorrentInfo, info: MetaInfo, film: Film | null): SearchContext {
  return {
    meta_info: info,
    media_info: film ? mediaInfo(film) : null,
    torrent_info: torrent,
    resource_source: 'search',
    match_source: 'title',
    candidate_recognized: false,
    media_info_is_target: film !== null,
    match_status: film ? 'matched' : null,
    match_reason: film ? 'title_equal' : null,
    score_breakdown: null,
  }
}

function torrent(site: DemoSite, title: string, part: Partial<TorrentInfo>): TorrentInfo {
  return {
    site: site.id,
    site_name: site.name,
    site_priority: site.priority,
    title,
    description: null,
    media_source: null,
    media_id: null,
    enclosure: `demo:${site.id}:${title}`,
    page_url: null,
    size: 0,
    seeders: 0,
    peers: 3,
    grabs: 40,
    pubdate: null,
    upload_factor: 1,
    download_factor: 1,
    hit_and_run: false,
    labels: [],
    category: 'movie',
    ...part,
  }
}

function release(film: Film, season: number | null, site: DemoSite, version: Version, episode: number | null, random: () => number): SearchContext {
  const [resolution, source, hdr, audio, codec, size] = version
  const tag = season ? `S${pad(season)}${episode ? `E${pad(episode)}` : ''}` : String(film.year)
  const team = TEAMS[site.id - 1] ?? 'DEMO'
  const title = [film.en.replace(/[ ,]+/g, '.'), tag, resolution, source, hdr, codec, audio].filter(Boolean).join('.') + `-${team}`
  const roll = random()
  const [, upload, download] = PROMOTIONS.find(([limit]) => roll < limit) ?? [1, 1, 1]
  const languages = [random() < 0.72 && '中字', random() < 0.3 && '国语'].filter(Boolean)
  const whole = season && !episode ? airedEpisodes(film, season) : 1
  return context(
    torrent(site, title, {
      description: [film.cn, ...languages].join(' '),
      size: Math.round(size * whole * (0.92 + random() * 0.16) * 2 ** 30),
      seeders: Math.round(random() ** 2.2 * 420),
      pubdate: new Date(Date.now() - (1 + Math.floor(random() * 9)) * DAY * 1000).toISOString(),
      upload_factor: upload,
      download_factor: download,
      hit_and_run: random() < 0.14,
      category: season ? 'tv' : 'movie',
    }),
    meta({
      title,
      type: season ? 'tv' : 'movie',
      en_name: film.en,
      name: film.en,
      original_name: film.en,
      begin_season: season ?? null,
      season_list: season ? [season] : [],
      begin_episode: episode,
      episode_list: episode ? [episode] : [],
      season: season ? `S${pad(season)}` : '',
      episode: episode ? `E${pad(episode)}` : '',
      season_episode: season ? `S${pad(season)}${episode ? ` E${pad(episode)}` : ''}` : '',
      resource_pix: resolution,
      resource_type: source.replace(/\./g, ' '),
      resource_effect: hdr.replace(/\./g, ' '),
      video_encode: codec,
      audio_encode: audio.replace(/\./g, ' '),
      resource_team: team,
    }),
    film,
  )
}

/** 一个站点搜到的全部片源；剧集给整季加最近播出的三集。 */
export function siteResults(film: Film, site: DemoSite, wanted = film.season): SearchContext[] {
  const season = film.season ? (wanted ?? film.season) : null
  const versions = season ? EPISODE : MOVIE
  const aired = airedEpisodes(film, season)
  const episodes = season ? [null, aired, aired - 1, aired - 2].filter((item) => item === null || item > 0) : [null]
  return episodes.flatMap((episode) => {
    const random = seeded(`${film.id}-${season}-${episode}-${site.id}`)
    const count = 2 + Math.floor(random() * 3)
    return versions
      .map((version) => ({ version, order: random() }))
      .sort((left, right) => left.order - right.order)
      .slice(0, count)
      .map(({ version }) => release(film, season, site, version, episode, random))
  })
}

// 只按名字搜时才有的音乐和有声书
const AUDIO: [string, string, string, number, number, number][] = [
  ['夜航', 'Luna Chen - Night Flight 2024 [FLAC 24bit 96kHz]', '林月 2024 年专辑《夜航》 分轨 无损', 1.4, 86, 0],
  ['夜航', 'Luna Chen - Night Flight 2024 [MP3 320K]', '林月 2024 年专辑《夜航》', 0.13, 212, 1],
  ['夜航', 'Ye Hang 2023 M4B Audiobook', '《夜航》有声书 主播：木子 全 86 集', 2.1, 41, 1],
]

export function audioResults(keyword: string, site: DemoSite): SearchContext[] {
  return AUDIO.filter(([name], index) => keyword.includes(name) && (index + site.id) % 2 === 1).map(
    ([, title, description, size, seeders, download]) =>
      context(
        torrent(site, title, {
          description,
          size: Math.round(size * 2 ** 30),
          seeders: Math.max(3, seeders - site.id * 4),
          pubdate: new Date(Date.now() - 30 * DAY * 1000).toISOString(),
          download_factor: download,
        }),
        meta({ title, subtitle: description }),
        null,
      ),
  )
}

/* ---------- 评分与筛选 ---------- */

export function scored(item: SearchContext, rules: PriorityProfileRules): SearchContext {
  const info = item.torrent_info!
  const weights = rules.weights
  const reasons: string[] = []
  const add = (category: string, value: string, points: number): number => {
    reasons.push(`${category}:${value}=${points < 0 ? '' : '+'}${points}`)
    return points
  }
  const pick = (category: string, table: [boolean, string, keyof ScoringWeights | null][]): number => {
    const [, value, weight] = table.find(([hit]) => hit)!
    return add(category, value, weight ? weights[weight] : 0)
  }
  const pix = item.meta_info?.resource_pix ?? ''
  const source = (item.meta_info?.resource_type ?? '').toUpperCase()
  const effect = item.meta_info?.resource_effect ?? ''
  const text = `${info.title ?? ''} ${info.description ?? ''}`.toLowerCase()
  const languages = [
    text.includes('中字') && (['中字', weights.language_chinese_subs] as const),
    text.includes('国语') && (['国语', weights.language_mandarin] as const),
  ].filter((entry) => entry !== false)

  const score: Omit<ScoreBreakdown, 'total' | 'reasons'> = {
    resolution: pick('resolution', [
      [pix === '2160p', '2160p', 'resolution_2160'],
      [pix === '1080p', '1080p', 'resolution_1080'],
      [pix === '720p', '720p', 'resolution_720'],
      [true, 'unknown', 'resolution_sd'],
    ]),
    source: pick('source', [
      [source.includes('REMUX'), 'remux', 'source_remux'],
      [source.includes('BLURAY'), 'bluray', 'source_bluray'],
      [source === 'WEB-DL', 'web-dl', 'source_web_dl'],
      [source === 'WEBRIP', 'webrip', 'source_webrip'],
      [source === 'HDTV', 'hdtv', 'source_hdtv'],
      [true, 'unknown', null],
    ]),
    hdr: pick('hdr', [
      [effect.includes('DV'), 'dolby_vision', 'hdr_dolby_vision'],
      [effect.includes('HDR10+'), 'hdr10+', 'hdr10_plus'],
      [effect.includes('HDR'), 'hdr', 'hdr_base'],
      [true, 'none', null],
    ]),
    language: add('language', languages.map(([name]) => name).join('+') || 'none', languages.reduce((sum, [, points]) => sum + points, 0)),
    promotion: pick('promotion', [
      [info.download_factor === 0 && (info.upload_factor ?? 1) >= 2, '2xfree', 'promotion_2x_free'],
      [info.download_factor === 0, 'free', 'promotion_free'],
      [info.download_factor === 0.5, '50%', 'promotion_50'],
      [true, 'normal', null],
    ]),
    health: add('health', `seeders=${info.seeders}`, info.seeders === 0 ? weights.health_zero_seeders : Math.min(weights.health_cap, Math.round(Math.log2(info.seeders + 1) * 50))),
    site_priority: add('site_priority', `pri=${info.site_priority}`, Math.max(weights.site_priority_floor, weights.site_priority_base - info.site_priority * weights.site_priority_step)),
    hit_and_run: add('hit_and_run', String(info.hit_and_run), info.hit_and_run ? weights.hit_and_run : 0),
    custom: rules.custom_rules
      .filter((rule) => text.includes(rule.pattern.toLowerCase()))
      .reduce((sum, rule) => sum + add('custom', rule.label, rule.delta), 0),
  }
  const total = Object.values(score).reduce((sum, points) => sum + points, 0)
  return { ...item, score_breakdown: { ...score, total, reasons } }
}

type Lists = Record<'resolution' | 'source' | 'hdr', [include: string[], exclude: string[]]>

function withLists(filters: SearchFilters, lists: Lists): SearchFilters {
  for (const group of ['resolution', 'source', 'hdr'] as const) {
    const [include, exclude] = lists[group]
    for (const value of include) filters[group][value] = 'include'
    for (const value of exclude) filters[group][value] = 'exclude'
  }
  return filters
}

/** 优先级方案里的硬过滤条件 → 搜索页的筛选条件。 */
export function filtersFromRules(rule: ResourceFilter): SearchFilters {
  return withLists(
    {
      ...emptyFilters(),
      freeOnly: rule.free_only,
      excludeHr: rule.exclude_hr,
      minSeeders: String(rule.min_seeders ?? ''),
      minSize: String(rule.min_size_gb ?? ''),
      maxSize: String(rule.max_size_gb ?? ''),
      include: rule.include_keywords.join(','),
      exclude: rule.exclude_keywords.join(','),
      sites: rule.site_ids ?? [],
    },
    {
      resolution: [rule.resolutions, rule.exclude_resolutions],
      source: [rule.video_sources, rule.exclude_video_sources],
      hdr: [rule.hdr_formats, rule.exclude_hdr_formats],
    },
  )
}

/** `GET /search/last` 的查询参数 → 搜索页的筛选条件。 */
export function filtersFromQuery(query: URLSearchParams): SearchFilters {
  const text = (key: string): string => query.get(key) ?? ''
  const list = (key: string): string[] => text(key).split(',').filter(Boolean)
  return withLists(
    {
      ...emptyFilters(),
      freeOnly: text('free_only') === 'true',
      excludeHr: text('exclude_hr') === 'true',
      minSeeders: text('min_seeders'),
      minSize: text('min_size_gb'),
      maxSize: text('max_size_gb'),
      include: text('include'),
      exclude: text('exclude'),
      sites: list('sites').map(Number),
    },
    {
      resolution: [list('resolution'), list('exclude_resolution')],
      source: [list('source'), list('exclude_source')],
      hdr: [list('hdr'), list('exclude_hdr')],
    },
  )
}
