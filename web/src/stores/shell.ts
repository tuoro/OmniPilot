import { computed, ref } from 'vue'
import {
  DEMO_DOWNLOAD_SEEDS,
  DEMO_TITLES,
  type DemoDownload,
  type DemoTitle,
} from '../lib/demoAssets'
import type { Recognition } from '../lib/recognize'

export interface EngineMetrics {
  residentMemoryMb?: number
  recognitionSpeed?: number
  uptimeSeconds?: number
}

export interface CompletionState {
  task: DemoDownload
  phase: 'waiting' | 'ingested'
}

export interface ShellUser {
  name: string
  role: string
  initial: string
}

const INGEST_WAIT_MS = 4000
const INGESTED_VISIBLE_MS = 5000

export const paletteOpen = ref(false)
export const engineOpen = ref(false)
export const tabsCollapsed = ref(false)
export const signedOut = ref(false)

export const engineOnline = ref<boolean | null>(true)
export const engineVersion = ref('0.1.0')
export const engineMetrics = ref<EngineMetrics | null>(null)
export const currentUser = ref<ShellUser>({ name: '林小满', role: '管理员', initial: '满' })

export const downloads = ref<DemoDownload[]>(
  DEMO_DOWNLOAD_SEEDS.map((download) => ({ ...download })),
)
export const completion = ref<CompletionState | null>(null)
export const tracked = ref<DemoTitle[]>(
  DEMO_TITLES.filter((title) => title.status !== 'none').map((title) => ({ ...title })),
)

export const searchQuery = ref('')
export const searchRecognition = ref<Recognition | null>(null)
export const lastInspectionLabel = ref('尚未巡检')

let ingestTimer: number | undefined
let clearCompletionTimer: number | undefined
let healthCheckPromise: Promise<void> | null = null

function clearCompletionTimers(): void {
  if (ingestTimer !== undefined) {
    window.clearTimeout(ingestTimer)
    ingestTimer = undefined
  }
  if (clearCompletionTimer !== undefined) {
    window.clearTimeout(clearCompletionTimer)
    clearCompletionTimer = undefined
  }
}

export function finishDownload(taskId: string): boolean {
  const task = downloads.value.find(
    (download) => download.id === taskId && download.state === 'downloading',
  )
  if (!task) return false
  task.progress = 100
  task.speedMBps = 0
  task.state = 'completed'
  clearCompletionTimers()
  completion.value = { task: { ...task }, phase: 'waiting' }

  // Demo ingestion: wait until the matching library record would appear, then
  // keep the "已入库" state on screen for exactly five seconds.
  ingestTimer = window.setTimeout(() => {
    if (!completion.value || completion.value.task.id !== taskId) return
    completion.value = { ...completion.value, phase: 'ingested' }
    clearCompletionTimer = window.setTimeout(() => {
      if (completion.value?.task.id === taskId && completion.value.phase === 'ingested') {
        completion.value = null
      }
      clearCompletionTimer = undefined
    }, INGESTED_VISIBLE_MS)
    ingestTimer = undefined
  }, INGEST_WAIT_MS)
  return true
}

export function tickDemoDownloads(): void {
  for (const download of downloads.value) {
    if (download.state !== 'downloading') continue
    download.progress = Math.min(
      100,
      download.progress + (download.speedMBps / 1024 / download.sizeGB) * 100,
    )
    if (download.progress >= 100) finishDownload(download.id)
  }
}

export function resetDemoDownloads(): void {
  clearCompletionTimers()
  completion.value = null
  downloads.value = DEMO_DOWNLOAD_SEEDS.map((download) => ({ ...download }))
}

export function toggleAllDownloads(): void {
  const hasDownloading = downloads.value.some((download) => download.state === 'downloading')
  for (const download of downloads.value) {
    if (hasDownloading && download.state === 'downloading') {
      download.state = 'paused'
    } else if (!hasDownloading && download.state === 'paused') {
      download.state = 'downloading'
    }
  }
}

export function addTracking(recognition: Recognition): DemoTitle {
  const existing = tracked.value.find(
    (item) => item.id === recognition.titleId || item.title === recognition.title,
  )
  if (existing) return existing
  const item: DemoTitle = {
    id: recognition.titleId,
    title: recognition.title,
    en: '',
    kind: recognition.kind,
    year: recognition.year ?? new Date().getFullYear(),
    season: recognition.season,
    status: 'active',
    meta: recognition.titleMeta,
    ambientId: recognition.posterAmbientId,
  }
  tracked.value.push(item)
  return item
}

export function findTracked(recognition: Recognition): DemoTitle | undefined {
  return tracked.value.find(
    (item) => item.id === recognition.titleId || item.title === recognition.title,
  )
}

export function inspectAllTrackings(): void {
  lastInspectionLabel.value = '刚刚巡检'
}

export function setSearch(query: string, recognition: Recognition | null): void {
  searchQuery.value = query
  searchRecognition.value = recognition
}

export function signOut(): void {
  signedOut.value = true
  paletteOpen.value = false
  engineOpen.value = false
}

export function signInDemo(): void {
  signedOut.value = false
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

export function checkEngineHealth(): Promise<void> {
  if (healthCheckPromise) return healthCheckPromise
  healthCheckPromise = (async () => {
    engineOnline.value = null
    const controller = new AbortController()
    const timer = window.setTimeout(() => controller.abort(), 2500)
    try {
      const response = await fetch('/health/ready', {
        signal: controller.signal,
        headers: { Accept: 'application/json' },
      })
      engineOnline.value = response.ok
      if (response.ok) {
        try {
          const infoResponse = await fetch('/api/v1/system/info', {
            signal: controller.signal,
            headers: { Accept: 'application/json' },
          })
          if (infoResponse.ok) {
            const data: unknown = await infoResponse.json()
            if (isRecord(data) && typeof data.version === 'string' && data.version) {
              engineVersion.value = data.version
            }
          }
        } catch {
          // Version falls back to the package value when info is unavailable.
        }
      }
    } catch {
      engineOnline.value = false
    } finally {
      window.clearTimeout(timer)
      healthCheckPromise = null
    }
  })()
  return healthCheckPromise
}

export const activeDownloads = computed(() =>
  downloads.value.filter((download) => download.state === 'downloading'),
)
export const activeTracked = computed(() =>
  tracked.value.filter((item) => item.status === 'active'),
)
export const totalSpeedMBps = computed(() =>
  activeDownloads.value.reduce((sum, download) => sum + download.speedMBps, 0),
)
export const hasCapsuleContent = computed(
  () => completion.value !== null || activeDownloads.value.length > 0,
)
export const canToggleDownloads = computed(() =>
  downloads.value.some(
    (download) => download.state === 'downloading' || download.state === 'paused',
  ),
)
export const toggleDownloadsLabel = computed(() =>
  downloads.value.some((download) => download.state === 'downloading')
    ? '暂停全部下载'
    : '恢复全部下载',
)
export const engineStatusLabel = computed(() => {
  if (engineOnline.value === null) return '正在检查引擎'
  return engineOnline.value ? '引擎运行正常' : '引擎连接异常'
})

export function remainingSeconds(download: DemoDownload): number {
  if (download.state !== 'downloading' || download.speedMBps <= 0) return 0
  const remainingMb = download.sizeGB * 1024 * (1 - download.progress / 100)
  return Math.max(0, remainingMb / download.speedMBps)
}

export function formatRemaining(download: DemoDownload): string {
  if (download.state === 'paused') return '已暂停'
  if (download.state === 'completed') return '已完成'
  const seconds = remainingSeconds(download)
  if (seconds < 60) return '不到 1 分钟'
  if (seconds < 3600) return `还剩 ${Math.ceil(seconds / 60)} 分钟`
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.floor((seconds % 3600) / 60)
  return `还剩 ${hours} 小时 ${minutes} 分`
}

export function formatUptime(seconds: number): string {
  const safe = Math.max(0, Math.floor(seconds))
  if (safe >= 86400) {
    const days = Math.floor(safe / 86400)
    const hours = Math.floor((safe % 86400) / 3600)
    return `${days} 天 ${hours} 小时`
  }
  if (safe >= 3600) {
    const hours = Math.floor(safe / 3600)
    const minutes = Math.floor((safe % 3600) / 60)
    return `${hours} 小时 ${minutes} 分钟`
  }
  return `${Math.max(1, Math.floor(safe / 60))} 分钟`
}

export function formatEpisode(episode: number | undefined): string {
  return episode === undefined ? '' : `第 ${episode} 集`
}

export function useShell() {
  return {
    paletteOpen,
    engineOpen,
    tabsCollapsed,
    signedOut,
    engineOnline,
    engineVersion,
    engineMetrics,
    currentUser,
    downloads,
    completion,
    tracked,
    searchQuery,
    searchRecognition,
    lastInspectionLabel,
    activeDownloads,
    activeTracked,
    totalSpeedMBps,
    hasCapsuleContent,
    canToggleDownloads,
    toggleDownloadsLabel,
    engineStatusLabel,
    finishDownload,
    tickDemoDownloads,
    resetDemoDownloads,
    toggleAllDownloads,
    addTracking,
    findTracked,
    inspectAllTrackings,
    setSearch,
    signOut,
    signInDemo,
    checkEngineHealth,
    formatRemaining,
    formatUptime,
    formatEpisode,
  }
}
