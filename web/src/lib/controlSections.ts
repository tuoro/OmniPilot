import { reactive } from 'vue'
import {
  downloadersApi,
  mcpApi,
  modulesApi,
  priorityProfilesApi,
  sitesApi,
  systemApi,
  usersApi,
  watchersApi,
} from '../api/client'
import type { IconName } from '../components/Icon.vue'
import { moduleMeta } from './control'

export type ControlSectionId =
  | 'sites'
  | 'downloads'
  | 'library'
  | 'profiles'
  | 'automation'
  | 'sources'
  | 'ai'
  | 'members'

export interface ControlSection {
  id: ControlSectionId
  label: string
  icon: IconName
  /** 普通成员也能看。 */
  everyone?: boolean
}

export const CONTROL_SECTIONS: readonly ControlSection[] = [
  { id: 'sites', label: '站点', icon: 'link' },
  { id: 'downloads', label: '下载', icon: 'get' },
  { id: 'library', label: '媒体库', icon: 'folder' },
  { id: 'profiles', label: '优先级方案', icon: 'filter', everyone: true },
  { id: 'automation', label: '自动化', icon: 'clock' },
  { id: 'sources', label: '资料来源', icon: 'film' },
  { id: 'ai', label: 'AI 与扩展', icon: 'ai', everyone: true },
  { id: 'members', label: '成员', icon: 'user' },
]

export interface SectionSummary {
  text: string
  /** 需要留意：还没配置，或上次运行失败。 */
  warn?: boolean
}

const ALL = { page: 1, page_size: 200 }

function activeSummary(
  items: readonly { is_active?: boolean }[],
  unit: string,
  missing: string,
): SectionSummary {
  const active = items.filter((item) => item.is_active).length
  if (items.length === 0) return { text: missing, warn: true }
  if (active === 0) return { text: '全部停用了', warn: true }
  const off = items.length - active
  return { text: off > 0 ? `${active} ${unit}启用，${off} ${unit}停用` : `${active} ${unit}启用` }
}

const LOADERS: Record<ControlSectionId, () => Promise<SectionSummary>> = {
  sites: async () => activeSummary((await sitesApi.listAdmin(ALL)).items, '个', '还没有站点'),
  downloads: async () =>
    activeSummary((await downloadersApi.list(ALL)).items, '台', '还没有下载器'),
  library: async () =>
    activeSummary((await watchersApi.list(ALL)).items, '个目录', '还没有目录监控'),
  profiles: async () => {
    const { items } = await priorityProfilesApi.list(ALL)
    const fallback = items.find((item) => item.is_default)
    return { text: fallback ? `默认 ${fallback.name}` : `${items.length} 个方案` }
  },
  automation: async () => {
    const { items } = await modulesApi.list(ALL)
    const enabled = items.filter((item) => item.enabled)
    const failed = enabled.find((item) => item.last_status === 'error')
    if (failed) return { text: `${moduleMeta(failed.id).name}上次失败`, warn: true }
    return { text: enabled.length > 0 ? `${enabled.length} 项开启` : '都关着' }
  },
  sources: async () => {
    const { items } = await systemApi.listSettings()
    const tmdb = items.some((item) => item.key === 'tmdb.api_key' && item.configured)
    return { text: tmdb ? 'TMDB 已填写' : 'TMDB 没有填写' }
  },
  ai: async () => {
    const keys = await mcpApi.listKeys()
    return { text: keys.length > 0 ? `${keys.length} 把密钥` : '还没有接入' }
  },
  members: async () => ({ text: `${(await usersApi.list(ALL)).items.length} 人` }),
}

/** 分区列表上的一行现状。读取失败就不显示，不用旧值或猜测冒充。 */
export function useSectionSummaries() {
  const summaries = reactive<Partial<Record<ControlSectionId, SectionSummary>>>({})
  async function refresh(ids: readonly ControlSectionId[]): Promise<void> {
    await Promise.all(
      ids.map(async (id) => {
        try {
          summaries[id] = await LOADERS[id]()
        } catch {
          delete summaries[id]
        }
      }),
    )
  }
  return { summaries, refresh }
}
