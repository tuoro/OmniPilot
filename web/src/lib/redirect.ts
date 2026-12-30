/**
 * 登录后回跳地址的白名单：只允许站内绝对路径（以单个 `/` 开头，非 `//`，不含反斜杠与控制字符），
 * 防止开放重定向。
 */

const CONTROL_CHARS = /[\u0000-\u001F\u007F]/

export function sanitizeRedirect(raw: unknown): string | null {
  if (typeof raw !== 'string') return null
  const value = raw.trim()
  if (!value || !value.startsWith('/')) return null
  if (value.startsWith('//') || value.includes('\\')) return null
  if (CONTROL_CHARS.test(value)) return null
  return value
}

/** 判断一个站内地址是否属于登录/首次设置页。 */
export function isAuthPath(path: string): boolean {
  const pathname = (path.split(/[?#]/, 1)[0] ?? '').replace(/\/+$/, '') || '/'
  return pathname === '/login' || pathname === '/setup'
}

/** 当前浏览器地址（pathname + search + hash），仅用于 401 时记住来源路径。 */
export function currentLocationPath(): string {
  if (typeof window === 'undefined') return '/'
  return `${window.location.pathname}${window.location.search}${window.location.hash}`
}
