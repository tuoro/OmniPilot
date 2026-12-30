<script setup lang="ts">
import type { CSSProperties } from 'vue'
import type { EpisodeStatus } from '../lib/episodes'
import { formatDate } from '../lib/format'

interface EpisodeItem {
  number: number
  title: string
  airDate: string | Date | number | null
  state: EpisodeStatus
  progress?: number
  label?: string
}

const props = withDefaults(
  defineProps<{
    episodes: EpisodeItem[]
    scanning?: boolean
    interactive?: boolean
  }>(),
  {
    scanning: false,
    interactive: false,
  },
)

const emit = defineEmits<{
  select: [episode: EpisodeItem]
}>()

function stateClass(state: EpisodeStatus): string {
  if (state === 'library') return 'h'
  if (state === 'downloading' || state === 'waiting') return 'd'
  if (state === 'aired') return 'm'
  return ''
}

function stateLabel(episode: EpisodeItem): string {
  if (episode.label) return episode.label
  if (episode.state === 'library') return '已入库'
  if (episode.state === 'downloading') return '下载中'
  if (episode.state === 'waiting') return '已下载，等待入库'
  if (episode.state === 'aired') return '已播出，还没有入库'
  return '未播出'
}

function tooltip(episode: EpisodeItem): string {
  const date = episode.airDate === null || episode.airDate === '' ? '' : ` ${formatDate(episode.airDate)}`
  return `第 ${episode.number} 集「${episode.title}」${date} ${stateLabel(episode)}`
}

function episodeStyle(episode: EpisodeItem, index: number): CSSProperties {
  const progress = Math.min(1, Math.max(0, (episode.progress ?? 0) / 100))
  return { '--p': progress, '--n': index }
}

function onSelect(episode: EpisodeItem): void {
  if (!props.interactive) return
  emit('select', episode)
}
</script>

<template>
  <div
    class="mx"
    :class="{ scan: scanning }"
    :role="interactive ? 'group' : 'list'"
    aria-label="剧集状态"
  >
    <component
      :is="interactive ? 'button' : 'span'"
      v-for="(episode, index) in episodes"
      :key="episode.number"
      class="ep"
      :type="interactive ? 'button' : undefined"
      :class="stateClass(episode.state)"
      :style="episodeStyle(episode, index)"
      :role="interactive ? undefined : 'listitem'"
      :title="tooltip(episode)"
      :aria-label="tooltip(episode)"
      :disabled="interactive ? false : undefined"
      @click="onSelect(episode)"
    >
      <span class="ep-num">{{ episode.number }}</span>
    </component>
  </div>
</template>
