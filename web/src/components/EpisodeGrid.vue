<script setup lang="ts">
import type { CSSProperties } from 'vue'
import { formatDate } from '../lib/format'

type EpisodeState = 'library' | 'downloading' | 'aired' | 'upcoming'

interface EpisodeItem {
  number: number
  title: string
  airDate: string | Date | number
  state: EpisodeState
  progress?: number
}

const props = withDefaults(
  defineProps<{
    episodes: EpisodeItem[]
    scanning?: boolean
  }>(),
  {
    scanning: false,
  },
)

function stateClass(state: EpisodeState): string {
  if (state === 'library') return 'h'
  if (state === 'downloading') return 'd'
  if (state === 'aired') return 'm'
  return ''
}

function stateLabel(state: EpisodeState): string {
  if (state === 'library') return '已入库'
  if (state === 'downloading') return '下载中'
  if (state === 'aired') return '已播出，还没有入库'
  return '未播出'
}

function tooltip(episode: EpisodeItem): string {
  return `第 ${episode.number} 集「${episode.title}」 ${formatDate(episode.airDate)} ${stateLabel(episode.state)}`
}

function episodeStyle(episode: EpisodeItem, index: number): CSSProperties {
  const progress = Math.min(1, Math.max(0, (episode.progress ?? 0) / 100))
  return { '--p': progress, '--n': index }
}
</script>

<template>
  <div class="mx" :class="{ scan: scanning }" role="list" aria-label="剧集状态">
    <span
      v-for="(episode, index) in episodes"
      :key="episode.number"
      class="ep"
      :class="stateClass(episode.state)"
      :style="episodeStyle(episode, index)"
      role="listitem"
      :title="tooltip(episode)"
      :aria-label="tooltip(episode)"
    >
      <span class="ep-num">{{ episode.number }}</span>
    </span>
  </div>
</template>
