export type PromoLabel = '2×FREE' | 'FREE' | '50%' | '30%'

function toDate(value: Date | string | number): Date | null {
  if (value instanceof Date) {
    return Number.isNaN(value.getTime()) ? null : value
  }
  if (typeof value === 'number') {
    const date = new Date(value * 1000)
    return Number.isNaN(date.getTime()) ? null : date
  }
  const dateOnly = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value)
  if (dateOnly) {
    const date = new Date(Number(dateOnly[1]), Number(dateOnly[2]) - 1, Number(dateOnly[3]))
    return Number.isNaN(date.getTime()) ? null : date
  }
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? null : date
}

/** Always includes the year, for example 2026年12月31日. */
export function formatDate(value: Date | string | number): string {
  const date = toDate(value)
  if (!date) return '—'
  return `${date.getFullYear()}年${date.getMonth() + 1}月${date.getDate()}日`
}

export function formatDateTime(value: Date | string | number): string {
  const date = toDate(value)
  if (!date) return '—'
  const hours = String(date.getHours()).padStart(2, '0')
  const minutes = String(date.getMinutes()).padStart(2, '0')
  return `${formatDate(date)} ${hours}:${minutes}`
}

/** 今天 08:51 / 昨天 21:05 / 2026年12月28日 22:17。 */
export function formatMoment(value: Date | string | number, now = new Date()): string {
  const date = toDate(value)
  if (!date) return '—'
  const text = formatDateTime(date)
  const clock = text.slice(text.lastIndexOf(' ') + 1)
  if (date.toDateString() === now.toDateString()) return `今天 ${clock}`
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1)
  return date.toDateString() === yesterday.toDateString() ? `昨天 ${clock}` : text
}

/** Formats a number with U+2212 for negatives and grouped thousands. */
export function formatNumber(value: number): string {
  const safe = Number.isFinite(value) ? value : 0
  const normalized = Object.is(safe, -0) ? 0 : safe
  const formatted = new Intl.NumberFormat('en-US', { maximumFractionDigits: 2 }).format(normalized)
  return formatted.replace('-', '−')
}

/** Formats a score integer without grouping commas, using U+2212 for negatives. */
export function formatScore(value: number): string {
  const safe = Number.isFinite(value) ? Math.round(value) : 0
  const normalized = Object.is(safe, -0) ? 0 : safe
  return normalized < 0 ? `−${Math.abs(normalized)}` : String(normalized)
}

/** Positive deltas get +, negative deltas use U+2212, zero stays 0. */
export function formatSignedScore(value: number): string {
  const safe = Number.isFinite(value) ? Math.round(value) : 0
  if (safe > 0) return `+${safe}`
  if (safe < 0) return `−${Math.abs(safe)}`
  return '0'
}

export function promoFromFactors(
  downloadFactor: number | null | undefined,
  uploadFactor: number | null | undefined,
): PromoLabel | null {
  if (downloadFactor === 0) {
    return (uploadFactor ?? 0) >= 2 ? '2×FREE' : 'FREE'
  }
  if (downloadFactor === 0.5) return '50%'
  if (downloadFactor === 0.3) return '30%'
  return null
}

/** 体积：≥1 GB 保留一位小数，否则用 MB 取整（按 1024 换算）。 */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 MB'
  const gb = bytes / (1024 * 1024 * 1024)
  if (gb >= 1) return `${gb.toFixed(1)} GB`
  return `${Math.round(bytes / (1024 * 1024))} MB`
}

/** 速度：46.0 MB/s。 */
export function formatSpeed(bytesPerSecond: number): string {
  if (!Number.isFinite(bytesPerSecond) || bytesPerSecond <= 0) return '0.0 MB/s'
  return `${(bytesPerSecond / (1024 * 1024)).toFixed(1)} MB/s`
}

/** 剩余时间：不到 1 分钟 / 还剩 35 分钟 / 还剩 2 小时 10 分。 */
export function formatEta(seconds: number | null | undefined): string {
  if (seconds === null || seconds === undefined || !Number.isFinite(seconds) || seconds < 0) {
    return ''
  }
  if (seconds < 60) return '不到 1 分钟'
  if (seconds < 3600) return `还剩 ${Math.round(seconds / 60)} 分钟`
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.round((seconds % 3600) / 60)
  return minutes > 0 ? `还剩 ${hours} 小时 ${minutes} 分` : `还剩 ${hours} 小时`
}

function pad2(value: number): string {
  return String(value).padStart(2, '0')
}

function isSameDay(a: Date, b: Date): boolean {
  return (
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate()
  )
}

/** 时间点：当天只写 HH:MM，其他日期带年份。用于「下次巡检」。 */
export function formatClock(unixSeconds: number, now = new Date()): string {
  if (!Number.isFinite(unixSeconds) || unixSeconds <= 0) return '—'
  const date = new Date(unixSeconds * 1000)
  const clock = `${pad2(date.getHours())}:${pad2(date.getMinutes())}`
  return isSameDay(date, now) ? clock : `${formatDate(date)} ${clock}`
}

/** 日期时间：始终带年份，例如 2026年12月30日 08:51。 */
export function formatDateTimeSeconds(unixSeconds: number): string {
  if (!Number.isFinite(unixSeconds) || unixSeconds <= 0) return '—'
  return formatMoment(unixSeconds)
}

/** 巡检间隔：每小时 / 每 6 小时 / 每天。 */
export function formatInterval(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return '每小时'
  if (seconds === 3600) return '每小时'
  if (seconds === 86400) return '每天'
  if (seconds % 3600 === 0) return `每 ${seconds / 3600} 小时`
  if (seconds % 60 === 0) return `每 ${seconds / 60} 分钟`
  return `每 ${seconds} 秒`
}

/** 片长：2 小时 28 分。 */
export function formatRuntime(minutes: number | null | undefined): string {
  if (minutes === null || minutes === undefined || !Number.isFinite(minutes) || minutes <= 0) {
    return ''
  }
  const total = Math.round(minutes)
  const hours = Math.floor(total / 60)
  const rest = total % 60
  if (hours === 0) return `${rest} 分钟`
  return rest > 0 ? `${hours} 小时 ${rest} 分` : `${hours} 小时`
}

/** 进度百分比：列表 76.4%，小字 76%。 */
export function formatPercent(progress: number, digits = 1): string {
  const safe = Number.isFinite(progress) ? progress : 0
  const percent = safe <= 1 ? safe * 100 : safe
  return `${Math.min(100, Math.max(0, percent)).toFixed(digits)}%`
}
