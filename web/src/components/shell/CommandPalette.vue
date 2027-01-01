<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import { errorMessage, mediaApi, subscriptionsApi } from '../../api/client'
import type {
  MediaInfo,
  MetaInfo,
  RecognizeContext,
  SubscriptionCreateRequest,
} from '../../api/types'
import Icon, { type IconName } from '../Icon.vue'
import { useModalOverlay } from '../../lib/overlay'
import { prefersReducedMotion } from '../../lib/motion'
import { SHELL_PAGES } from '../../lib/shellPages'
import { posterThumbUrl } from '../../lib/images'
import { getSeasonDetail } from '../../lib/episodes'
import { useShell } from '../../stores/shell'
import { useAuth } from '../../stores/auth'
import { useTheme } from '../../stores/theme'
import {
  inspectAllSubscriptions,
  refreshSubscriptions,
  subscriptions,
  toggleAllDownloads,
  toggleTargetDownloads,
} from '../../stores/live'
import { closeDetail, detailOpen, openDetail } from '../../stores/detail'

interface PaletteItem {
  id: string
  group: string
  label: string
  hint?: string
  icon?: IconName
  kb?: string
  disabled?: boolean
  poster?: string | null
  run: () => void
  alt?: () => void
}

interface PaletteGroup {
  name: string
  items: { item: PaletteItem; index: number }[]
}

interface RawSegment {
  text: string
  kind: 'plain' | 'title' | 'field'
  index: number
}

type MediaKind = 'movie' | 'tv'

const SAMPLE_SEEDS = [
  '剧名.S01E05.2160p.WEB-DL',
  '电影名.2025.1080p.BluRay',
  '片名.2026.4K.HDR',
]

const router = useRouter()
const { paletteOpen, engineOpen } = useShell()
const { engineOnline, isSuperuser } = useAuth()
const { theme, toggleTheme } = useTheme()

const dialogRef = ref<HTMLElement | null>(null)
const inputRef = ref<HTMLInputElement | null>(null)
const query = ref('')
const debouncedQuery = ref('')
const pending = ref(false)
const recognition = ref<RecognizeContext | null>(null)
const candidates = ref<MediaInfo[]>([])
const resultError = ref<string | null>(null)
const activeIndex = ref(0)
const joinBusy = ref(false)
const inspectBusy = ref(false)
const toggleBusy = ref(false)
const inspectHint = ref('')
const toggleHint = ref('')
const statusText = ref('')

let debounceTimer: number | undefined
let openTimer: number | undefined
let searchSeq = 0

const modKey = /Mac|iPhone|iPad|iPod/.test(navigator.platform) ? '⌘' : 'Ctrl'
const modEnter = `${modKey}↵`

const { rendered, active, onBackdrop } = useModalOverlay({
  open: () => paletteOpen.value,
  onClose: () => closePalette(),
  dialogRef,
  inertTarget: () => '#app-content',
})

function closePalette(): void {
  paletteOpen.value = false
}

function clearDebounce(): void {
  if (debounceTimer !== undefined) {
    window.clearTimeout(debounceTimer)
    debounceTimer = undefined
  }
}

function mediaTarget(media: MediaInfo): {
  source: string
  id: string
  mediaType: MediaKind
} | null {
  const mediaType: MediaKind = media.type === 'tv' ? 'tv' : 'movie'
  if (media.tmdb_id !== null) return { source: 'tmdb', id: String(media.tmdb_id), mediaType }
  if (media.douban_id) return { source: 'douban', id: media.douban_id, mediaType }
  return null
}

const meta = computed<MetaInfo | null>(() => recognition.value?.meta_info ?? null)
const media = computed<MediaInfo | null>(() => recognition.value?.media_info ?? null)

const recogTitle = computed(() => {
  const info = media.value
  const m = meta.value
  return info?.title || m?.cn_name || m?.name || query.value.trim()
})

const recogMeta = computed(() => {
  const info = media.value
  const m = meta.value
  const parts: string[] = []
  if (info?.type === 'tv' || m?.type === 'tv') parts.push('剧集')
  else if (info?.type === 'movie' || m?.type === 'movie') parts.push('电影')
  const year = info?.year || m?.year
  if (year) parts.push(year)
  const genres = info?.genres?.slice(0, 2).join(' / ')
  if (genres) parts.push(genres)
  return parts.join(' · ')
})

const recogPoster = computed(() => posterThumbUrl(media.value?.poster_path))

const metaFields = computed(() => {
  const m = meta.value
  if (!m) return []
  const fields: { label: string; value: string }[] = []
  const add = (label: string, value: string | null | undefined): void => {
    const text = value?.trim()
    if (text) fields.push({ label, value: text })
  }
  add('季集', m.season_episode)
  add('年份', m.year)
  add('分辨率', m.resource_pix)
  add('片源', m.resource_type)
  add('画面', m.resource_effect)
  add('音轨', m.audio_encode)
  add('编码', m.video_encode)
  add('制作组', m.resource_team)
  return fields
})

function escapeRegExp(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

const rawSegments = computed<RawSegment[]>(() => {
  const m = meta.value
  const raw = m?.title || m?.subtitle || ''
  if (!raw) return []
  const tokens = [
    m?.season_episode,
    m?.resource_pix,
    m?.resource_type,
    m?.resource_effect,
    m?.video_encode,
    m?.audio_encode,
  ].filter((token): token is string => Boolean(token && token.trim()))
  if (tokens.length === 0) {
    return [{ text: raw, kind: 'title', index: 0 }]
  }
  const pattern = new RegExp(
    [...new Set(tokens)].sort((a, b) => b.length - a.length).map(escapeRegExp).join('|'),
    'gi',
  )
  const segments: RawSegment[] = []
  let last = 0
  let index = 0
  let match: RegExpExecArray | null
  while ((match = pattern.exec(raw)) !== null) {
    if (match[0].length === 0) {
      pattern.lastIndex += 1
      continue
    }
    if (match.index > last) {
      segments.push({ text: raw.slice(last, match.index), kind: 'plain', index: index++ })
    }
    segments.push({ text: match[0], kind: 'field', index: index++ })
    last = match.index + match[0].length
  }
  if (last < raw.length) {
    segments.push({ text: raw.slice(last), kind: 'plain', index: index++ })
  }
  if (segments[0] && segments[0].kind === 'plain') {
    segments[0] = { ...segments[0], kind: 'title' }
  }
  return segments
})

const trackedSubscription = computed(() => {
  const info = media.value
  if (!info) return null
  const target = mediaTarget(info)
  if (!target) return null
  const season = target.mediaType === 'tv' ? (meta.value?.begin_season ?? 1) : null
  return (
    subscriptions.value.find((entry) => {
      if (entry.media_source !== target.source || entry.media_id !== target.id) return false
      if (entry.media_type !== target.mediaType) return false
      if (target.mediaType === 'tv') return (entry.season ?? 1) === (season ?? 1)
      return true
    }) ?? null
  )
})

function scheduleOpenDetail(target: {
  source: string
  id: string
  mediaType: MediaKind
  title: string
  season: number | null
}): void {
  closePalette()
  if (openTimer !== undefined) window.clearTimeout(openTimer)
  openTimer = window.setTimeout(() => {
    openTimer = undefined
    openDetail(target)
  }, prefersReducedMotion() ? 0 : 430)
}

function openTarget(target: { source: string; id: string; mediaType: MediaKind; title: string; season: number | null }): void {
  scheduleOpenDetail(target)
}

function searchFromRecognized(): void {
  const info = media.value
  const m = meta.value
  const target = info ? mediaTarget(info) : null
  const params: Record<string, string> = {
    q: info?.title || m?.cn_name || m?.name || query.value.trim(),
  }
  if (target) {
    params.source = target.source
    params.id = target.id
    params.type = target.mediaType
    if (target.mediaType === 'tv') {
      params.season = String(m?.begin_season ?? 1)
      if (m?.begin_episode) params.episode = String(m.begin_episode)
    }
  }
  closePalette()
  void router.push({ name: 'search', query: params })
}

async function joinMedia(info: MediaInfo, m: MetaInfo | null): Promise<void> {
  const target = mediaTarget(info)
  if (!target) {
    statusText.value = '没有识别出影片编号，无法加入追更'
    return
  }
  if (joinBusy.value) return
  joinBusy.value = true
  statusText.value = ''
  try {
    const payload: SubscriptionCreateRequest = {
      title: info.title || m?.name || query.value.trim(),
      media_type: target.mediaType === 'tv' ? 'tv' : 'movie',
      media_source: target.source,
      media_id: target.id,
    }
    const year = info.year ? Number(info.year) : Number.NaN
    if (Number.isFinite(year)) payload.year = year
    const season = target.mediaType === 'tv' ? (m?.begin_season ?? 1) : null
    if (season !== null) payload.season = season
    if (target.mediaType === 'tv') {
      const entry = info.seasons.find((item) => item.season_number === (season ?? 1))
      let total = entry?.episode_count ?? undefined
      if (!total && info.tmdb_id !== null) {
        const detail = await getSeasonDetail(info.tmdb_id, season ?? 1)
        total = detail?.episode_count ?? detail?.episodes.length ?? undefined
      }
      if (total && total > 0) payload.total_episodes = total
    }
    await subscriptionsApi.create(payload)
    await refreshSubscriptions()
    scheduleOpenDetail({
      source: target.source,
      id: target.id,
      mediaType: target.mediaType,
      title: info.title,
      season,
    })
  } catch (error) {
    statusText.value = errorMessage(error, '加入追更失败')
  } finally {
    joinBusy.value = false
  }
}

function joinRecognized(): void {
  const info = media.value
  if (!info) return
  if (trackedSubscription.value) {
    openTracked()
    return
  }
  void joinMedia(info, meta.value)
}

function openTracked(): void {
  const info = media.value
  if (!info) return
  const target = mediaTarget(info)
  if (!target) return
  openTarget({
    ...target,
    title: info.title,
    season: target.mediaType === 'tv' ? (meta.value?.begin_season ?? 1) : null,
  })
}

function openCandidate(candidate: MediaInfo): void {
  const target = mediaTarget(candidate)
  if (!target) {
    statusText.value = '这部影片没有 TMDB 或豆瓣编号，无法打开详情'
    return
  }
  const season =
    target.mediaType === 'tv'
      ? (candidate.seasons.find((entry) => entry.season_number > 0)?.season_number ?? 1)
      : null
  openTarget({ ...target, title: candidate.title, season })
}

function joinCandidate(candidate: MediaInfo): void {
  const target = mediaTarget(candidate)
  if (!target) {
    openCandidate(candidate)
    return
  }
  const existing = subscriptions.value.find(
    (entry) =>
      entry.media_source === target.source &&
      entry.media_id === target.id &&
      entry.media_type === target.mediaType,
  )
  if (existing) {
    openCandidate(candidate)
    return
  }
  void joinMedia(candidate, null)
}

function goPage(path: string): void {
  closePalette()
  void router.push(path)
}

function openEngineFromPalette(): void {
  closePalette()
  const delay = prefersReducedMotion() ? 0 : 460
  window.setTimeout(() => {
    if (!paletteOpen.value) engineOpen.value = true
  }, delay)
}

async function runInspectAll(): Promise<void> {
  if (inspectBusy.value) return
  inspectBusy.value = true
  inspectHint.value = '正在巡检…'
  statusText.value = ''
  try {
    const result = await inspectAllSubscriptions()
    if (result.failed > 0 && result.checked === 0 && result.submitted === 0) {
      inspectHint.value = result.error ?? '巡检失败'
    } else if (result.checked === 0 && result.failed === 0 && result.submitted === 0) {
      inspectHint.value = '没有追更中的订阅'
    } else {
      const parts = [`已巡检 ${result.checked} 个追更`]
      if (result.submitted > 0) parts.push(`推送 ${result.submitted} 个`)
      if (result.failed > 0) parts.push(`${result.failed} 个失败`)
      inspectHint.value = parts.join('，')
    }
  } catch (error) {
    inspectHint.value = errorMessage(error, '巡检失败')
  } finally {
    inspectBusy.value = false
  }
}

async function runToggleDownloads(): Promise<void> {
  if (toggleBusy.value) return
  toggleBusy.value = true
  statusText.value = ''
  try {
    const result = await toggleAllDownloads()
    if (result.action === 'none') {
      toggleHint.value = '没有可操作的任务'
    } else {
      const verb = result.action === 'paused' ? '已暂停' : '已恢复'
      const parts = [`${verb} ${result.count} 个任务`]
      if (result.failed > 0) parts.push(`${result.failed} 个失败`)
      if (result.error && result.failed > 0) parts.push(result.error)
      toggleHint.value = parts.join('，')
    }
  } catch (error) {
    toggleHint.value = errorMessage(error, '操作失败')
  } finally {
    toggleBusy.value = false
  }
}

const goItems = computed<PaletteItem[]>(() =>
  SHELL_PAGES.map((page) => ({
    id: `go-${page.id}`,
    group: '前往',
    label: page.label,
    icon: page.icon,
    run: () => goPage(page.path),
  })),
)

const actionItems = computed<PaletteItem[]>(() => {
  const target = toggleTargetDownloads()
  const toggleLabel =
    target.action === 'pause'
      ? '暂停全部下载'
      : target.action === 'resume'
        ? '恢复全部下载'
        : '暂停或恢复全部下载'
  const items: PaletteItem[] = [
    {
      id: 'inspect-track',
      group: '操作',
      label: '巡检全部追更',
      hint: inspectHint.value || '检查所有追更中的订阅',
      icon: 'scan',
      disabled: inspectBusy.value,
      run: () => {
        void runInspectAll()
      },
    },
    {
      id: 'toggle-downloads',
      group: '操作',
      label: toggleLabel,
      hint: toggleHint.value || (target.tasks.length > 0 ? `${target.tasks.length} 个任务` : '没有可操作的任务'),
      icon: target.action === 'resume' ? 'play' : 'pause',
      disabled: target.tasks.length === 0 || toggleBusy.value,
      run: () => {
        void runToggleDownloads()
      },
    },
  ]
  if (isSuperuser.value) {
    items.push({
      id: 'priority',
      group: '操作',
      label: '管理优先级方案',
      hint: '前往控制中心',
      icon: 'filter',
      run: () => goPage('/control/profiles'),
    })
  }
  items.push(
    {
      id: 'theme',
      group: '操作',
      label: '切换主题',
      hint: theme.value === 'dark' ? '当前：深色' : '当前：浅色',
      icon: 'theme',
      run: () => {
        toggleTheme()
        closePalette()
      },
    },
    {
      id: 'engine',
      group: '操作',
      label: '引擎状态',
      hint: engineOnline.value === false ? '连接异常' : '查看版本与后台任务',
      icon: 'gauge',
      run: openEngineFromPalette,
    },
  )
  return items
})

const commandItems = computed<PaletteItem[]>(() => [...goItems.value, ...actionItems.value])

const flatItems = computed<PaletteItem[]>(() => {
  const text = query.value.trim()
  if (!text) return commandItems.value
  const items: PaletteItem[] = []
  const info = media.value
  const target = info ? mediaTarget(info) : null
  const existing = trackedSubscription.value
  items.push({
    id: 'search-source',
    group: '操作',
    label: '搜索片源',
    hint: target ? '在所有启用的站点里搜索' : '用片名搜索',
    icon: 'search',
    kb: '↵',
    run: searchFromRecognized,
  })
  if (recognition.value) {
    if (target && info) {
      items.push({
        id: 'join-track',
        group: '操作',
        label: existing
          ? existing.status === 'completed'
            ? '已完结，查看详情'
            : '已在追更，查看进度'
          : '加入追更',
        hint: existing ? '打开影片详情抽屉' : '加入后按间隔自动巡检',
        icon: existing ? 'track' : 'plus',
        kb: existing ? '↵' : modEnter,
        disabled: joinBusy.value,
        run: existing ? openTracked : joinRecognized,
        alt: openTracked,
      })
    }
  }
  const lowered = text.toLowerCase()
  for (const item of commandItems.value) {
    if (item.label.toLowerCase().includes(lowered)) items.push(item)
  }
  for (const candidate of candidates.value) {
    const targetForCandidate = mediaTarget(candidate)
    items.push({
      id: `candidate-${candidate.tmdb_id ?? candidate.douban_id ?? candidate.title}`,
      group: '候选影片',
      label: candidate.title,
      hint: [candidate.year, candidate.type === 'tv' ? '剧集' : '电影'].filter(Boolean).join(' · '),
      icon: 'film',
      poster: posterThumbUrl(candidate.poster_path),
      kb: '↵',
      run: () => openCandidate(candidate),
      alt: targetForCandidate ? () => joinCandidate(candidate) : undefined,
    })
  }
  return items
})

const groups = computed<PaletteGroup[]>(() => {
  const result: PaletteGroup[] = []
  flatItems.value.forEach((item, index) => {
    const last = result[result.length - 1]
    if (last && last.name === item.group) last.items.push({ item, index })
    else result.push({ name: item.group, items: [{ item, index }] })
  })
  return result
})

function moveActive(delta: number): void {
  const list = flatItems.value
  if (list.length === 0) return
  let next = activeIndex.value
  for (let step = 0; step < list.length; step += 1) {
    next = (next + delta + list.length) % list.length
    if (!list[next]?.disabled) break
  }
  activeIndex.value = next
  void nextTick(() => {
    const element = dialogRef.value?.querySelector<HTMLElement>('.cmdk-item.on')
    element?.scrollIntoView({ block: 'nearest' })
  })
}

function onPaletteKeydown(event: KeyboardEvent): void {
  if (event.isComposing) return
  if (event.key === 'ArrowDown') {
    event.preventDefault()
    moveActive(1)
  } else if (event.key === 'ArrowUp') {
    event.preventDefault()
    moveActive(-1)
  } else if (event.key === 'Enter') {
    event.preventDefault()
    const item = flatItems.value[activeIndex.value]
    if (!item || item.disabled) return
    if (event.metaKey || event.ctrlKey) item.alt?.()
    else item.run()
  } else if (event.key === 'Escape') {
    event.preventDefault()
    closePalette()
  }
}

function onGlobalKeydown(event: KeyboardEvent): void {
  if (event.isComposing || event.repeat) return
  if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === 'k') {
    event.preventDefault()
    if (paletteOpen.value) {
      closePalette()
      return
    }
    engineOpen.value = false
    paletteOpen.value = true
  }
}

function onGlobalPaste(event: ClipboardEvent): void {
  if (paletteOpen.value) return
  const target = event.target
  if (
    target instanceof HTMLElement &&
    target.closest('input, textarea, [contenteditable="true"]')
  ) {
    return
  }
  const firstLine =
    (event.clipboardData?.getData('text/plain') ?? '').split(/\r?\n/)[0]?.trim() ?? ''
  if (!firstLine || firstLine.length > 400) return
  const text = firstLine
  event.preventDefault()
  engineOpen.value = false
  paletteOpen.value = true
  void nextTick(() => {
    query.value = text
    inputRef.value?.focus({ preventScroll: true })
  })
}

function useSample(sample: string): void {
  query.value = sample
  inputRef.value?.focus({ preventScroll: true })
}

async function runSearch(text: string): Promise<void> {
  const seq = ++searchSeq
  pending.value = true
  resultError.value = null
  recognition.value = null
  candidates.value = []
  const [rec, page] = await Promise.allSettled([
    mediaApi.recognize({ title: text }),
    mediaApi.search({ title: text, page_size: 6 }),
  ])
  if (seq !== searchSeq) return
  if (rec.status === 'fulfilled') recognition.value = rec.value
  if (page.status === 'fulfilled') candidates.value = page.value.items
  if (rec.status === 'rejected' && page.status === 'rejected') {
    resultError.value = errorMessage(rec.reason, '搜索失败，请稍后重试')
  }
  pending.value = false
  activeIndex.value = 0
}

function scheduleSearch(value: string): void {
  clearDebounce()
  searchSeq += 1
  const text = value.trim()
  if (!text) {
    pending.value = false
    recognition.value = null
    candidates.value = []
    resultError.value = null
    debouncedQuery.value = ''
    return
  }
  debounceTimer = window.setTimeout(() => {
    debounceTimer = undefined
    debouncedQuery.value = text
    void runSearch(text)
  }, 250)
}

watch(query, (value) => {
  activeIndex.value = 0
  statusText.value = ''
  scheduleSearch(value)
})

watch(debouncedQuery, () => {
  activeIndex.value = 0
})

watch(paletteOpen, (open) => {
  if (open) {
    if (detailOpen.value) closeDetail()
    if (openTimer !== undefined) {
      window.clearTimeout(openTimer)
      openTimer = undefined
    }
    clearDebounce()
    query.value = ''
    debouncedQuery.value = ''
    pending.value = false
    recognition.value = null
    candidates.value = []
    resultError.value = null
    statusText.value = ''
    inspectHint.value = ''
    toggleHint.value = ''
    activeIndex.value = 0
    engineOpen.value = false
    void nextTick(() => inputRef.value?.focus({ preventScroll: true }))
  } else {
    clearDebounce()
    searchSeq += 1
    pending.value = false
  }
})

onMounted(() => {
  window.addEventListener('keydown', onGlobalKeydown)
  window.addEventListener('paste', onGlobalPaste)
})

onBeforeUnmount(() => {
  clearDebounce()
  if (openTimer !== undefined) {
    window.clearTimeout(openTimer)
    openTimer = undefined
  }
  window.removeEventListener('keydown', onGlobalKeydown)
  window.removeEventListener('paste', onGlobalPaste)
})
</script>

<template>
  <Teleport to="#app-overlays">
    <div v-if="rendered" class="ov cmd-ov" :class="{ on: active }">
      <div class="bk0" @click="onBackdrop"></div>
      <section
        ref="dialogRef"
        class="cmdk-panel glass pan"
        role="dialog"
        aria-modal="true"
        aria-label="命令面板"
        tabindex="-1"
        @keydown="onPaletteKeydown"
      >
        <div class="cmdk-input-row">
          <Icon name="search" />
          <input
            ref="inputRef"
            v-model="query"
            class="cmdk-input"
            type="text"
            placeholder="搜索或粘贴片名、种子名，或输入命令"
            aria-label="命令面板输入"
            autocomplete="off"
            autocapitalize="off"
            spellcheck="false"
          />
          <kbd v-if="query" class="cmdk-esc">Esc</kbd>
        </div>

        <div class="cmdk-body">
          <template v-if="!query.trim()">
            <section class="cmdk-group cmdk-samples-group" aria-label="粘贴试试">
              <h2>粘贴试试</h2>
              <div class="cmdk-samples">
                <button
                  v-for="sample in SAMPLE_SEEDS"
                  :key="sample"
                  type="button"
                  class="cmdk-sample"
                  @click="useSample(sample)"
                >
                  <Icon name="clip" />
                  <span>{{ sample }}</span>
                </button>
              </div>
            </section>

            <section
              v-for="group in groups"
              :key="group.name"
              class="cmdk-group"
              :aria-label="group.name"
            >
              <h2>{{ group.name }}</h2>
              <div class="cmdk-items">
                <button
                  v-for="entry in group.items"
                  :key="entry.item.id"
                  type="button"
                  class="cmdk-item"
                  :class="{ on: entry.index === activeIndex, 'is-disabled': entry.item.disabled }"
                  :disabled="entry.item.disabled"
                  @click="entry.item.run()"
                  @pointerenter="activeIndex = entry.index"
                >
                  <Icon v-if="entry.item.icon" :name="entry.item.icon" />
                  <span class="cmdk-item-copy">
                    <b>{{ entry.item.label }}</b>
                    <small v-if="entry.item.hint">{{ entry.item.hint }}</small>
                  </span>
                  <kbd v-if="entry.item.kb">{{ entry.item.kb }}</kbd>
                </button>
              </div>
            </section>
          </template>

          <template v-else>
            <div v-if="pending" class="cmdk-pending" role="status">
              <span class="spin" aria-hidden="true"></span>
              正在识别并搜索…
            </div>

            <template v-else>
              <section v-if="recognition" class="cmdk-group" aria-label="识别结果">
                <h2>识别结果</h2>
                <div class="cmdk-recog">
                  <img
                    v-if="recogPoster"
                    class="cmdk-poster"
                    :src="recogPoster"
                    alt=""
                    crossorigin="anonymous"
                    loading="lazy"
                    decoding="async"
                  />
                  <span v-else class="cmdk-poster cmdk-poster-fallback" aria-hidden="true">
                    <Icon name="film" />
                  </span>
                  <div class="cmdk-recog-copy">
                    <div class="cmdk-title">{{ recogTitle }}</div>
                    <div v-if="recogMeta" class="cmdk-meta">{{ recogMeta }}</div>
                    <div v-if="rawSegments.length" class="cmdk-raw">
                      <template v-for="segment in rawSegments" :key="segment.index">
                        <span
                          v-if="segment.kind !== 'plain'"
                          class="cmdk-seg"
                          :class="{ title: segment.kind === 'title' }"
                          :style="{ '--n': segment.index }"
                        >{{ segment.text }}</span>
                        <template v-else>{{ segment.text }}</template>
                      </template>
                    </div>
                    <dl v-if="metaFields.length" class="cmdk-fields">
                      <div v-for="field in metaFields" :key="field.label" class="cmdk-field">
                        <dt>{{ field.label }}</dt>
                        <dd>{{ field.value }}</dd>
                      </div>
                    </dl>
                  </div>
                </div>
              </section>

              <section
                v-for="group in groups"
                :key="group.name"
                class="cmdk-group"
                :aria-label="group.name"
              >
                <h2>{{ group.name }}</h2>
                <div class="cmdk-items">
                  <button
                    v-for="entry in group.items"
                    :key="entry.item.id"
                    type="button"
                    class="cmdk-item"
                    :class="{ on: entry.index === activeIndex, 'is-disabled': entry.item.disabled }"
                    :disabled="entry.item.disabled"
                    @click="entry.item.run()"
                    @pointerenter="activeIndex = entry.index"
                  >
                    <img
                      v-if="entry.item.poster"
                      class="cmdk-item-poster"
                      :src="entry.item.poster"
                      alt=""
                      crossorigin="anonymous"
                      loading="lazy"
                      decoding="async"
                    />
                    <Icon v-else-if="entry.item.icon" :name="entry.item.icon" />
                    <span class="cmdk-item-copy">
                      <b>{{ entry.item.label }}</b>
                      <small v-if="entry.item.hint">{{ entry.item.hint }}</small>
                    </span>
                    <kbd v-if="entry.item.kb">{{ entry.item.kb }}</kbd>
                  </button>
                </div>
              </section>

              <p v-if="resultError" class="cmdk-pending" role="alert">{{ resultError }}</p>
              <p v-else-if="!recognition && candidates.length === 0" class="cmdk-pending">
                没有识别出影片，试试完整片名或粘贴种子名。
              </p>
            </template>
          </template>
        </div>

        <footer class="cmdk-foot">
          <span><kbd>↑</kbd><kbd>↓</kbd> 选择</span>
          <span><kbd>↵</kbd> 执行</span>
          <span><kbd>{{ modEnter }}</kbd> 加入追更</span>
          <span><kbd>Esc</kbd> 关闭</span>
          <span v-if="statusText" class="cmdk-status" role="status">{{ statusText }}</span>
        </footer>
      </section>
    </div>
  </Teleport>
</template>
