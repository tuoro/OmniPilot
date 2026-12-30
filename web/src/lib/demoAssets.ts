import type { IconName } from '../components/Icon.vue'

export type ShellPageId = 'home' | 'search' | 'track' | 'transfer' | 'music' | 'control'

export interface ShellPageConfig {
  id: ShellPageId
  path: string
  name: ShellPageId
  label: string
  shortLabel: string
  icon: IconName
  title: string
  kicker: string
  subtitle: string
  ambientOpacity: number
}

export const SHELL_PAGES: readonly ShellPageConfig[] = [
  {
    id: 'home',
    path: '/',
    name: 'home',
    label: '首页',
    shortLabel: '首页',
    icon: 'home',
    title: '首页',
    kicker: 'STEP 2 · 应用外壳',
    subtitle: '液态玻璃、背景光与导航外壳的演示视图',
    ambientOpacity: 0.62,
  },
  {
    id: 'search',
    path: '/search',
    name: 'search',
    label: '搜源',
    shortLabel: '搜源',
    icon: 'search',
    title: '搜源',
    kicker: 'STEP 2 · 搜索入口',
    subtitle: '粘贴种子名，识别结构并查看演示候选',
    ambientOpacity: 0.34,
  },
  {
    id: 'track',
    path: '/track',
    name: 'track',
    label: '追更',
    shortLabel: '追更',
    icon: 'track',
    title: '追更',
    kicker: 'STEP 2 · 追更视图',
    subtitle: '演示追更列表、巡检状态与外壳滚动行为',
    ambientOpacity: 0.34,
  },
  {
    id: 'transfer',
    path: '/transfer',
    name: 'transfer',
    label: '传输',
    shortLabel: '传输',
    icon: 'xfer',
    title: '传输',
    kicker: 'STEP 2 · 下载与入库',
    subtitle: '下载胶囊在本页自动隐藏，可在这里模拟完成与入库',
    ambientOpacity: 0.3,
  },
  {
    id: 'music',
    path: '/music',
    name: 'music',
    label: '音乐',
    shortLabel: '音乐',
    icon: 'music',
    title: '音乐',
    kicker: 'STEP 2 · 音乐视图',
    subtitle: '中性演示封面与玻璃背景块',
    ambientOpacity: 0.34,
  },
  {
    id: 'control',
    path: '/control',
    name: 'control',
    label: '控制中心',
    shortLabel: '控制',
    icon: 'ctrl',
    title: '控制中心',
    kicker: 'STEP 2 · 控制中心',
    subtitle: '优先级方案入口与引擎状态演示',
    ambientOpacity: 0.34,
  },
] as const

export const SHELL_PAGE_BY_ID: Record<ShellPageId, ShellPageConfig> = Object.fromEntries(
  SHELL_PAGES.map((page) => [page.id, page]),
) as Record<ShellPageId, ShellPageConfig>

type Palette = readonly [base: string, mid: string, accent: string, glow: string]

const PALETTES: Record<ShellPageId, Palette> = {
  home: ['#07101f', '#152a5a', '#6b4bc9', '#ef9aae'],
  search: ['#061a1c', '#103a3d', '#2a9186', '#d6bf78'],
  track: ['#171026', '#3a1d55', '#a95092', '#f0a068'],
  transfer: ['#151006', '#3a2c16', '#a77c3b', '#e8c17b'],
  music: ['#0c1226', '#202c63', '#4f60c6', '#e28fb4'],
  control: ['#0b1517', '#1b3b36', '#478a6b', '#c5d287'],
}

function svgData(svg: string): string {
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg).replace(/[()]/g, (char) => `%${char.charCodeAt(0).toString(16)}`)}`
}

function ambientSvg(page: ShellPageId): string {
  const [base, mid, accent, glow] = PALETTES[page]
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 900 600"><defs><linearGradient id="b" x1="0" y1="0" x2="1" y2="1"><stop stop-color="${base}"/><stop offset=".56" stop-color="${mid}"/><stop offset="1" stop-color="${accent}"/></linearGradient><radialGradient id="g1" cx=".2" cy=".2" r=".7"><stop stop-color="${glow}" stop-opacity=".78"/><stop offset="1" stop-color="${glow}" stop-opacity="0"/></radialGradient><radialGradient id="g2" cx=".84" cy=".74" r=".68"><stop stop-color="${accent}" stop-opacity=".95"/><stop offset="1" stop-color="${accent}" stop-opacity="0"/></radialGradient></defs><rect width="900" height="600" fill="url(#b)"/><rect width="900" height="600" fill="url(#g1)"/><rect width="900" height="600" fill="url(#g2)"/><ellipse cx="620" cy="210" rx="300" ry="150" fill="${glow}" opacity=".16"/><ellipse cx="200" cy="470" rx="330" ry="170" fill="${base}" opacity=".32"/></svg>`
}

function heroSvg(page: ShellPageId): string {
  const [base, mid, accent, glow] = PALETTES[page]
  const pageOffset: Record<ShellPageId, number> = {
    home: 0,
    search: 90,
    track: 180,
    transfer: 270,
    music: 360,
    control: 450,
  }
  const o = pageOffset[page]
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1600 900"><defs><linearGradient id="bg" x1="0" y1="0" x2="1" y2="1"><stop stop-color="${base}"/><stop offset=".48" stop-color="${mid}"/><stop offset="1" stop-color="${accent}"/></linearGradient><radialGradient id="r1" cx=".22" cy=".28" r=".62"><stop stop-color="${glow}" stop-opacity=".74"/><stop offset="1" stop-color="${glow}" stop-opacity="0"/></radialGradient><radialGradient id="r2" cx=".78" cy=".68" r=".62"><stop stop-color="${accent}" stop-opacity=".92"/><stop offset="1" stop-color="${accent}" stop-opacity="0"/></radialGradient><linearGradient id="shade" x1="0" y1="0" x2="0" y2="1"><stop stop-color="#03040a" stop-opacity=".1"/><stop offset=".56" stop-color="#03040a" stop-opacity=".3"/><stop offset="1" stop-color="#03040a" stop-opacity=".86"/></linearGradient></defs><rect width="1600" height="900" fill="url(#bg)"/><rect width="1600" height="900" fill="url(#r1)"/><rect width="1600" height="900" fill="url(#r2)"/><circle cx="${520 + o}" cy="${250 + o * 0.3}" r="270" fill="${glow}" opacity=".2"/><circle cx="${1170 - o * 0.4}" cy="${470 - o * 0.2}" r="340" fill="${accent}" opacity=".25"/><path d="M-80 ${680 - o * 0.2} C 320 ${470 + o * 0.2}, 720 ${870 - o * 0.1}, 1720 ${430 + o * 0.2} L 1720 940 L -80 940 Z" fill="${base}" opacity=".58"/><path d="M-80 ${770 - o * 0.2} C 420 ${590 + o * 0.1}, 860 ${930 - o * 0.2}, 1720 ${560 + o * 0.1} L 1720 940 L -80 940 Z" fill="#050711" opacity=".72"/><rect width="1600" height="900" fill="url(#shade)"/></svg>`
}

function posterSvg(page: ShellPageId, variant: 'wide' | 'poster'): string {
  const [base, mid, accent, glow] = PALETTES[page]
  const width = variant === 'poster' ? 600 : 900
  const height = variant === 'poster' ? 900 : 506
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${width} ${height}"><defs><linearGradient id="bg" x1="0" y1="0" x2="1" y2="1"><stop stop-color="${base}"/><stop offset=".55" stop-color="${mid}"/><stop offset="1" stop-color="${accent}"/></linearGradient><radialGradient id="g" cx=".26" cy=".2" r=".7"><stop stop-color="${glow}" stop-opacity=".85"/><stop offset="1" stop-color="${glow}" stop-opacity="0"/></radialGradient></defs><rect width="${width}" height="${height}" fill="url(#bg)"/><rect width="${width}" height="${height}" fill="url(#g)"/><circle cx="${width * 0.72}" cy="${height * 0.34}" r="${Math.min(width, height) * 0.29}" fill="${glow}" opacity=".26"/><circle cx="${width * 0.3}" cy="${height * 0.78}" r="${Math.min(width, height) * 0.42}" fill="${accent}" opacity=".34"/><path d="M0 ${height * 0.72} Q ${width * 0.42} ${height * 0.48} ${width} ${height * 0.8} L ${width} ${height} L 0 ${height} Z" fill="${base}" opacity=".62"/><path d="M${width * 0.08} ${height * 0.9} L${width * 0.58} ${height * 0.14} L${width * 0.64} ${height * 0.14} L${width * 0.14} ${height * 0.9} Z" fill="${glow}" opacity=".12"/></svg>`
}

export const AMBIENT_IMAGES: Record<ShellPageId, string> = Object.fromEntries(
  SHELL_PAGES.map((page) => [page.id, svgData(ambientSvg(page.id))]),
) as Record<ShellPageId, string>

export const HERO_IMAGES: Record<ShellPageId, string> = Object.fromEntries(
  SHELL_PAGES.map((page) => [page.id, svgData(heroSvg(page.id))]),
) as Record<ShellPageId, string>

export const WIDE_IMAGES: Record<ShellPageId, string> = Object.fromEntries(
  SHELL_PAGES.map((page) => [page.id, svgData(posterSvg(page.id, 'wide'))]),
) as Record<ShellPageId, string>

export const POSTER_IMAGES: Record<ShellPageId, string> = Object.fromEntries(
  SHELL_PAGES.map((page) => [page.id, svgData(posterSvg(page.id, 'poster'))]),
) as Record<ShellPageId, string>

export type DemoTitleStatus = 'active' | 'completed' | 'none'

export interface DemoTitle {
  id: string
  title: string
  en: string
  kind: 'tv' | 'movie'
  year: number
  season?: number
  episodeCount?: number
  status: DemoTitleStatus
  meta: string
  ambientId: ShellPageId
}

export const DEMO_TITLES: readonly DemoTitle[] = [
  {
    id: 'city',
    title: '城市漫游指南',
    en: 'City Walk Notes',
    kind: 'tv',
    year: 2026,
    season: 2,
    episodeCount: 8,
    status: 'active',
    meta: '剧集 · 第 2 季 · 2026',
    ambientId: 'home',
  },
  {
    id: 'field',
    title: '山野手记',
    en: 'Field Notes',
    kind: 'tv',
    year: 2026,
    season: 1,
    episodeCount: 6,
    status: 'active',
    meta: '剧集 · 第 1 季 · 2026',
    ambientId: 'control',
  },
  {
    id: 'radio',
    title: '夜航电台',
    en: 'Night Radio',
    kind: 'tv',
    year: 2026,
    season: 1,
    episodeCount: 10,
    status: 'active',
    meta: '剧集 · 第 1 季 · 2026',
    ambientId: 'music',
  },
  {
    id: 'garden',
    title: '纸上花园',
    en: 'Paper Garden',
    kind: 'tv',
    year: 2026,
    season: 1,
    episodeCount: 8,
    status: 'active',
    meta: '剧集 · 第 1 季 · 2026',
    ambientId: 'track',
  },
  {
    id: 'breakfast',
    title: '晨间食光',
    en: 'Morning Table',
    kind: 'movie',
    year: 2025,
    status: 'active',
    meta: '电影 · 2025',
    ambientId: 'transfer',
  },
  {
    id: 'books',
    title: '旧书修复计划',
    en: 'Book Repair Diary',
    kind: 'tv',
    year: 2025,
    season: 1,
    episodeCount: 6,
    status: 'completed',
    meta: '剧集 · 全 6 集 · 2025',
    ambientId: 'search',
  },
  {
    id: 'ocean',
    title: '海岸线来信',
    en: 'Letters From The Coast',
    kind: 'movie',
    year: 2026,
    status: 'none',
    meta: '电影 · 2026',
    ambientId: 'search',
  },
]

export interface DemoDownload {
  id: string
  titleId: string
  title: string
  episode?: number
  sizeGB: number
  progress: number
  speedMBps: number
  state: 'downloading' | 'paused' | 'completed'
  ambientId: ShellPageId
}

export const DEMO_DOWNLOAD_SEEDS: readonly DemoDownload[] = [
  {
    id: 'd1',
    titleId: 'city',
    title: '城市漫游指南',
    episode: 2,
    sizeGB: 1.2,
    progress: 62.4,
    speedMBps: 18.6,
    state: 'downloading',
    ambientId: 'home',
  },
  {
    id: 'd2',
    titleId: 'field',
    title: '山野手记',
    episode: 5,
    sizeGB: 2.4,
    progress: 38.1,
    speedMBps: 15.2,
    state: 'downloading',
    ambientId: 'control',
  },
  {
    id: 'd3',
    titleId: 'radio',
    title: '夜航电台',
    episode: 1,
    sizeGB: 1.8,
    progress: 12.7,
    speedMBps: 12.2,
    state: 'downloading',
    ambientId: 'music',
  },
]

export const SEED_SAMPLES: readonly string[] = [
  '海岸线来信.2026.2160p.WEB-DL.HDR10.H265.DDP5.1.中字',
  '山野手记.S01E05.2026.1080p.BluRay.HDR10.x264.DTS-HD.中英字幕',
  '纸上花园.S01.2160p.WEB-DL.HDR10.DV.Atmos.HEVC.简繁字幕-GARDEN',
]
