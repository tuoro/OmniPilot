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
