/**
 * 会话级状态清理：登出、401 与 AppShell 卸载时统一清空跨页面状态与缓存，
 * 避免上一个会话的详情、背景光、实时数据或资料缓存残留到下一个会话。
 */

import { resetResourceCookieRefresh } from '../api/client'
import { clearSeasonCache } from '../lib/episodes'
import { clearMediaCache } from '../lib/mediaCache'
import { clearSourceSearchCache } from '../lib/sources'
import { resetAmbientState } from './ambient'
import { resetDetailState } from './detail'
import { resetLiveState } from './live'

export function resetSessionState(): void {
  resetResourceCookieRefresh()
  resetDetailState()
  resetAmbientState()
  resetLiveState()
  clearMediaCache()
  clearSourceSearchCache()
  clearSeasonCache()
}
