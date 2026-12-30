import type { IconName } from '../components/Icon.vue'

export type ShellPageId = 'home' | 'search' | 'track' | 'transfer' | 'music' | 'control'

export interface ShellPageConfig {
  id: ShellPageId
  path: string
  name: ShellPageId
  label: string
  shortLabel: string
  icon: IconName
  title: string
  ambientOpacity: number
}

export const SHELL_PAGES: readonly ShellPageConfig[] = [
  {
    id: 'home',
    path: '/',
    name: 'home',
    label: '首页',
    shortLabel: '首页',
    icon: 'home',
    title: '首页',
    ambientOpacity: 0.62,
  },
  {
    id: 'search',
    path: '/search',
    name: 'search',
    label: '搜源',
    shortLabel: '搜源',
    icon: 'search',
    title: '搜源',
    ambientOpacity: 0.34,
  },
  {
    id: 'track',
    path: '/track',
    name: 'track',
    label: '追更',
    shortLabel: '追更',
    icon: 'track',
    title: '追更',
    ambientOpacity: 0.34,
  },
  {
    id: 'transfer',
    path: '/transfer',
    name: 'transfer',
    label: '传输',
    shortLabel: '传输',
    icon: 'xfer',
    title: '传输',
    ambientOpacity: 0.3,
  },
  {
    id: 'music',
    path: '/music',
    name: 'music',
    label: '音乐',
    shortLabel: '音乐',
    icon: 'music',
    title: '音乐',
    ambientOpacity: 0.34,
  },
  {
    id: 'control',
    path: '/control',
    name: 'control',
    label: '控制中心',
    shortLabel: '控制',
    icon: 'ctrl',
    title: '控制中心',
    ambientOpacity: 0.34,
  },
] as const

export const SHELL_PAGE_BY_ID: Record<ShellPageId, ShellPageConfig> = Object.fromEntries(
  SHELL_PAGES.map((page) => [page.id, page]),
) as Record<ShellPageId, ShellPageConfig>
