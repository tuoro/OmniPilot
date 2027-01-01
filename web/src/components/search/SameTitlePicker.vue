<script setup lang="ts">
import type { MediaInfo } from '../../api/types'
import { posterUrl } from '../../lib/images'
import { mediaRef } from '../../lib/search'

defineProps<{ films: MediaInfo[]; active: string }>()
const emit = defineEmits<{ pick: [film: MediaInfo] }>()

function key(film: MediaInfo): string {
  return mediaRef(film)?.key ?? ''
}
</script>

<template>
  <div class="same" role="group" aria-label="同名影片">
    <span class="same-label">同名影片</span>
    <div class="same-list">
      <button
        v-for="film in films"
        :key="key(film)"
        type="button"
        :class="{ on: key(film) === active }"
        :aria-pressed="key(film) === active"
        @click="emit('pick', film)"
      >
        <img v-if="film.poster_path" :src="posterUrl(film.poster_path) ?? undefined" alt="" loading="lazy" decoding="async" />
        <span class="num">{{ film.year || '年份未知' }}</span>
        <small>{{ film.type === 'tv' ? '剧集' : '电影' }}</small>
      </button>
    </div>
  </div>
</template>
