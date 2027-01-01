<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import { errorMessage, subscriptionsApi } from '../api/client'
import type {
  MediaInfo,
  MediaType,
  PriorityProfileView,
  SeasonInfo,
  SubscriptionCheckResult,
  SubscriptionRecord,
} from '../api/types'
import AppButton from '../components/AppButton.vue'
import AsyncState from '../components/AsyncState.vue'
import EpisodeGrid from '../components/EpisodeGrid.vue'
import Icon from '../components/Icon.vue'
import SegmentedControl from '../components/SegmentedControl.vue'
import {
  buildDoubanEpisodeViews,
  buildEpisodeViews,
  getSeasonDetail,
  isAired,
  nextPendingEpisode,
  type EpisodeStatus,
  type EpisodeView,
} from '../lib/episodes'
import { formatClock, formatDate, formatInterval } from '../lib/format'
import { ambientImageUrl, backdropUrl, posterUrl } from '../lib/images'
import { getMediaInfo, mediaCacheKey, peekMediaInfo } from '../lib/mediaCache'
import { PALETTE_KEY } from '../lib/platform'
import {
  formatRequirement,
  resolutionConflict,
  subscriptionCheckMessage,
} from '../lib/status'
import { setPageAmbient } from '../stores/ambient'
import { useAuth } from '../stores/auth'
import { openDetail } from '../stores/detail'
import {
  downloads,
  profiles,
  refreshDownloads,
  refreshSubscriptions,
  refreshTransfers,
  subscriptions,
  subscriptionsError,
  subscriptionsLoaded,
  transfers,
  users,
} from '../stores/live'

type ButtonPhase = 'idle' | 'loading' | 'success' | 'error'
type FeedbackKind = 'result' | 'warn' | 'error'
type PageState = 'loading' | 'error' | 'empty' | 'ready'

interface CheckFeedback {
  text: string
  kind: FeedbackKind
  detail?: string
}

interface GridEpisode {
  number: number
  title: string
  airDate: string | null
  state: EpisodeStatus
  progress: number
  label: string
}

interface CalendarItem {
  sub: SubscriptionRecord
  view: EpisodeView
  title: string
}

interface CalendarDay {
  key: string
  relative: string
  dateText: string
  isToday: boolean
  items: CalendarItem[]
}

const router = useRouter()
const { isSuperuser } = useAuth()

const memberFilter = ref('all')
const now = ref(new Date())
const failedImages = reactive(new Set<string>())
const mediaInfoMap = reactive(new Map<string, MediaInfo | null>())
const mediaPending = new Set<string>()
const seasonMap = reactive(new Map<string, SeasonInfo | null>())
const seasonPending = new Set<string>()
const checking = reactive(new Set<number>())
const checkState = reactive<Record<number, ButtonPhase>>({})
const checkFeedback = reactive<Record<number, CheckFeedback>>({})
const rowActionState = reactive<Record<number, ButtonPhase>>({})
const rowActionMode = reactive<Record<number, 'pause' | 'resume'>>({})
const bulkState = ref<ButtonPhase>('idle')
const bulkDone = ref(0)
const bulkTotal = ref(0)
const bulkError = ref<string | null>(null)

const checkTimers = new Map<number, number>()
const toggleTimers = new Map<number, number>()
let bulkTimer: number | undefined
let clockTimer: number | undefined
let disposed = false

const memberOptions = computed(() => [
  { value: 'all', label: '所有人' },
  ...users.value.map((user) => ({ value: String(user.id), label: user.name })),
])

watch(memberOptions, (options) => {
  if (!options.some((option) => option.value === memberFilter.value)) {
    memberFilter.value = 'all'
  }
})

const visibleSubscriptions = computed(() => {
  const list = subscriptions.value.filter(
    (sub) =>
      !isSuperuser.value ||
      memberFilter.value === 'all' ||
      String(sub.user_id) === memberFilter.value,
  )
  const rank = (sub: SubscriptionRecord): number => {
    if (sub.status === 'active') return 0
    if (sub.status === 'paused') return 1
    return 2
  }
  return [...list].sort((a, b) => rank(a) - rank(b))
})

const completedCount = computed(
  () => visibleSubscriptions.value.filter((sub) => sub.status === 'completed').length,
)

const activeVisible = computed(() =>
  visibleSubscriptions.value.filter((sub) => sub.status === 'active'),
)

const pageState = computed<PageState>(() => {
  if (subscriptionsError.value && !subscriptionsLoaded.value) return 'error'
  if (!subscriptionsLoaded.value) return 'loading'
  if (visibleSubscriptions.value.length === 0) return 'empty'
  return 'ready'
})

const canCheckAll = computed(
  () =>
    checking.size === 0 &&
    activeVisible.value.length > 0 &&
    bulkState.value !== 'loading' &&
    bulkState.value !== 'success',
)

const bulkLoadingText = computed(() => `巡检中 ${bulkDone.value}/${bulkTotal.value}`)

function dateKey(date: Date): string {
  const year = date.getFullYear()
  const month = String(date.getMonth() + 1).padStart(2, '0')
  const day = String(date.getDate()).padStart(2, '0')
  return `${year}-${month}-${day}`
}

function weekdayLabel(date: Date): string {
  return `周${'日一二三四五六'[date.getDay()] ?? ''}`
}

function clearTimers(map: Map<number, number>): void {
  for (const timer of map.values()) window.clearTimeout(timer)
  map.clear()
}

function scheduleReset(
  map: Map<number, number>,
  id: number,
  delay: number,
  apply: () => void,
): void {
  const previous = map.get(id)
  if (previous !== undefined) window.clearTimeout(previous)
  const timer = window.setTimeout(() => {
    map.delete(id)
    if (!disposed) apply()
  }, delay)
  map.set(id, timer)
}

function ensureMedia(source: string, mediaType: MediaType | string, id: string | number): void {
  const key = mediaCacheKey(source, mediaType, id)
  if (!key || mediaInfoMap.has(key) || mediaPending.has(key)) return
  const cached = peekMediaInfo(source, mediaType, id)
  if (cached) {
    mediaInfoMap.set(key, cached)
    return
  }
  mediaPending.add(key)
  void getMediaInfo(source, mediaType, id)
    .then((info) => {
      if (!disposed) mediaInfoMap.set(key, info)
    })
    .finally(() => {
      mediaPending.delete(key)
    })
}

function mediaInfoFor(
  source: string,
  mediaType: MediaType | string,
  id: string | number,
): MediaInfo | null {
  const key = mediaCacheKey(source, mediaType, id)
  if (!key) return null
  if (mediaInfoMap.has(key)) return mediaInfoMap.get(key) ?? null
  return peekMediaInfo(source, mediaType, id)
}

function seasonKeyFor(sub: SubscriptionRecord): string | null {
  if (sub.media_type !== 'tv' || sub.media_source.toLowerCase() !== 'tmdb') return null
  const id = Number(sub.media_id)
  if (!Number.isInteger(id) || id <= 0) return null
  return `${id}:${sub.season ?? 1}`
}

function ensureSeason(sub: SubscriptionRecord): void {
  const key = seasonKeyFor(sub)
  if (!key || seasonMap.has(key) || seasonPending.has(key)) return
  const id = Number(sub.media_id)
  const season = sub.season ?? 1
  seasonPending.add(key)
  void getSeasonDetail(id, season)
    .then((data) => {
      if (!disposed) seasonMap.set(key, data)
    })
    .finally(() => {
      seasonPending.delete(key)
    })
}

watch(
  visibleSubscriptions,
  (list) => {
    for (const sub of list) {
      ensureMedia(sub.media_source, sub.media_type, sub.media_id)
      ensureSeason(sub)
    }
  },
  { immediate: true },
)

function episodesForSubscription(sub: SubscriptionRecord): EpisodeView[] {
  if (sub.media_type !== 'tv') return []
  const ctx = {
    mediaSource: sub.media_source,
    mediaId: sub.media_id,
    season: sub.season,
    transfers: transfers.value,
    downloads: downloads.value,
    subscription: sub,
  }
  if (sub.media_source.toLowerCase() === 'tmdb') {
    const key = seasonKeyFor(sub)
    if (!key) return buildDoubanEpisodeViews(ctx, sub)
    if (!seasonMap.has(key)) return []
    const season = seasonMap.get(key)
    if (season && season.episodes.length > 0) return buildEpisodeViews(season.episodes, ctx)
    return buildDoubanEpisodeViews(ctx, sub)
  }
  return buildDoubanEpisodeViews(ctx, sub)
}

const episodesBySub = computed<Map<number, EpisodeView[]>>(() => {
  const map = new Map<number, EpisodeView[]>()
  for (const sub of visibleSubscriptions.value) {
    map.set(sub.id, episodesForSubscription(sub))
  }
  return map
})

const gridEpisodesBySub = computed<Map<number, GridEpisode[]>>(() => {
  const map = new Map<number, GridEpisode[]>()
  for (const [id, views] of episodesBySub.value) {
    map.set(
      id,
      views.map((view) => ({
        number: view.number,
        title: view.title,
        airDate: view.airDate,
        state: view.status,
        progress: view.progress,
        label: view.label,
      })),
    )
  }
  return map
})

function imageForSub(sub: SubscriptionRecord): string | null {
  const info = mediaInfoFor(sub.media_source, sub.media_type, sub.media_id)
  const src = backdropUrl(info?.backdrop_path) ?? posterUrl(info?.poster_path)
  return src && !failedImages.has(src) ? src : null
}

watch(
  () => {
    const first = visibleSubscriptions.value[0]
    const info = first ? mediaInfoFor(first.media_source, first.media_type, first.media_id) : null
    return ambientImageUrl(info?.poster_path)
  },
  (image) => setPageAmbient('track', image),
  { immediate: true },
)

function onImageError(event: Event): void {
  const target = event.target
  if (target instanceof HTMLImageElement && target.currentSrc) failedImages.add(target.currentSrc)
}

function displayTitle(sub: SubscriptionRecord): string {
  const info = mediaInfoFor(sub.media_source, sub.media_type, sub.media_id)
  const title = info?.title?.trim() || sub.title.trim() || '未命名影片'
  if (sub.media_type === 'tv' && sub.season !== null && sub.season > 1) {
    const seasonText = `第 ${sub.season} 季`
    if (!title.includes(seasonText) && !title.includes(`第${sub.season}季`)) return `${title} ${seasonText}`
  }
  return title
}

function ownerName(sub: SubscriptionRecord): string {
  if (!isSuperuser.value) return ''
  return users.value.find((user) => user.id === sub.user_id)?.name ?? `成员 #${sub.user_id}`
}

function ownerInitial(sub: SubscriptionRecord): string {
  return ownerName(sub).trim().charAt(0) || '?'
}

function profileFor(sub: SubscriptionRecord): PriorityProfileView | null {
  if (sub.priority_profile_id !== null) {
    return profiles.value.find((profile) => profile.id === sub.priority_profile_id) ?? null
  }
  return profiles.value.find((profile) => profile.is_default) ?? null
}

function profileLabel(sub: SubscriptionRecord): string {
  if (sub.priority_profile_id === null) return ''
  const profile = profiles.value.find((entry) => entry.id === sub.priority_profile_id)
  return `方案「${profile?.name ?? `#${sub.priority_profile_id}`}」`
}

function isConflict(sub: SubscriptionRecord): boolean {
  const profile = profileFor(sub)
  if (!profile) return false
  return resolutionConflict(
    sub.resolution_filter,
    profile.rules.filter.resolutions,
    profile.rules.filter.exclude_resolutions,
  ).conflict
}

function scheduleText(sub: SubscriptionRecord): string {
  const interval = formatInterval(sub.check_interval_secs)
  const last = sub.last_checked_at
    ? `上次 ${formatClock(sub.last_checked_at, now.value)}`
    : '还没巡检'
  return `${interval}巡检，${last}`
}

function feedbackFor(sub: SubscriptionRecord): CheckFeedback | null {
  return checkFeedback[sub.id] ?? null
}

function statusClass(sub: SubscriptionRecord): Record<string, boolean> {
  const feedback = feedbackFor(sub)
  return {
    'is-warn': isConflict(sub) || feedback?.kind === 'warn',
    'is-error': !isConflict(sub) && feedback?.kind === 'error',
    'is-result': !isConflict(sub) && feedback?.kind === 'result',
  }
}

function episodeLine(view: EpisodeView): string {
  const name = view.title.trim()
  if (!name || name === `第 ${view.number} 集`) return `第 ${view.number} 集`
  return `第 ${view.number} 集「${name}」`
}

const calendarDays = computed<CalendarDay[]>(() => {
  const today = new Date(now.value)
  today.setHours(0, 0, 0, 0)
  const todayKey = dateKey(today)
  const currentYear = now.value.getFullYear()
  const days: CalendarDay[] = []
  for (let index = 0; index < 7; index += 1) {
    const date = new Date(today)
    date.setDate(today.getDate() + index)
    const key = dateKey(date)
    const relative = index === 0 ? '今天' : index === 1 ? '明天' : weekdayLabel(date)
    const month = date.getMonth() + 1
    const day = date.getDate()
    const dateText =
      date.getFullYear() !== currentYear
        ? `${date.getFullYear()}年${month}月${day}日`
        : `${month}月${day}日`
    days.push({
      key,
      relative,
      dateText,
      isToday: key === todayKey,
      items: [],
    })
  }
  const byDay = new Map(days.map((day) => [day.key, day]))
  for (const sub of visibleSubscriptions.value) {
    if (sub.media_type !== 'tv' || sub.media_source.toLowerCase() !== 'tmdb') continue
    const views = episodesBySub.value.get(sub.id) ?? []
    for (const view of views) {
      if (!view.airDate) continue
      const day = byDay.get(view.airDate.slice(0, 10))
      if (!day) continue
      day.items.push({
        sub,
        view,
        title: displayTitle(sub),
      })
    }
  }
  return days
})

function openDetailForSubscription(sub: SubscriptionRecord, episode?: number): void {
  const info = mediaInfoFor(sub.media_source, sub.media_type, sub.media_id)
  let mediaType: MediaType = sub.media_type
  if (mediaType !== 'movie' && mediaType !== 'tv') {
    mediaType =
      info?.type === 'movie' || info?.type === 'tv' ? info.type : 'unknown'
  }
  openDetail({
    source: sub.media_source,
    id: sub.media_id,
    mediaType,
    title: displayTitle(sub),
    season: sub.media_type === 'tv' ? (sub.season ?? 1) : null,
    episode: sub.media_type === 'tv' ? (episode ?? null) : null,
  })
}

function selectEpisode(sub: SubscriptionRecord, episode: { number: number }): void {
  const title = displayTitle(sub)
  const query: Record<string, string> = { q: `${title} 第 ${episode.number} 集`, title }
  const source = sub.media_source.trim().toLowerCase()
  const id = sub.media_id.trim()
  if ((source === 'tmdb' || source === 'douban') && /^\d+$/.test(id) && Number(id) > 0) {
    query.source = source
    query.id = id
    query.type = sub.media_type === 'tv' ? 'tv' : 'movie'
    if (sub.media_type === 'tv') {
      query.season = String(sub.season ?? 1)
      query.episode = String(episode.number)
    }
  }
  void router.push({ name: 'search', query })
}

function mergeSubscription(updated: SubscriptionRecord): void {
  const index = subscriptions.value.findIndex((sub) => sub.id === updated.id)
  if (index < 0) {
    subscriptions.value = [...subscriptions.value, updated]
    return
  }
  const next = [...subscriptions.value]
  next[index] = updated
  subscriptions.value = next
}

function checkFeedbackFor(result: SubscriptionCheckResult): CheckFeedback {
  const sub = result.subscription
  if (isConflict(sub)) {
    return { text: '方案和画质要求冲突，找不到片源', kind: 'warn' }
  }
  const message = result.message
  if (message.startsWith('search_failed') || message.startsWith('submit_failed')) {
    const colon = message.indexOf(':')
    const detail = colon >= 0 ? message.slice(colon + 1).trim() : ''
    return {
      text: message.startsWith('search_failed') ? '搜索失败' : '推送失败',
      kind: 'error',
      detail: detail || undefined,
    }
  }
  if (message === 'submitted') return { text: subscriptionCheckMessage(result), kind: 'result' }
  const next = nextPendingEpisode(episodesBySub.value.get(sub.id) ?? [])
  if (message === 'no_candidates' && next) {
    if (next.status === 'downloading') {
      return { text: `第 ${next.number} 集已经在下载`, kind: 'result' }
    }
    if (next.status === 'waiting') {
      return { text: `第 ${next.number} 集已下载，等待入库`, kind: 'result' }
    }
    if (next.status === 'upcoming' && next.airDate && !isAired(next.airDate)) {
      return { text: `第 ${next.number} 集 ${formatDate(next.airDate)}播出`, kind: 'result' }
    }
  }
  const profile = profileFor(sub)
  return {
    text: subscriptionCheckMessage(result, { profileName: profile?.name ?? null }),
    kind: 'result',
  }
}

async function runCheck(
  sub: SubscriptionRecord,
  fromBulk = false,
): Promise<{ ok: boolean; error: string | null }> {
  if (checking.has(sub.id)) return { ok: true, error: null }
  checking.add(sub.id)
  checkState[sub.id] = 'loading'
  delete checkFeedback[sub.id]
  try {
    const result = await subscriptionsApi.check(sub.id)
    if (disposed) return { ok: true, error: null }
    mergeSubscription(result.subscription)
    const feedback = checkFeedbackFor(result)
    checkFeedback[sub.id] = feedback
    const failed = feedback.kind === 'error'
    checkState[sub.id] = failed ? 'error' : 'success'
    scheduleReset(checkTimers, sub.id, failed ? 2000 : 1500, () => {
      if (checkState[sub.id] === (failed ? 'error' : 'success')) checkState[sub.id] = 'idle'
    })
    if (!fromBulk) {
      void refreshSubscriptions()
      if (result.submitted) void Promise.all([refreshDownloads(), refreshTransfers()])
    }
    return { ok: !failed, error: failed ? (feedback.detail ?? feedback.text) : null }
  } catch (error) {
    const message = errorMessage(error, '巡检失败')
    if (!disposed) {
      checkFeedback[sub.id] = { text: message, kind: 'error' }
      checkState[sub.id] = 'error'
      scheduleReset(checkTimers, sub.id, 2000, () => {
        if (checkState[sub.id] === 'error') checkState[sub.id] = 'idle'
      })
    }
    return { ok: false, error: message }
  } finally {
    checking.delete(sub.id)
  }
}

function scheduleBulkReset(delay: number): void {
  if (bulkTimer !== undefined) window.clearTimeout(bulkTimer)
  bulkTimer = window.setTimeout(() => {
    bulkTimer = undefined
    if (!disposed) bulkState.value = 'idle'
  }, delay)
}

async function runBulk(): Promise<void> {
  if (bulkState.value === 'loading') return
  const targets = activeVisible.value.filter((sub) => !checking.has(sub.id))
  if (targets.length === 0) return
  bulkState.value = 'loading'
  bulkDone.value = 0
  bulkTotal.value = targets.length
  bulkError.value = null
  let cursor = 0
  let failed = 0
  let firstError: string | null = null
  const worker = async (): Promise<void> => {
    while (true) {
      const index = cursor
      cursor += 1
      if (index >= targets.length) return
      const result = await runCheck(targets[index], true)
      if (!result.ok) {
        failed += 1
        if (!firstError) firstError = result.error
      }
      if (!disposed) bulkDone.value += 1
    }
  }
  await Promise.all([worker(), worker()])
  void Promise.all([refreshSubscriptions(), refreshDownloads(), refreshTransfers()])
  if (disposed) return
  if (failed > 0) {
    bulkState.value = 'error'
    bulkError.value = `有 ${failed} 个追更没有巡检完成${firstError ? `：${firstError}` : ''}`
    scheduleBulkReset(2500)
  } else {
    bulkState.value = 'success'
    scheduleBulkReset(1500)
  }
}

function toggleMode(sub: SubscriptionRecord): 'pause' | 'resume' {
  const phase = rowActionState[sub.id]
  if (phase && phase !== 'idle') {
    return rowActionMode[sub.id] ?? (sub.status === 'paused' ? 'resume' : 'pause')
  }
  return sub.status === 'paused' ? 'resume' : 'pause'
}

function toggleLabel(sub: SubscriptionRecord): string {
  return toggleMode(sub) === 'pause' ? '暂停' : '恢复'
}

function toggleIcon(sub: SubscriptionRecord): 'pause' | 'play' {
  return toggleMode(sub) === 'pause' ? 'pause' : 'play'
}

function toggleLoadingText(sub: SubscriptionRecord): string {
  return toggleMode(sub) === 'pause' ? '暂停中' : '恢复中'
}

function toggleSuccessText(sub: SubscriptionRecord): string {
  return toggleMode(sub) === 'pause' ? '已暂停' : '已恢复'
}

function toggleErrorText(sub: SubscriptionRecord): string {
  return toggleMode(sub) === 'pause' ? '暂停失败' : '恢复失败'
}

async function toggleSubscription(sub: SubscriptionRecord): Promise<void> {
  if (rowActionState[sub.id] === 'loading') return
  const mode = toggleMode(sub)
  rowActionMode[sub.id] = mode
  rowActionState[sub.id] = 'loading'
  try {
    if (mode === 'pause') await subscriptionsApi.pause(sub.id)
    else await subscriptionsApi.resume(sub.id)
    if (disposed) return
    mergeSubscription({ ...sub, status: mode === 'pause' ? 'paused' : 'active' })
    delete checkFeedback[sub.id]
    rowActionState[sub.id] = 'success'
    scheduleReset(toggleTimers, sub.id, 1200, () => {
      if (rowActionState[sub.id] === 'success') rowActionState[sub.id] = 'idle'
    })
    void refreshSubscriptions()
  } catch (error) {
    const message = errorMessage(error, mode === 'pause' ? '暂停失败' : '恢复失败')
    if (!disposed) {
      checkFeedback[sub.id] = { text: message, kind: 'error' }
      rowActionState[sub.id] = 'error'
      scheduleReset(toggleTimers, sub.id, 2000, () => {
        if (rowActionState[sub.id] === 'error') rowActionState[sub.id] = 'idle'
      })
    }
  }
}

function retryLoad(): void {
  void refreshSubscriptions()
}

onMounted(() => {
  void refreshSubscriptions()
  clockTimer = window.setInterval(() => {
    now.value = new Date()
  }, 60_000)
})

onBeforeUnmount(() => {
  disposed = true
  clearTimers(checkTimers)
  clearTimers(toggleTimers)
  if (bulkTimer !== undefined) window.clearTimeout(bulkTimer)
  if (clockTimer !== undefined) window.clearInterval(clockTimer)
})
</script>

<template>
  <div class="track-page">
    <div class="wrap">
      <header class="ph">
        <h1>追更</h1>
        <div class="head-actions">
          <SegmentedControl
            v-if="isSuperuser"
            v-model="memberFilter"
            :options="memberOptions"
            aria-label="按成员筛选追更"
          />
          <AppButton
            class="head-action"
            label="全部巡检"
            icon="scan"
            variant="sec"
            size="header"
            :state="bulkState"
            :loading-text="bulkLoadingText"
            success-text="全部已巡检"
            error-text="部分失败"
            :disabled="!canCheckAll"
            @click="runBulk"
          />
        </div>
      </header>

      <p v-if="bulkError" class="track-inline-error" role="alert">{{ bulkError }}</p>

      <AsyncState
        :state="pageState"
        loading-title="正在加载追更"
        error-title="追更没有加载出来"
        :error-message="subscriptionsError ?? undefined"
        :retrying="subscriptionsLoaded === false && subscriptionsError !== null"
        skeleton="rows"
        :rows="4"
        @retry="retryLoad"
      >
        <template #empty>
          <span class="async-empty-icon" aria-hidden="true">
            <Icon name="track" />
          </span>
          <p class="async-title">
            <span class="track-empty-wide">还没有追更。搜一部片子，或按 {{ PALETTE_KEY }} 粘贴片名。</span>
            <span class="track-empty-phone">还没有追更。搜一部片子。</span>
          </p>
        </template>

        <section class="track-week" aria-label="一周更新日历">
          <div
            v-for="day in calendarDays"
            :key="day.key"
            class="track-day"
            :class="{ 'is-today': day.isToday }"
          >
            <div class="track-day-head">
              <b>{{ day.relative }}</b>
              <span>{{ day.dateText }}</span>
            </div>
            <p v-if="day.items.length === 0" class="track-day-empty">没有更新</p>
            <div v-else class="track-day-items">
              <button
                v-for="item in day.items"
                :key="`${item.sub.id}-${item.view.number}`"
                type="button"
                class="track-cal-item"
                :class="{ 'is-paused': item.sub.status === 'paused' }"
                @click="openDetailForSubscription(item.sub, item.view.number)"
              >
                <span class="track-cal-thumb">
                  <img
                    v-if="imageForSub(item.sub)"
                    :src="imageForSub(item.sub) ?? undefined"
                    :alt="item.title"
                    crossorigin="anonymous"
                    loading="lazy"
                    decoding="async"
                    @error="onImageError"
                  />
                  <span v-else class="media-fallback" aria-hidden="true">
                    <Icon name="film" />
                  </span>
                </span>
                <b>{{ item.title }}</b>
                <span>{{ episodeLine(item.view) }}</span>
              </button>
            </div>
          </div>
        </section>

        <div class="track-list">
          <template v-for="(sub, index) in visibleSubscriptions" :key="sub.id">
            <div
              v-if="
                sub.status === 'completed' &&
                (index === 0 || visibleSubscriptions[index - 1]?.status !== 'completed')
              "
              class="track-section-title"
            >
              <h2>已完结</h2>
              <span>{{ completedCount }} 部</span>
            </div>
            <article
              class="track-row"
              :class="{
                'is-paused': sub.status === 'paused',
                'is-completed': sub.status === 'completed',
                'is-conflict': isConflict(sub),
              }"
            >
              <div class="track-row-main">
                <button
                  type="button"
                  class="track-thumb"
                  :aria-label="`查看 ${displayTitle(sub)}`"
                  @click="openDetailForSubscription(sub)"
                >
                  <img
                    v-if="imageForSub(sub)"
                    :src="imageForSub(sub) ?? undefined"
                    :alt="displayTitle(sub)"
                    crossorigin="anonymous"
                    loading="lazy"
                    decoding="async"
                    @error="onImageError"
                  />
                  <span v-else class="media-fallback" aria-hidden="true">
                    <Icon name="film" />
                  </span>
                </button>

                <div class="track-content">
                  <h2 class="track-title">{{ displayTitle(sub) }}</h2>
                  <p
                    class="track-status"
                    :class="statusClass(sub)"
                    :title="feedbackFor(sub)?.detail || undefined"
                  >
                    <template v-if="isConflict(sub)">方案和画质要求冲突，找不到片源</template>
                    <template v-else-if="feedbackFor(sub)">{{ feedbackFor(sub)?.text }}</template>
                    <template v-else>
                      <span v-if="isSuperuser" class="track-owner">
                        <i aria-hidden="true">{{ ownerInitial(sub) }}</i>
                        {{ ownerName(sub) }}
                      </span>
                      <span>{{ formatRequirement(sub.resolution_filter, sub.quality_filter) }}</span>
                      <span v-if="profileLabel(sub)">{{ profileLabel(sub) }}</span>
                      <span>{{ scheduleText(sub) }}</span>
                    </template>
                  </p>
                </div>

                <div class="track-episodes">
                  <EpisodeGrid
                    v-if="(gridEpisodesBySub.get(sub.id) ?? []).length > 0"
                    :episodes="gridEpisodesBySub.get(sub.id) ?? []"
                    :scanning="checking.has(sub.id)"
                    interactive
                    @select="selectEpisode(sub, $event)"
                  />
                </div>

                <div class="track-actions">
                  <template v-if="sub.status === 'active'">
                    <AppButton
                      label="立即巡检"
                      icon="scan"
                      variant="sec"
                      size="sm"
                      :state="checkState[sub.id] ?? 'idle'"
                      loading-text="巡检中"
                      success-text="已巡检"
                      error-text="巡检失败"
                      :disabled="bulkState === 'loading' || checking.has(sub.id)"
                      @click="runCheck(sub)"
                    />
                    <AppButton
                      :label="toggleLabel(sub)"
                      :icon="toggleIcon(sub)"
                      variant="sec"
                      size="sm"
                      :state="rowActionState[sub.id] ?? 'idle'"
                      :loading-text="toggleLoadingText(sub)"
                      :success-text="toggleSuccessText(sub)"
                      :error-text="toggleErrorText(sub)"
                      :disabled="checking.has(sub.id)"
                      @click="toggleSubscription(sub)"
                    />
                  </template>
                  <template v-else-if="sub.status === 'paused'">
                    <AppButton
                      :label="toggleLabel(sub)"
                      :icon="toggleIcon(sub)"
                      variant="sec"
                      size="sm"
                      :state="rowActionState[sub.id] ?? 'idle'"
                      :loading-text="toggleLoadingText(sub)"
                      :success-text="toggleSuccessText(sub)"
                      :error-text="toggleErrorText(sub)"
                      @click="toggleSubscription(sub)"
                    />
                  </template>
                  <template v-else>
                    <AppButton
                      label="查看"
                      icon="right"
                      variant="sec"
                      size="sm"
                      @click="openDetailForSubscription(sub)"
                    />
                  </template>
                </div>
              </div>
            </article>
          </template>
        </div>
      </AsyncState>
    </div>
  </div>
</template>
