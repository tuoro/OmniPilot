/**
 * 页面 / 抽屉的背景光调度。
 * 首页用第一张大图的海报（强度 .62），抽屉用影片海报（.7），其他页面沿用外壳配置。
 */

import { ref } from 'vue'
import { amb, ambientState, clearAmbient } from '../lib/ambient'
import { AMBIENT_IMAGES } from '../lib/ambientArt'
import { SHELL_PAGE_BY_ID, type ShellPageId } from '../lib/shellPages'
import { ambientImageUrl } from '../lib/images'

/** 首页当前大图对应的海报小图 URL；没有影片时为 null。 */
export const homeAmbientUrl = ref<string | null>(null)

export function setHomeAmbient(posterPath: string | null | undefined): void {
  homeAmbientUrl.value = ambientImageUrl(posterPath)
  if (homeAmbientUrl.value) amb(homeAmbientUrl.value, 0.62)
  else clearAmbient()
}

export function applyPageAmbient(page: ShellPageId): void {
  if (page === 'home') {
    if (homeAmbientUrl.value) amb(homeAmbientUrl.value, 0.62)
    else clearAmbient()
    return
  }
  const url = AMBIENT_IMAGES[page as keyof typeof AMBIENT_IMAGES]
  if (url) amb(page, SHELL_PAGE_BY_ID[page].ambientOpacity)
  else clearAmbient()
}

export function applyDetailAmbient(url: string | null | undefined): void {
  if (url) amb(url, 0.7)
  else clearAmbient()
}

/** 会话结束时清掉首页背景图缓存与全部环境光图层。 */
export function resetAmbientState(): void {
  homeAmbientUrl.value = null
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
