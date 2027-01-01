<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import Icon from '../Icon.vue'
import ProgressBar from '../ProgressBar.vue'
import ProgressRing from '../ProgressRing.vue'
import { Glass } from '../../lib/glass'
import { episodeText } from '../../lib/episodes'
import { formatEta, formatPercent, formatSpeed } from '../../lib/format'
import { ambientImageUrl, posterThumbUrl } from '../../lib/images'
import { getMediaInfo } from '../../lib/mediaCache'
import { setFallbackAmbient } from '../../stores/ambient'
import { completion, completionLabel, downloadingTasks } from '../../stores/live'
import { useShell } from '../../stores/shell'

const route = useRoute()
const router = useRouter()
const { tabsCollapsed } = useShell()

const liveRef = ref<HTMLElement | null>(null)
const expanded = ref(false)
const posters = reactive(new Map<string, string | null>())
const titles = reactive(new Map<string, string>())

const activeDownloads = computed(() => downloadingTasks.value)
const firstTask = computed(() => activeDownloads.value[0] ?? null)

const visible = computed(
  () => route.meta.page !== 'transfer' && (activeDownloads.value.length > 0 || completion.value !== null),
)

const totalSpeed = computed(() =>
  activeDownloads.value
    .filter((task) => task.status === 'downloading')
    .reduce((sum, task) => sum + task.download_speed, 0),
)

const headerImage = computed(() => {
  const task = firstTask.value
  if (!task?.media_source || !task.media_id) return ''
  return posters.get(mediaKey(task.media_source, task.media_type, task.media_id)) ?? ''
})

const headerTitle = computed(() => {
  if (completion.value) {
    const { mediaSource, mediaType, mediaId, title } = completion.value
    const known = mediaSource && mediaId ? titles.get(mediaKey(mediaSource, mediaType, mediaId)) : ''
    return known || title
  }
  return firstTask.value ? taskTitle(firstTask.value) : ''
})

const headerSub = computed(() => {
  if (completion.value) return completionLabel.value
  const count = activeDownloads.value.length
  return `${formatSpeed(totalSpeed.value)} · 共 ${count} 个任务`
})

const ringValue = computed(() => {
  if (completion.value) return 100
  const task = firstTask.value
  return task ? Math.min(100, Math.max(0, task.progress * 100)) : 0
})

const liveAria = computed(() => {
  if (completion.value) return `${headerTitle.value}，${completionLabel.value}`
  if (!firstTask.value) return '下载任务'
  return `下载任务，${headerTitle.value}，${headerSub.value}`
})

const completionIcon = computed(() =>
  completion.value?.phase === 'ingested' ? 'check' : 'clock',
)

function taskEta(task: (typeof activeDownloads.value)[number]): string {
  if (task.status === 'paused') return '已暂停'
  if (task.status === 'seeding') return '等待入库'
  return formatEta(task.eta) || formatPercent(task.progress, 0)
}

function mediaKey(source: string, type: string | null | undefined, id: string): string {
  return `${source}:${type === 'tv' ? 'tv' : 'movie'}:${id}`
}

/** 影片名加集数；还没识别出影片时才显示发布名。 */
function taskTitle(task: (typeof activeDownloads.value)[number]): string {
  const known =
    task.media_source && task.media_id
      ? titles.get(mediaKey(task.media_source, task.media_type, task.media_id))
      : undefined
  return known ? `${known} ${episodeText(task.episodes)}`.trim() : task.title
}

function resolveMedia(task: (typeof activeDownloads.value)[number] | null | undefined): void {
  if (!task?.media_source || !task.media_id) return
  const type = task.media_type === 'tv' ? 'tv' : 'movie'
  const key = mediaKey(task.media_source, type, task.media_id)
  if (posters.has(key)) return
  posters.set(key, null)
  void getMediaInfo(task.media_source, type, task.media_id)
    .then((info) => {
      const poster = posterThumbUrl(info?.poster_path)
      posters.set(key, poster)
      if (info?.title) titles.set(key, info.title)
      setFallbackAmbient(ambientImageUrl(info?.poster_path))
    })
    .catch(() => undefined)
}

function toggle(): void {
  if (!visible.value) return
  expanded.value = !expanded.value
}

function goTransfer(): void {
  expanded.value = false
  void router.push({ name: 'transfer' })
}

function onDocumentPointerDown(event: Event): void {
  if (!expanded.value) return
  const root = liveRef.value
  const target = event.target
  if (!root || !(target instanceof Node)) return
  if (!root.contains(target)) expanded.value = false
}

function onDocumentKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape' && expanded.value) expanded.value = false
}

watch(
  () => (expanded.value ? activeDownloads.value : [firstTask.value]),
  (tasks) => {
    tasks.forEach(resolveMedia)
  },
  { immediate: true },
)

watch(visible, async (isVisible) => {
  if (!isVisible) expanded.value = false
  await nextTick()
  Glass.poke(600)
})

watch(expanded, async () => {
  await nextTick()
  Glass.poke(600)
})

watch(
  () => route.fullPath,
  () => {
    expanded.value = false
  },
)

watch(tabsCollapsed, async () => {
  await nextTick()
  Glass.poke(300)
})

onMounted(() => {
  Glass.add(liveRef.value, 12, 28)
  document.addEventListener('pointerdown', onDocumentPointerDown, true)
  document.addEventListener('keydown', onDocumentKeydown)
})

onBeforeUnmount(() => {
  Glass.remove(liveRef.value)
  document.removeEventListener('pointerdown', onDocumentPointerDown, true)
  document.removeEventListener('keydown', onDocumentKeydown)
})
</script>

<template>
  <section
    ref="liveRef"
    class="live glass"
    :class="{ off: !visible, ex: expanded, pan: expanded }"
    aria-label="下载任务"
  >
    <button
      class="hd"
      type="button"
      :aria-expanded="expanded"
      :aria-label="liveAria"
      :disabled="!visible"
      @click="toggle"
    >
      <img v-if="headerImage" class="th" :src="headerImage" alt="" crossorigin="anonymous" />
      <span v-else class="th live-th-fallback" aria-hidden="true">
        <Icon name="film" />
      </span>
      <span class="tx">
        <b>{{ headerTitle }}</b>
        <span class="live-sub">
          <Icon v-if="completion" class="live-state-icon" :name="completionIcon" />
          {{ headerSub }}
        </span>
      </span>
      <Icon
        v-if="completion"
        class="live-state-icon live-state-icon--large"
        :name="completionIcon"
      />
      <ProgressRing v-else class="live-ring" :value="ringValue" label="当前下载进度" />
    </button>

    <div class="live-fold" :class="{ on: expanded }" :inert="!expanded">
      <div>
        <div class="bdy">
          <div v-if="activeDownloads.length" class="live-list">
            <div v-for="task in activeDownloads" :key="`${task.downloader_id}:${task.info_hash}`" class="lr">
              <span class="lr-title">{{ taskTitle(task) }}</span>
              <span class="lr-eta">{{ taskEta(task) }}</span>
              <ProgressBar
                :value="task.progress * 100"
                :aria-label="`${taskTitle(task)} 下载进度`"
              />
            </div>
          </div>
          <p v-else class="live-empty">暂无正在下载的任务</p>
          <button class="live-all" type="button" @click="goTransfer">
            查看全部传输
            <Icon name="right" />
          </button>
        </div>
      </div>
    </div>
  </section>
</template>
