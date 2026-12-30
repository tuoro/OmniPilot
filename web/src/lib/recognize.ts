import { DEMO_TITLES, type DemoTitle, type ShellPageId } from './demoAssets'

export type SeedSegmentKind = 'plain' | 'title' | 'spec'

export interface SeedSegment {
  text: string
  kind: SeedSegmentKind
  label?: string
  value?: string
  order?: number
}

export interface RecognizedField {
  key: string
  label: string
  value: string
}

export interface Recognition {
  raw: string
  title: string
  titleId: string
  titleMeta: string
  kind: 'tv' | 'movie'
  year?: number
  season?: number
  episode?: number
  fields: RecognizedField[]
  segments: SeedSegment[]
  posterAmbientId: ShellPageId
  titleOnly: boolean
  isKnown: boolean
  candidates: DemoTitle[]
}

interface SpecPattern {
  key: string
  label: string
  regex: RegExp
}

const SPEC_PATTERNS: readonly SpecPattern[] = [
  { key: 'episode', label: '季集', regex: /(?:S\d{1,2}E\d{1,3}|S\d{1,2}|E\d{1,3}|第\s*\d+\s*[季集])/gi },
  { key: 'year', label: '年份', regex: /(?:19|20)\d{2}/g },
  { key: 'resolution', label: '分辨率', regex: /(?:2160p|1080p|720p|480p)/gi },
  { key: 'source', label: '片源', regex: /(?:BluRay|Blu-ray|WEB-DL|WEBRip|HDTV|REMUX)/gi },
  { key: 'visual', label: '画面', regex: /(?:HDR10\+?|HDR|杜比视界|Dolby[ .]?Vision|DV)/gi },
  { key: 'audio', label: '音轨', regex: /(?:Atmos|DTS-HD(?:[ .]?MA)?|DTS|DDP(?:[ .]?5\.1)?|AAC|FLAC)/gi },
  { key: 'codec', label: '编码', regex: /(?:H[ .]?265|H[ .]?264|HEVC|x265|x264|AV1)/gi },
  { key: 'language', label: '语言', regex: /(?:中英字幕|简繁字幕|中字|双语|国语|粤语|英语)/g },
  { key: 'group', label: '制作组', regex: /(?<![A-Za-z0-9])-([A-Za-z][A-Za-z0-9]{2,15})\s*$/g },
]

const FIELD_ORDER = [
  'episode',
  'year',
  'resolution',
  'source',
  'visual',
  'audio',
  'codec',
  'language',
  'group',
] as const

interface FoundRange {
  start: number
  end: number
  key: string
  label: string
  text: string
  value: string
}

function formatEpisode(text: string): { display: string; season?: number; episode?: number } {
  const full = /S(\d{1,2})(?:E(\d{1,3}))?/i.exec(text)
  if (full) {
    const season = Number(full[1])
    const episode = full[2] ? Number(full[2]) : undefined
    return {
      display: episode ? `第 ${season} 季 · 第 ${episode} 集` : `第 ${season} 季`,
      season,
      episode,
    }
  }
  const episodeOnly = /E(\d{1,3})/i.exec(text)
  if (episodeOnly) {
    const episode = Number(episodeOnly[1])
    return { display: `第 ${episode} 集`, episode }
  }
  return { display: text }
}

function displayValue(key: string, text: string, match: RegExpExecArray): string {
  if (key === 'group') return match[1] ?? text.replace(/^-/, '')
  if (key === 'episode') return formatEpisode(text).display
  if (key === 'resolution') return text.toLowerCase()
  return text
}

function findKnownTitle(raw: string): DemoTitle | undefined {
  return [...DEMO_TITLES]
    .sort((a, b) => b.title.length - a.title.length)
    .find((title) => raw.startsWith(title.title))
}

/**
 * Step 2's deterministic recogniser. It recognises the neutral demo seed
 * structure without touching the network, so the palette's debounce and
 * segment choreography can be verified before the real search API lands.
 */
export function recognizeSeed(input: string): Recognition {
  const raw = input.trim()
  const known = findKnownTitle(raw)
  const ranges: FoundRange[] = []
  let firstSpecStart = raw.length

  for (const pattern of SPEC_PATTERNS) {
    const matches = Array.from(raw.matchAll(pattern.regex))
    for (const match of matches) {
      const text = match[0]
      if (match.index === undefined || !text) continue
      const start = match.index
      const end = start + text.length
      ranges.push({
        start,
        end,
        key: pattern.key,
        label: pattern.label,
        text,
        value: displayValue(pattern.key, text, match),
      })
      firstSpecStart = Math.min(firstSpecStart, start)
    }
  }

  ranges.sort((a, b) => a.start - b.start || b.end - a.end)
  const accepted: FoundRange[] = []
  let lastEnd = -1
  for (const range of ranges) {
    if (range.start < lastEnd) continue
    accepted.push(range)
    lastEnd = range.end
  }

  let title = known?.title ?? raw.slice(0, firstSpecStart).replace(/[.\s_-]+$/g, '').trim()
  if (!title) title = raw
  const titleStart = raw.indexOf(title)
  const titleRange: FoundRange | undefined =
    title && titleStart >= 0
      ? {
          start: titleStart,
          end: titleStart + title.length,
          key: 'title',
          label: '片名',
          text: title,
          value: title,
        }
      : undefined

  const allRanges = [...(titleRange ? [titleRange] : []), ...accepted]
    .filter((range) => !titleRange || range.key === 'title' || range.start >= titleRange.end)
    .sort((a, b) => a.start - b.start)

  const segments: SeedSegment[] = []
  let cursor = 0
  let order = 0
  for (const range of allRanges) {
    if (range.start < cursor) continue
    if (range.start > cursor) {
      segments.push({ text: raw.slice(cursor, range.start), kind: 'plain' })
    }
    segments.push({
      text: range.text,
      kind: range.key === 'title' ? 'title' : 'spec',
      label: range.label,
      value: range.value,
      order,
    })
    order += 1
    cursor = range.end
  }
  if (cursor < raw.length) segments.push({ text: raw.slice(cursor), kind: 'plain' })

  const fields: RecognizedField[] = []
  for (const key of FIELD_ORDER) {
    const matching = accepted.filter((range) => range.key === key)
    if (!matching.length) continue
    const values = Array.from(new Set(matching.map((range) => range.value)))
    fields.push({
      key,
      label: matching[0]?.label ?? key,
      value: values.join(' · '),
    })
  }

  const episodeField = fields.find((field) => field.key === 'episode')
  const episodeRaw = accepted.find((range) => range.key === 'episode')?.text ?? ''
  const episodeInfo = formatEpisode(episodeRaw)
  const yearRaw = accepted.find((range) => range.key === 'year')?.text
  const titleOnly = accepted.length === 0
  const candidates = titleOnly
    ? DEMO_TITLES.filter(
        (item) =>
          item.title.includes(title) ||
          item.en.toLowerCase().includes(title.toLowerCase()) ||
          title.includes(item.title),
      ).slice(0, 4)
    : []

  return {
    raw,
    title,
    titleId: known?.id ?? `virtual:${title}`,
    titleMeta: known?.meta ?? `${episodeField ? '演示识别' : '演示候选'} · ${yearRaw ?? '年份待定'}`,
    kind: known?.kind ?? (episodeInfo.episode ? 'tv' : 'movie'),
    year: yearRaw ? Number(yearRaw) : undefined,
    season: episodeInfo.season,
    episode: episodeInfo.episode,
    fields,
    segments,
    posterAmbientId: known?.ambientId ?? 'search',
    titleOnly,
    isKnown: !!known,
    candidates,
  }
}
