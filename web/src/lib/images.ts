/**
 * 影片图片地址（设计规范 §12）。
 * - 以 `/` 开头的是 TMDB 路径，拼 `https://image.tmdb.org/t/p/{尺寸}`；
 * - 以 `http` 开头的直接使用；
 * - 空值返回 null，由调用方渲染占位图。
 */

export type TmdbImageSize = 'w92' | 'w185' | 'w500' | 'w780' | 'w1280' | 'original'

export function imageUrl(path: string | null | undefined, size: TmdbImageSize): string | null {
  if (!path) return null
  const trimmed = path.trim()
  if (!trimmed) return null
  if (/^https?:\/\//i.test(trimmed)) return trimmed
  if (trimmed.startsWith('/')) return `https://image.tmdb.org/t/p/${size}${trimmed}`
  return `https://image.tmdb.org/t/p/${size}/${trimmed}`
}

export function posterUrl(path: string | null | undefined): string | null {
  return imageUrl(path, 'w500')
}

export function posterThumbUrl(path: string | null | undefined): string | null {
  return imageUrl(path, 'w185')
}

export function backdropUrl(path: string | null | undefined): string | null {
  return imageUrl(path, 'w780')
}

export function heroBackdropUrl(
  path: string | null | undefined,
  options: { original?: boolean } = {},
): string | null {
  return imageUrl(path, options.original ? 'original' : 'w1280')
}

export function ambientImageUrl(path: string | null | undefined): string | null {
  return imageUrl(path, 'w92')
}

/** 首页大图：像素比 ≥ 1.5 且视口宽度 ≥ 1280 时用 original。 */
export function heroImageUrl(path: string | null | undefined): string | null {
  if (typeof window === 'undefined') return heroBackdropUrl(path)
  const original = window.devicePixelRatio >= 1.5 && window.innerWidth >= 1280
  return heroBackdropUrl(path, { original })
}
