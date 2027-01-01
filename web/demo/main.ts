/**
 * 在线演示的入口，只在 `vite build --mode demo` 时注入，正式版里没有这些代码。
 * 它接管站内接口，让同一套界面在没有后端的静态网站上也能操作。
 */
import { musicApi } from '../src/api/client'
import { writeMusicLibrary } from '../src/lib/music'
import { coverForPath, MUSIC_FILES, MUSIC_ROOT } from './films'
import { DemoError, handle, ME, streamSearch } from './server'
import './notice.css'

const API = '/api/v1'

/** 站内接口地址；`/health/*` 没有 `/api/v1` 前缀。 */
function apiUrl(input: string): URL | null {
  const url = new URL(input, location.origin)
  const isApi = /^\/(api\/v1|health)\//.test(url.pathname)
  return url.origin === location.origin && isApi ? url : null
}
const apiPath = (url: URL): string => url.pathname.replace(API, '')

const wait = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms))

const realFetch = window.fetch.bind(window)
window.fetch = async (input, init) => {
  const url = typeof input === 'string' ? apiUrl(input) : null
  if (!url) return realFetch(input, init)
  await wait(80 + Math.random() * 120)
  init?.signal?.throwIfAborted()
  try {
    const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as unknown) : undefined
    const result = handle(init?.method ?? 'GET', apiPath(url), url.searchParams, body)
    return result === undefined ? new Response(null, { status: 204 }) : Response.json(result)
  } catch (error) {
    if (!(error instanceof DemoError)) throw error
    return Response.json({ code: 'demo', message: error.message }, { status: error.status })
  }
}

/** 搜索页只用到 onmessage、onerror 和 close。 */
window.EventSource = class {
  onmessage: ((event: MessageEvent) => void) | null = null
  onerror: (() => void) | null = null
  readonly close: () => void
  constructor(address: string) {
    const url = new URL(address, location.origin)
    const path = apiPath(url).replace(/\/stream$/, '')
    this.close = streamSearch(path, url.searchParams, (event) => {
      this.onmessage?.(new MessageEvent('message', { data: JSON.stringify(event) }))
    })
  }
} as unknown as typeof EventSource

// 专辑封面直接用作图片地址，不经过 fetch。
musicApi.coverUrl = coverForPath

// 每次打开都从同一份示例数据开始，只保留主题选择。
for (const key of Object.keys(localStorage)) {
  if (key.startsWith('omnipilot.') && key !== 'omnipilot.theme') localStorage.removeItem(key)
}
localStorage.setItem(
  'omnipilot.auth.session',
  JSON.stringify({ token: 'demo', expiresAt: Date.now() + 7 * 86_400_000, user: ME }),
)
writeMusicLibrary(ME.id, {
  path: MUSIC_ROOT,
  savedAt: Date.now(),
  scan: { root: MUSIC_ROOT, files: MUSIC_FILES, total_files: MUSIC_FILES.length, truncated: false, skipped: 0, tag_text_bytes: 4096 },
})

const notice = document.createElement('button')
notice.type = 'button'
notice.className = 'demo-notice'
notice.textContent = '演示版：数据是示例，刷新后恢复原样'
notice.title = '点一下关闭'
notice.addEventListener('click', () => notice.remove())
document.body.append(notice)
setTimeout(() => notice.classList.add('is-leaving'), 9000)
notice.addEventListener('transitionend', () => notice.classList.contains('is-leaving') && notice.remove())
