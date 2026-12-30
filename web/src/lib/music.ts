import type {
  MusicRelease,
  MusicReleaseTrack,
  MusicScanResult,
  MusicTag,
  MusicTagRequest,
  ScannedAudioFile,
} from '../api/types'
import { formatDate } from './format'

/** 缺专辑名或艺人时归入的组名。 */
export const MUSIC_UNKNOWN_TITLE = '未识别的专辑'
/** 单次扫描的上限，与后端 `MAX_SCAN_FILES` 一致。 */
export const MUSIC_SCAN_MAX_FILES = 2000

/** 本地资料库缓存：上次扫描的目录、时间与完整结果。 */
export interface MusicLibraryCache {
  path: string
  savedAt: number
  scan: MusicScanResult
}

/** 按专辑艺人 + 专辑名归组后的专辑。 */
export interface AlbumGroup {
  key: string
  unknown: boolean
  title: string
  artist: string
  files: ScannedAudioFile[]
  firstTrack: ScannedAudioFile
}

/** 编辑标签时表单里的值（年份保留输入框文本，保存前再校验）。 */
export interface AlbumEditValues {
  album: string
  album_artist: string
  artist: string
  year: string
  genre: string
  titles: string[]
}

/** 一首曲目要提交的标签补丁。 */
export interface PendingTagWrite {
  file: ScannedAudioFile
  payload: MusicTagRequest
}

export function musicLibraryCacheKey(userId: number): string {
  return `omnipilot.music.library.v1.user.${userId}`
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isNullableString(value: unknown): value is string | null {
  return value === null || typeof value === 'string'
}

function isNullableNumber(value: unknown): value is number | null {
  return value === null || (typeof value === 'number' && Number.isFinite(value))
}

function isMusicTag(value: unknown): value is MusicTag {
  if (!isRecord(value)) return false
  return (
    isNullableString(value.title) &&
    isNullableString(value.artist) &&
    isNullableString(value.album) &&
    isNullableString(value.album_artist) &&
    isNullableNumber(value.track) &&
    isNullableNumber(value.disc) &&
    isNullableNumber(value.year) &&
    isNullableString(value.genre) &&
    isNullableNumber(value.duration_secs) &&
    isNullableNumber(value.bitrate_kbps) &&
    isNullableNumber(value.sample_rate_hz) &&
    typeof value.has_cover === 'boolean'
  )
}

function isScannedAudioFile(value: unknown): value is ScannedAudioFile {
  if (!isRecord(value)) return false
  return (
    typeof value.path === 'string' &&
    typeof value.relative_path === 'string' &&
    typeof value.size_bytes === 'number' &&
    Number.isFinite(value.size_bytes) &&
    isMusicTag(value.tags) &&
    isNullableString(value.tag_read_error)
  )
}

function isMusicScanResult(value: unknown): value is MusicScanResult {
  if (!isRecord(value)) return false
  return (
    typeof value.root === 'string' &&
    Array.isArray(value.files) &&
    value.files.every(isScannedAudioFile) &&
    typeof value.total_files === 'number' &&
    Number.isFinite(value.total_files) &&
    typeof value.truncated === 'boolean' &&
    typeof value.skipped === 'number' &&
    Number.isFinite(value.skipped) &&
    typeof value.tag_text_bytes === 'number' &&
    Number.isFinite(value.tag_text_bytes)
  )
}

function isMusicLibraryCache(value: unknown): value is MusicLibraryCache {
  if (!isRecord(value)) return false
  return (
    typeof value.path === 'string' &&
    typeof value.savedAt === 'number' &&
    Number.isFinite(value.savedAt) &&
    value.savedAt > 0 &&
    isMusicScanResult(value.scan)
  )
}

/** 读取当前用户的资料库缓存；结构不对时清理掉这条缓存并返回 null。 */
export function readMusicLibrary(userId: number): MusicLibraryCache | null {
  const key = musicLibraryCacheKey(userId)
  try {
    const raw = localStorage.getItem(key)
    if (!raw) return null
    const parsed: unknown = JSON.parse(raw)
    if (isMusicLibraryCache(parsed)) return parsed
    localStorage.removeItem(key)
    return null
  } catch {
    try {
      localStorage.removeItem(key)
    } catch {
      // localStorage 不可用时没有可清理的内容。
    }
    return null
  }
}

/** 写回缓存；容量不足或隐私模式禁用存储时只保留内存中的结果。 */
export function writeMusicLibrary(userId: number, cache: MusicLibraryCache): void {
  try {
    localStorage.setItem(musicLibraryCacheKey(userId), JSON.stringify(cache))
  } catch {
    // 存储失败不影响页面继续使用已扫描的数据。
  }
}

/** 专辑艺人：优先 album_artist，缺省时用 artist。 */
export function albumArtistName(tags: MusicTag): string {
  const albumArtist = tags.album_artist?.trim() ?? ''
  if (albumArtist) return albumArtist
  return tags.artist?.trim() ?? ''
}

export function albumName(tags: MusicTag): string {
  return tags.album?.trim() ?? ''
}

export function isUnknownAlbum(tags: MusicTag): boolean {
  return albumName(tags) === '' || albumArtistName(tags) === ''
}

function compareText(a: string, b: string): number {
  return a.localeCompare(b, 'zh-CN')
}

function compareNumber(a: number | null, b: number | null): number {
  const left = a ?? Number.POSITIVE_INFINITY
  const right = b ?? Number.POSITIVE_INFINITY
  if (left === right) return 0
  return left < right ? -1 : 1
}

/** 专辑内顺序：碟号、音轨号、标题、相对路径；缺编号的排在最后。 */
export function sortAlbumFiles(files: ScannedAudioFile[]): ScannedAudioFile[] {
  return [...files].sort(
    (a, b) =>
      compareNumber(a.tags.disc, b.tags.disc) ||
      compareNumber(a.tags.track, b.tags.track) ||
      compareText(trackDisplayTitle(a), trackDisplayTitle(b)) ||
      compareText(a.relative_path, b.relative_path) ||
      compareText(a.path, b.path),
  )
}

/** 用给定顺序构建专辑视图；调用方负责先排好序，详情视图依赖这个顺序保持稳定。 */
export function buildAlbumGroup(files: ScannedAudioFile[]): AlbumGroup | null {
  if (files.length === 0) return null
  const first = files[0]
  const unknown = isUnknownAlbum(first.tags)
  const artist = albumArtistName(first.tags)
  const title = albumName(first.tags)
  return {
    key: unknown ? 'unknown' : `known:${artist}\u0000${title}`,
    unknown,
    title: unknown ? MUSIC_UNKNOWN_TITLE : title,
    artist: unknown ? '' : artist,
    files: [...files],
    firstTrack: first,
  }
}

/** 把扫描结果按专辑艺人 + 专辑名分组；缺标签的归入「未识别的专辑」，排在最后。 */
export function groupAlbums(files: ScannedAudioFile[]): AlbumGroup[] {
  const buckets = new Map<string, ScannedAudioFile[]>()
  for (const file of files) {
    const unknown = isUnknownAlbum(file.tags)
    const key = unknown
      ? 'unknown'
      : `known:${albumArtistName(file.tags)}\u0000${albumName(file.tags)}`
    const bucket = buckets.get(key)
    if (bucket) bucket.push(file)
    else buckets.set(key, [file])
  }
  const groups: AlbumGroup[] = []
  for (const bucket of buckets.values()) {
    const group = buildAlbumGroup(sortAlbumFiles(bucket))
    if (group) groups.push(group)
  }
  return groups.sort((a, b) => {
    if (a.unknown !== b.unknown) return a.unknown ? 1 : -1
    return compareText(a.title, b.title) || compareText(a.artist, b.artist) || compareText(a.key, b.key)
  })
}

/** 从文件路径取扩展名并大写；没有扩展名时返回空字符串。 */
export function audioExtension(path: string): string {
  const name = path.split(/[\\/]/).pop() ?? ''
  const dot = name.lastIndexOf('.')
  if (dot <= 0 || dot === name.length - 1) return ''
  return name.slice(dot + 1).toUpperCase()
}

/** 采样率：96000 → 96 kHz，44100 → 44.1 kHz，88200 → 88.2 kHz；没有时返回空字符串。 */
export function formatSampleRate(hz: number | null | undefined): string {
  if (hz === null || hz === undefined || !Number.isFinite(hz) || hz <= 0) return ''
  return `${Number((hz / 1000).toFixed(2))} kHz`
}

/** 音质只写格式与采样率，例如 FLAC · 96 kHz；不写位深，也不编造码率。 */
export function formatAudioQuality(tags: MusicTag, path: string): string {
  const parts: string[] = []
  const extension = audioExtension(path)
  if (extension) parts.push(extension)
  const rate = formatSampleRate(tags.sample_rate_hz)
  if (rate) parts.push(rate)
  return parts.length > 0 ? parts.join(' · ') : '—'
}

export function formatBitrate(kbps: number | null | undefined): string {
  if (kbps === null || kbps === undefined || !Number.isFinite(kbps) || kbps <= 0) return ''
  const value = Number.isInteger(kbps) ? kbps : Number(kbps.toFixed(1))
  return `${value} kbps`
}

/** 单曲时长 mm:ss；没有时显示「—」。 */
export function formatTrackDuration(seconds: number | null | undefined): string {
  if (seconds === null || seconds === undefined || !Number.isFinite(seconds) || seconds < 0) {
    return '—'
  }
  const total = Math.round(seconds)
  const minutes = Math.floor(total / 60)
  const rest = total % 60
  return `${minutes}:${String(rest).padStart(2, '0')}`
}

export function totalDurationSeconds(files: ScannedAudioFile[]): number {
  let total = 0
  for (const file of files) {
    const value = file.tags.duration_secs
    if (value !== null && Number.isFinite(value) && value > 0) total += value
  }
  return total
}

/** 专辑总时长：不到 1 小时写 mm:ss，否则写「N 小时 M 分」。 */
export function formatTotalDuration(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return '—'
  const total = Math.round(seconds)
  if (total < 3600) {
    return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, '0')}`
  }
  const minutes = Math.round(total / 60)
  const hours = Math.floor(minutes / 60)
  const rest = minutes % 60
  return rest > 0 ? `${hours} 小时 ${rest} 分` : `${hours} 小时`
}

export function totalFileBytes(files: ScannedAudioFile[]): number {
  let total = 0
  for (const file of files) {
    if (Number.isFinite(file.size_bytes) && file.size_bytes > 0) total += file.size_bytes
  }
  return total
}

export function relativeDirectory(relativePath: string): string {
  const index = relativePath.lastIndexOf('/')
  return index > 0 ? relativePath.slice(0, index) : ''
}

/** 曲目编号：有音轨号用音轨号，没有时用专辑内顺序（从 1 开始）。 */
export function trackNumber(tags: MusicTag, index: number): number {
  return tags.track ?? index + 1
}

export function fileStem(path: string): string {
  const name = path.split(/[\\/]/).pop() ?? ''
  const dot = name.lastIndexOf('.')
  return dot > 0 ? name.slice(0, dot) : name
}

/** 列表与写入结果里显示曲目名：标题 → 文件名 → 占位文案。 */
export function trackDisplayTitle(file: ScannedAudioFile): string {
  const title = file.tags.title?.trim() ?? ''
  if (title) return title
  return fileStem(file.relative_path || file.path) || '未命名曲目'
}

/** MusicBrainz 匹配的查询词：已识别的用「专辑 艺人」，未识别的用首曲目标题或文件名兜底。 */
export function matchQuery(group: AlbumGroup): string {
  if (!group.unknown) return `${group.title} ${group.artist}`.trim()
  const first = group.firstTrack
  const title = first.tags.title?.trim() ?? ''
  if (title) return title
  return fileStem(first.relative_path || first.path)
}

/** 从发行日期里取前 4 位作为年份；取不到时返回 null（不修改年份）。 */
export function releaseYear(date: string | null | undefined): number | null {
  const matched = /^(\d{4})/.exec(date?.trim() ?? '')
  if (!matched) return null
  const year = Number(matched[1])
  return Number.isSafeInteger(year) && year > 0 ? year : null
}

/** 发行日期都带年份：2026-12-30 → 2026年12月30日；只有年月或年份时按原精度显示。 */
export function formatReleaseDate(value: string | null | undefined): string {
  const text = value?.trim() ?? ''
  if (!text) return '—'
  const full = /^(\d{4})-(\d{2})-(\d{2})/.exec(text)
  if (full && Number(full[2]) >= 1 && Number(full[2]) <= 12 && Number(full[3]) >= 1) {
    return formatDate(`${full[1]}-${full[2]}-${full[3]}`)
  }
  const month = /^(\d{4})-(\d{2})$/.exec(text)
  if (month && Number(month[2]) >= 1 && Number(month[2]) <= 12) {
    return `${month[1]}年${Number(month[2])}月`
  }
  const year = /^(\d{4})$/.exec(text)
  if (year) return `${year[1]}年`
  return text
}

export function labelsText(labels: string[]): string {
  const names = labels.map((label) => label.trim()).filter((label) => label !== '')
  return names.length > 0 ? names.join('、') : '—'
}

/** 发行版曲目编号：碟内位置 → 曲目编号 → 顺序。 */
export function releaseTrackNumber(track: MusicReleaseTrack, index: number): string {
  const number = track.position ?? track.number
  return number && number.trim() !== '' ? number : String(index + 1)
}

/**
 * 按匹配结果生成单个文件的写入请求。
 * 专辑名、艺人、专辑艺人、年份、曲名都取自发行版；发行版缺的字段不传（不改）。
 * 不写流派，因为发行版没有流派字段。
 */
export function buildMatchPayload(
  file: ScannedAudioFile,
  release: MusicRelease,
  index: number,
): MusicTagRequest {
  const payload: MusicTagRequest = { path: file.path }
  const album = release.title.trim()
  if (album) payload.album = album
  const artist = release.artist?.trim() ?? ''
  if (artist) {
    payload.artist = artist
    payload.album_artist = artist
  }
  const year = releaseYear(release.date)
  if (year !== null) payload.year = year
  const title = release.tracks[index]?.title.trim() ?? ''
  if (title) payload.title = title
  return payload
}

/** 请求体里除了 path 之外是否还有要改的字段。 */
export function tagPayloadHasChanges(payload: MusicTagRequest): boolean {
  return (
    payload.title !== undefined ||
    payload.artist !== undefined ||
    payload.album !== undefined ||
    payload.album_artist !== undefined ||
    payload.genre !== undefined ||
    payload.year !== undefined
  )
}

/** 把一次成功写入的结果应用到内存里的标签快照（清空统一记为 null）。 */
export function applyTagPayload(file: ScannedAudioFile, payload: MusicTagRequest): void {
  const tags = file.tags
  if (payload.title !== undefined && payload.title !== null) {
    tags.title = payload.title === '' ? null : payload.title
  }
  if (payload.artist !== undefined && payload.artist !== null) {
    tags.artist = payload.artist === '' ? null : payload.artist
  }
  if (payload.album !== undefined && payload.album !== null) {
    tags.album = payload.album === '' ? null : payload.album
  }
  if (payload.album_artist !== undefined && payload.album_artist !== null) {
    tags.album_artist = payload.album_artist === '' ? null : payload.album_artist
  }
  if (payload.genre !== undefined && payload.genre !== null) {
    tags.genre = payload.genre === '' ? null : payload.genre
  }
  if (payload.year !== undefined && payload.year !== null) {
    tags.year = payload.year === 0 ? null : payload.year
  }
}

/** 年份输入校验：留空或 0 表示清除；只接受非负整数。 */
export function editYearError(text: string): string | null {
  const trimmed = text.trim()
  if (trimmed === '') return null
  if (!/^\d+$/.test(trimmed)) return '年份请填写数字，留空或填 0 表示清除'
  if (!Number.isSafeInteger(Number(trimmed))) return '年份请填写数字，留空或填 0 表示清除'
  return null
}

/**
 * 按编辑表单与文件当前标签的差异生成请求；没有改动的文件返回 null。
 * 未改的字段不传，清空字符串传 ''，清空年份传 0。
 */
export function buildEditPayload(
  file: ScannedAudioFile,
  index: number,
  values: AlbumEditValues,
): MusicTagRequest | null {
  const payload: MusicTagRequest = { path: file.path }
  let changed = false

  const album = values.album.trim()
  if (album !== (file.tags.album ?? '').trim()) {
    payload.album = album
    changed = true
  }
  const albumArtist = values.album_artist.trim()
  if (albumArtist !== (file.tags.album_artist ?? '').trim()) {
    payload.album_artist = albumArtist
    changed = true
  }
  const artist = values.artist.trim()
  if (artist !== (file.tags.artist ?? '').trim()) {
    payload.artist = artist
    changed = true
  }
  const genre = values.genre.trim()
  if (genre !== (file.tags.genre ?? '').trim()) {
    payload.genre = genre
    changed = true
  }

  const yearText = values.year.trim()
  if (yearText === '') {
    if ((file.tags.year ?? 0) !== 0) {
      payload.year = 0
      changed = true
    }
  } else if (/^\d+$/.test(yearText)) {
    const year = Number(yearText)
    if (Number.isSafeInteger(year) && year !== (file.tags.year ?? 0)) {
      payload.year = year
      changed = true
    }
  }

  const title = (values.titles[index] ?? '').trim()
  if (title !== (file.tags.title ?? '').trim()) {
    payload.title = title
    changed = true
  }

  return changed ? payload : null
}
