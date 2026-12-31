/**
 * 页面 / 抽屉的背景光调度（设计规范 §13.7）。
 * 每个页面取自己第一部影片的颜色；这一页没有影片时沿用最近看到的那部，一部都没有就不显示。
 */

import { amb, ambientState, clearAmbient } from '../lib/ambient'
import { SHELL_PAGE_BY_ID, type ShellPageId } from '../lib/shellPages'

const pageImages = new Map<ShellPageId, string>()
let latestImage: string | null = null
/** 正在控制背景光的页面；抽屉打开时为 null。 */
let activePage: ShellPageId | null = null

function applyActivePage(): void {
  if (!activePage) return
  const image = pageImages.get(activePage) ?? latestImage
  if (image) amb(image, SHELL_PAGE_BY_ID[activePage].ambientOpacity)
  else clearAmbient()
}

export function setPageAmbient(page: ShellPageId, image: string | null | undefined): void {
  if (image) {
    pageImages.set(page, image)
    latestImage = image
  } else {
    pageImages.delete(page)
  }
  if (activePage === page) applyActivePage()
}

/** 没有自己影片的页面（控制中心等）用它兜底，不覆盖已有的影片。 */
export function setFallbackAmbient(image: string | null | undefined): void {
  if (!image || latestImage) return
  latestImage = image
  applyActivePage()
}

export function applyPageAmbient(page: ShellPageId): void {
  activePage = page
  applyActivePage()
}

export function applyDetailAmbient(url: string | null | undefined): void {
  activePage = null
  if (url) amb(url, 0.7)
  else clearAmbient()
}

/** 会话结束时清掉影片图片缓存与全部环境光图层。 */
export function resetAmbientState(): void {
  pageImages.clear()
  latestImage = null
  activePage = null
  clearAmbient()
  ambientState.key = ''
  ambientState.visible = false
  ambientState.index = 0
  for (const layer of ambientState.layers) {
    layer.image = ''
    layer.opacity = 0
    layer.active = false
  }
}
